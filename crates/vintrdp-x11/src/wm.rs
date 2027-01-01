//! vintrdp's own window manager, for X programs that come to an `x11://`
//! display with none of their own: without one their windows pile up in the
//! top left corner, undecorated, and can't be moved, raised or closed.
//!
//! It's a small one in the style of twm and evilwm, and an ordinary X
//! client of the server (over the loopback, speaking the protocol through
//! x11rb-protocol): each top-level window gets a frame with a title bar
//! (its name, and a close box on the right) and a strip along the bottom.
//! Drag the title to move a window, the bottom strip to resize it; a click
//! anywhere raises it and gives it the keyboard. New windows that don't say
//! where to go are cascaded.
//!
//! It logs in with a secret ([`AUTH_NAME`], `Settings::builtin_wm`), so the
//! server knows it: when another window manager asks for the root's
//! windows (twm, or a session's), this one's connection is closed and its
//! save set puts the windows it framed back on the root, where the other
//! takes them.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use x11rb_protocol::connect::Connect;
use x11rb_protocol::connection::{Connection, PollReply, ReplyFdKind};
use x11rb_protocol::packet_reader::PacketReader;
use x11rb_protocol::protocol::xproto::*;
use x11rb_protocol::x11_utils::{ReplyRequest, TryParse, VoidRequest};
use x11rb_protocol::SequenceNumber;

/// No window, cursor or the like; now, as a time.
const NONE: u32 = 0;
const CURRENT_TIME: u32 = 0;

/// The authorization name it gives, with the server's secret as the data.
pub const AUTH_NAME: &[u8] = b"VINTRDP-WM";

/// The title bar's height, the bottom strip's, and the close box's margin.
const TITLE_H: u16 = 18;
const BOTTOM_H: u16 = 6;
/// The frame's border, in the border colour.
const BORDER: u16 = 1;
/// The smallest a window is made by resizing.
const MIN_W: u16 = 60;
const MIN_H: u16 = 20;

/// RGB, 16 bits a channel, as AllocColor has them.
const ACTIVE: (u16, u16, u16) = (0x2a00, 0x5d00, 0xb000);
const INACTIVE: (u16, u16, u16) = (0x7800, 0x7800, 0x7800);
const TEXT: (u16, u16, u16) = (0xffff, 0xffff, 0xffff);

/// How a run ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// Asked to stop.
    Stopped,
    /// Another window manager has the root, or took it: the connection closed.
    GaveWay,
}

/// Manage the windows of the server at `addr` until `stop`, or another
/// window manager takes over.
pub fn run(addr: SocketAddr, secret: &[u8], stop: &AtomicBool) -> io::Result<Ended> {
    let mut wm = Wm::connect(addr, secret)?;
    if !wm.take_root()? {
        return Ok(Ended::GaveWay);
    }
    wm.manage_existing()?;
    wm.flush()?;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(Ended::Stopped);
        }
        match wm.next_event() {
            Ok(Some(ev)) => wm.handle(&ev)?,
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(Ended::GaveWay),
            Err(e) => return Err(e),
        }
        wm.flush()?;
    }
}

/// A window it frames.
struct Managed {
    frame: Window,
    /// The frame's place on the root, and the client's size.
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    name: Vec<u8>,
    /// It takes WM_DELETE_WINDOW: the close box asks rather than kills.
    delete: bool,
    /// UnmapNotify events to ignore: those of reparenting a mapped window.
    ignore_unmaps: u32,
}

enum DragKind {
    Move,
    Resize,
}

struct Drag {
    client: Window,
    kind: DragKind,
    /// Where the pointer was on the root, and the window's place and size then.
    root: (i16, i16),
    start: (i16, i16, u16, u16),
}

struct Atoms {
    wm_protocols: Atom,
    wm_delete_window: Atom,
}

struct Wm {
    stream: TcpStream,
    conn: Connection,
    reader: PacketReader,
    out: Vec<u8>,
    root: Window,
    width: u16,
    height: u16,
    black: u32,
    id_base: u32,
    id_mask: u32,
    next_id: u32,
    atoms: Atoms,
    gc: Gcontext,
    /// The title's font, if the server has "fixed".
    font: Option<Font>,
    active: u32,
    inactive: u32,
    text: u32,
    managed: HashMap<Window, Managed>,
    /// Frame → the window it frames.
    frames: HashMap<Window, Window>,
    drag: Option<Drag>,
    focused: Option<Window>,
    /// The next place for a window that gives none.
    cascade: i16,
}

