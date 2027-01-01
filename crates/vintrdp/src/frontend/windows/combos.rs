//! Key combinations the local system keeps for itself (the Windows keys,
//! Alt+Tab, Alt+Esc, Ctrl+Esc, Alt+Space): a low-level keyboard hook sends
//! them to the session instead while its window is in front and either full
//! screen or "Send key combinations to remote" is on. Ctrl+Alt+Del can't be
//! caught by anything; Ctrl+Alt+End sends it.

use super::*;

/// "Send key combinations to remote": in a window too, not only full screen.
static ON: AtomicBool = AtomicBool::new(false);

pub(super) fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub(super) fn set(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Combinations go to the session now.
fn to_remote() -> bool {
    on() || is_fullscreen()
}

/// Watch the keyboard for the session's window. WH_KEYBOARD_LL came with
/// NT 4.0 SP3: before that (or if it's refused) the combinations stay local.
pub(super) unsafe fn install() {
    if SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), Some(instance()), 0).is_err() {
        eprintln!("vintrdp: no keyboard hook: key combinations stay on this computer");
    }
}

/// A key the system would act on itself, with the modifiers held now.
fn the_systems(vk: u32, alt: bool) -> bool {
    let held = |vk: VIRTUAL_KEY| {
        // SAFETY: reads the keyboard's state.
        let state = unsafe { GetAsyncKeyState(vk.0 as i32) };
        state < 0
    };
    match VIRTUAL_KEY(vk as u16) {
        VK_LWIN | VK_RWIN => true,
        VK_TAB | VK_SPACE => alt,
        VK_ESCAPE => alt || held(VK_CONTROL),
        _ => false,
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && to_remote() {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let ours = with_session(|ui| ui.hwnd).is_some_and(|hwnd| GetForegroundWindow() == hwnd);
        if ours && k.flags.0 & LLKHF_INJECTED.0 == 0 && the_systems(k.vkCode, k.flags.0 & LLKHF_ALTDOWN.0 != 0) {
            let sc = (k.scanCode as u8, k.flags.0 & LLKHF_EXTENDED.0 != 0);
            send_key(sc, k.flags.0 & LLKHF_UP.0 == 0);
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
