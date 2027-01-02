//! macOS front-end: AppKit via objc2.
//!
//! An `NSView` subclass draws the framebuffer with CoreGraphics and turns
//! key/mouse events into RDP input. Events from the rdesktop thread are
//! posted to the main queue with GCD. The view is also the window's delegate.

use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSApplicationTerminateReply, NSBackingStoreType, NSBeep,
    NSButton, NSControlStateValueOff, NSControlStateValueOn, NSCursor, NSEvent, NSEventModifierFlags,
    NSBorderType, NSGraphicsContext, NSGridCellPlacement, NSGridRowAlignment, NSGridView, NSImage, NSMenu, NSMenuItem, NSPopUpButton, NSResponder, NSScreen,
    NSScrollView, NSProgressIndicator, NSProgressIndicatorStyle, NSSecureTextField, NSSlider, NSStackView, NSImageView, NSColor, NSBezierPath, NSTextAlignment, NSLineBreakMode, NSTextFieldDelegate, NSModalResponseOK, NSOpenPanel, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardWriting, NSPasteboardTypeString, NSDragOperation, NSDraggingInfo, NSImageScaling,  NSControlTextEditingDelegate, NSTextField, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CFMachPort, CFRetained, CFRunLoop, CGFloat, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGContext, CGDataProvider, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
    CGAssociateMouseAndMouseCursorPosition, CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
    CGInterpolationQuality, CGWarpMouseCursorPosition,
};
use objc2_app_kit::{
    NSAboutPanelOptionApplicationIcon, NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion,
    NSAboutPanelOptionCredits, NSAboutPanelOptionKey, NSAboutPanelOptionVersion, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSLinkAttributeName, NSMutableParagraphStyle, NSParagraphStyleAttributeName,
};
use objc2_foundation::{NSArray, NSNumber, NSAttributedString, NSAttributedStringKey, NSData, NSDictionary, NSMutableAttributedString, NSURL, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, ns_string};

use vintrdp_core::scancode::{self, Scancode};
use vintrdp_core::{Config, CursorShape, Event, Frontend, MouseButton, Session};

use crate::launch::{self, DEPTHS, Form, Picture, ServerKind, SIZES, Store, TileImage, remember, size_index, size_label};

pub fn run(config: Option<Config>) -> i32 {
    let mtm = MainThreadMarker::new().expect("must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    install_menu(&app, mtm);
    // The delegate is weak in AppKit; this one lives until exit.
    let delegate: Retained<AppDelegate> = unsafe { msg_send![AppDelegate::alloc(mtm), init] };
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    std::mem::forget(delegate);
    if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(launch::APP_ICON)) {
        // SAFETY: setting the Dock icon to a valid image.
        unsafe { app.setApplicationIconImage(Some(&icon)) };
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);

    match config {
        Some(c) => start_session(mtm, c, None),
        None => show_manager(mtm),
    }
    app.run();
    0
}

// ---------------------------------------------------------------------------
// Sessions: one app, any number of session windows, each with its own
// Session. The connection manager stays open beside them.

thread_local! {
    /// The open session windows, in the order they were opened. A window
    /// leaves the list once it has closed and its session has finished.
    static SESSIONS: RefCell<Vec<SessionWindow>> = const { RefCell::new(Vec::new()) };
    /// Where the next session window goes, so they don't stack exactly.
    static CASCADE: Cell<NSPoint> = const { Cell::new(NSPoint::new(0.0, 0.0)) };
}

struct SessionWindow {
    id: u64,
    window: Retained<NSWindow>,
    view: Retained<RdpView>,
}

/// The session window `id`, if it's still open.
fn find_session(id: u64) -> Option<(Retained<NSWindow>, Retained<RdpView>)> {
    SESSIONS.with(|s| s.borrow().iter().find(|w| w.id == id).map(|w| (w.window.clone(), w.view.clone())))
}

fn session_views() -> Vec<Retained<RdpView>> {
    SESSIONS.with(|s| s.borrow().iter().map(|w| w.view.clone()).collect())
}

/// Save the current screen as the connection's tile picture. `background`
/// encodes on another thread (used while the session runs).
fn save_thumbnail(view: &RdpView, background: bool) {
    let Some(id) = view.ivars().saved_id.borrow().clone() else { return };
    let Some(session) = view.ivars().session.get() else { return };
    let Some((w, h, px)) = session.with_framebuffer(|w, h, px| (w, h, px.to_vec())) else { return };
    let work = move || {
        if let Err(e) = launch::save_thumbnail(&id, w, h, &px) {
            eprintln!("vintrdp: could not save thumbnail: {e}");
        }
    };
    if background {
        std::thread::spawn(work);
    } else {
        work();
    }
}

/// Connect in a new window. `saved_id` names the saved connection (for its
/// tile picture), if the manager started it. The window appears once the
/// server sends its first screen; until then the manager says "Connecting".
fn start_session(mtm: MainThreadMarker, config: Config, saved_id: Option<String>) {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let view = RdpView::new(mtm, NSSize::new(config.width as f64, config.height as f64));
    view.ivars().id.set(id);
    view.ivars().saved_id.replace(saved_id);
    let title = config.window_title();
    view.ivars().title.replace(title.strip_suffix(" - vintrdp").unwrap_or(&title).to_string());
    view.ivars().server.replace(config.server.to_ascii_lowercase());
    view.ivars().scale.set(config.scale);
    view.ivars().smooth.set(config.smooth);
    view.ivars().geometry.set(config.window);
    let window = make_window(mtm, &view, &config);
    SESSIONS.with(|s| s.borrow_mut().push(SessionWindow { id, window, view: view.clone() }));
    update_manager_status();

    let screen = NSScreen::mainScreen(mtm).map(|s| s.visibleFrame().size).unwrap_or(NSSize::new(1440.0, 900.0));
    let frontend = Arc::new(MacFrontend { id, screen: (screen.width as u32, screen.height as u32), redraw_queued: view.ivars().redraw_queued.clone() });
    match Session::start(config, frontend) {
        Ok(session) => {
            let _ = view.ivars().session.set(session);
        }
        Err(e) => {
            alert(mtm, "Could not start the session", &e);
            view.finish_session();
        }
    }
}

/// The server sent its first screen: show the window, and tuck the manager
/// away in the Dock if this session came from it.
fn session_connected(window: &NSWindow, view: &RdpView) {
    let mtm = MainThreadMarker::from(view);
    view.ivars().connected.set(true);
    // The progress sheet goes before the manager goes to the Dock.
    update_manager_status();
    match view.ivars().geometry.get() {
        Some(g) => place_window(window, g),
        None => {
            window.center();
            CASCADE.set(window.cascadeTopLeftFromPoint(CASCADE.get()));
        }
    }
    NSApplication::sharedApplication(mtm).activate();
    window.makeKeyAndOrderFront(None);
    window.makeFirstResponder(Some(view));
    view.sync_locks(NSEvent::modifierFlags_class());
    if view.ivars().saved_id.borrow().is_some() {
        with_manager(|m| {
            let w = m.window();
            if w.isVisible() && !w.isMiniaturized() {
                w.miniaturize(None);
            }
        });
    }
    update_manager_status();
}

/// `-G`: the window's content size, and its place on its screen's visible part
/// (less the menu bar and Dock), counted from the top left as X11 has it.
fn place_window(window: &NSWindow, g: vintrdp_core::WindowGeometry) {
    // The size is the session's: the status bar goes under it.
    window.setContentSize(NSSize::new(g.width as f64, g.height as f64 + STATUS_H));
    let frame = window.frame();
    let Some(visible) = window.screen().or_else(|| NSScreen::mainScreen(MainThreadMarker::from(window))).map(|s| s.visibleFrame()) else { return };
    let (fw, fh) = (frame.size.width as i32, frame.size.height as i32);
    let (vx, vy, vw, vh) = (visible.origin.x as i32, visible.origin.y as i32, visible.size.width as i32, visible.size.height as i32);
    let x = g.x.map_or(vx + (vw - fw) / 2, |o| o.place(vx, vw, fw));
    let top = g.y.map_or((vh - fh) / 2, |o| o.place(0, vh, fh));
    // AppKit counts up from the bottom.
    window.setFrameOrigin(NSPoint::new(x as f64, (vy + vh - top - fh) as f64));
}

/// A session's window has closed and its session has finished (`code` is
/// its exit status). With none left, the manager comes back; started from
/// the command line with no manager, the app exits.
fn session_gone(id: u64, code: i32) {
    let mtm = MainThreadMarker::new().unwrap();
    SESSIONS.with(|s| s.borrow_mut().retain(|w| w.id != id));
    update_manager_status();
    if SESSIONS.with(|s| s.borrow().is_empty()) {
        if MANAGER.with(|m| m.get().is_some()) {
            show_manager_window(mtm);
        } else {
            std::process::exit(code);
        }
    }
}

/// The sessions still connecting, not yet ended or given up.
fn connecting_views() -> Vec<Retained<RdpView>> {
    session_views().into_iter().filter(|v| !v.ivars().connected.get() && !v.ivars().closed.get() && !v.ivars().ended.get()).collect()
}

/// The manager's subtitle lists the sessions still connecting, and its
/// progress sheet says what the first is waiting on.
fn update_manager_status() {
    // A session window stays hidden until it connects, so what it's waiting
    // on ("Server busy, trying again…", "Authenticating…": the part of its
    // title before "… ") shows here.
    let views = connecting_views();
    if !DETECTING.with(|d| d.borrow().is_some()) {
        match views.first() {
            Some(v) => {
                let name = v.ivars().title.borrow().clone();
                let status = v.ivars().window_title.borrow().split_once("\u{2026} ").map(|(s, _)| format!("{s}\u{2026}"));
                show_progress(&format!("Connecting to {name}\u{2026}"), status.as_deref().unwrap_or(""));
            }
            None => hide_progress(),
        }
    }
    let connecting: Vec<String> = views
        .iter()
        .map(|v| {
            let name = v.ivars().title.borrow().clone();
            match v.ivars().window_title.borrow().split_once("\u{2026} ") {
                Some((status, _)) => format!("{name} ({status})"),
                None => name,
            }
        })
        .collect();
    let text = if connecting.is_empty() { String::new() } else { format!("Connecting to {}\u{2026}", connecting.join(", ")) };
    with_manager(|m| m.window().setSubtitle(&NSString::from_str(&text)));
}

struct MacFrontend {
    id: u64,
    screen: (u32, u32),
    /// Set while a redraw is queued, so a burst of updates costs one dispatch.
    redraw_queued: Arc<AtomicBool>,
}

impl Frontend for MacFrontend {
    fn notify(&self, event: Event) {
        if matches!(event, Event::Updated) && self.redraw_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        let id = self.id;
        DispatchQueue::main().exec_async(move || handle_event(id, event));
    }

    fn screen_size(&self) -> (u32, u32) {
        self.screen
    }

    fn can_capture_pointer(&self) -> bool {
        true
    }

    fn ask(&self, title: &str, message: &str, accept: &str, reject: &str) -> bool {
        let (tx, rx) = mpsc::channel();
        let (title, message, accept, reject) = (title.to_owned(), message.to_owned(), accept.to_owned(), reject.to_owned());
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().unwrap();
            let a = NSAlert::new(mtm);
            a.setMessageText(&NSString::from_str(&title));
            a.setInformativeText(&NSString::from_str(&message));
            a.addButtonWithTitle(&NSString::from_str(&accept));
            a.addButtonWithTitle(&NSString::from_str(&reject));
            let _ = tx.send(a.runModal() == NSAlertFirstButtonReturn);
        });
        rx.recv().unwrap_or(false)
    }
}

fn handle_event(id: u64, event: Event) {
    let mtm = MainThreadMarker::new().unwrap();
    // Events still on their way from a session whose window has gone.
    let Some((window, view)) = find_session(id) else { return };
    match event {
        Event::Resized { width, height } => {
            // `-G` gave the window its own size.
            if view.ivars().geometry.get().is_none() && !view.fullscreen() {
                window.setContentSize(NSSize::new(width as f64, height as f64 + STATUS_H));
            }
            if !view.ivars().connected.get() && !view.ivars().closed.get() {
                session_connected(&window, &view);
            }
            view.setNeedsDisplay(true);
        }
        Event::Updated => {
            view.ivars().redraw_queued.store(false, Ordering::Release);
            view.setNeedsDisplay(true);
            // Refresh the tile picture now and then, so a dropped connection
            // still leaves a recent one.
            let last = view.ivars().last_thumbnail.get();
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(15)) {
                view.ivars().last_thumbnail.set(Some(Instant::now()));
                save_thumbnail(&view, true);
            }
        }
        Event::Cursor => {
            if let Some(session) = view.ivars().session.get() {
                view.ivars().cursor.replace(Some(make_cursor(&session.cursor())));
                window.invalidateCursorRectsForView(&view);
            }
        }
        Event::Title(t) => {
            view.ivars().window_title.replace(t);
            view.show_title(&window);
            if !view.ivars().connected.get() {
                update_manager_status();
            }
        }
        Event::PointerMode { relative } => {
            view.ivars().relative.set(relative);
            if !relative {
                view.release_pointer();
            }
            view.show_title(&window);
        }
        Event::Message(m) => eprintln!("vintrdp: {m}"),
        Event::Bell => NSBeep(),
        Event::Clipboard(text) => {
            let board = NSPasteboard::generalPasteboard();
            board.clearContents();
            // SAFETY: AppKit's own pasteboard type constant.
            unsafe { board.setString_forType(&NSString::from_str(&text), NSPasteboardTypeString) };
        }
        Event::ClipboardFiles(paths) => {
            let urls: Vec<Retained<NSURL>> = paths.iter().map(|p| NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()))).collect();
            let objects: Vec<&ProtocolObject<dyn NSPasteboardWriting>> = urls.iter().map(|u| ProtocolObject::from_ref(&**u)).collect();
            let board = NSPasteboard::generalPasteboard();
            board.clearContents();
            board.writeObjects(&NSArray::from_slice(&objects));
        }
        Event::WarpPointer { x, y } => view.warp_pointer(&window, x, y),
        Event::Ended(outcome) => {
            if view.ivars().closed.get() {
                return; // the window was closed: nothing to tell
            }
            let name = view.ivars().title.borrow().clone();
            view.ivars().ended.set(true);
            if !view.ivars().connected.get() {
                // It never got as far as a screen: say why over the manager,
                // which is still there to fix the settings in.
                update_manager_status();
                if !outcome.user_quit && (outcome.code != 0 || !outcome.message.is_empty()) {
                    if MANAGER.with(|m| m.get().is_some()) {
                        show_manager_window(mtm);
                    }
                    let mut message = outcome.message.clone();
                    // Windows XP and 2000 Professional take one connection:
                    // a second hangs up, or takes over with a password.
                    let server = view.ivars().server.borrow().clone();
                    let twin = session_views().iter().any(|v| v.ivars().id.get() != id && !v.ivars().closed.get() && *v.ivars().server.borrow() == server);
                    if twin {
                        message.push_str(
                            "\n\nAnother window is already connected to this computer. Windows XP and 2000 Professional take only one connection at a time: close that window (or connect with the password, which takes its session over) and try again.",
                        );
                    }
                    alert(mtm, &format!("Could not connect to {name}"), &message);
                }
            } else if !outcome.user_quit && outcome.code != 0 {
                alert(mtm, &format!("The session with {name} ended"), &outcome.message);
            }
            window.close();
            // A window that never showed may not say it closed.
            view.finish_session();
        }
    }
}

