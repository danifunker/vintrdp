//! One native front-end per OS. Each module provides
//!
//! ```ignore
//! pub fn run(config: Option<Config>) -> i32
//! ```
//!
//! which must:
//! - show the connection manager when `config` is `None`: saved connections as
//!   tiles, a details form, New, Delete, Save, Connect and About, all built on
//!   [`crate::launch`], which holds everything that isn't UI,
//! - open a native window and start [`vintrdp_core::Session`] with a
//!   [`vintrdp_core::Frontend`] implementation that forwards each
//!   [`vintrdp_core::Event`] to the UI thread,
//! - draw the framebuffer (`Session::with_framebuffer`, 0x00RRGGBB pixels)
//!   scaled to the window, keeping the aspect ratio,
//! - send keys as scancodes (`vintrdp_core::scancode`), mouse moves, buttons
//!   and wheel notches in session coordinates, and fall back to
//!   `scancode::from_us_char` for text with no key behind it (remote-control
//!   apps, on-screen keyboards), and to `Session::type_char` for characters no
//!   US key makes,
//! - call `Session::sync_locks` when the session starts and whenever its
//!   window gets the keyboard back,
//! - put text (`Event::Clipboard`) and files (`Event::ClipboardFiles`) from
//!   the server on the local clipboard,
//! - show the remote cursor (`Session::cursor`),
//! - answer `Frontend::ask` with a native modal dialog,
//! - save a tile thumbnail on close and every 15 seconds while connected,
//! - on `Event::Ended`: show the message unless the user quit or the code is
//!   0, then exit with the outcome's code,
//! - call `Session::quit` (then `Session::wait`) when the window is closed,
//!   and go back to the manager if the session came from it. The core is one
//!   session per process, so that means starting a new copy of the app.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::run;

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
mod gtk;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
pub use gtk::run;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::run;

// ---------------------------------------------------------------------------
// Shared by every front end: the session window's key commands, so all three
// say and do the same.

/// The toggle that sends the local system's key combinations (Alt+Tab, the
/// Windows key, Alt+Esc, Ctrl+Esc...) to the remote even in a window. In full
/// screen they always go there.
#[allow(dead_code)]
pub const SEND_COMBOS_LABEL: &str = "Send key combinations to remote";
/// The window title's note while that toggle is on, like a Caps Lock light.
#[allow(dead_code)]
pub const SEND_COMBOS_NOTE: &str = "key combinations go to the remote";
#[allow(dead_code)]
pub const SEND_CAD_LABEL: &str = "Send Ctrl+Alt+Del";

/// The window title with the toggle's note when it's on.
#[allow(dead_code)]
pub fn title_with_note(title: &str, combos: bool) -> String {
    if combos { format!("{title} \u{2014} {SEND_COMBOS_NOTE}") } else { title.to_string() }
}

/// Ctrl+Alt+Del, which the local system keeps for itself, as key events.
#[allow(dead_code)]
pub fn send_ctrl_alt_del(session: &vintrdp_core::Session) {
    use vintrdp_core::scancode::{LALT, LCTRL};
    const DELETE: vintrdp_core::scancode::Scancode = (0x53, true);
    for (key, down) in [(LCTRL, true), (LALT, true), (DELETE, true), (DELETE, false), (LALT, false), (LCTRL, false)] {
        session.key(key.0, key.1, down);
    }
}

/// Scale `src` (`sw` by `sh`, 0x00RRGGBB) up to `dw` by `dh` into `out`,
/// bilinearly: each pixel a blend of the four nearest, in 8-bit fixed point.
/// Red and blue are blended together in one u32, green on its own.
#[allow(dead_code)] // Windows only: macOS and GTK have their own
pub fn smooth_scale(src: &[u32], sw: usize, sh: usize, dw: usize, dh: usize, out: &mut Vec<u32>) {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    smooth_scale_on(src, sw, sh, dw, dh, out, cores);
}

