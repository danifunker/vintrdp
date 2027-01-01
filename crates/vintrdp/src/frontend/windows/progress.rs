//! The progress window: over the manager while it detects, and over the
//! session window while a connection is on its way. It disables the window
//! under it, says what's happening (a bold line and a detail line, with a
//! moving bar) and Cancel stops it. The macOS and GTK front ends show the
//! same.

use super::*;

/// Its client area at 96 DPI.
const W: i32 = 380;
const H: i32 = 118;
const ID_CANCEL: u16 = 2; // IDCANCEL: Escape and Enter press it too
const TIMER: usize = 1;
/// The bar's range when it moves by our own timer (see `animate`).
const STEPS: isize = 24;

struct Progress {
    hwnd: HWND,
    owner: HWND,
    title: HWND,
    detail: HWND,
    bar: HWND,
    fonts: [HFONT; 2],
    /// The bar is moved by our timer: comctl32 before 6.0 has no marquee.
    step: Option<isize>,
}

thread_local! {
    static PROGRESS: RefCell<Option<Progress>> = const { RefCell::new(None) };
    static ON_CANCEL: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(super) unsafe fn register_class() {
    let class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(progress_proc),
        hInstance: instance(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut c_void),
        lpszClassName: w!("VintrdpProgress"),
        ..Default::default()
    };
    RegisterClassExW(&class);
}

/// comctl32 6.0 or later (Windows XP on, with our manifest): it has the
/// marquee bar.
fn has_marquee() -> bool {
    #[repr(C)]
    struct DllVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
    }
    type GetVersion = unsafe extern "system" fn(*mut DllVersionInfo) -> HRESULT;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let mut info = DllVersionInfo { size: size_of::<DllVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0 };
        // SAFETY: comctl32's export with its prototype, and a structure of the size it's told.
        unsafe { win32::proc::<GetVersion>("comctl32.dll", "DllGetVersion").is_some_and(|get| get(&mut info).is_ok() && info.major >= 6) }
    })
}

/// Show the window over `owner`, or change what it says. `on_cancel` runs
/// when Cancel is pressed; the window is gone by then.
pub(super) unsafe fn show(owner: HWND, title: &str, detail: &str, on_cancel: impl FnOnce() + 'static) {
    ON_CANCEL.with(|c| *c.borrow_mut() = Some(Box::new(on_cancel)));
    let shown = PROGRESS.with(|p| {
        p.borrow().as_ref().filter(|p| p.owner == owner).map(|p| {
            set_text(p.title, title);
            set_text(p.detail, detail);
        })
    });
    if shown.is_some() {
        return;
    }
    hide();
    let dpi = dpi_of(owner);
    let px = |v: i32| v * dpi / 96;
    let style = WS_POPUP | WS_CAPTION;
    let mut rect = RECT { left: 0, top: 0, right: px(W), bottom: px(H) };
    adjust_window_rect(&mut rect, style, dpi);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    let mut over = RECT::default();
    let _ = GetWindowRect(owner, &mut over);
    let (x, y) = (over.left + (over.right - over.left - w) / 2, over.top + (over.bottom - over.top - h) / 2);
    let Ok(hwnd) = CreateWindowExW(WS_EX_DLGMODALFRAME, w!("VintrdpProgress"), w!("vintrdp"), style, x, y, w, h, Some(owner), None, Some(instance()), None) else {
        return;
    };
    theme::title_bar(hwnd);
    let font = make_font(dpi);
    let mut face = LOGFONTW::default();
    GetObjectW(HGDIOBJ(font.0), size_of::<LOGFONTW>() as i32, Some((&raw mut face).cast()));
    face.lfWeight = FW_BOLD.0 as i32;
    let bold = CreateFontIndirectW(&face);
    let child = |class: PCWSTR, text: &str, style: WINDOW_STYLE, font: HFONT, id: u16, x: i32, y: i32, w: i32, h: i32| {
        let text = wide(text);
        let c = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(text.as_ptr()),
            WS_CHILD | WS_VISIBLE | style,
            px(x),
            px(y),
            px(w),
            px(h),
            Some(hwnd),
            Some(HMENU(id as usize as *mut c_void)),
            Some(instance()),
            None,
        )
        .unwrap_or_default();
        send(c, WM_SETFONT, font.0 as usize, 0);
        c
    };
    // SS_ENDELLIPSIS (Windows 95 on): a long name ends in "..." rather than being cut.
    const SS_ENDELLIPSIS: u32 = 0x4000;
    let title_label = child(w!("STATIC"), title, WINDOW_STYLE(SS_ENDELLIPSIS), bold, 0, 16, 14, W - 32, 18);
    let detail_label = child(w!("STATIC"), detail, WINDOW_STYLE(SS_ENDELLIPSIS), font, 0, 16, 36, W - 32, 18);
    let marquee = has_marquee();
    let bar_style = WINDOW_STYLE(if marquee { PBS_MARQUEE } else { 0 });
    let bar = child(w!("msctls_progress32"), "", bar_style, font, 0, 16, 60, W - 32, 14);
    if marquee {
        send(bar, PBM_SETMARQUEE, 1, 30);
    } else {
        send(bar, PBM_SETRANGE32, 0, STEPS);
        SetTimer(Some(hwnd), TIMER, 100, None);
    }
    let cancel = child(w!("BUTTON"), "Cancel", WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), font, ID_CANCEL, W - 16 - 90, H - 12 - 28, 90, 28);
    theme::controls(hwnd);
    PROGRESS.with(|p| {
        *p.borrow_mut() = Some(Progress { hwnd, owner, title: title_label, detail: detail_label, bar, fonts: [font, bold], step: (!marquee).then_some(0) });
    });
    let _ = EnableWindow(owner, false);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetFocus(Some(cancel));
}

/// Take the window away and give its owner back.
pub(super) unsafe fn hide() {
    let Some(p) = PROGRESS.with(|p| p.borrow_mut().take()) else { return };
    if IsWindow(Some(p.owner)).as_bool() {
        let _ = EnableWindow(p.owner, true);
    }
    let _ = KillTimer(Some(p.hwnd), TIMER);
    let _ = DestroyWindow(p.hwnd);
    for f in p.fonts {
        let _ = DeleteObject(HGDIOBJ(f.0));
    }
    if IsWindow(Some(p.owner)).as_bool() {
        let _ = SetForegroundWindow(p.owner);
    }
}

/// The window, while it's up.
pub(super) fn window() -> Option<HWND> {
    PROGRESS.with(|p| p.borrow().as_ref().map(|p| p.hwnd))
}

/// The bar without a marquee: it fills, then starts again.
unsafe fn animate() {
    let next = PROGRESS.with(|p| {
        let mut p = p.borrow_mut();
        let p = p.as_mut()?;
        let step = p.step.as_mut()?;
        *step = (*step + 1) % (STEPS + 1);
        Some((p.bar, *step))
    });
    if let Some((bar, step)) = next {
        send(bar, PBM_SETPOS, step as usize, 0);
    }
}

unsafe extern "system" fn progress_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND if (wparam.0 & 0xffff) as u16 == ID_CANCEL => {
            hide();
            if let Some(cancel) = ON_CANCEL.with(|c| c.borrow_mut().take()) {
                cancel();
            }
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == TIMER => {
            animate();
            return LRESULT(0);
        }
        // No close box: Cancel is the way out.
        WM_CLOSE => return LRESULT(0),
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
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