// ---------------------------------------------------------------------------
// The session view

#[derive(Default)]
struct ViewIvars {
    /// This window's place in SESSIONS.
    id: Cell<u64>,
    session: OnceCell<Session>,
    /// The saved connection, for its tile picture.
    saved_id: RefCell<Option<String>>,
    /// What to call the connection in messages.
    title: RefCell<String>,
    /// The computer it's connected to, as given (for the one-connection hint).
    server: RefCell<String>,
    /// The server has sent a screen, so the window is showing.
    connected: Cell<bool>,
    /// The window has closed (or is closing): the session is on its way out.
    closed: Cell<bool>,
    /// The session has ended (the window may still be open).
    ended: Cell<bool>,
    /// Scale the session to the window (`-S`, "Scale to window"); else 1:1.
    scale: Cell<bool>,
    /// "Smooth scaling": scaled up with interpolation, not pixel by pixel.
    smooth: Cell<bool>,
    smooth_box: OnceCell<Retained<NSButton>>,
    /// `-G`: the window's size and place, instead of the session's size.
    geometry: Cell<Option<vintrdp_core::WindowGeometry>>,
    /// "Send key combinations to remote": ⌘Tab, ⌘Space and the like go to the
    /// server in a window too (in full screen they always do).
    combos: Cell<bool>,
    /// The status bar under the session, and its two checkboxes.
    bar: OnceCell<Retained<NSView>>,
    combos_box: OnceCell<Retained<NSButton>>,
    scale_box: OnceCell<Retained<NSButton>>,
    redraw_queued: Arc<AtomicBool>,
    last_thumbnail: Cell<Option<Instant>>,
    /// A Command key is down with nothing pressed since: let go, it's a tap
    /// of the Windows key (see modifier_changed).
    command_tap: Cell<bool>,
    /// The title the session gave the window, before any mouse hint.
    window_title: RefCell<String>,
    /// The server's mouse takes only movements (QEMU with a PS/2 mouse):
    /// a click captures the Mac's pointer to send them.
    relative: Cell<bool>,
    /// The pointer is captured: hidden, held still, its movements sent.
    captured: Cell<bool>,
    /// Fractional movement not yet sent, in session pixels.
    motion_left: Cell<(f64, f64)>,
    cursor: RefCell<Option<Retained<NSCursor>>>,
    /// Keys we've sent as pressed, released again when focus is lost.
    held: RefCell<Vec<Scancode>>,
    /// Fractional trackpad scrolling not yet sent as a wheel notch.
    wheel: Cell<f64>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; RdpView has no Drop impl.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewIvars]
    struct RdpView;

    impl RdpView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            false
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw();
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            if let Some(cursor) = self.ivars().cursor.borrow().as_ref() {
                self.addCursorRect_cursor(self.bounds(), cursor);
            }
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, _sender: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(performDragOperation:))]
        fn perform_drag(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            self.files_dropped(sender);
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            self.press(event);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            trace_key("up", event);
            if text_key(event).is_some() {
                return; // already sent as a complete keystroke on key-down
            }
            if let Some(sc) = scancode::from_mac_keycode(event.keyCode()) {
                self.send_key(sc, false);
            }
            self.sync_modifiers(event.modifierFlags());
        }

        /// Command-key combinations arrive here instead of keyDown:. Send
        /// them to the server (Command acts as Ctrl), except Cmd-Q.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            const KVK_Q: u16 = 0x0c;
            let cmd = event.modifierFlags().contains(NSEventModifierFlags::Command);
            let ours = cmd && event.keyCode() != KVK_Q && !is_fullscreen_key(event.keyCode(), event.modifierFlags());
            if ours {
                self.press(event);
            }
            ours
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            self.modifier_changed(event);
        }

        /// Session ▸ Send Key Combinations to Remote, ⌃⌥Home, the status bar.
        #[unsafe(method(toggleCombos:))]
        fn toggle_combos(&self, _sender: Option<&AnyObject>) {
            self.ivars().combos.set(!self.ivars().combos.get());
            if self.combos_active() {
                ensure_tap();
            }
            self.toggles_changed();
        }

        /// Session ▸ Send Ctrl+Alt+Del, ⌃⌥End, the status bar.
        #[unsafe(method(sendCtrlAltDel:))]
        fn send_cad(&self, _sender: Option<&AnyObject>) {
            if let Some(s) = self.session() {
                crate::frontend::send_ctrl_alt_del(s);
            }
            self.refocus();
        }

        /// Session ▸ Smooth Scaling, the status bar.
        #[unsafe(method(toggleSmooth:))]
        fn toggle_smooth(&self, _sender: Option<&AnyObject>) {
            self.ivars().smooth.set(!self.ivars().smooth.get());
            self.setNeedsDisplay(true);
            self.toggles_changed();
        }

        /// Session ▸ Scale to Window, the status bar.
        #[unsafe(method(toggleScale:))]
        fn toggle_scale(&self, _sender: Option<&AnyObject>) {
            self.ivars().scale.set(!self.ivars().scale.get());
            self.setNeedsDisplay(true);
            self.toggles_changed();
        }

        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            let state = |on: bool| if on { NSControlStateValueOn } else { NSControlStateValueOff };
            match item.action() {
                Some(a) if a == sel!(toggleCombos:) => item.setState(state(self.ivars().combos.get())),
                Some(a) if a == sel!(toggleScale:) => item.setState(state(self.ivars().scale.get())),
                Some(a) if a == sel!(toggleSmooth:) => item.setState(state(self.ivars().smooth.get())),
                _ => {}
            }
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            self.button(e, MouseButton::Left, true);
        }
        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            self.button(e, MouseButton::Left, false);
        }
        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, e: &NSEvent) {
            self.button(e, MouseButton::Right, true);
        }
        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, e: &NSEvent) {
            self.button(e, MouseButton::Right, false);
        }
        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, e: &NSEvent) {
            if e.buttonNumber() == 2 {
                self.button(e, MouseButton::Middle, true);
            }
        }
        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, e: &NSEvent) {
            if e.buttonNumber() == 2 {
                self.button(e, MouseButton::Middle, false);
            }
        }
        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            self.motion(e);
        }
        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) {
            self.motion(e);
        }
        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, e: &NSEvent) {
            self.motion(e);
        }
        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, e: &NSEvent) {
            self.motion(e);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            self.ivars().command_tap.set(false);
            let Some((session, (x, y))) = self.session().zip(self.to_session(e)) else { return };
            // Trackpads report points; a wheel notch is roughly 10 of them.
            let delta = if e.hasPreciseScrollingDeltas() { e.scrollingDeltaY() / 10.0 } else { e.scrollingDeltaY() };
            let mut acc = self.ivars().wheel.get() + delta;
            while acc.abs() >= 1.0 {
                session.wheel(acc > 0.0, x, y);
                acc -= acc.signum();
            }
            self.ivars().wheel.set(acc);
        }
    }

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for RdpView {}

    // SAFETY: NSWindowDelegate has no safety requirements.
    unsafe impl NSWindowDelegate for RdpView {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _n: &NSNotification) {
            self.finish_session();
        }

        // Text copied elsewhere reaches the server when you come back here.
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _n: &NSNotification) {
            self.sync_locks(NSEvent::modifierFlags_class());
            let Some(s) = self.session() else { return };
            let board = NSPasteboard::generalPasteboard();
            let files = file_paths(&board);
            if !files.is_empty() {
                launch::offer_clipboard_files(s.clone(), files);
            // SAFETY: AppKit's own pasteboard type constant.
            } else if let Some(text) = unsafe { board.stringForType(NSPasteboardTypeString) } {
                s.set_clipboard(&text.to_string());
            }
        }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn window_did_enter_full_screen(&self, _n: &NSNotification) {
            self.layout_bar();
            ensure_tap();
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _n: &NSNotification) {
            self.layout_bar();
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _n: &NSNotification) {
            // ⌘-Tab away is no Windows-key tap, and gives the pointer back.
            self.ivars().command_tap.set(false);
            self.release_pointer();
            // Don't leave keys stuck down on the server.
            let held: Vec<Scancode> = self.ivars().held.borrow_mut().drain(..).collect();
            if let Some(s) = self.session() {
                for (code, ext) in held {
                    s.key(code, ext, false);
                }
            }
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _n: &NSNotification) {
            self.setNeedsDisplay(true);
        }
    }
);

