//! The status bar under the session in a window (not in full screen): Send
//! Ctrl+Alt+Del, Send key combinations to remote, Scale to window, Smooth
//! and Full screen. The macOS and GTK front ends have the same.

use super::*;

/// Its height at 96 DPI.
const H: i32 = 30;
const ID_CAD: u16 = 1;
const ID_COMBOS: u16 = 2;
const ID_SCALE: u16 = 3;
const ID_FULLSCREEN: u16 = 4;
const ID_SMOOTH: u16 = 5;

struct Bar {
    hwnd: HWND,
    combos: HWND,
    scale: HWND,
    smooth: HWND,
    buttons: Vec<(HWND, i32, i32)>,
    font: HFONT,
}

thread_local! {
    static BAR: RefCell<Option<Bar>> = const { RefCell::new(None) };
}

pub(super) unsafe fn register_class() {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(status_proc),
        hInstance: instance(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut c_void),
        lpszClassName: w!("VintrdpStatus"),
        ..Default::default()
    };
    RegisterClassExW(&class);
}

/// Make the bar in the session window `parent`.
pub(super) unsafe fn create(parent: HWND) {
    let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("VintrdpStatus"), None, WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN, 0, 0, 10, 10, Some(parent), None, Some(instance()), None) else {
        return;
    };
    let font = make_font(dpi_of(parent));
    let mut buttons = Vec::new();
    let mut control = |text: &str, style: u32, id: u16, width: i32| {
        let label = wide(text);
        let c = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            PCWSTR(label.as_ptr()),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
            0,
            0,
            10,
            10,
            Some(hwnd),
            Some(HMENU(id as usize as *mut c_void)),
            Some(instance()),
            None,
        )
        .unwrap_or_default();
        send(c, WM_SETFONT, font.0 as usize, 0);
        let x = buttons.last().map_or(6, |&(_, x, w): &(HWND, i32, i32)| x + w + 8);
        buttons.push((c, x, width));
        c
    };
    let push = BS_PUSHBUTTON as u32;
    let check = BS_AUTOCHECKBOX as u32;
    control(crate::frontend::SEND_CAD_LABEL, push, ID_CAD, 120);
    let combos = control(crate::frontend::SEND_COMBOS_LABEL, check, ID_COMBOS, 210);
    let scale = control("Scale to window", check, ID_SCALE, 112);
    let smooth = control("Smooth", check, ID_SMOOTH, 70);
    control("Full screen", push, ID_FULLSCREEN, 86);
    theme::controls(hwnd);
    BAR.with(|b| *b.borrow_mut() = Some(Bar { hwnd, combos, scale, smooth, buttons, font }));
    sync();
    layout(parent);
}

/// Its height now in `parent` (the session window), 0 when hidden (in
/// full screen). Its own style, not IsWindowVisible: that says no while the
/// session window itself isn't showing yet.
pub(super) unsafe fn height(parent: HWND) -> i32 {
    let shown = BAR.with(|b| b.borrow().as_ref().is_some_and(|b| WINDOW_STYLE(GetWindowLongPtrW(b.hwnd, GWL_STYLE) as u32).contains(WS_VISIBLE)));
    if shown { room(parent) } else { 0 }
}

/// Its height in a window, shown or not: what a window leaves for it.
pub(super) unsafe fn room(parent: HWND) -> i32 {
    if BAR.with(|b| b.borrow().is_some()) { H * dpi_of(parent) / 96 } else { 0 }
}

/// Along the bottom of the session window's client area.
pub(super) unsafe fn layout(parent: HWND) {
    let Some((hwnd, buttons)) = BAR.with(|b| b.borrow().as_ref().map(|b| (b.hwnd, b.buttons.clone()))) else { return };
    let dpi = dpi_of(parent);
    let px = |v: i32| v * dpi / 96;
    let mut client = RECT::default();
    let _ = GetClientRect(parent, &mut client);
    let h = px(H);
    let _ = SetWindowPos(hwnd, None, 0, client.bottom - h, client.right, h, SWP_NOZORDER | SWP_NOACTIVATE);
    for (c, x, w) in buttons {
        let _ = SetWindowPos(c, None, px(x), px(4), px(w), px(H - 8), SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Shown in a window, hidden in full screen.
pub(super) unsafe fn show(parent: HWND, on: bool) {
    if let Some(hwnd) = BAR.with(|b| b.borrow().as_ref().map(|b| b.hwnd)) {
        let _ = ShowWindow(hwnd, if on { SW_SHOW } else { SW_HIDE });
        layout(parent);
    }
}

/// The checkboxes follow the settings (changed from the menu or a shortcut).
pub(super) fn sync() {
    let Some((combos, scale, smooth)) = BAR.with(|b| b.borrow().as_ref().map(|b| (b.combos, b.scale, b.smooth))) else { return };
    // SAFETY: our own controls.
    unsafe {
        send(combos, BM_SETCHECK, combos::on() as usize, 0);
        send(scale, BM_SETCHECK, SCALE_TO_WINDOW.load(Ordering::Relaxed) as usize, 0);
        send(smooth, BM_SETCHECK, SMOOTH.load(Ordering::Relaxed) as usize, 0);
    }
}

unsafe extern "system" fn status_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let Some(session) = GetParent(hwnd).ok() else { return LRESULT(0) };
            match (wparam.0 & 0xffff) as u16 {
                ID_CAD => send_ctrl_alt_del(),
                ID_COMBOS => toggle_combos(session),
                ID_SCALE => toggle_scale(session),
                ID_SMOOTH => toggle_smooth(session),
                ID_FULLSCREEN => set_fullscreen(session, true),
                _ => {}
            }
            // The keys belong to the session, not the button just clicked.
            let _ = SetFocus(Some(session));
            return LRESULT(0);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if let Some(brush) = theme::control_color(msg, wparam) {
                return brush;
            }
        }
        WM_ERASEBKGND => {
            if let Some(done) = theme::erase(hwnd, wparam) {
                return done;
            }
        }
        WM_DESTROY => {
            if let Some(bar) = BAR.with(|b| b.borrow_mut().take()) {
                let _ = DeleteObject(HGDIOBJ(bar.font.0));
            }
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
