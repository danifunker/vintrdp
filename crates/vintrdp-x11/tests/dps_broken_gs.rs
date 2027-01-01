//! Display PostScript with a Ghostscript that won't start, and one that
//! dies at once: the client gets BadAlloc or a zombie context, nothing is
//! left registered or on disk, and the server carries on. A test binary
//! of its own, as it sets VINTRDP_GS before each server starts.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use vintrdp_x11::keymap::Keymap;
use vintrdp_x11::{Host, Settings};

struct Nothing;
impl Host for Nothing {
    fn resize(&self, _: u16, _: u16) {}
    fn draw(&self, _: usize, _: usize, _: usize, _: usize, _: &[u32]) {}
    fn updated(&self) {}
}

struct X {
    s: TcpStream,
    seq: u16,
    base: u32,
}

impl X {
    fn connect(addr: std::net::SocketAddr) -> X {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut head = [0u8; 8];
        s.read_exact(&mut head).unwrap();
        assert_eq!(head[0], 1, "setup accepted");
        let mut rest = vec![0u8; u16::from_le_bytes([head[6], head[7]]) as usize * 4];
        s.read_exact(&mut rest).unwrap();
        let base = u32::from_le_bytes(rest[4..8].try_into().unwrap());
        X { s, seq: 0, base }
    }

    fn request(&mut self, major: u8, data: u8, body: &[u8]) -> u16 {
        let mut b = vec![major, data, 0, 0];
        b.extend_from_slice(body);
        while b.len() % 4 != 0 {
            b.push(0);
        }
        let n = (b.len() / 4) as u16;
        b[2..4].copy_from_slice(&n.to_le_bytes());
        self.s.write_all(&b).unwrap();
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    /// The reply or error to `seq`; events, and errors for other requests,
    /// are skipped (a GetInputFocus after a request shows it raised none).
    fn answer(&mut self, seq: u16) -> Vec<u8> {
        loop {
            let mut b = [0u8; 32];
            self.s.read_exact(&mut b).unwrap();
            let this = u16::from_le_bytes([b[2], b[3]]) == seq;
            match b[0] {
                1 => {
                    let mut rest = vec![0u8; u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize * 4];
                    self.s.read_exact(&mut rest).unwrap();
                    if this {
                        let mut r = b.to_vec();
                        r.extend(rest);
                        return r;
                    }
                }
                0 if this => return b.to_vec(),
                0 => panic!("an error: {b:?}"),
                _ => {}
            }
        }
    }

    /// The DPS extension's major opcode.
    fn dps(&mut self) -> u8 {
        let name = b"Adobe-DPS-Extension";
        let mut q = (name.len() as u16).to_le_bytes().to_vec();
        q.extend_from_slice(&[0, 0]);
        q.extend_from_slice(name);
        let seq = self.request(98, 0, &q);
        let r = self.answer(seq);
        assert_eq!(r[8], 1, "DPS offered: VINTRDP_GS names a file");
        r[9]
    }

    /// CreateContext with no drawable or GC yet: its reply or error.
    fn create_context(&mut self, major: u8, cx: u32, sx: u32) -> Vec<u8> {
        let mut c = u32s(&[cx, sx, 0, 0]);
        c.extend_from_slice(&[0, 0, 0, 0]);
        c.extend(u32s(&[0, 0]));
        c.extend(u32s(&[0; 11]));
        let seq = self.request(major, 2, &c);
        self.answer(seq)
    }

    fn sync(&mut self) {
        let seq = self.request(43, 0, &[]);
        assert_eq!(self.answer(seq)[0], 1);
    }
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn settings() -> Settings {
    Settings {
        width: 320,
        height: 240,
        listen: "127.0.0.1:0".parse().unwrap(),
        unix_socket: false,
        allow: Vec::new(),
        keymap: Keymap::new(|_, _| None),
        xdmcp: None,
        cookie: None,
        font_path: Vec::new(),
        primary: false,
        visual: Default::default(),
        builtin_wm: None,
        verbose: false,
    }
}

/// The DPS work folders in the temp folder.
fn work_dirs() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("vintrdp-dps-"))
        .collect();
    v.sort();
    v
}

fn script(dir: &Path, name: &str, text: &str, mode: u32) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

#[test]
fn a_ghostscript_that_fails() {
    let dir = std::env::temp_dir().join(format!("vintrdp-test-broken-gs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let before = work_dirs();

    // Won't start: not executable. BadAlloc, and neither XID was taken.
    let not_exec = script(&dir, "not-exec", "#!/bin/sh\nexit 0\n", 0o644);
    // SAFETY: the only test in this binary; no other thread reads the
    // environment while it's set.
    unsafe { std::env::set_var("VINTRDP_GS", &not_exec) };
    let server = vintrdp_x11::start(settings(), Box::new(Nothing)).unwrap();
    let mut x = X::connect(server.local_addr());
    let major = x.dps();
    let (cx, sx) = (x.base | 1, x.base | 2);
    for _ in 0..2 {
        let r = x.create_context(major, cx, sx);
        assert_eq!((r[0], r[1]), (0, 11), "BadAlloc, the same both times (not BadIDChoice)");
    }
    // The space's XID is free for a core resource.
    let mut p = u32s(&[sx, 0x100]);
    p.extend_from_slice(&[8, 0, 8, 0]);
    x.request(53, 24, &p);
    x.sync();
    assert_eq!(work_dirs(), before, "the work folder was removed");
    drop(x);
    drop(server);

    // Starts and dies at once: the context is a zombie, input to it is
    // dropped, the server still answers and the folder goes.
    let dies = script(&dir, "dies", "#!/bin/sh\nexit 1\n", 0o755);
    unsafe { std::env::set_var("VINTRDP_GS", &dies) };
    let server = vintrdp_x11::start(settings(), Box::new(Nothing)).unwrap();
    let mut x = X::connect(server.local_addr());
    let major = x.dps();
    let (cx, sx) = (x.base | 1, x.base | 2);
    assert_eq!(x.create_context(major, cx, sx)[0], 1, "it started");
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let seq = x.request(major, 5, &u32s(&[cx, 0]));
        let status = x.answer(seq)[1];
        if status == 3 {
            break;
        }
        assert!(Instant::now() < until, "still status {status} after 10 s");
        std::thread::sleep(Duration::from_millis(20));
    }
    let ps = b"1 2 add ==\n";
    let mut g = (ps.len() as u16).to_le_bytes().to_vec();
    g.extend_from_slice(&[0, 0]);
    g.extend(u32s(&[cx]));
    g.extend_from_slice(ps);
    x.request(major, 4, &g);
    x.sync();
    assert_eq!(work_dirs(), before, "the work folder was removed");

    unsafe { std::env::remove_var("VINTRDP_GS") };
    let _ = std::fs::remove_dir_all(&dir);
}