impl RdpView {
    fn new(mtm: MainThreadMarker, size: NSSize) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars::default());
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), size);
        // SAFETY: NSView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// The window is in macOS's full screen.
    fn fullscreen(&self) -> bool {
        self.window().is_some_and(|w| w.styleMask().contains(NSWindowStyleMask::FullScreen))
    }

    /// Key combinations go to the server now.
    fn combos_active(&self) -> bool {
        self.ivars().combos.get() || self.fullscreen()
    }

    /// The keyboard back to the session after a click on the status bar.
    fn refocus(&self) {
        if let Some(w) = self.window() {
            w.makeFirstResponder(Some(self));
        }
    }

    /// A toggle changed: the status bar's boxes, the title's note.
    fn toggles_changed(&self) {
        let state = |on: bool| if on { NSControlStateValueOn } else { NSControlStateValueOff };
        if let Some(b) = self.ivars().combos_box.get() {
            b.setState(state(self.ivars().combos.get()));
        }
        if let Some(b) = self.ivars().scale_box.get() {
            b.setState(state(self.ivars().scale.get()));
        }
        if let Some(b) = self.ivars().smooth_box.get() {
            b.setState(state(self.ivars().smooth.get()));
        }
        if let Some(w) = self.window() {
            self.show_title(&w);
        }
        self.refocus();
    }

    /// The status bar along the bottom in a window; none in full screen.
    fn layout_bar(&self) {
        // SAFETY: reading the view's own superview, on the main thread.
        let (Some(bar), Some(content)) = (self.ivars().bar.get(), unsafe { self.superview() }) else { return };
        let b = content.bounds();
        let h = if self.fullscreen() { 0.0 } else { STATUS_H };
        bar.setHidden(h == 0.0);
        bar.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(b.size.width, STATUS_H)));
        self.setFrame(NSRect::new(NSPoint::new(0.0, h), NSSize::new(b.size.width, (b.size.height - h).max(0.0))));
    }

    /// The window is closing: save its picture, disconnect, and once the
    /// session has finished (on another thread, so other windows carry on),
    /// let it go. Safe to call more than once.
    fn finish_session(&self) {
        if self.ivars().closed.replace(true) {
            return;
        }
        self.release_pointer();
        if self.ivars().connected.get() {
            save_thumbnail(self, false);
        }
        let id = self.ivars().id.get();
        let Some(session) = self.session().cloned() else {
            DispatchQueue::main().exec_async(move || session_gone(id, 1));
            return;
        };
        session.quit();
        std::thread::spawn(move || {
            let code = session.wait(Duration::from_secs(5)).map_or(0, |o| if o.user_quit { 0 } else { o.code });
            DispatchQueue::main().exec_async(move || session_gone(id, code));
        });
    }

    /// Hide the pointer and hold it still; its movements go to the server.
    fn capture_pointer(&self) {
        if self.ivars().captured.replace(true) {
            return;
        }
        self.ivars().motion_left.set((0.0, 0.0));
        NSCursor::hide();
        // Held still, the pointer still reports how far it was moved.
        CGAssociateMouseAndMouseCursorPosition(false);
        if let Some(window) = self.window() {
            self.show_title(&window);
        }
    }

    fn release_pointer(&self) {
        if !self.ivars().captured.replace(false) {
            return;
        }
        CGAssociateMouseAndMouseCursorPosition(true);
        NSCursor::unhide();
        if let Some(window) = self.window() {
            self.show_title(&window);
        }
    }

    /// The session's title, with how to take or give back the pointer when
    /// the server's mouse is relative.
    fn show_title(&self, window: &NSWindow) {
        let title = self.ivars().window_title.borrow().clone();
        let title = if title.is_empty() { window.title().to_string() } else { title };
        let hint = match (self.ivars().relative.get(), self.ivars().captured.get()) {
            (true, true) => " \u{2014} press Ctrl+\u{2318} to release the mouse",
            (true, false) => " \u{2014} click to control the mouse",
            _ => "",
        };
        let base = title.split(" \u{2014} ").next().unwrap_or(&title).to_string();
        let base = crate::frontend::title_with_note(&base, self.ivars().combos.get());
        window.setTitle(&NSString::from_str(&format!("{base}{hint}")));
    }

    /// A move of the captured pointer, in session pixels (the window may
    /// be scaled), as whole-pixel movements.
    fn send_motion(&self, e: &NSEvent) {
        let Some(s) = self.session() else { return };
        let scale = s.with_framebuffer(|w, h, _| self.fit(w, h).1).unwrap_or(1.0);
        let (lx, ly) = self.ivars().motion_left.get();
        // NSEvent's deltaY grows downwards, as the server's y does.
        let (x, y) = (lx + e.deltaX() / scale, ly + e.deltaY() / scale);
        let (dx, dy) = (x.trunc(), y.trunc());
        self.ivars().motion_left.set((x - dx, y - dy));
        if dx != 0.0 || dy != 0.0 {
            s.mouse_motion(dx.clamp(-32000.0, 32000.0) as i16, dy.clamp(-32000.0, 32000.0) as i16);
        }
    }

    fn files_dropped(&self, sender: &ProtocolObject<dyn NSDraggingInfo>) {
        let Some(session) = self.session() else { return };
        let paths = file_paths(&sender.draggingPasteboard());
        let point = self.convertPoint_fromView(sender.draggingLocation(), None);
        let (x, y) = self.point_to_session(point).unwrap_or((0, 0));
        let title = self.window().map(|w| w.title().to_string()).unwrap_or_default();
        let id = self.ivars().id.get();
        launch::drop_files(session.clone(), paths, x, y, move |line| {
            let text = line.unwrap_or_else(|| title.clone());
            DispatchQueue::main().exec_async(move || {
                if let Some((window, _)) = find_session(id) {
                    window.setTitle(&NSString::from_str(&text));
                }
            });
        });
    }

    fn session(&self) -> Option<&Session> {
        self.ivars().session.get()
    }

    /// Where the framebuffer is drawn inside the view, and its scale.
    fn fit(&self, fb_w: usize, fb_h: usize) -> (NSRect, f64) {
        let b = self.bounds();
        let fits = (b.size.width / fb_w as f64).min(b.size.height / fb_h as f64);
        // Scaling off is 1:1, but never cut off: with no scroll bars, a window
        // smaller than the session still shows all of it, smaller.
        let scale = if self.ivars().scale.get() { fits } else { fits.min(1.0) };
        let (w, h) = (fb_w as f64 * scale, fb_h as f64 * scale);
        let origin = NSPoint::new((b.size.width - w) / 2.0, (b.size.height - h) / 2.0);
        (NSRect::new(origin, NSSize::new(w, h)), scale)
    }

    fn draw(&self) {
        let Some(ctx) = NSGraphicsContext::currentContext() else { return };
        let cg = ctx.CGContext();
        CGContext::set_rgb_fill_color(Some(&cg), 0.0, 0.0, 0.0, 1.0);
        CGContext::fill_rect(Some(&cg), self.bounds());
        let Some(session) = self.session() else { return };
        // The image is a copy: the framebuffer's lock is held only while
        // it's made, not while Quartz scales and draws it.
        let made = session.with_framebuffer(|w, h, px| {
            // 0x00RRGGBB in a little-endian u32 is B,G,R,X in memory.
            // SAFETY: reinterpreting initialised u32s as bytes.
            let bytes = unsafe { std::slice::from_raw_parts(px.as_ptr().cast::<u8>(), px.len() * 4) };
            let info = CGBitmapInfo(CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::NoneSkipFirst.0);
            make_cgimage(w, h, bytes, info).map(|image| (w, h, image))
        });
        if let Some(Some((w, h, image))) = made {
            let (dest, scale) = self.fit(w, h);
            // Scaled up: pixel by pixel, or smoothly if asked. Down: always smoothly.
            let quality = match (scale >= 1.0, self.ivars().smooth.get()) {
                (true, false) => CGInterpolationQuality::None,
                (true, true) => CGInterpolationQuality::High,
                (false, _) => CGInterpolationQuality::Default,
            };
            CGContext::set_interpolation_quality(Some(&cg), quality);
            CGContext::draw_image(Some(&cg), dest, Some(&image));
        }
    }

    /// The event's position in session pixels, if a framebuffer exists.
    fn to_session(&self, e: &NSEvent) -> Option<(u16, u16)> {
        self.point_to_session(self.convertPoint_fromView(e.locationInWindow(), None))
    }

    /// A point in this view, in session pixels.
    fn point_to_session(&self, p: NSPoint) -> Option<(u16, u16)> {
        self.session()?.with_framebuffer(|w, h, _| {
            let (dest, scale) = self.fit(w, h);
            let x = ((p.x - dest.origin.x) / scale).clamp(0.0, w as f64 - 1.0);
            // The view isn't flipped: y grows upwards.
            let y = ((dest.origin.y + dest.size.height - p.y) / scale).clamp(0.0, h as f64 - 1.0);
            (x as u16, y as u16)
        })
    }

    /// An X client moved the pointer to (x, y) in the framebuffer: move the
    /// Mac's there, if the window is key and the pointer is over the view.
    fn warp_pointer(&self, window: &NSWindow, x: i32, y: i32) {
        if !window.isKeyWindow() {
            return;
        }
        let now = self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
        let b = self.bounds();
        if now.x < b.origin.x || now.y < b.origin.y || now.x >= b.origin.x + b.size.width || now.y >= b.origin.y + b.size.height {
            return;
        }
        // point_to_session, inverted: the middle of the framebuffer pixel.
        let Some(p) = self.session().and_then(|s| {
            s.with_framebuffer(|w, h, _| {
                let (dest, scale) = self.fit(w, h);
                let (x, y) = (x.clamp(0, w as i32 - 1) as f64 + 0.5, y.clamp(0, h as i32 - 1) as f64 + 0.5);
                NSPoint::new(dest.origin.x + x * scale, dest.origin.y + dest.size.height - y * scale)
            })
        }) else {
            return;
        };
        let screen = window.convertPointToScreen(self.convertPoint_toView(p, None));
        // Quartz's global coordinates start at the primary screen's top left.
        let Some(primary) = NSScreen::screens(MainThreadMarker::from(self)).firstObject() else { return };
        let to = objc2_core_foundation::CGPoint::new(screen.x, primary.frame().size.height - screen.y);
        CGWarpMouseCursorPosition(to);
        // Warping stops mouse events for a moment unless they're associated again.
        CGAssociateMouseAndMouseCursorPosition(true);
    }

    fn motion(&self, e: &NSEvent) {
        if self.ivars().relative.get() {
            if self.ivars().captured.get() {
                self.send_motion(e);
            }
            return;
        }
        if let Some((s, (x, y))) = self.session().zip(self.to_session(e)) {
            s.mouse_move(x, y);
        }
    }

    fn button(&self, e: &NSEvent, button: MouseButton, down: bool) {
        self.ivars().command_tap.set(false);
        // A relative mouse: the first click takes the pointer, and isn't sent.
        if self.ivars().relative.get() && !self.ivars().captured.get() {
            if down {
                self.capture_pointer();
            }
            return;
        }
        if let Some((s, (x, y))) = self.session().zip(self.to_session(e)) {
            s.mouse_button(button, down, x, y);
        }
    }

    fn press(&self, event: &NSEvent) {
        trace_key("down", event);
        // ⌘C and the like: Command was Ctrl, not a Windows-key tap.
        self.ivars().command_tap.set(false);
        self.sync_modifiers(event.modifierFlags());
        if let Some(typed) = text_key(event) {
            for t in typed {
                match t {
                    Typed::Key(sc, shift) => self.type_char(sc, shift),
                    Typed::Char(c) => self.type_text(c),
                }
            }
            return;
        }
        if let Some(sc) = scancode::from_mac_keycode(event.keyCode()) {
            self.send_key(sc, true);
            // AppKit swallows key-up events while Command is held.
            if event.modifierFlags().contains(NSEventModifierFlags::Command) {
                self.send_key(sc, false);
            }
        }
    }

    /// Make the server's Shift/Ctrl/Alt state match the flags on a key
    /// event. Normally flagsChanged: has done this already; this catches
    /// events whose modifiers never produced one (e.g. synthesized input).
    fn sync_modifiers(&self, flags: NSEventModifierFlags) {
        let want = [
            (scancode::LSHIFT, scancode::RSHIFT, flags.contains(NSEventModifierFlags::Shift)),
            (scancode::LCTRL, scancode::RCTRL, flags.intersects(NSEventModifierFlags::Control | NSEventModifierFlags::Command)),
            (scancode::LALT, scancode::RALT, flags.contains(NSEventModifierFlags::Option)),
        ];
        for (left, right, down) in want {
            let held = self.ivars().held.borrow().iter().any(|&k| k == left || k == right);
            if down && !held {
                self.send_key(left, true);
            } else if !down && held {
                self.send_key(left, false);
                self.send_key(right, false);
            }
        }
    }

    /// Type one character-derived key, with Shift held exactly if needed.
    fn type_char(&self, sc: Scancode, shift: bool) {
        let shift_held = self.ivars().held.borrow().iter().any(|&k| k == scancode::LSHIFT || k == scancode::RSHIFT);
        if shift != shift_held {
            self.send_key(scancode::LSHIFT, shift);
            if !shift {
                self.send_key(scancode::RSHIFT, false);
            }
        }
        self.send_key(sc, true);
        self.send_key(sc, false);
        if shift != shift_held {
            self.send_key(scancode::LSHIFT, shift_held);
        }
    }

    /// Type a character no US key makes, with Shift up: Shift would turn the
    /// keypad keys of an Alt+0nnn code into arrows.
    fn type_text(&self, c: char) {
        let Some(s) = self.session() else { return };
        let shift: Vec<Scancode> = self.ivars().held.borrow().iter().copied().filter(|&k| k == scancode::LSHIFT || k == scancode::RSHIFT).collect();
        for &k in &shift {
            self.send_key(k, false);
        }
        s.type_char(c);
        for &k in &shift {
            self.send_key(k, true);
        }
    }

    fn send_key(&self, sc: Scancode, down: bool) {
        let Some(s) = self.session() else { return };
        let mut held = self.ivars().held.borrow_mut();
        held.retain(|&k| k != sc);
        if down {
            held.push(sc);
        }
        s.key(sc.0, sc.1, down);
    }

    /// Give the server our Caps Lock. Macs have no Num Lock (the keypad always
    /// types digits), so the server's stays on.
    fn sync_locks(&self, flags: NSEventModifierFlags) {
        if let Some(s) = self.session() {
            s.sync_locks(flags.contains(NSEventModifierFlags::CapsLock), true, false);
        }
    }

    /// Modifiers come as flagsChanged: with the key's code; the
    /// device-dependent bits say whether that particular key is now down.
    fn modifier_changed(&self, e: &NSEvent) {
        // NX_DEVICE*KEYMASK from IOKit's IOLLEvent.h
        const LCTL: usize = 0x0001;
        const LSHIFT: usize = 0x0002;
        const RSHIFT: usize = 0x0004;
        const LCMD: usize = 0x0008;
        const RCMD: usize = 0x0010;
        const LALT: usize = 0x0020;
        const RALT: usize = 0x0040;
        const RCTL: usize = 0x2000;

        let code = e.keyCode();
        let flags = e.modifierFlags().0;
        // Ctrl+⌘ lets go of a captured pointer, as in VMware Fusion.
        let both = NSEventModifierFlags::Control | NSEventModifierFlags::Command;
        if self.ivars().captured.get() && e.modifierFlags().contains(both) {
            self.ivars().command_tap.set(false);
            self.release_pointer();
        }
        let Some(sc) = scancode::from_mac_keycode(code) else { return };
        if code == 0x39 {
            // Caps Lock reports its toggle state, not the key: send the state.
            self.sync_locks(e.modifierFlags());
            return;
        }
        let mask = match code {
            0x38 => LSHIFT,
            0x3c => RSHIFT,
            0x3b => LCTL,
            0x3e => RCTL,
            0x3a => LALT,
            0x3d => RALT,
            0x37 => LCMD,
            0x36 => RCMD,
            _ => return,
        };
        let down = flags & mask != 0;
        if mask != LCMD && mask != RCMD {
            if down {
                self.ivars().command_tap.set(false); // ⌘⇧…: a chord, not a tap
            }
            self.send_key(sc, down);
            return;
        }
        // Command is Ctrl to the server (⌘C copies), but pressed and let go
        // on its own it's the Windows key: the Start menu.
        if down {
            // With Ctrl, Option or Shift already down it's a chord, not a tap.
            let others = NSEventModifierFlags::Control | NSEventModifierFlags::Option | NSEventModifierFlags::Shift;
            self.ivars().command_tap.set(!e.modifierFlags().intersects(others));
            self.send_key(sc, true);
        } else {
            self.send_key(sc, false);
            if self.ivars().command_tap.replace(false) {
                let win = if mask == LCMD { scancode::LWIN } else { scancode::RWIN };
                self.send_key(win, true);
                self.send_key(win, false);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Window, menu, dialogs, cursors

fn make_window(mtm: MainThreadMarker, view: &RdpView, config: &Config) -> Retained<NSWindow> {
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(config.width as f64, config.height as f64));
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    // SAFETY: standard initializer; we keep our own reference to the window,
    // so it must not release itself when closed.
    let window = unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), rect, style, NSBackingStoreType::Buffered, false);
        w.setReleasedWhenClosed(false);
        w
    };
    window.setTitle(&NSString::from_str(&config.window_title()));
    // The session above the status bar, in one view that fills the window.
    let (w, h) = (config.width as f64, config.height as f64);
    let content = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h + STATUS_H)));
    view.setFrame(NSRect::new(NSPoint::new(0.0, STATUS_H), NSSize::new(w, h)));
    view.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable | objc2_app_kit::NSAutoresizingMaskOptions::ViewHeightSizable);
    let bar = status_bar(mtm, view);
    bar.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, STATUS_H)));
    bar.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable | objc2_app_kit::NSAutoresizingMaskOptions::ViewMaxYMargin);
    content.addSubview(view);
    content.addSubview(&bar);
    let _ = view.ivars().bar.set(bar);
    window.setContentView(Some(&content));
    window.setContentSize(NSSize::new(w, h + STATUS_H));
    window.setDelegate(Some(ProtocolObject::from_ref(view)));
    window.setAcceptsMouseMovedEvents(true);
    // SAFETY: AppKit's own pasteboard type constant.
    view.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeFileURL }]));
    window.makeFirstResponder(Some(view));
    // Shown once the server sends a screen (session_connected).
    window
}