impl Wm {
    fn connect(addr: SocketAddr, secret: &[u8]) -> io::Result<Wm> {
        let mut stream = TcpStream::connect(addr)?;
        let _ = stream.set_nodelay(true);
        let (mut connect, hello) = Connect::with_authorization(AUTH_NAME.to_vec(), secret.to_vec());
        stream.write_all(&hello)?;
        loop {
            let n = stream.read(connect.buffer())?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if connect.advance(n) {
                break;
            }
        }
        let setup = connect.into_setup().map_err(|e| io::Error::new(io::ErrorKind::ConnectionRefused, format!("{e:?}")))?;
        let screen = setup.roots.first().ok_or_else(|| io::Error::other("no screen"))?;
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        let mut wm = Wm {
            stream,
            conn: Connection::new(),
            reader: PacketReader::new(),
            out: Vec::new(),
            root: screen.root,
            width: screen.width_in_pixels,
            height: screen.height_in_pixels,
            black: screen.black_pixel,
            id_base: setup.resource_id_base,
            id_mask: setup.resource_id_mask,
            next_id: 1,
            atoms: Atoms { wm_protocols: 0, wm_delete_window: 0 },
            gc: 0,
            font: None,
            active: screen.black_pixel,
            inactive: screen.black_pixel,
            text: screen.white_pixel,
            managed: HashMap::new(),
            frames: HashMap::new(),
            drag: None,
            focused: None,
            cascade: 0,
        };
        let colormap = screen.default_colormap;
        wm.atoms.wm_protocols = wm.atom(b"WM_PROTOCOLS")?;
        wm.atoms.wm_delete_window = wm.atom(b"WM_DELETE_WINDOW")?;
        let pixel = |wm: &mut Wm, (red, green, blue): (u16, u16, u16), or: u32| -> io::Result<u32> {
            Ok(wm.request(AllocColorRequest { cmap: colormap, red, green, blue })?.map_or(or, |r| r.pixel))
        };
        let (black, white) = (wm.black, wm.text);
        wm.active = pixel(&mut wm, ACTIVE, black)?;
        wm.inactive = pixel(&mut wm, INACTIVE, black)?;
        wm.text = pixel(&mut wm, TEXT, white)?;
        let font = wm.new_id();
        let seq = wm.void(OpenFontRequest { fid: font, name: Cow::Borrowed(b"fixed") });
        wm.font = wm.check(seq)?.then_some(font);
        wm.gc = wm.new_id();
        let mut aux = CreateGCAux::new().foreground(wm.text).background(wm.active).graphics_exposures(0);
        if let Some(f) = wm.font {
            aux = aux.font(f);
        }
        let (gc, root) = (wm.gc, wm.root);
        wm.void(CreateGCRequest { cid: gc, drawable: root, value_list: Cow::Owned(aux) });
        Ok(wm)
    }

    fn new_id(&mut self) -> u32 {
        let id = self.id_base | (self.next_id & self.id_mask);
        self.next_id += 1;
        id
    }

    fn atom(&mut self, name: &[u8]) -> io::Result<Atom> {
        Ok(self.request(InternAtomRequest { only_if_exists: false, name: Cow::Borrowed(name) })?.map_or(0, |r| r.atom))
    }

    /// Queue a request with no reply.
    fn void<R: VoidRequest>(&mut self, request: R) -> SequenceNumber {
        let (bufs, _fds) = request.serialize(0);
        let seq = self.conn.send_request(ReplyFdKind::NoReply).expect("sequence numbers");
        self.out.extend_from_slice(&bufs);
        seq
    }

    /// Send a request and wait for its reply; None for an error.
    fn request<R: ReplyRequest>(&mut self, request: R) -> io::Result<Option<R::Reply>> {
        let (bufs, _fds) = request.serialize(0);
        let seq = self.conn.send_request(ReplyFdKind::ReplyWithoutFDs).expect("sequence numbers");
        self.out.extend_from_slice(&bufs);
        self.flush()?;
        loop {
            if let Some((buf, _)) = self.conn.poll_for_reply_or_error(seq) {
                if buf.first() == Some(&0) {
                    return Ok(None);
                }
                return Ok(R::Reply::try_parse(&buf).ok().map(|(r, _)| r));
            }
            self.read_packet()?;
        }
    }

