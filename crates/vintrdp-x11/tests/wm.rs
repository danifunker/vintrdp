//! vintrdp's own window manager: it frames a client's window, and gives way
//! to another window manager, which then finds the window on the root.

use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use vintrdp_x11::keymap::Keymap;
use vintrdp_x11::{Host, Server, Settings};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask, WindowClass};
use x11rb::rust_connection::{DefaultStream, RustConnection};

struct Nothing;

impl Host for Nothing {
    fn resize(&self, _width: u16, _height: u16) {}
    fn draw(&self, _x: usize, _y: usize, _w: usize, _h: usize, _px: &[u32]) {}
    fn updated(&self) {}
}

fn connect(server: &Server) -> RustConnection {
    let stream = DefaultStream::from_tcp_stream(TcpStream::connect(server.local_addr()).unwrap()).unwrap().0;
    RustConnection::connect_to_stream(stream, 0).unwrap()
}

/// Wait for `test` to hold, asking again every 20 ms.
fn eventually(what: &str, mut test: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !test() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn frames_a_window_then_gives_way() {
    let secret = vintrdp_x11::new_cookie();
    let settings = Settings {
        width: 640,
        height: 480,
        listen: "127.0.0.1:0".parse().unwrap(),
        unix_socket: false,
        allow: Vec::new(),
        keymap: Keymap::new(|_, _| None),
        xdmcp: None,
        cookie: None,
        font_path: Vec::new(),
        primary: false,
        visual: Default::default(),
        builtin_wm: Some(secret.clone()),
        verbose: false,
    };
    let server = vintrdp_x11::start(settings, Box::new(Nothing)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (at, s) = (server.local_addr(), stop.clone());
    let wm = std::thread::spawn(move || vintrdp_x11::wm::run(at, &secret, &s));

    // A program's window: mapped, it's put in a frame, at a cascaded place.
    let app = connect(&server);
    let root = app.setup().roots[0].root;
    let win = app.generate_id().unwrap();
    app.create_window(0, win, root, 0, 0, 200, 100, 0, WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new()).unwrap();
    let parent = || app.query_tree(win).unwrap().reply().unwrap().parent;
    // Mapped once the window manager has the root's windows.
    eventually("the window manager takes the root", || {
        let masks = app.get_window_attributes(root).unwrap().reply().unwrap().all_event_masks;
        masks.contains(EventMask::SUBSTRUCTURE_REDIRECT)
    });
    app.map_window(win).unwrap();
    app.flush().unwrap();
    eventually("the window is framed", || parent() != root);
    let frame = parent();
    let geometry = app.get_geometry(frame).unwrap().reply().unwrap();
    assert!(geometry.x > 0 && geometry.y > 0, "cascaded: {geometry:?}");
    assert!(geometry.height > 100, "a title bar: {geometry:?}");

    // Another window manager asks for the root: it gets it (no BadAccess),
    // and the window is back on the root, showing.
    let other = connect(&server);
    let asked = other.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT)).unwrap();
    assert!(asked.check().is_ok(), "the other window manager is refused");
    eventually("the window is back on the root", || parent() == root);
    let attrs = app.get_window_attributes(win).unwrap().reply().unwrap();
    assert_eq!(attrs.map_state, x11rb::protocol::xproto::MapState::VIEWABLE);
    assert_eq!(wm.join().unwrap().unwrap(), vintrdp_x11::wm::Ended::GaveWay);
}