// ---------------------------------------------------------------------------
// The status bar, and key combinations macOS keeps for itself

/// The status bar's height.
const STATUS_H: f64 = 30.0;

/// Send Ctrl+Alt+Del, Send key combinations to remote, Scale to window and
/// Full screen, under the session in a window. Windows and GTK have the same.
fn status_bar(mtm: MainThreadMarker, view: &RdpView) -> Retained<NSView> {
    // SAFETY: the view lives as long as the window and implements these actions;
    // toggleFullScreen: has a nil target, which reaches the window.
    let (cad, combos, scale, smooth, full) = unsafe {
        (
            NSButton::buttonWithTitle_target_action(&NSString::from_str(crate::frontend::SEND_CAD_LABEL), Some(view), Some(sel!(sendCtrlAltDel:)), mtm),
            NSButton::checkboxWithTitle_target_action(&NSString::from_str(crate::frontend::SEND_COMBOS_LABEL), Some(view), Some(sel!(toggleCombos:)), mtm),
            NSButton::checkboxWithTitle_target_action(ns_string!("Scale to window"), Some(view), Some(sel!(toggleScale:)), mtm),
            NSButton::checkboxWithTitle_target_action(ns_string!("Smooth"), Some(view), Some(sel!(toggleSmooth:)), mtm),
            NSButton::buttonWithTitle_target_action(ns_string!("Full screen"), None, Some(sel!(toggleFullScreen:)), mtm),
        )
    };
    for b in [&cad, &full] {
        b.setControlSize(objc2_app_kit::NSControlSize::Small);
        b.setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize(objc2_app_kit::NSFont::smallSystemFontSize())));
    }
    for b in [&combos, &scale, &smooth] {
        b.setControlSize(objc2_app_kit::NSControlSize::Small);
        b.setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize(objc2_app_kit::NSFont::smallSystemFontSize())));
    }
    scale.setState(if view.ivars().scale.get() { NSControlStateValueOn } else { NSControlStateValueOff });
    smooth.setState(if view.ivars().smooth.get() { NSControlStateValueOn } else { NSControlStateValueOff });
    let cells: [&NSView; 5] = [&cad, &combos, &scale, &smooth, &full];
    let row = NSStackView::stackViewWithViews(&NSArray::from_slice(&cells), mtm);
    row.setSpacing(12.0);
    row.setEdgeInsets(objc2_foundation::NSEdgeInsets { top: 0.0, left: 8.0, bottom: 0.0, right: 8.0 });
    let _ = view.ivars().combos_box.set(combos);
    let _ = view.ivars().scale_box.set(scale);
    let _ = view.ivars().smooth_box.set(smooth);
    Retained::into_super(row)
}

/// ⌃⌘F: full screen, which stays with macOS.
fn is_fullscreen_key(code: u16, flags: NSEventModifierFlags) -> bool {
    const KVK_F: u16 = 0x03;
    code == KVK_F && flags.contains(NSEventModifierFlags::Control | NSEventModifierFlags::Command)
}

use std::ffi::c_void;
use std::ptr::NonNull;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: *const c_void;
}

thread_local! {
    /// The event tap that takes ⌘Tab, ⌘Space and Ctrl+arrows for a session.
    static TAP: RefCell<Option<CFRetained<CFMachPort>>> = const { RefCell::new(None) };
    static ASKED: Cell<bool> = const { Cell::new(false) };
}

/// macOS hands ⌘Tab, ⌘Space, ⌘⇧3 and Ctrl+arrows to itself before any app
/// sees them; an event tap can take them first, once vintrdp may control the
/// computer (Privacy & Security ▸ Accessibility). Without that, macOS asks,
/// once a run, and they stay with it meanwhile.
fn ensure_tap() {
    if TAP.with(|t| t.borrow().is_some()) {
        return;
    }
    // SAFETY: ApplicationServices' functions and constant, with a dictionary
    // of the key they document.
    unsafe {
        if !AXIsProcessTrusted() {
            if !ASKED.replace(true) {
                let key: &NSString = &*kAXTrustedCheckOptionPrompt.cast::<NSString>();
                let yes = NSNumber::new_bool(true);
                let options = NSDictionary::from_slices(&[key], &[&*yes]);
                AXIsProcessTrustedWithOptions(Retained::as_ptr(&options).cast());
            }
            return;
        }
        let mask = (1u64 << CGEventType::KeyDown.0) | (1u64 << CGEventType::KeyUp.0);
        let Some(tap) = CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            mask,
            Some(tap_callback),
            std::ptr::null_mut(),
        ) else {
            return;
        };
        let Some(source) = CFMachPort::new_run_loop_source(None, Some(&tap), 0) else { return };
        if let Some(main) = CFRunLoop::main() {
            main.add_source(Some(&source), kCFRunLoopCommonModes);
        }
        TAP.with(|t| *t.borrow_mut() = Some(tap));
    }
}

/// On the main run loop: a key with ⌘ (but ⌘Q, ⌃⌘F), or Ctrl with an arrow,
/// goes to the key session window when its combinations go to the server.
unsafe extern "C-unwind" fn tap_callback(_proxy: CGEventTapProxy, kind: CGEventType, event: NonNull<CGEvent>, _info: *mut c_void) -> *mut CGEvent {
    let pass = event.as_ptr();
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        TAP.with(|t| {
            if let Some(t) = t.borrow().as_ref() {
                CGEvent::tap_enable(t, true);
            }
        });
        return pass;
    }
    let Some(mtm) = MainThreadMarker::new() else { return pass };
    // SAFETY: the event the tap was given, valid for the call.
    let cg = unsafe { event.as_ref() };
    let flags = CGEvent::flags(Some(cg));
    let code = CGEvent::integer_value_field(Some(cg), CGEventField::KeyboardEventKeycode) as u16;
    const KVK_Q: u16 = 0x0c;
    let cmd = flags.contains(CGEventFlags::MaskCommand);
    let ctrl = flags.contains(CGEventFlags::MaskControl);
    let ours = (cmd && code != KVK_Q && !(ctrl && code == 0x03)) || (ctrl && (0x7b..=0x7e).contains(&code));
    if !ours {
        return pass;
    }
    let Some(key) = NSApplication::sharedApplication(mtm).keyWindow() else { return pass };
    let Some(view) = session_views().into_iter().find(|v| v.window().as_deref() == Some(&*key)) else { return pass };
    if !view.ivars().connected.get() || !view.combos_active() {
        return pass;
    }
    let Some(ns) = NSEvent::eventWithCGEvent(cg) else { return pass };
    if kind == CGEventType::KeyDown {
        view.press(&ns);
    } else {
        // SAFETY: the view's own keyUp:, with a key event.
        let _: () = unsafe { msg_send![&*view, keyUp: &*ns] };
    }
    std::ptr::null_mut()
}

// ---------------------------------------------------------------------------
// The app: Dock clicks, the Window menu, quitting

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct AppDelegate;

    impl AppDelegate {
        #[unsafe(method(showManager:))]
        fn show_manager_action(&self, _sender: Option<&AnyObject>) {
            show_manager_window(self.mtm());
        }
    }

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for AppDelegate {}

    // SAFETY: the methods below have AppKit's signatures.
    unsafe impl NSApplicationDelegate for AppDelegate {
        /// A click on the Dock icon with nothing showing brings the manager back.
        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn should_handle_reopen(&self, _app: &NSApplication, visible: bool) -> bool {
            if !visible {
                show_manager_window(self.mtm());
            }
            true
        }

        /// Quitting disconnects every session, after asking if the manager
        /// started them (a session from the command line just goes).
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            let views: Vec<Retained<RdpView>> = session_views().into_iter().filter(|v| !v.ivars().closed.get()).collect();
            if views.is_empty() {
                return NSApplicationTerminateReply::TerminateNow;
            }
            if MANAGER.with(|m| m.get().is_some()) {
                let a = NSAlert::new(self.mtm());
                let what = if views.len() == 1 { "the open session".to_string() } else { format!("all {} open sessions", views.len()) };
                a.setMessageText(&NSString::from_str(&format!("Disconnect {what} and quit?")));
                a.addButtonWithTitle(ns_string!("Quit"));
                a.addButtonWithTitle(ns_string!("Cancel"));
                if a.runModal() != NSAlertFirstButtonReturn {
                    return NSApplicationTerminateReply::TerminateCancel;
                }
            }
            let sessions: Vec<Session> = views
                .iter()
                .filter_map(|v| {
                    if v.ivars().connected.get() {
                        save_thumbnail(v, false);
                    }
                    v.ivars().closed.set(true);
                    v.session().cloned()
                })
                .collect();
            for s in &sessions {
                s.quit();
            }
            // Give them a few seconds, together, to log off cleanly.
            let deadline = Instant::now() + Duration::from_secs(3);
            for s in &sessions {
                s.wait(deadline.saturating_duration_since(Instant::now()));
            }
            NSApplicationTerminateReply::TerminateNow
        }
    }
);

/// Bring the connection manager to the front, opening it if this run
/// started with a session from the command line.
fn show_manager_window(mtm: MainThreadMarker) {
    if MANAGER.with(|m| m.get().is_none()) {
        show_manager(mtm);
        return;
    }
    NSApplication::sharedApplication(mtm).activate();
    with_manager(|m| {
        let w = m.window();
        if w.isMiniaturized() {
            w.deminiaturize(None);
        }
        w.makeKeyAndOrderFront(None);
    });
}

fn with_manager(f: impl FnOnce(&Manager)) {
    MANAGER.with(|m| {
        if let Some(m) = m.get() {
            f(m)
        }
    });
}

// ---------------------------------------------------------------------------
// Progress sheet

/// The sheet over the manager while it detects or a connection it started
/// is on its way: it keeps the form out of reach until then, says what's
/// happening, and Cancel stops it.
struct Progress {
    sheet: Retained<NSWindow>,
    title: Retained<NSTextField>,
    detail: Retained<NSTextField>,
}

/// Detection under way for the manager: its number, so a cancelled one's
/// answer is dropped, and what to do once it's in the form (true to go on).
struct Detecting {
    number: u64,
    always: bool,
    then: Box<dyn FnOnce(&Manager, bool)>,
}

thread_local! {
    static PROGRESS: RefCell<Option<Progress>> = const { RefCell::new(None) };
    static DETECTING: RefCell<Option<Detecting>> = const { RefCell::new(None) };
}

fn show_progress(title: &str, detail: &str) {
    let mtm = MainThreadMarker::new().unwrap();
    let shown = PROGRESS.with(|p| {
        p.borrow().as_ref().map(|p| {
            p.title.setStringValue(&NSString::from_str(title));
            p.detail.setStringValue(&NSString::from_str(detail));
        })
    });
    if shown.is_some() {
        return;
    }
    with_manager(|m| {
        let (w, h) = (420.0, 124.0);
        // SAFETY: a fresh window; it's kept in PROGRESS until it's ended, and
        // isn't released when closed.
        let sheet = unsafe {
            let sheet = NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
                NSWindowStyleMask::Titled,
                NSBackingStoreType::Buffered,
                false,
            );
            sheet.setReleasedWhenClosed(false);
            sheet
        };
        let content = sheet.contentView().unwrap();
        let spinner = NSProgressIndicator::initWithFrame(NSProgressIndicator::alloc(mtm), NSRect::new(NSPoint::new(20.0, h - 52.0), NSSize::new(32.0, 32.0)));
        spinner.setStyle(NSProgressIndicatorStyle::Spinning);
        // SAFETY: no sender.
        unsafe { spinner.startAnimation(None) };
        content.addSubview(&spinner);
        let text = |s: &str, y: f64, bold: bool| {
            let t = NSTextField::labelWithString(&NSString::from_str(s), mtm);
            t.setFrame(NSRect::new(NSPoint::new(66.0, y), NSSize::new(w - 86.0, 18.0)));
            t.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
            if bold {
                t.setFont(Some(&NSFont::boldSystemFontOfSize(NSFont::systemFontSize())));
            }
            content.addSubview(&t);
            t
        };
        let title = text(title, h - 40.0, true);
        let detail = text(detail, h - 62.0, false);
        // SAFETY: the Manager outlives the sheet, and handles cancelProgress:.
        let cancel = unsafe { NSButton::buttonWithTitle_target_action(ns_string!("Cancel"), Some(m), Some(sel!(cancelProgress:)), mtm) };
        cancel.setFrame(NSRect::new(NSPoint::new(w - 110.0, 14.0), NSSize::new(92.0, 32.0)));
        cancel.setKeyEquivalent(ns_string!("\u{1b}"));
        content.addSubview(&cancel);
        m.window().beginSheet_completionHandler(&sheet, None);
        PROGRESS.with(|p| *p.borrow_mut() = Some(Progress { sheet, title, detail }));
    });
}