    /// Whether a request sent with [`Wm::void`] succeeded.
    fn check(&mut self, seq: SequenceNumber) -> io::Result<bool> {
        if self.conn.prepare_check_for_reply_or_error(seq) {
            // A request with a reply after it shows when it's done.
            let (bufs, _) = x11rb_protocol::x11_utils::Request::serialize(GetInputFocusRequest, 0);
            self.conn.send_request(ReplyFdKind::ReplyWithoutFDs);
            self.out.extend_from_slice(&bufs);
        }
        self.flush()?;
        loop {
            match self.conn.poll_check_for_reply_or_error(seq) {
                PollReply::TryAgain => {
                    self.read_packet()?;
                }
                PollReply::NoReply => return Ok(true),
                PollReply::Reply(buf) => return Ok(buf.first() != Some(&0)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            self.stream.write_all(&self.out)?;
            self.out.clear();
        }
        Ok(())
    }

    /// Read a packet into the connection: false if none came for a moment.
    fn read_packet(&mut self) -> io::Result<bool> {
        loop {
            match self.stream.read(self.reader.buffer()) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    if let Some(packet) = self.reader.advance(n) {
                        self.conn.enqueue_packet(packet);
                        return Ok(true);
                    }
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e) => return Err(e),
            }
        }
    }