/// [`smooth_scale`] on up to `cores` threads, a band of rows each.
fn smooth_scale_on(src: &[u32], sw: usize, sh: usize, dw: usize, dh: usize, out: &mut Vec<u32>, cores: usize) {
    out.clear();
    out.resize(dw * dh, 0);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh {
        return;
    }
    // Where each destination column and row samples, pixel centres aligned:
    // the left/top source pixel and the weight (0..=256) of the next one.
    let sample = |d: usize, dn: usize, sn: usize| -> (usize, u32) {
        let pos = ((2 * d + 1) * sn * 256 / (2 * dn)).saturating_sub(128);
        let i = (pos >> 8).min(sn - 1);
        (i, if i + 1 < sn { (pos & 0xff) as u32 } else { 0 })
    };
    let columns: Vec<(usize, u32)> = (0..dw).map(|x| sample(x, dw, sw)).collect();
    let blend = |a: u32, b: u32, t: u32| -> u32 {
        let (rb, g) = (a & 0xff00ff, a & 0xff00);
        let rb = (rb + (((b & 0xff00ff).wrapping_sub(rb)).wrapping_mul(t) >> 8)) & 0xff00ff;
        let g = (g + (((b & 0xff00).wrapping_sub(g)).wrapping_mul(t) >> 8)) & 0xff00;
        rb | g
    };
    let rows = |first: usize, out: &mut [u32]| {
        for (i, row) in out.chunks_exact_mut(dw).enumerate() {
            let (sy, ty) = sample(first + i, dh, sh);
            let top = &src[sy * sw..][..sw];
            let bottom = &src[(sy + (ty > 0) as usize) * sw..][..sw];
            for (o, &(sx, tx)) in row.iter_mut().zip(&columns) {
                let next = sx + (tx > 0) as usize;
                let upper = blend(top[sx], top[next], tx);
                let lower = blend(bottom[sx], bottom[next], tx);
                *o = blend(upper, lower, ty);
            }
        }
    };
    // A band of rows for each core: a full screen is a few million pixels.
    if cores < 2 || dw * dh < 256 * 1024 {
        rows(0, out);
        return;
    }
    let band = dh.div_ceil(cores);
    std::thread::scope(|scope| {
        for (i, chunk) in out.chunks_mut(band * dw).enumerate() {
            let rows = &rows;
            scope.spawn(move || rows(i * band, chunk));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::smooth_scale;

    #[test]
    fn smooth_scale_blends_between_pixels() {
        // Black and white side by side, doubled: the ends stay, the middle blends.
        let mut out = Vec::new();
        smooth_scale(&[0x000000, 0xffffff], 2, 1, 4, 1, &mut out);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0], 0x000000);
        assert_eq!(out[3], 0xffffff);
        let grey = |p: u32| (p >> 16 & 0xff, p >> 8 & 0xff, p & 0xff);
        let (r, g, b) = grey(out[1]);
        assert!(r == g && g == b && (32..=96).contains(&r), "{:06x}", out[1]);
        let (r, ..) = grey(out[2]);
        assert!((160..=224).contains(&r), "{:06x}", out[2]);
        // Each channel on its own: red doesn't bleed into green.
        smooth_scale(&[0xff0000, 0x0000ff], 2, 1, 3, 1, &mut out);
        assert_eq!(out[1] >> 8 & 0xff, 0);
        // A big one in bands on four threads is the same as on one.
        let src: Vec<u32> = (0..64u32 * 48).map(|i| i.wrapping_mul(2654435761) & 0xffffff).collect();
        let mut one = Vec::new();
        super::smooth_scale_on(&src, 64, 48, 1280, 960, &mut one, 1);
        super::smooth_scale_on(&src, 64, 48, 1280, 960, &mut out, 4);
        assert_eq!(out, one);
        assert_eq!(out[0], src[0]);
        // One colour stays that colour everywhere.
        smooth_scale(&[0x123456; 4], 2, 2, 5, 7, &mut out);
        assert!(out.iter().all(|&p| p == 0x123456));
    }
}