fn hide_progress() {
    let Some(p) = PROGRESS.with(|p| p.borrow_mut().take()) else { return };
    with_manager(|m| m.window().endSheet(&p.sheet));
    p.sheet.orderOut(None);
}

/// Detection's answer, back on the main thread.
fn detect_done(number: u64, address: String, found: Result<Vec<vintrdp_core::detect::Found>, String>) {
    let Some(d) = DETECTING.with(|d| {
        let mut d = d.borrow_mut();
        if d.as_ref().is_some_and(|d| d.number == number) { d.take() } else { None }
    }) else {
        return; // cancelled
    };
    with_manager(|m| {
        let go_on = m.apply_detected(d.always, &address, found);
        (d.then)(m, go_on);
    });
    update_manager_status();
}

// ---------------------------------------------------------------------------
// About window

use launch::{GPL_URL, RDESKTOP_URL, REPO_URL};

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct AboutHandler;

    impl AboutHandler {
        #[unsafe(method(showAbout:))]
        fn show_about(&self, _sender: Option<&AnyObject>) {
            show_about(self.mtm());
        }

        #[unsafe(method(importLicence:))]
        fn import_licence(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseDirectories(false);
            panel.setAllowsMultipleSelection(false);
            panel.setMessage(Some(ns_string!("Choose a Terminal Services licence file (.cal) to use for every server")));
            if panel.runModal() != NSModalResponseOK {
                return;
            }
            let Some(path) = panel.URL().and_then(|u| u.path()) else { return };
            match launch::import_licence(&std::path::PathBuf::from(path.to_string())) {
                Ok(()) => alert(mtm, "Licence imported", "vintrdp will present it to every server you connect to."),
                Err(e) => alert(mtm, "Could not import the licence", &e.to_string()),
            }
        }
    }
);

/// The About credits: what vintrdp is, where it comes from, its licence.
fn about_credits() -> Retained<NSAttributedString> {
    let style = NSMutableParagraphStyle::new();
    style.setAlignment(NSTextAlignment::Center);
    let font = NSFont::systemFontOfSize(11.0);
    let colour = NSColor::labelColor();
    let piece = |text: &str, link: Option<&str>| -> Retained<NSAttributedString> {
        let url = link.and_then(|l| NSURL::URLWithString(&NSString::from_str(l)));
        // SAFETY: the attribute keys are AppKit's and the values have the types they expect.
        unsafe {
            let mut keys: Vec<&NSAttributedStringKey> = vec![NSFontAttributeName, NSParagraphStyleAttributeName, NSForegroundColorAttributeName];
            let mut values: Vec<&AnyObject> = vec![&font, &style, &colour];
            if let Some(url) = &url {
                keys.push(NSLinkAttributeName);
                values.push(url);
            }
            let attrs = NSDictionary::from_slices(&keys, &values);
            NSAttributedString::initWithString_attributes(NSAttributedString::alloc(), &NSString::from_str(text), Some(&attrs))
        }
    };
    let credits = NSMutableAttributedString::new();
    for (text, link) in [
        ("RDP 4 and 5 client for Windows NT 4.0 TSE to Server 2003.\n", None),
        ("github.com/danifunker/vintrdp", Some(REPO_URL)),
        ("\n\nA fork of ", None),
        ("rdesktop", Some(RDESKTOP_URL)),
        (", \u{a9} 1999\u{2013}2016 Matthew Chapman et al.\n\nFree software under the ", None),
        ("GNU GPL v3", Some(GPL_URL)),
        (" or later.\nIt comes with ABSOLUTELY NO WARRANTY.", None),
    ] {
        credits.appendAttributedString(&piece(text, link));
    }
    Retained::into_super(credits)
}

fn show_about(mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let credits = about_credits();
    let name = NSString::from_str("vintrdp");
    let version = NSString::from_str(launch::VERSION);
    let build = NSString::from_str("");
    let icon = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(launch::APP_ICON));
    // SAFETY: AppKit's About-panel keys with the value types it documents.
    unsafe {
        let mut keys: Vec<&NSAboutPanelOptionKey> =
            vec![NSAboutPanelOptionApplicationName, NSAboutPanelOptionApplicationVersion, NSAboutPanelOptionVersion, NSAboutPanelOptionCredits];
        let mut values: Vec<&AnyObject> = vec![&name, &version, &build, &credits];
        if let Some(icon) = &icon {
            keys.push(NSAboutPanelOptionApplicationIcon);
            values.push(icon);
        }
        app.orderFrontStandardAboutPanelWithOptions(&NSDictionary::from_slices(&keys, &values));
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
}

fn install_menu(app: &NSApplication, mtm: MainThreadMarker) {
    let menubar = NSMenu::new(mtm);
    let app_item = NSMenuItem::new(mtm);
    menubar.addItem(&app_item);
    let app_menu = NSMenu::new(mtm);
    let about_target: Retained<AboutHandler> = unsafe { msg_send![AboutHandler::alloc(mtm), init] };
    // SAFETY: showAbout: exists on the handler, which lives until exit (leaked below).
    let about = unsafe {
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("About vintrdp"), Some(sel!(showAbout:)), ns_string!(""));
        item.setTarget(Some(&about_target));
        item
    };
    app_menu.addItem(&about);
    // SAFETY: importLicence: exists on the handler, which lives until exit.
    let import = unsafe {
        let item = NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Import Licence\u{2026}"), Some(sel!(importLicence:)), ns_string!(""));
        item.setTarget(Some(&about_target));
        item
    };
    app_menu.addItem(&import);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    std::mem::forget(about_target);
    // Asks first if sessions are open, then disconnects them all
    // (AppDelegate's applicationShouldTerminate:).
    // SAFETY: terminate: is NSApplication's action; a nil target reaches it.
    let quit = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Quit vintrdp"), Some(sel!(terminate:)), ns_string!("q"))
    };
    app_menu.addItem(&quit);
    app_item.setSubmenu(Some(&app_menu));

    // Edit: ⌘X, ⌘C, ⌘V, ⌘A and ⌘Z reach text fields only through these items. A
    // session window takes ⌘ keys first (its performKeyEquivalent:), so they
    // still go to the server there.
    let edit_item = NSMenuItem::new(mtm);
    menubar.addItem(&edit_item);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
    let items: [(&str, objc2::runtime::Sel, &str); 6] = [
        ("Undo", sel!(undo:), "z"),
        ("Redo", sel!(redo:), "Z"),
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
    ];
    for (i, (title, action, key)) in items.into_iter().enumerate() {
        if i == 2 || i == 5 {
            edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
        }
        // SAFETY: standard responder actions; a nil target reaches the first responder.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(key))
        };
        edit_menu.addItem(&item);
    }
    edit_item.setSubmenu(Some(&edit_menu));

    // Session: for the key session window (a nil target reaches its view).
    let session_item = NSMenuItem::new(mtm);
    menubar.addItem(&session_item);
    let session_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Session"));
    // ⌃⌥Home and ⌃⌥End, as Ctrl+Alt+Home and Ctrl+Alt+End on Windows and Linux.
    const HOME: char = '\u{f729}';
    const END: char = '\u{f72b}';
    let items: [(&str, objc2::runtime::Sel, Option<char>); 4] = [
        ("Send Key Combinations to Remote", sel!(toggleCombos:), Some(HOME)),
        ("Send Ctrl+Alt+Del", sel!(sendCtrlAltDel:), Some(END)),
        ("Scale to Window", sel!(toggleScale:), None),
        ("Smooth Scaling", sel!(toggleSmooth:), None),
    ];
    for (title, action, key) in items {
        let key = key.map(String::from).unwrap_or_default();
        // SAFETY: the session view's actions; a nil target reaches the first responder.
        let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), Some(action), &NSString::from_str(&key)) };
        if !key.is_empty() {
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::Control | NSEventModifierFlags::Option);
        }
        session_menu.addItem(&item);
    }
    session_menu.addItem(&NSMenuItem::separatorItem(mtm));
    // SAFETY: NSWindow's action; a nil target reaches the key window.
    let full = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Enter Full Screen"), Some(sel!(toggleFullScreen:)), ns_string!("f")) };
    full.setKeyEquivalentModifierMask(NSEventModifierFlags::Control | NSEventModifierFlags::Command);
    session_menu.addItem(&full);
    session_item.setSubmenu(Some(&session_menu));

    // Window: the manager, then AppKit's list of open windows (the sessions).
    let window_item = NSMenuItem::new(mtm);
    menubar.addItem(&window_item);
    let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Window"));
    // SAFETY: standard NSWindow action; a nil target reaches the key window.
    let minimize = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Minimize"), Some(sel!(performMiniaturize:)), ns_string!("m"))
    };
    window_menu.addItem(&minimize);
    // SAFETY: showManager: exists on the app delegate, the nil target's last stop.
    let manager = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Connection Manager"), Some(sel!(showManager:)), ns_string!("0"))
    };
    window_menu.addItem(&manager);
    window_menu.addItem(&NSMenuItem::separatorItem(mtm));
    window_item.setSubmenu(Some(&window_menu));
    app.setWindowsMenu(Some(&window_menu));
    app.setMainMenu(Some(&menubar));
}

fn alert(mtm: MainThreadMarker, title: &str, message: &str) {
    let a = NSAlert::new(mtm);
    a.setMessageText(&NSString::from_str(title));
    a.setInformativeText(&NSString::from_str(message));
    a.runModal();
}

/// One button per choice, then Cancel: the index chosen, or None.
fn choose(mtm: MainThreadMarker, title: &str, message: &str, choices: &[String]) -> Option<usize> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&NSString::from_str(title));
    a.setInformativeText(&NSString::from_str(message));
    for c in choices {
        a.addButtonWithTitle(&NSString::from_str(c));
    }
    a.addButtonWithTitle(ns_string!("Cancel"));
    let i = (a.runModal() - NSAlertFirstButtonReturn) as usize;
    (i < choices.len()).then_some(i)
}

// ---------------------------------------------------------------------------
// Connection manager: saved connections on the left (tiles or a list),
// details on the right.

/// The editable fields for one connection.
struct Fields {
    name: Retained<NSTextField>,
    /// "Computer", or "Address" for X11.
    computer_label: Retained<NSTextField>,
    computer: Retained<NSTextField>,
    user: Retained<NSTextField>,
    password: Retained<NSSecureTextField>,
    save_password: Retained<NSButton>,
    domain: Retained<NSTextField>,
    size_slider: Retained<NSSlider>,
    size_label: Retained<NSTextField>,
    width: Retained<NSTextField>,
    height: Retained<NSTextField>,
    depth: Retained<NSPopUpButton>,
    server: Retained<NSPopUpButton>,
    /// "Last screen", then one item per built-in monitor colour.
    picture: Retained<NSPopUpButton>,
    share: Retained<NSTextField>,
    clipboard: Retained<NSButton>,
    sound: Retained<NSButton>,
    fallback: Retained<NSButton>,
    encryption: Retained<NSButton>,
    scale: Retained<NSButton>,
    smooth: Retained<NSButton>,
    /// "None", then the local printers (launch::printer_choices).
    printer: Retained<NSPopUpButton>,
    ports: Retained<NSTextField>,
    x11_display: Retained<NSTextField>,
    /// launch::X11_VISUALS
    x11_visual: Retained<NSPopUpButton>,
    x11_primary: Retained<NSButton>,
    x11_allow: Retained<NSTextField>,
    x11_font_path: Retained<NSTextField>,
    /// Shows this connection's licence: Custom, Global or None.
    licence_label: Retained<NSTextField>,
    grid: OnceCell<Retained<NSGridView>>,
    /// The connection's colour, kept while "Last screen" is chosen.
    color: Cell<usize>,
}

// The form's grid rows (Fields::build).
const ROW_COMPUTER: usize = 1;
const ROW_USER: usize = 2;
const ROW_PASSWORD: usize = 3;
const ROW_SAVE_PASSWORD: usize = 4;
const ROW_DOMAIN: usize = 5;
/// Display, Visual, Allow hosts, Font path.
const ROW_X11: [usize; 4] = [10, 11, 12, 13];
const ROW_DEPTH: usize = 14;
/// Sound, RDP 4 fallback and Share PRIMARY.
const ROW_OPTIONS2: usize = 17;
const ROW_FOLDER: usize = 18;
const ROW_PRINTER: usize = 19;
const ROW_PORTS: usize = 20;

/// A built-in picture as an NSImage (decoded once per index).
fn monitor_image(index: usize) -> Retained<NSImage> {
    thread_local!(static CACHE: RefCell<Vec<Option<Retained<NSImage>>>> = RefCell::new(vec![None; launch::MONITORS.len()]));
    CACHE.with(|c| {
        c.borrow_mut()[index]
            .get_or_insert_with(|| {
                let data = NSData::with_bytes(launch::MONITORS[index].1);
                NSImage::initWithData(NSImage::alloc(), &data).expect("built-in picture decodes")
            })
            .clone()
    })
}