    /// The next event (errors for requests nobody checks are dropped).
    fn next_event(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            if let Some((ev, _)) = self.conn.poll_for_event_with_sequence() {
                if ev.first() == Some(&0) {
                    continue;
                }
                return Ok(Some(ev));
            }
            if !self.read_packet()? {
                return Ok(None); // nothing came: time to look at `stop`
            }
        }
    }

    /// Ask for the root's windows; false if another window manager has them.
    fn take_root(&mut self) -> io::Result<bool> {
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
        let root = self.root;
        let seq = self.void(ChangeWindowAttributesRequest { window: root, value_list: Cow::Owned(ChangeWindowAttributesAux::new().event_mask(mask)) });
        self.check(seq)
    }

    /// Frame the windows already showing.
    fn manage_existing(&mut self) -> io::Result<()> {
        let root = self.root;
        let Some(tree) = self.request(QueryTreeRequest { window: root })? else { return Ok(()) };
        for w in tree.children {
            let Some(a) = self.request(GetWindowAttributesRequest { window: w })? else { continue };
            if !a.override_redirect && a.map_state == MapState::VIEWABLE {
                self.manage(w, true)?;
            }
        }
        Ok(())
    }

    fn handle(&mut self, ev: &[u8]) -> io::Result<()> {
        match ev[0] & 0x7f {
            MAP_REQUEST_EVENT => {
                if let Ok((e, _)) = MapRequestEvent::try_parse(ev) {
                    if self.managed.contains_key(&e.window) {
                        let frame = self.managed[&e.window].frame;
                        self.void(MapWindowRequest { window: e.window });
                        self.void(MapWindowRequest { window: frame });
                        self.raise_and_focus(e.window);
                    } else {
                        self.manage(e.window, false)?;
                    }
                }
            }
            CONFIGURE_REQUEST_EVENT => {
                if let Ok((e, _)) = ConfigureRequestEvent::try_parse(ev) {
                    self.configure_request(&e);
                }
            }
            UNMAP_NOTIFY_EVENT => {
                if let Ok((e, _)) = UnmapNotifyEvent::try_parse(ev) {
                    if let Some(m) = self.managed.get_mut(&e.window) {
                        if m.ignore_unmaps > 0 {
                            m.ignore_unmaps -= 1;
                        } else {
                            self.unmanage(e.window, true);
                        }
                    }
                }
            }
            DESTROY_NOTIFY_EVENT => {
                if let Ok((e, _)) = DestroyNotifyEvent::try_parse(ev) {
                    if self.managed.contains_key(&e.window) {
                        self.unmanage(e.window, false);
                    }
                }
            }
            EXPOSE_EVENT => {
                if let Ok((e, _)) = ExposeEvent::try_parse(ev) {
                    if e.count == 0 {
                        if let Some(&client) = self.frames.get(&e.window) {
                            self.draw(client);
                        }
                    }
                }
            }
            PROPERTY_NOTIFY_EVENT => {
                if let Ok((e, _)) = PropertyNotifyEvent::try_parse(ev) {
                    if e.atom == u32::from(AtomEnum::WM_NAME) && self.managed.contains_key(&e.window) {
                        let name = self.name_of(e.window)?;
                        if let Some(m) = self.managed.get_mut(&e.window) {
                            m.name = name;
                        }
                        self.draw(e.window);
                    }
                }
            }
            BUTTON_PRESS_EVENT => {
                if let Ok((e, _)) = ButtonPressEvent::try_parse(ev) {
                    self.button_press(&e);
                }
            }
            MOTION_NOTIFY_EVENT => {
                if let Ok((e, _)) = MotionNotifyEvent::try_parse(ev) {
                    self.motion(e.root_x, e.root_y);
                }
            }
            BUTTON_RELEASE_EVENT => {
                if let Ok((e, _)) = ButtonReleaseEvent::try_parse(ev) {
                    self.motion(e.root_x, e.root_y);
                    self.drag = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn name_of(&mut self, w: Window) -> io::Result<Vec<u8>> {
        let request = GetPropertyRequest { delete: false, window: w, property: AtomEnum::WM_NAME.into(), type_: AtomEnum::ANY.into(), long_offset: 0, long_length: 64 };
        Ok(self.request(request)?.map(|r| r.value).unwrap_or_default())
    }

    fn manage(&mut self, client: Window, mapped: bool) -> io::Result<()> {
        let Some(attrs) = self.request(GetWindowAttributesRequest { window: client })? else { return Ok(()) };
        if attrs.override_redirect {
            self.void(MapWindowRequest { window: client });
            return Ok(());
        }
        let Some(geo) = self.request(GetGeometryRequest { drawable: client })? else { return Ok(()) };
        let name = self.name_of(client)?;
        let protocols = GetPropertyRequest { delete: false, window: client, property: self.atoms.wm_protocols, type_: AtomEnum::ATOM.into(), long_offset: 0, long_length: 32 };
        let delete = self.request(protocols)?.is_some_and(|r| r.value32().is_some_and(|mut v| v.any(|a| a == self.atoms.wm_delete_window)));
        // WM_NORMAL_HINTS' flags: USPosition 1, PPosition 4.
        let hints = GetPropertyRequest { delete: false, window: client, property: AtomEnum::WM_NORMAL_HINTS.into(), type_: AtomEnum::WM_SIZE_HINTS.into(), long_offset: 0, long_length: 1 };
        let placed = self.request(hints)?.and_then(|r| r.value32().and_then(|mut v| v.next())).is_some_and(|flags| flags & 5 != 0);
        let (mut x, mut y) = (geo.x, geo.y);
        if !placed && !mapped && x == 0 && y == 0 {
            // Cascaded from the top left, starting again before the windows run off.
            self.cascade = if self.cascade > 240 { 0 } else { self.cascade + 24 };
            (x, y) = (self.cascade, self.cascade);
        }
        let (w, h) = (geo.width.max(1), geo.height.max(1));
        // Kept on the screen: at least the title bar.
        x = x.min(self.width as i16 - 40).max(0);
        y = y.min(self.height as i16 - TITLE_H as i16).max(0);

        let frame = self.new_id();
        let aux = CreateWindowAux::new()
            .background_pixel(self.inactive)
            .border_pixel(self.black)
            .override_redirect(1)
            .event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON_MOTION
                    | EventMask::EXPOSURE,
            );
        let root = self.root;
        self.void(CreateWindowRequest {
            depth: 0,
            wid: frame,
            parent: root,
            x,
            y,
            width: w,
            height: TITLE_H + h + BOTTOM_H,
            border_width: BORDER,
            class: WindowClass::INPUT_OUTPUT,
            visual: 0,
            value_list: Cow::Owned(aux),
        });
        self.void(ConfigureWindowRequest { window: client, value_list: Cow::Owned(ConfigureWindowAux::new().border_width(0)) });
        self.void(ChangeSaveSetRequest { mode: SetMode::INSERT, window: client });
        self.void(ReparentWindowRequest { window: client, parent: frame, x: 0, y: TITLE_H as i16 });
        self.void(ChangeWindowAttributesRequest { window: client, value_list: Cow::Owned(ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE)) });
        // A click in the window raises it and gives it the keyboard, then
        // goes on to the window (AllowEvents ReplayPointer).
        self.void(GrabButtonRequest {
            owner_events: false,
            grab_window: client,
            event_mask: EventMask::BUTTON_PRESS,
            pointer_mode: GrabMode::SYNC,
            keyboard_mode: GrabMode::ASYNC,
            confine_to: NONE,
            cursor: NONE,
            button: ButtonIndex::ANY,
            modifiers: ModMask::ANY,
        });
        self.managed.insert(client, Managed { frame, x, y, w, h, name, delete, ignore_unmaps: mapped as u32 });
        self.frames.insert(frame, client);
        self.void(MapWindowRequest { window: client });
        self.void(MapWindowRequest { window: frame });
        self.raise_and_focus(client);
        Ok(())
    }

    /// A window went (`unmapped`: withdrawn, else destroyed): its frame goes,
    /// and a withdrawn window goes back to the root where the frame was.
    fn unmanage(&mut self, client: Window, unmapped: bool) {
        let Some(m) = self.managed.remove(&client) else { return };
        self.frames.remove(&m.frame);
        if unmapped {
            let root = self.root;
            self.void(ReparentWindowRequest { window: client, parent: root, x: m.x, y: m.y + TITLE_H as i16 });
            self.void(ChangeSaveSetRequest { mode: SetMode::DELETE, window: client });
        }
        self.void(DestroyWindowRequest { window: m.frame });
        if self.focused == Some(client) {
            self.focused = None;
        }
        if self.drag.as_ref().is_some_and(|d| d.client == client) {
            self.drag = None;
        }
    }

    /// As the window asked, in its frame; a window not framed gets it as is.
    fn configure_request(&mut self, e: &ConfigureRequestEvent) {
        let Some(m) = self.managed.get_mut(&e.window) else {
            let mut aux = ConfigureWindowAux::from_configure_request(e);
            aux.sibling = None;
            aux.stack_mode = None;
            self.void(ConfigureWindowRequest { window: e.window, value_list: Cow::Owned(aux) });
            return;
        };
        let mask = e.value_mask;
        if mask.contains(ConfigWindow::X) {
            m.x = e.x;
        }
        if mask.contains(ConfigWindow::Y) {
            m.y = e.y;
        }
        if mask.contains(ConfigWindow::WIDTH) {
            m.w = e.width.max(1);
        }
        if mask.contains(ConfigWindow::HEIGHT) {
            m.h = e.height.max(1);
        }
        let (frame, x, y, w, h) = (m.frame, m.x, m.y, m.w, m.h);
        let raise = mask.contains(ConfigWindow::STACK_MODE);
        self.place(e.window, frame, x, y, w, h);
        if raise {
            self.void(ConfigureWindowRequest { window: frame, value_list: Cow::Owned(ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)) });
        }
    }

    /// Put a framed window at (x, y) on the root, `w` by `h`, and tell it
    /// where it is now (ICCCM's synthetic ConfigureNotify).
    fn place(&mut self, client: Window, frame: Window, x: i16, y: i16, w: u16, h: u16) {
        let frame_aux = ConfigureWindowAux::new().x(x as i32).y(y as i32).width(w as u32).height((TITLE_H + h + BOTTOM_H) as u32);
        self.void(ConfigureWindowRequest { window: frame, value_list: Cow::Owned(frame_aux) });
        self.void(ConfigureWindowRequest { window: client, value_list: Cow::Owned(ConfigureWindowAux::new().x(0).y(TITLE_H as i32).width(w as u32).height(h as u32)) });
        let notify = ConfigureNotifyEvent {
            response_type: CONFIGURE_NOTIFY_EVENT,
            sequence: 0,
            event: client,
            window: client,
            above_sibling: NONE,
            x: x + BORDER as i16,
            y: y + BORDER as i16 + TITLE_H as i16,
            width: w,
            height: h,
            border_width: 0,
            override_redirect: false,
        };
        let bytes: [u8; 32] = notify.into();
        self.void(SendEventRequest { propagate: false, destination: client, event_mask: EventMask::STRUCTURE_NOTIFY, event: Cow::Owned(bytes) });
    }

    fn raise_and_focus(&mut self, client: Window) {
        let Some(frame) = self.managed.get(&client).map(|m| m.frame) else { return };
        self.void(ConfigureWindowRequest { window: frame, value_list: Cow::Owned(ConfigureWindowAux::new().stack_mode(StackMode::ABOVE)) });
        self.void(SetInputFocusRequest { revert_to: InputFocus::POINTER_ROOT, focus: client, time: CURRENT_TIME });
        let before = self.focused.replace(client);
        if let Some(b) = before.filter(|&b| b != client) {
            self.draw(b);
        }
        self.draw(client);
    }

    fn button_press(&mut self, e: &ButtonPressEvent) {
        // In a framed window, through its grab: raise, focus, pass it on.
        if self.managed.contains_key(&e.event) {
            self.raise_and_focus(e.event);
            self.void(AllowEventsRequest { mode: Allow::REPLAY_POINTER, time: CURRENT_TIME });
            return;
        }
        let Some(&client) = self.frames.get(&e.event) else { return };
        self.raise_and_focus(client);
        let m = &self.managed[&client];
        let start = (m.x, m.y, m.w, m.h);
        let (x, y) = (e.event_x, e.event_y);
        if y < TITLE_H as i16 {
            if x >= m.w as i16 - TITLE_H as i16 {
                self.close(client);
            } else {
                self.drag = Some(Drag { client, kind: DragKind::Move, root: (e.root_x, e.root_y), start });
            }
        } else if y >= (TITLE_H + m.h) as i16 {
            self.drag = Some(Drag { client, kind: DragKind::Resize, root: (e.root_x, e.root_y), start });
        }
    }

    fn motion(&mut self, root_x: i16, root_y: i16) {
        let Some(d) = &self.drag else { return };
        let (dx, dy) = (root_x as i32 - d.root.0 as i32, root_y as i32 - d.root.1 as i32);
        let (sx, sy, sw, sh) = d.start;
        let client = d.client;
        let (x, y, w, h) = match d.kind {
            DragKind::Move => ((sx as i32 + dx) as i16, (sy as i32 + dy).max(0) as i16, sw, sh),
            DragKind::Resize => (sx, sy, (sw as i32 + dx).max(MIN_W as i32) as u16, (sh as i32 + dy).max(MIN_H as i32) as u16),
        };
        let Some(m) = self.managed.get_mut(&client) else { return };
        if (m.x, m.y, m.w, m.h) == (x, y, w, h) {
            return;
        }
        (m.x, m.y, m.w, m.h) = (x, y, w, h);
        let frame = m.frame;
        self.place(client, frame, x, y, w, h);
        self.draw(client);
    }

    /// The close box: ask the program (WM_DELETE_WINDOW), or close its
    /// connection if it doesn't take that.
    fn close(&mut self, client: Window) {
        let Some(m) = self.managed.get(&client) else { return };
        if m.delete {
            let data = ClientMessageData::from([self.atoms.wm_delete_window, CURRENT_TIME, 0, 0, 0]);
            let message = ClientMessageEvent { response_type: CLIENT_MESSAGE_EVENT, format: 32, sequence: 0, window: client, type_: self.atoms.wm_protocols, data };
            let bytes: [u8; 32] = message.into();
            self.void(SendEventRequest { propagate: false, destination: client, event_mask: EventMask::NO_EVENT, event: Cow::Owned(bytes) });
        } else {
            self.void(KillClientRequest { resource: client });
        }
    }

    /// The title bar: its colour (the focused window's stands out), the name,
    /// and the close box.
    fn draw(&mut self, client: Window) {
        let Some(m) = self.managed.get(&client) else { return };
        let (frame, w, name) = (m.frame, m.w, m.name.clone());
        let color = if self.focused == Some(client) { self.active } else { self.inactive };
        let gc = self.gc;
        self.void(ChangeGCRequest { gc, value_list: Cow::Owned(ChangeGCAux::new().foreground(color)) });
        let title = Rectangle { x: 0, y: 0, width: w, height: TITLE_H };
        self.void(PolyFillRectangleRequest { drawable: frame, gc, rectangles: Cow::Owned(vec![title]) });
        self.void(ChangeGCRequest { gc, value_list: Cow::Owned(ChangeGCAux::new().foreground(self.text).background(color)) });
        if self.font.is_some() {
            // Room for the close box: "fixed" is 6 pixels a character.
            let room = (w.saturating_sub(TITLE_H + 10) / 6) as usize;
            let text: Vec<u8> = name.into_iter().take(room.min(255)).collect();
            self.void(ImageText8Request { drawable: frame, gc, x: 5, y: 13, string: Cow::Owned(text) });
        }
        // The close box: a cross in a square at the right.
        let (bx, by, s) = (w as i16 - TITLE_H as i16 + 4, 4i16, TITLE_H as i16 - 8);
        let segments = vec![
            Segment { x1: bx, y1: by, x2: bx + s, y2: by + s },
            Segment { x1: bx, y1: by + s, x2: bx + s, y2: by },
        ];
        self.void(PolySegmentRequest { drawable: frame, gc, segments: Cow::Owned(segments) });
    }
}
