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