fn small_copy(image: &NSImage, side: f64) -> Retained<NSImage> {
    let copy: Retained<NSImage> = unsafe { msg_send![image, copy] };
    copy.setSize(NSSize::new(side, side));
    copy
}

impl Fields {
    /// `owner` receives the slider, icon-button and size-field events.
    fn build(mtm: MainThreadMarker, owner: &Manager) -> (Fields, Retained<NSGridView>) {
        let text = || NSTextField::textFieldWithString(ns_string!(""), mtm);
        let label = |s: &str| NSTextField::labelWithString(&NSString::from_str(s), mtm);
        let popup = || NSPopUpButton::initWithFrame_pullsDown(NSPopUpButton::alloc(mtm), NSRect::ZERO, false);
        // SAFETY (both): the owner lives until exit and implements the actions.
        let checkbox = |s: &str| unsafe { NSButton::checkboxWithTitle_target_action(&NSString::from_str(s), None, None, mtm) };
        let size_slider = unsafe {
            NSSlider::sliderWithValue_minValue_maxValue_target_action(2.0, 0.0, (SIZES.len() - 1) as f64, Some(owner), Some(sel!(sizeSlider:)), mtm)
        };
        size_slider.setNumberOfTickMarks(SIZES.len() as isize);
        size_slider.setAllowsTickMarkValuesOnly(true);

        let f = Fields {
            name: text(),
            computer_label: label("Computer"),
            computer: text(),
            user: text(),
            password: NSSecureTextField::new(mtm),
            save_password: checkbox("Save password in Keychain"),
            domain: text(),
            size_slider,
            size_label: label(""),
            width: text(),
            height: text(),
            depth: popup(),
            server: popup(),
            picture: popup(),
            share: text(),
            clipboard: checkbox("Clipboard"),
            sound: checkbox("Sound"),
            fallback: checkbox("RDP 4 fallback"),
            encryption: checkbox("Encryption"),
            scale: checkbox("Scale to window"),
            smooth: checkbox("Smooth scaling"),
            printer: popup(),
            ports: text(),
            x11_display: text(),
            x11_visual: popup(),
            x11_primary: checkbox("Share PRIMARY too"),
            x11_allow: text(),
            x11_font_path: text(),
            licence_label: label("Global"),
            grid: OnceCell::new(),
            color: Cell::new(0),
        };
        // SAFETY: the owner lives until exit and implements serverChanged:.
        unsafe {
            f.server.setTarget(Some(owner));
            f.server.setAction(Some(sel!(serverChanged:)));
        }
        // Two rows: four checkboxes on one are wider than the column, and push the form left.
        let option_cells: [&NSView; 2] = [&f.encryption, &f.clipboard];
        let options_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&option_cells), mtm);
        options_row.setSpacing(8.0);
        let option_cells2: [&NSView; 3] = [&f.sound, &f.fallback, &f.x11_primary];
        let options_row2 = NSStackView::stackViewWithViews(&NSArray::from_slice(&option_cells2), mtm);
        options_row2.setSpacing(8.0);
        f.share.setPlaceholderString(Some(ns_string!("No folder selected")));
        // SAFETY: the owner lives until exit and implements chooseFolder:.
        let choose = unsafe { NSButton::buttonWithTitle_target_action(ns_string!("Choose\u{2026}"), Some(owner), Some(sel!(chooseFolder:)), mtm) };
        f.share.widthAnchor().constraintEqualToConstant(170.0).setActive(true);
        // SAFETY: the owner lives until exit and implements detect:.
        let detect = unsafe { NSButton::buttonWithTitle_target_action(ns_string!("Detect"), Some(owner), Some(sel!(detect:)), mtm) };
        f.computer.widthAnchor().constraintEqualToConstant(190.0).setActive(true);
        let computer_cells: [&NSView; 2] = [&f.computer, &detect];
        let computer_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&computer_cells), mtm);
        computer_row.setSpacing(6.0);
        let share_cells: [&NSView; 2] = [&f.share, &choose];
        let share_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&share_cells), mtm);
        share_row.setSpacing(6.0);
        // SAFETY: the owner lives until exit and implements these actions.
        let (choose_licence, use_global) = unsafe {
            (
                NSButton::buttonWithTitle_target_action(ns_string!("Choose\u{2026}"), Some(owner), Some(sel!(chooseLicence:)), mtm),
                NSButton::buttonWithTitle_target_action(ns_string!("Use Global"), Some(owner), Some(sel!(useGlobalLicence:)), mtm),
            )
        };
        let licence_cells: [&NSView; 3] = [&f.licence_label, &choose_licence, &use_global];
        let licence_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&licence_cells), mtm);
        licence_row.setSpacing(6.0);
        f.ports.setPlaceholderString(Some(&NSString::from_str(launch::PORTS_HINT)));
        f.x11_display.setPlaceholderString(Some(&NSString::from_str(launch::X11_DISPLAY_HINT)));
        f.x11_allow.setPlaceholderString(Some(&NSString::from_str(launch::X11_ALLOW_HINT)));
        f.x11_font_path.setPlaceholderString(Some(&NSString::from_str(launch::X11_FONT_PATH_HINT)));
        let visuals: Vec<Retained<NSString>> = launch::X11_VISUALS.iter().map(|v| NSString::from_str(v.0)).collect();
        f.x11_visual.addItemsWithTitles(&NSArray::from_retained_slice(&visuals));
        // SAFETY: the owner lives until exit and implements controlTextDidChange:.
        unsafe {
            f.width.setDelegate(Some(ProtocolObject::from_ref(owner)));
            f.height.setDelegate(Some(ProtocolObject::from_ref(owner)));
        }
        let depths: Vec<Retained<NSString>> = DEPTHS.iter().map(|d| NSString::from_str(&format!("{d} bit"))).collect();
        f.depth.addItemsWithTitles(&NSArray::from_retained_slice(&depths));
        let protocols: Vec<Retained<NSString>> = ServerKind::ALL.iter().map(|p| NSString::from_str(p.label())).collect();
        f.server.addItemsWithTitles(&NSArray::from_retained_slice(&protocols));

        let mut pictures = vec![NSString::from_str("Last screen")];
        pictures.extend(launch::MONITORS.iter().map(|(name, _)| NSString::from_str(&format!("{name} monitor"))));
        f.picture.addItemsWithTitles(&NSArray::from_retained_slice(&pictures));
        for i in 0..launch::MONITORS.len() {
            if let Some(item) = f.picture.itemAtIndex(i as isize + 1) {
                item.setImage(Some(&small_copy(&monitor_image(i), 20.0)));
            }
        }

        // "W [1024]  H [768]  XGA" on one line under the slider.
        for field in [&f.width, &f.height] {
            field.widthAnchor().constraintEqualToConstant(64.0).setActive(true);
        }
        let (w_label, h_label) = (label("W"), label("H"));
        let size_cells: [&NSView; 5] = [&w_label, &f.width, &h_label, &f.height, &f.size_label];
        let size_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&size_cells), mtm);
        size_row.setSpacing(6.0);

        // Scale to window and Smooth scaling, on the line under the size.
        let scale_cells: [&NSView; 2] = [&f.scale, &f.smooth];
        let scale_row = NSStackView::stackViewWithViews(&NSArray::from_slice(&scale_cells), mtm);
        scale_row.setSpacing(8.0);

        // Row order: see the ROW_ constants.
        let labels = ["Name", "", "User name", "Password", "", "Domain", "Size", "", "", "Server", "Display", "Visual", "Allow hosts", "Font path", "Colours", "Picture", "Options", "", "Folder", "Printer", "Ports", "License"].map(label);
        let cells: [&NSView; 22] = [
            &f.name, &computer_row, &f.user, &f.password, &f.save_password, &f.domain, &f.size_slider, &size_row, &scale_row, &f.server,
            &f.x11_display, &f.x11_visual, &f.x11_allow, &f.x11_font_path,
            &f.depth, &f.picture, &options_row, &options_row2, &share_row, &f.printer, &f.ports, &licence_row,
        ];
        let rows: Vec<Retained<NSArray<NSView>>> = labels
            .iter()
            .zip(cells)
            .enumerate()
            .map(|(i, (l, c))| NSArray::from_slice(&[if i == ROW_COMPUTER { &*f.computer_label as &NSView } else { &**l as &NSView }, c]))
            .collect();
        let grid = NSGridView::gridViewWithViews(&NSArray::from_retained_slice(&rows), mtm);
        grid.columnAtIndex(0).setXPlacement(NSGridCellPlacement::Trailing);
        grid.columnAtIndex(1).setWidth(270.0);
        grid.setRowAlignment(NSGridRowAlignment::FirstBaseline);
        grid.setRowSpacing(10.0);
        grid.setColumnSpacing(10.0);
        let _ = f.grid.set(grid.clone());
        (f, grid)
    }

    fn load(&self, form: &Form) {
        let set = |f: &NSTextField, v: &str| f.setStringValue(&NSString::from_str(v));
        set(&self.name, &form.name);
        set(&self.computer, &form.computer);
        set(&self.user, &form.username);
        set(&self.password, &form.password);
        set(&self.domain, &form.domain);
        set(&self.width, &form.width);
        set(&self.height, &form.height);
        set(&self.share, &form.share);
        set(&self.ports, &form.ports);
        set(&self.x11_display, &form.x11_display);
        set(&self.x11_allow, &form.x11_allow);
        set(&self.x11_font_path, &form.x11_font_path);
        self.x11_visual.selectItemAtIndex(form.x11_visual.min(launch::X11_VISUALS.len() - 1) as isize);
        let choices = launch::printer_choices(&form.printer);
        self.printer.removeAllItems();
        let titles: Vec<Retained<NSString>> = choices.iter().map(|c| NSString::from_str(c)).collect();
        self.printer.addItemsWithTitles(&NSArray::from_retained_slice(&titles));
        let chosen = choices.iter().position(|c| *c == form.printer).unwrap_or(0);
        self.printer.selectItemAtIndex(chosen as isize);
        let server = ServerKind::ALL.iter().position(|&p| p == form.server).unwrap_or(0);
        self.server.selectItemAtIndex(server as isize);
        self.server_changed();
        self.depth.selectItemAtIndex(form.depth_index.min(form.server.depths() - 1) as isize);
        let on = |b: bool| if b { NSControlStateValueOn } else { NSControlStateValueOff };
        self.clipboard.setState(on(form.clipboard));
        self.sound.setState(on(form.sound));
        self.fallback.setState(on(form.fallback_rdp4));
        self.encryption.setState(on(form.encryption));
        self.scale.setState(on(form.scale));
        self.smooth.setState(on(form.smooth));
        self.x11_primary.setState(on(form.x11_primary));
        self.save_password.setState(if form.save_password { NSControlStateValueOn } else { NSControlStateValueOff });
        self.color.set(form.color);
        let picture = match form.picture {
            Picture::Screen => 0,
            Picture::Monitor => form.color % launch::MONITORS.len() + 1,
        };
        self.picture.selectItemAtIndex(picture as isize);
        self.size_changed();
    }

    fn read(&self) -> Form {
        Form {
            name: self.name.stringValue().to_string(),
            computer: self.computer.stringValue().to_string(),
            username: self.user.stringValue().to_string(),
            password: self.password.stringValue().to_string(),
            domain: self.domain.stringValue().to_string(),
            width: self.width.stringValue().to_string(),
            height: self.height.stringValue().to_string(),
            share: self.share.stringValue().to_string(),
            printer: self.printer.titleOfSelectedItem().map(|t| launch::printer_from_choice(&t.to_string())).unwrap_or_default(),
            ports: self.ports.stringValue().to_string(),
            x11_display: self.x11_display.stringValue().to_string(),
            x11_visual: self.x11_visual.indexOfSelectedItem().max(0) as usize,
            x11_primary: self.x11_primary.state() == NSControlStateValueOn,
            x11_allow: self.x11_allow.stringValue().to_string(),
            x11_font_path: self.x11_font_path.stringValue().to_string(),
            depth_index: self.depth.indexOfSelectedItem().max(0) as usize,
            server: self.server_kind(),
            clipboard: self.clipboard.state() == NSControlStateValueOn,
            sound: self.sound.state() == NSControlStateValueOn,
            fallback_rdp4: self.fallback.state() == NSControlStateValueOn,
            encryption: self.encryption.state() == NSControlStateValueOn,
            scale: self.scale.state() == NSControlStateValueOn,
            smooth: self.smooth.state() == NSControlStateValueOn,
            save_password: self.save_password.state() == NSControlStateValueOn,
            picture: if self.picture.indexOfSelectedItem() <= 0 { Picture::Screen } else { Picture::Monitor },
            color: match self.picture.indexOfSelectedItem() {
                i if i > 0 => i as usize - 1,
                _ => self.color.get(),
            },
        }
    }

    fn server_kind(&self) -> ServerKind {
        ServerKind::at(self.server.indexOfSelectedItem())
    }

    /// Offer only what the chosen kind of server can do.
    fn server_changed(&self) {
        let kind = self.server_kind();
        let depth = self.depth.indexOfSelectedItem().max(0) as usize;
        self.depth.removeAllItems();
        let titles: Vec<Retained<NSString>> = DEPTHS[..kind.depths()].iter().map(|d| NSString::from_str(&format!("{d} bit"))).collect();
        self.depth.addItemsWithTitles(&NSArray::from_retained_slice(&titles));
        self.depth.selectItemAtIndex(depth.min(kind.depths() - 1) as isize);
        self.sound.setHidden(!kind.has_sound());
        self.encryption.setHidden(!kind.has_encryption());
        self.clipboard.setHidden(!kind.has_clipboard());
        self.fallback.setHidden(!kind.has_rdp4_fallback());
        let x11 = kind == ServerKind::X11;
        self.x11_primary.setHidden(!x11);
        let (label, hint) = kind.address_label();
        self.computer_label.setStringValue(&NSString::from_str(label));
        self.computer.setPlaceholderString(Some(&NSString::from_str(hint)));
        if let Some(grid) = self.grid.get() {
            for row in [ROW_USER, ROW_PASSWORD, ROW_SAVE_PASSWORD, ROW_DOMAIN, ROW_DEPTH] {
                grid.rowAtIndex(row as isize).setHidden(!kind.has_logon());
            }
            for row in ROW_X11 {
                grid.rowAtIndex(row as isize).setHidden(!x11);
            }
            grid.rowAtIndex(ROW_OPTIONS2 as isize).setHidden(!kind.has_sound() && !kind.has_rdp4_fallback() && !x11);
            grid.rowAtIndex(ROW_FOLDER as isize).setHidden(!kind.has_folder());
            grid.rowAtIndex(ROW_PRINTER as isize).setHidden(!kind.has_devices());
            grid.rowAtIndex(ROW_PORTS as isize).setHidden(!kind.has_devices());
            // License stays visible: every server kind, NT4 TSE included,
            // may ask for a per-device licence.
            // Fit the rows left, from the top: the grid would spread out a spare height.
            let (frame, size) = (grid.frame(), grid.fittingSize());
            if frame.size.height > 0.0 {
                let top = frame.origin.y + frame.size.height;
                grid.setFrame(NSRect::new(NSPoint::new(frame.origin.x, top - size.height), NSSize::new(frame.size.width, size.height)));
            }
        }
    }

    /// Width/height were edited: move the slider to match, or say "Custom".
    fn size_changed(&self) {
        for field in [&self.width, &self.height] {
            let (text, clean) = (field.stringValue().to_string(), launch::clean_dimension(&field.stringValue().to_string()));
            if text != clean {
                field.setStringValue(&NSString::from_str(&clean));
            }
        }
        let (w, h) = (self.width.stringValue().to_string(), self.height.stringValue().to_string());
        if let Some(i) = size_index(&w, &h) {
            self.size_slider.setDoubleValue(i as f64);
        }
        self.size_label.setStringValue(&NSString::from_str(&size_label(&w, &h)));
    }

    /// The slider moved: fill in width and height.
    fn slider_changed(&self) {
        let i = (self.size_slider.doubleValue().round() as usize).min(SIZES.len() - 1);
        let (w, h, _) = SIZES[i];
        self.width.setStringValue(&NSString::from_str(&w.to_string()));
        self.height.setStringValue(&NSString::from_str(&h.to_string()));
        self.size_changed();
    }
}

