//! The screen's updates to the front end, at most so many a second. A busy
//! server changes the screen hundreds of times a second (every RDP order, every
//! VNC rectangle); drawing each is work nobody sees past the display's own
//! rate, and costs power. So a change only marks the screen changed, and a
//! thread of its own passes `Event::Updated` on at most `-F` times a second,
//! always once more after the last change, so the final screen is shown.
//! Every protocol's updates go through it; other events go straight on.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::session::{Event, Frontend};

pub(crate) struct Paced {
    inner: Arc<dyn Frontend>,
    state: Arc<(Mutex<State>, Condvar)>,
}

#[derive(Default)]
struct State {
    changed: bool,
    stopped: bool,
    /// For `-v`: changes and updates passed on since `since`.
    changes: u32,
    shown: u32,
}

impl Paced {
    /// `fps`: at most that many updates a second; 0 passes every one on.
    pub(crate) fn new(inner: Arc<dyn Frontend>, fps: u32, verbose: bool) -> Arc<dyn Frontend> {
        if fps == 0 && !verbose {
            return inner;
        }
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let (front, shared) = (inner.clone(), state.clone());
        let interval = (fps > 0).then(|| Duration::from_secs_f64(1.0 / fps as f64));
        let spawned = std::thread::Builder::new().name("pace".into()).spawn(move || run(&*front, &shared, interval, verbose));
        if spawned.is_err() {
            return inner;
        }
        Arc::new(Paced { inner, state })
    }
}

fn run(front: &dyn Frontend, state: &(Mutex<State>, Condvar), interval: Option<Duration>, verbose: bool) {
    let (lock, cv) = state;
    let mut since = Instant::now();
    loop {
        let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !s.changed && !s.stopped {
            let (next, _) = cv.wait_timeout(s, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner());
            s = next;
            if verbose {
                report(&mut s, &mut since, interval);
            }
        }
        if s.stopped {
            return;
        }
        s.changed = false;
        s.shown += 1;
        if verbose {
            report(&mut s, &mut since, interval);
        }
        drop(s);
        let sent = Instant::now();
        front.notify(Event::Updated);
        if let Some(i) = interval {
            std::thread::sleep(i.saturating_sub(sent.elapsed()));
        }
    }
}

/// With `-v`, every five seconds: how often the screen changed, and how
/// often the window was told.
fn report(s: &mut State, since: &mut Instant, interval: Option<Duration>) {
    let secs = since.elapsed().as_secs_f64();
    if secs < 5.0 {
        return;
    }
    if s.changes > 0 {
        let cap = interval.map_or("no limit".to_string(), |i| format!("at most {:.0}/s", 1.0 / i.as_secs_f64()));
        eprintln!("vintrdp: screen: {:.0} changes/s, {:.0} shown/s ({cap})", s.changes as f64 / secs, s.shown as f64 / secs);
    }
    (s.changes, s.shown) = (0, 0);
    *since = Instant::now();
}

impl Frontend for Paced {
    fn notify(&self, event: Event) {
        let (lock, cv) = &*self.state;
        match event {
            Event::Updated => {
                let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                s.changed = true;
                s.changes += 1;
                cv.notify_one();
            }
            Event::Ended(_) => {
                // The last screen first, then the end; and the thread goes.
                let pending = {
                    let mut s = lock.lock().unwrap_or_else(|e| e.into_inner());
                    s.stopped = true;
                    std::mem::take(&mut s.changed)
                };
                cv.notify_one();
                if pending {
                    self.inner.notify(Event::Updated);
                }
                self.inner.notify(event);
            }
            other => self.inner.notify(other),
        }
    }

    fn screen_size(&self) -> (u32, u32) {
        self.inner.screen_size()
    }

    fn ask(&self, title: &str, message: &str, accept: &str, reject: &str) -> bool {
        self.inner.ask(title, message, accept, reject)
    }

    fn can_capture_pointer(&self) -> bool {
        self.inner.can_capture_pointer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Frontend for Count {
        fn notify(&self, event: Event) {
            if matches!(event, Event::Updated) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// A thousand changes in a burst: a few updates, and the last change is shown.
    #[test]
    fn bursts_are_paced_and_the_last_is_shown() {
        let count = Arc::new(Count::default());
        let paced = Paced::new(count.clone(), 20, false);
        for _ in 0..1000 {
            paced.notify(Event::Updated);
        }
        std::thread::sleep(Duration::from_millis(300));
        let n = count.0.load(Ordering::SeqCst);
        assert!((1..=8).contains(&n), "{n} updates for a burst");
        // After a quiet spell, one more change is passed on promptly.
        paced.notify(Event::Updated);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(count.0.load(Ordering::SeqCst), n + 1);
    }

    #[test]
    fn no_limit_passes_every_update() {
        let count = Arc::new(Count::default());
        let paced = Paced::new(count.clone(), 0, false);
        for _ in 0..10 {
            paced.notify(Event::Updated);
        }
        assert_eq!(count.0.load(Ordering::SeqCst), 10);
    }
}
