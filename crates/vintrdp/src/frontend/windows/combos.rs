//! Key combinations the local system keeps for itself (the Windows keys,
//! Alt+Tab, Alt+Esc, Ctrl+Esc, Alt+Space, Alt+F4): a low-level keyboard hook
//! sends every key to the session instead while its window is in front and
//! either full screen or "Send key combinations to remote" is on. Otherwise
//! they stay on this computer (see the session window's WM_SYSKEYDOWN).
//! Ctrl+Alt+Del can't be caught by anything; Ctrl+Alt+End sends it.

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
pub(super) fn to_remote() -> bool {
    on() || is_fullscreen()
}

/// Watch the keyboard for the session's window. WH_KEYBOARD_LL came with
/// NT 4.0 SP3: before that (or if it's refused) the combinations stay local.
pub(super) unsafe fn install() {
    if SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), Some(instance()), 0).is_err() {
        eprintln!("vintrdp: no keyboard hook: key combinations stay on this computer");
    }
}

/// Ctrl and Alt are both down.
fn ctrl_alt() -> bool {
    // SAFETY: reads the keyboard's state.
    let held = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } < 0;
    held(VK_CONTROL) && held(VK_MENU)
}

/// vintrdp's own keys, which the hook can't send on: Ctrl+Alt+Break (full
/// screen), Ctrl+Alt+Home (this toggle) and Ctrl+Alt+End (Ctrl+Alt+Del), as
/// the window menu's command.
fn ours(vk: u32) -> Option<usize> {
    if !ctrl_alt() {
        return None;
    }
    match VIRTUAL_KEY(vk as u16) {
        VK_CANCEL | VK_PAUSE => Some(FULLSCREEN_COMMAND),
        VK_HOME => Some(COMBOS_COMMAND),
        VK_END => Some(CAD_COMMAND),
        _ => None,
    }
}

/// While the combinations go to the session and its window is in front,
/// every key goes to it from here, before the system sees any: catching only
/// the combination's last key (Tab) would leave the rest (Shift+Alt) to the
/// system, which switches the keyboard's language on that. Text injected with
/// no key behind it (VK_PACKET) goes on to the window, which types it.
unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    const VK_PACKET: u32 = 0xe7;
    if code == HC_ACTION as i32 && to_remote() {
        let k = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let session = with_session(|ui| ui.hwnd).filter(|&hwnd| GetForegroundWindow() == hwnd);
        if let Some(hwnd) = session.filter(|_| k.flags.0 & LLKHF_INJECTED.0 == 0 && k.vkCode != VK_PACKET) {
            let down = k.flags.0 & LLKHF_UP.0 == 0;
            match ours(k.vkCode) {
                Some(command) => {
                    if down {
                        let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(command), LPARAM(0));
                    }
                }
                None => send_key((k.scanCode as u8, k.flags.0 & LLKHF_EXTENDED.0 != 0), down),
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}