// A document view that lays out top-down, for the tile grid.
define_class!(
    // SAFETY: NSView has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    struct FlippedView;

    impl FlippedView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }
    }
);

/// One saved connection in the tile grid: a picture centred above its name,
/// with a rounded highlight when selected. Clicks go to the manager.
struct TileIvars {
    index: Cell<usize>,
    selected: Cell<bool>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TileIvars]
    struct TileView;

    impl TileView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        /// Take every click inside the tile ourselves, not the picture or label.
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            let f = self.frame();
            let inside = point.x >= f.origin.x && point.x < f.origin.x + f.size.width && point.y >= f.origin.y && point.y < f.origin.y + f.size.height;
            if inside { (self as *const Self).cast_mut().cast() } else { std::ptr::null_mut() }
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let color = if self.ivars().selected.get() { NSColor::selectedContentBackgroundColor() } else { NSColor::quaternaryLabelColor() };
            color.setFill();
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(self.bounds(), 8.0, 8.0).fill();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let (index, clicks) = (self.ivars().index.get(), event.clickCount());
            MANAGER.with(|m| {
                if let Some(m) = m.get() {
                    m.tile_clicked(index, clicks);
                }
            });
        }
    }
);

impl TileView {
    fn new(mtm: MainThreadMarker, frame: NSRect, index: usize, image: Option<&NSImage>, title: &str) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TileIvars { index: Cell::new(index), selected: Cell::new(false) });
        // SAFETY: NSView's designated initializer.
        let tile: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let (w, h) = (frame.size.width, frame.size.height);
        if let Some(image) = image {
            let picture = NSImageView::imageViewWithImage(image, mtm);
            picture.setImageScaling(NSImageScaling::ScaleProportionallyDown);
            picture.setFrame(NSRect::new(NSPoint::new(8.0, 8.0), NSSize::new(w - 16.0, h - 40.0)));
            tile.addSubview(&picture);
        }
        let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
        label.setAlignment(NSTextAlignment::Center);
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        label.setFrame(NSRect::new(NSPoint::new(6.0, h - 28.0), NSSize::new(w - 12.0, 20.0)));
        tile.addSubview(&label);
        tile
    }

    fn set_selected(&self, selected: bool) {
        self.ivars().selected.set(selected);
        self.setNeedsDisplay(true);
    }
}

thread_local! {
    static MANAGER: OnceCell<Retained<Manager>> = const { OnceCell::new() };
}

const TILE_W: f64 = 132.0;
const TILE_H: f64 = 112.0;
const TILE_GAP: f64 = 10.0;

struct ManagerIvars {
    store: RefCell<Store>,
    /// The saved connection being edited; None before the first one exists.
    selected: RefCell<Option<String>>,
    fields: OnceCell<Fields>,
    window: OnceCell<Retained<NSWindow>>,
    tile_scroll: OnceCell<Retained<NSScrollView>>,
    tile_area: OnceCell<Retained<FlippedView>>,
    tiles: RefCell<Vec<Retained<TileView>>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop impl.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ManagerIvars]
    struct Manager;

    impl Manager {
        #[unsafe(method(connect:))]
        fn connect(&self, _sender: Option<&AnyObject>) {
            self.detect_then(false, |m, go_on| {
                if go_on {
                    m.do_connect();
                }
            });
        }

        #[unsafe(method(detect:))]
        fn detect(&self, _sender: Option<&AnyObject>) {
            self.detect_then(true, |m, go_on| {
                if go_on {
                    m.do_save();
                }
            });
        }

        /// Cancel on the progress sheet: drop the detection, and stop the
        /// connections still on their way.
        #[unsafe(method(cancelProgress:))]
        fn cancel_progress(&self, _sender: Option<&AnyObject>) {
            DETECTING.with(|d| d.borrow_mut().take());
            for view in connecting_views() {
                view.ivars().ended.set(true);
                view.finish_session();
            }
            hide_progress();
            update_manager_status();
        }

        #[unsafe(method(save:))]
        fn save(&self, _sender: Option<&AnyObject>) {
            self.do_save();
        }

        #[unsafe(method(newConnection:))]
        fn new_connection(&self, _sender: Option<&AnyObject>) {
            self.add_new();
        }

        #[unsafe(method(deleteConnection:))]
        fn delete_connection(&self, _sender: Option<&AnyObject>) {
            self.do_delete();
        }

        #[unsafe(method(importLicence:))]
        fn import_licence(&self, _sender: Option<&AnyObject>) {
            let mtm = self.mtm();
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseDirectories(false);
            panel.setAllowsMultipleSelection(false);
            panel.setMessage(Some(ns_string!("Choose a Terminal Services licence file (.cal) to use for every server")));
            if panel.runModal() != NSModalResponseOK {
                return;
            }
            let Some(path) = panel.URL().and_then(|u| u.path()) else { return };
            match launch::import_licence(&std::path::PathBuf::from(path.to_string())) {
                Ok(()) => alert(mtm, "Licence imported", "vintrdp will present it to every server you connect to."),
                Err(e) => alert(mtm, "Could not import the licence", &e.to_string()),
            }
        }

        #[unsafe(method(serverChanged:))]
        fn server_changed(&self, _sender: Option<&AnyObject>) {
            self.fields().server_changed();
        }

        #[unsafe(method(chooseLicence:))]
        fn choose_licence(&self, _sender: Option<&AnyObject>) {
            let Some(id) = self.ivars().selected.borrow().clone() else { return };
            let panel = NSOpenPanel::openPanel(self.mtm());
            panel.setCanChooseDirectories(false);
            panel.setAllowsMultipleSelection(false);
            panel.setMessage(Some(ns_string!("Choose a licence file (.cal) for this connection")));
            if panel.runModal() != NSModalResponseOK {
                return;
            }
            let Some(path) = panel.URL().and_then(|u| u.path()) else { return };
            let r = self.ivars().store.borrow().set_connection_licence(&id, &std::path::PathBuf::from(path.to_string()));
            self.report(r);
            self.update_licence_label();
        }

        #[unsafe(method(useGlobalLicence:))]
        fn use_global_licence(&self, _sender: Option<&AnyObject>) {
            if let Some(id) = self.ivars().selected.borrow().clone() {
                self.ivars().store.borrow().clear_connection_licence(&id);
                self.update_licence_label();
            }
        }

        #[unsafe(method(showLicences:))]
        fn show_licences(&self, _sender: Option<&AnyObject>) {
            self.do_show_licences();
        }

        #[unsafe(method(chooseFolder:))]
        fn choose_folder(&self, _sender: Option<&AnyObject>) {
            let panel = NSOpenPanel::openPanel(self.mtm());
            panel.setCanChooseFiles(false);
            panel.setCanChooseDirectories(true);
            panel.setAllowsMultipleSelection(false);
            panel.setMessage(Some(ns_string!("Choose a folder to share with the server")));
            if panel.runModal() == NSModalResponseOK {
                if let Some(path) = panel.URL().and_then(|u| u.path()) {
                    self.fields().share.setStringValue(&path);
                }
            }
        }

        #[unsafe(method(sizeSlider:))]
        fn size_slider(&self, _sender: Option<&AnyObject>) {
            self.fields().slider_changed();
        }

        #[unsafe(method(controlTextDidChange:))]
        fn control_text_did_change(&self, _n: &NSNotification) {
            self.fields().size_changed();
        }
    }

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for Manager {}
    // SAFETY: no required methods; NSTextFieldDelegate below builds on it.
    unsafe impl NSControlTextEditingDelegate for Manager {}
    // SAFETY: controlTextDidChange: above has the server's signature.
    unsafe impl NSTextFieldDelegate for Manager {}

    // SAFETY: NSWindowDelegate has no safety requirements.
    unsafe impl NSWindowDelegate for Manager {
        /// With sessions open the manager just goes out of sight (the Window
        /// menu or the Dock icon brings it back); without, it's the app.
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _n: &NSNotification) {
            if session_views().iter().all(|v| v.ivars().closed.get()) {
                std::process::exit(0);
            }
        }
    }
);

impl Manager {
    fn fields(&self) -> &Fields {
        self.ivars().fields.get().unwrap()
    }
    fn window(&self) -> &NSWindow {
        self.ivars().window.get().unwrap()
    }

    fn tile_clicked(&self, index: usize, clicks: isize) {
        let id = self.ivars().store.borrow().connections.get(index).map(|c| c.id.clone());
        self.select(id);
        if clicks >= 2 {
            self.do_connect();
        }
    }

    fn report(&self, r: std::io::Result<()>) {
        if let Err(e) = r {
            alert(self.mtm(), "Could not update saved connections", &e.to_string());
        }
    }

    /// Show `id` in the details pane and highlight its tile.
    fn select(&self, id: Option<String>) {
        let saved = id.as_deref().and_then(|id| self.ivars().store.borrow().get(id).cloned());
        self.ivars().selected.replace(saved.as_ref().map(|s| s.id.clone()));
        self.fields().load(&saved.map(|s| s.to_form()).unwrap_or_default());
        self.update_licence_label();
        self.sync_selection();
    }

    /// Update the License row to show this connection's licence source.
    fn update_licence_label(&self) {
        let id = self.ivars().selected.borrow().clone();
        let text = match id.as_deref() {
            Some(id) if launch::connection_licence_path(id).exists() => "Custom",
            _ if launch::imported_licence().exists() => "Global",
            _ => "None",
        };
        self.fields().licence_label.setStringValue(&NSString::from_str(text));
    }

    fn do_show_licences(&self) {
        let (global, per) = self.ivars().store.borrow().licences();
        let report = launch::licence_report(global, &per);
        let a = NSAlert::new(self.mtm());
        a.setMessageText(ns_string!("Imported licenses"));
        a.setInformativeText(&NSString::from_str(&report));
        a.addButtonWithTitle(ns_string!("Close"));
        if global.is_some() {
            a.addButtonWithTitle(ns_string!("Remove Global License"));
        }
        // The non-first button is "Remove Global License".
        if a.runModal() != NSAlertFirstButtonReturn && global.is_some() {
            let r = launch::remove_global_licence();
            self.report(r);
            self.update_licence_label();
        }
    }

    fn sync_selection(&self) {
        let selected = self.ivars().selected.borrow().clone();
        let row = selected.as_deref().and_then(|id| self.ivars().store.borrow().position(id));
        for (i, tile) in self.ivars().tiles.borrow().iter().enumerate() {
            tile.set_selected(Some(i) == row);
        }
    }

    /// Rebuild the tiles from the store.
    fn refresh(&self) {
        self.rebuild_tiles();
        self.sync_selection();
    }

    fn rebuild_tiles(&self) {
        let mtm = self.mtm();
        let area = self.ivars().tile_area.get().unwrap();
        for old in self.ivars().tiles.borrow_mut().drain(..) {
            old.removeFromSuperview();
        }
        let width = self.ivars().tile_scroll.get().unwrap().contentSize().width;
        let columns = (((width - TILE_GAP) / (TILE_W + TILE_GAP)).floor() as usize).max(1);
        let store = self.ivars().store.borrow();
        let mut tiles = Vec::new();
        for (i, c) in store.connections.iter().enumerate() {
            let image = match c.tile_image() {
                TileImage::Screenshot(path) => NSImage::initWithContentsOfFile(NSImage::alloc(), &NSString::from_str(&path.to_string_lossy())),
                TileImage::Monitor(i) => Some(monitor_image(i)),
            }
            .unwrap_or_else(|| monitor_image(c.color % launch::MONITORS.len()));
            let (col, row) = (i % columns, i / columns);
            let origin = NSPoint::new(TILE_GAP + col as f64 * (TILE_W + TILE_GAP), TILE_GAP + row as f64 * (TILE_H + TILE_GAP));
            let frame = NSRect::new(origin, NSSize::new(TILE_W, TILE_H));
            let tile = TileView::new(mtm, frame, i, Some(&image), c.display_name());
            area.addSubview(&tile);
            tiles.push(tile);
        }
        let rows = store.connections.len().div_ceil(columns);
        let height = (TILE_GAP + rows as f64 * (TILE_H + TILE_GAP)).max(self.ivars().tile_scroll.get().unwrap().contentSize().height);
        area.setFrameSize(NSSize::new(width, height));
        *self.ivars().tiles.borrow_mut() = tiles;
    }

    /// "New": add a tile straight away and start editing it.
    fn add_new(&self) {
        let made = self.ivars().store.borrow_mut().new_blank();
        match made {
            Ok(blank) => {
                self.refresh();
                self.select(Some(blank.id));
            }
            Err(e) => self.report(Err(e)),
        }
        self.window().makeFirstResponder(Some(&self.fields().name));
    }

    /// Validate and save the form. Returns the config to connect with.
    fn do_save(&self) -> Option<(Config, String)> {
        let form = self.fields().read();
        let id = self.ivars().selected.borrow().clone();
        let checked = self.ivars().store.borrow().validate(&form, id.as_deref());
        let mut config = match checked {
            Ok(c) => c,
            Err(e) => {
                alert(self.mtm(), "Check the connection settings", &e);
                return None;
            }
        };
        let saved = remember(&mut self.ivars().store.borrow_mut(), &form, &config, id);
        config.licence = launch::effective_licence(&saved.id);
        self.ivars().selected.replace(Some(saved.id.clone()));
        self.refresh();
        Some((config, saved.id))
    }

    /// Find out what the address speaks (see [`launch::Form::detect_address`]), on
    /// another thread under the progress sheet, put the answer in the form,
    /// then `then`, told whether to go on. `always`: the Detect button.
    fn detect_then(&self, always: bool, then: impl FnOnce(&Manager, bool) + 'static) {
        static NUMBER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let form = self.fields().read();
        if always && form.computer.trim().is_empty() {
            alert(self.mtm(), "Detect", "Enter a computer name or address first.");
            return;
        }
        let Some(address) = form.detect_address(always) else { return then(self, true) };
        if DETECTING.with(|d| d.borrow().is_some()) {
            return;
        }
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        DETECTING.with(|d| *d.borrow_mut() = Some(Detecting { number, always, then: Box::new(then) }));
        show_progress(&format!("Detecting {}\u{2026}", form.computer.trim()), "Asking it about RDP, VNC and XDMCP");
        std::thread::spawn(move || {
            let found = vintrdp_core::detect::detect(&address);
            DispatchQueue::main().exec_async(move || detect_done(number, address, found));
        });
    }

    /// Put detection's answer in the form, asking when there's more than
    /// one. False to stop.
    fn apply_detected(&self, always: bool, address: &str, found: Result<Vec<vintrdp_core::detect::Found>, String>) -> bool {
        let mtm = self.mtm();
        let mut form = self.fields().read();
        let computer = form.computer.clone();
        let detected = form.detected(always, address, found);
        // What's asked next is asked over the form, not the sheet.
        if matches!(detected, launch::Detected::Nothing(_) | launch::Detected::Several(_)) {
            hide_progress();
        }
        match detected {
            launch::Detected::NotNeeded => return true,
            launch::Detected::Nothing(why) => {
                alert(mtm, "Nothing answered", &why);
                return false;
            }
            launch::Detected::One => {}
            launch::Detected::Several(found) => {
                let labels: Vec<String> = found.iter().map(|f| f.label.clone()).collect();
                let Some(i) = choose(mtm, launch::CHOOSE_TITLE, &launch::choose_message(&computer), &labels) else { return false };
                form.apply_found(&found[i]);
            }
        }
        self.fields().load(&form);
        true
    }

    /// Connect with what the form says (after detection, see `connect:`).
    fn do_connect(&self) {
        let Some((config, id)) = self.do_save() else { return };
        // Already open: show that window rather than connect again (Windows XP
        // takes one connection, so a second would fail or take it over).
        // Option-Connect opens another anyway.
        let force = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Option);
        let open = session_views().into_iter().find(|v| !v.ivars().closed.get() && v.ivars().saved_id.borrow().as_deref() == Some(id.as_str()));
        if let (Some(view), false) = (open, force) {
            if let Some(window) = view.window().filter(|_| view.ivars().connected.get()) {
                NSApplication::sharedApplication(self.mtm()).activate();
                if window.isMiniaturized() {
                    window.deminiaturize(None);
                }
                window.makeKeyAndOrderFront(None);
            }
            return;
        }
        // The manager stays: it goes to the Dock once the session's window
        // shows, and says here if it can't connect.
        start_session(self.mtm(), config, Some(id));
    }

    fn do_delete(&self) {
        let Some(id) = self.ivars().selected.borrow().clone() else { return };
        let shown = self.ivars().store.borrow().get(&id).map(|c| c.display_name().to_string()).unwrap_or_default();
        let a = NSAlert::new(self.mtm());
        a.setMessageText(&NSString::from_str(&format!("Delete \u{201c}{shown}\u{201d}?")));
        a.setInformativeText(ns_string!("Its settings, picture and saved password will be removed."));
        a.addButtonWithTitle(ns_string!("Delete"));
        a.addButtonWithTitle(ns_string!("Cancel"));
        if a.runModal() != NSAlertFirstButtonReturn {
            return;
        }
        let r = self.ivars().store.borrow_mut().remove(&id);
        self.report(r);
        let first = self.ivars().store.borrow().connections.first().map(|c| c.id.clone());
        self.refresh();
        self.select(first);
    }
}

fn show_manager(mtm: MainThreadMarker) {
    // The smallest window; it grows to fit the form, whose width follows the system font.
    const MIN_W: f64 = 820.0;
    const MIN_H: f64 = 650.0;
    const LEFT_W: f64 = 3.0 * (TILE_W + TILE_GAP) + TILE_GAP + 16.0;

    let store = Store::load();
    let manager: Retained<Manager> = {
        let this = Manager::alloc(mtm).set_ivars(ManagerIvars {
            store: RefCell::new(store),
            selected: RefCell::new(None),
            fields: OnceCell::new(),
            window: OnceCell::new(),
            tile_scroll: OnceCell::new(),
            tile_area: OnceCell::new(),
            tiles: RefCell::new(Vec::new()),
        });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    };

    let (fields, grid) = Fields::build(mtm, &manager);
    let size = grid.fittingSize();
    let win_w = MIN_W.max(20.0 + LEFT_W + 20.0 + size.width + 20.0).ceil();
    let win_h = MIN_H.max(20.0 + size.height + 60.0).ceil();

    let rect = |x: f64, y: f64, w: f64, h: f64| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable;
    // SAFETY: standard initializer; the manager keeps a reference.
    let window = unsafe {
        let w = NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), rect(0.0, 0.0, win_w, win_h), style, NSBackingStoreType::Buffered, false);
        w.setReleasedWhenClosed(false);
        w
    };
    window.setTitle(ns_string!("vintrdp"));
    let content = window.contentView().unwrap();
    let list_frame = rect(20.0, 60.0, LEFT_W, win_h - 80.0);

    // Tiles
    let tile_scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), list_frame);
    tile_scroll.setHasVerticalScroller(true);
    tile_scroll.setBorderType(NSBorderType::BezelBorder);
    let tile_area = {
        let this = FlippedView::alloc(mtm);
        // SAFETY: NSView's designated initializer.
        let v: Retained<FlippedView> = unsafe { msg_send![this, initWithFrame: rect(0.0, 0.0, LEFT_W, win_h - 80.0)] };
        v
    };
    tile_scroll.setDocumentView(Some(&tile_area));
    content.addSubview(&tile_scroll);

    // SAFETY: buttons whose target (the manager) lives until exit.
    let button = |title: &str, action, x: f64, w: f64| unsafe {
        let b = NSButton::buttonWithTitle_target_action(&NSString::from_str(title), Some(&manager), Some(action), mtm);
        b.setFrame(rect(x, 16.0, w, 32.0));
        content.addSubview(&b);
        b
    };
    button("New", sel!(newConnection:), 20.0, 80.0);
    button("Delete", sel!(deleteConnection:), 104.0, 80.0);
    button("Import TS License\u{2026}", sel!(importLicence:), 188.0, 160.0);
    button("Licenses\u{2026}", sel!(showLicences:), 352.0, 96.0);
    button("Save", sel!(save:), win_w - 228.0, 100.0);
    let connect = button("Connect", sel!(connect:), win_w - 120.0, 100.0);
    connect.setKeyEquivalent(ns_string!("\r"));

    // Details
    grid.setFrame(rect(win_w - 20.0 - size.width, win_h - 20.0 - size.height, size.width, size.height));
    content.addSubview(&grid);

    window.setDelegate(Some(ProtocolObject::from_ref(&*manager)));
    let _ = manager.ivars().fields.set(fields);
    let _ = manager.ivars().tile_scroll.set(tile_scroll);
    let _ = manager.ivars().tile_area.set(tile_area);
    let _ = manager.ivars().window.set(window.clone());

    manager.refresh();
    let first = manager.ivars().store.borrow().connections.first().map(|c| c.id.clone());
    match first {
        Some(id) => manager.select(Some(id)),
        None => manager.add_new(),
    }
    window.center();
    window.makeKeyAndOrderFront(None);
    // Tiles find the manager here; this also keeps it alive.
    MANAGER.with(|m| {
        let _ = m.set(manager);
    });
}

fn make_cgimage(w: usize, h: usize, bytes: &[u8], info: CGBitmapInfo) -> Option<CFRetained<CGImage>> {
    let data = CFData::from_bytes(bytes);
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: bytes holds w*h 32-bit pixels laid out as `info` describes.
    unsafe {
        CGImage::new(
            w,
            h,
            8,
            32,
            w * 4,
            Some(&space),
            info,
            Some(&provider),
            std::ptr::null::<CGFloat>(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
}

fn make_cursor(shape: &CursorShape) -> Retained<NSCursor> {
    let rgba = CGBitmapInfo(CGImageAlphaInfo::Last.0);
    let image = match shape {
        CursorShape::Default => return NSCursor::arrowCursor(),
        CursorShape::Hidden => make_cgimage(1, 1, &[0; 4], rgba).map(|i| (i, 0, 0)),
        CursorShape::Image(c) => make_cgimage(c.width, c.height, &c.rgba, rgba).map(|i| (i, c.hot_x, c.hot_y)),
    };
    let Some((cg, hx, hy)) = image else { return NSCursor::arrowCursor() };
    let size = NSSize::new(CGImage::width(Some(&cg)) as f64, CGImage::height(Some(&cg)) as f64);
    let ns = NSImage::initWithCGImage_size(NSImage::alloc(), &cg, size);
    // NSCursor hot spots are measured from the image's top-left corner.
    NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &ns, NSPoint::new(hx as f64, hy as f64))
}

/// What a key event with no real key behind it should type.
enum Typed {
    /// A key on a US keyboard, and whether it needs Shift.
    Key(Scancode, bool),
    /// A character no US key makes; see `Session::type_char`.
    Char(char),
}

/// Key events with no hardware key code. Remote-control apps (e.g. RustDesk's
/// phone keyboard) post text with key code 0, which is also the A key, so
/// every key would arrive as "a". For those, use the characters instead.
fn text_key(e: &NSEvent) -> Option<Vec<Typed>> {
    if e.keyCode() != 0 {
        return None;
    }
    let text = e.characters()?.to_string();
    if text.is_empty() || text.eq_ignore_ascii_case("a") {
        return None; // a real A key
    }
    Some(text.chars().map(|c| scancode::from_us_char(c).map_or(Typed::Char(c), |(sc, shift)| Typed::Key(sc, shift))).collect())
}

/// The files on a pasteboard.
fn file_paths(board: &NSPasteboard) -> Vec<PathBuf> {
    // SAFETY: AppKit's own pasteboard type constant.
    let file_url = unsafe { NSPasteboardTypeFileURL };
    let items = board.pasteboardItems();
    items
        .iter()
        .flat_map(|items| items.iter())
        .filter_map(|item| item.stringForType(file_url))
        .filter_map(|url| NSURL::URLWithString(&url))
        .filter_map(|url| url.path())
        .map(|path| PathBuf::from(path.to_string()))
        .collect()
}

/// With VINTRDP_TRACE_INPUT set, log what AppKit reports for each key.
fn trace_key(what: &str, e: &NSEvent) {
    if std::env::var_os("VINTRDP_TRACE_INPUT").is_none() {
        return;
    }
    let chars = e.characters().map(|s| s.to_string()).unwrap_or_default();
    eprintln!("key {what}: keyCode={:#04x} chars={chars:?} flags={:#x}", e.keyCode(), e.modifierFlags().0);
}
