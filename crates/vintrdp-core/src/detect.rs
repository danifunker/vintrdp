//! What a host answers on: RDP, VNC or XDMCP, for an address typed without
//! `rdp://`, `vnc://` or `xdmcp://`. Each protocol is asked in its own way, so
//! a port forwarded somewhere unusual is still recognized: an RDP server
//! answers an X.224 connection request with a TPKT, a VNC server greets first
//! with `RFB `, and a display manager answers an XDMCP Query with Willing.
//!
//! Without a port: RDP on 3389, VNC on 5900 to 5909, XDMCP on 177. With one:
//! all three on that port. Everything is asked at once and given about three
//! seconds: emulated machines and old servers answer slowly.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::config::Protocol;

/// The whole detection's time: emulated machines and old servers answer slowly.
const BUDGET: Duration = Duration::from_millis(3000);

/// A protocol the host answered on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub protocol: Protocol,
    /// The address to connect to, with its scheme and port: `rdp://host:3389`,
    /// `vnc://host::5901`, `xdmcp://host:177`.
    pub address: String,
    /// What to show: `RDP (port 3389)`, `VNC (display :1)`, `XDMCP (aix43)`.
    pub label: String,
}

/// Whether `address` already says what to speak.
pub fn has_scheme(address: &str) -> bool {
    let lower = address.trim().to_ascii_lowercase();
    ["rdp://", "vnc://", "xdmcp://", "x11://"].iter().any(|s| lower.starts_with(s))
}

/// The host and the port typed after it, if any: `host`, `host:port`,
/// `[v6]`, `[v6]:port` (a bare IPv6 address has no port).
fn split(address: &str) -> Result<(String, Option<u16>), String> {
    let s = address.trim();
    let port = |p: &str| p.parse::<u16>().map(Some).map_err(|_| format!("bad port in {s}"));
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| format!("unterminated [ in {s}"))?;
        return match after.strip_prefix(':') {
            Some(p) => Ok((host.into(), port(p)?)),
            None if after.is_empty() => Ok((host.into(), None)),
            None => Err(format!("unexpected text after ] in {s}")),
        };
    }
    match s.rsplit_once(':') {
        Some((host, p)) if !host.contains(':') && !host.is_empty() => Ok((host.into(), port(p)?)),
        _ if s.is_empty() => Err("Enter a computer name or address.".into()),
        _ => Ok((s.into(), None)),
    }
}

/// The host as it goes in a URL: IPv6 in brackets.
fn url_host(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_string() }
}

/// An address without its scheme and query: what to detect. `vnc://h:1` is
/// `h:5901`, `vnc://h::5905` is `h:5905`; `rdp://h:3390` is `h:3390`.
pub fn bare_address(address: &str) -> String {
    let a = address.trim();
    let Some((scheme, rest)) = a.split_once("://") else { return a.to_string() };
    let rest = rest.split('?').next().unwrap_or("").trim_end_matches('/');
    if scheme.eq_ignore_ascii_case("vnc") {
        if let Some((host, port)) = rest.split_once("::") {
            return format!("{host}:{port}");
        }
        if let Some((host, n)) = rest.rsplit_once(':') {
            if let Ok(n) = n.parse::<u16>() {
                return format!("{host}:{}", if n < 100 { 5900 + n } else { n });
            }
        }
    }
    rest.to_string()
}

/// Ask `address` (with or without a scheme) what it speaks. In the order RDP,
/// VNC (by display), XDMCP; empty when nothing answered. Every address the
/// name resolves to is asked; the answers name the host as given.
pub fn detect(address: &str) -> Result<Vec<Found>, String> {
    let bare = bare_address(address);
    if bare.is_empty() || bare.starts_with(':') || bare.starts_with('*') {
        return Err("This address listens for X programs or broadcasts for a login: there's no one host to ask.".into());
    }
    let (host, port) = split(&bare)?;
    let mut ips: Vec<std::net::IpAddr> = Vec::new();
    for a in (host.as_str(), 0).to_socket_addrs().map_err(|e| format!("could not find {host}: {e}"))? {
        if !ips.contains(&a.ip()) {
            ips.push(a.ip());
        }
    }
    if ips.is_empty() {
        return Err(format!("could not find {host}"));
    }
    let rdp_ports: Vec<u16> = port.map_or(vec![3389], |p| vec![p]);
    let vnc_ports: Vec<u16> = port.map_or((5900..=5909).collect(), |p| vec![p]);
    let xdmcp_port = port.unwrap_or(177);
    // Every probe works to one deadline, so none can answer after it's past.
    let deadline = Instant::now() + BUDGET;

    let (tx, rx) = mpsc::channel();
    let mut asked = 0;
    for &ip in &ips {
        for (i, &p) in rdp_ports.iter().enumerate() {
            let tx = tx.clone();
            asked += 1;
            std::thread::spawn(move || {
                let _ = tx.send((0, i, is_rdp(SocketAddr::new(ip, p), deadline).then_some(p).map(|p| (p, String::new()))));
            });
        }
        for (i, &p) in vnc_ports.iter().enumerate() {
            let tx = tx.clone();
            asked += 1;
            std::thread::spawn(move || {
                let _ = tx.send((1, i, is_vnc(SocketAddr::new(ip, p), deadline).then_some(p).map(|p| (p, String::new()))));
            });
        }
        let tx = tx.clone();
        asked += 1;
        std::thread::spawn(move || {
            let _ = tx.send((2, 0, xdmcp_willing(SocketAddr::new(ip, xdmcp_port), deadline).map(|name| (xdmcp_port, name))));
        });
    }
    drop(tx);

    let mut answers: Vec<(u8, usize, (u16, String))> = Vec::new();
    for _ in 0..asked {
        let left = (deadline + Duration::from_millis(200)).saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            // The same protocol on the same port through another address: once.
            Ok((kind, order, Some(hit))) if !answers.iter().any(|(k, _, h)| *k == kind && h.0 == hit.0) => answers.push((kind, order, hit)),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    answers.sort_by_key(|&(kind, order, _)| (kind, order));
    let h = url_host(&host);
    Ok(answers
        .into_iter()
        .map(|(kind, _, (p, name))| match kind {
            0 => Found { protocol: Protocol::Rdp, address: format!("rdp://{h}:{p}"), label: format!("RDP (port {p})") },
            1 => {
                let label = match p {
                    5900..=5999 => format!("VNC (display :{}, port {p})", p - 5900),
                    _ => format!("VNC (port {p})"),
                };
                Found { protocol: Protocol::Vnc, address: format!("vnc://{h}::{p}"), label }
            }
            _ => {
                let label = if name.is_empty() { format!("XDMCP login (port {p})") } else { format!("XDMCP login: {name} (port {p})") };
                Found { protocol: Protocol::X11, address: format!("xdmcp://{h}:{p}"), label }
            }
        })
        .collect())
}

/// Addresses found to be RDP, and when. Each probe is a connection that never
/// becomes a session, and Windows XP refuses an address for about 30 seconds
/// once it has seen a couple of those (TermService event 1006, "large number
/// of incomplete connections"). So an address is probed at most once a
/// [`REMEMBER`]: until then the answer is remembered. Only RDP answers are:
/// a server that was off is asked again as soon as it's turned on.
static PROBED: std::sync::Mutex<Vec<(SocketAddr, Instant)>> = std::sync::Mutex::new(Vec::new());
const REMEMBER: Duration = Duration::from_secs(60);
/// An old server (NT 4.0) needs a moment to tidy up after the probe's
/// connection before it takes the real one.
const SETTLE: Duration = Duration::from_millis(1500);

/// When `at` was found to be RDP, if that's recent enough to go by.
fn probed_at(at: SocketAddr) -> Option<Instant> {
    let mut probed = PROBED.lock().unwrap_or_else(|e| e.into_inner());
    probed.retain(|(_, t)| t.elapsed() < REMEMBER);
    probed.iter().find(|(a, _)| *a == at).map(|&(_, t)| t)
}

/// Before connecting to `at` over RDP: wait out the rest of the settle time if
/// detection probed it a moment ago.
pub fn settle_before_connecting(at: SocketAddr) {
    let wait = probed_at(at).map(|t| SETTLE.saturating_sub(t.elapsed())).filter(|w| !w.is_zero());
    if let Some(w) = wait {
        std::thread::sleep(w);
    }
}

/// What's left until `deadline`, or None once it's past.
fn left(deadline: Instant) -> Option<Duration> {
    let d = deadline.saturating_duration_since(Instant::now());
    (d >= Duration::from_millis(50)).then_some(d)
}

fn open(at: SocketAddr, deadline: Instant) -> Option<TcpStream> {
    let tcp = TcpStream::connect_timeout(&at, left(deadline)?).ok()?;
    let rest = left(deadline)?;
    tcp.set_read_timeout(Some(rest)).ok()?;
    tcp.set_write_timeout(Some(rest)).ok()?;
    Some(tcp)
}

/// An X.224 Connection Request; a TPKT back means RDP. First as RDP 4 sent it,
/// without negotiation, which NT 4.0 TSE and most servers answer at once (and
/// NT 4.0 doesn't answer the other kind at all). A server that insists on NLA
/// hangs up on that straight away; only then is it asked again, with RDP's
/// negotiation. One connection at a time, never left hanging: old servers have
/// few connection slots. A reset is Windows XP refusing us for now (see
/// [`PROBED`]): RDP, and busy, so not asked again.
fn is_rdp(at: SocketAddr, deadline: Instant) -> bool {
    if probed_at(at).is_some() {
        return true;
    }
    const PLAIN: [u8; 11] = [3, 0, 0, 11, 6, 0xe0, 0, 0, 0, 0, 0];
    const NEGOTIATE: [u8; 19] = [3, 0, 0, 19, 14, 0xe0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 3, 0, 0, 0];
    enum Reply {
        Tpkt,
        Reset,
        HungUp,
        Nothing,
    }
    fn ask(at: SocketAddr, deadline: Instant, request: &[u8]) -> Reply {
        let Some(mut tcp) = open(at, deadline) else { return Reply::Nothing };
        let mut reply = [0u8; 4];
        let answer = tcp.write_all(request).and_then(|()| tcp.read_exact(&mut reply));
        match answer {
            Ok(()) if reply[0] == 3 && reply[1] == 0 => Reply::Tpkt,
            Ok(()) => Reply::Nothing,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Reply::Nothing,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => Reply::Reset,
            Err(_) => Reply::HungUp,
        }
    }
    let rdp = match ask(at, deadline, &PLAIN) {
        Reply::Tpkt | Reply::Reset => true,
        Reply::HungUp => matches!(ask(at, deadline, &NEGOTIATE), Reply::Tpkt | Reply::Reset),
        Reply::Nothing => false,
    };
    if rdp {
        PROBED.lock().unwrap_or_else(|e| e.into_inner()).push((at, Instant::now()));
    }
    rdp
}

/// A VNC server speaks first: "RFB 003.008\n".
fn is_vnc(at: SocketAddr, deadline: Instant) -> bool {
    let Some(mut tcp) = open(at, deadline) else { return false };
    let mut greeting = [0u8; 12];
    tcp.read_exact(&mut greeting).is_ok() && greeting.starts_with(b"RFB ")
}

/// An XDMCP Query: Willing comes back with the host's name.
fn xdmcp_willing(at: SocketAddr, deadline: Instant) -> Option<String> {
    let bind: SocketAddr = if at.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
    let udp = UdpSocket::bind(bind).ok()?;
    udp.set_read_timeout(Some(left(deadline)?)).ok()?;
    // Version 1, Query, length 1: no authentication names.
    udp.send_to(&[0, 1, 0, 2, 0, 1, 0], at).ok()?;
    let mut buf = [0u8; 512];
    loop {
        udp.set_read_timeout(Some(left(deadline)?)).ok()?;
        // From any address: the Query went to one host, and a host with
        // several may answer from another.
        let Ok((n, _)) = udp.recv_from(&mut buf) else { return None };
        if n < 6 || buf[..4] != [0, 1, 0, 5] {
            continue;
        }
        // Willing: authentication name, hostname, status (ARRAY8s).
        let mut at = 6;
        let mut next = || -> Option<String> {
            let len = u16::from_be_bytes([*buf.get(at)?, *buf.get(at + 1)?]) as usize;
            let s = buf.get(at + 2..at + 2 + len)?;
            at += 2 + len;
            Some(String::from_utf8_lossy(s).into_owned())
        };
        let _auth = next();
        return Some(next().unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn schemes() {
        assert!(has_scheme("rdp://h") && has_scheme("VNC://h") && has_scheme("xdmcp://h:177") && has_scheme("x11://:1"));
        assert!(!has_scheme("host") && !has_scheme("host:3389"));
    }

    #[test]
    fn split_addresses() {
        assert_eq!(split("host").unwrap(), ("host".into(), None));
        assert_eq!(split("host:5901").unwrap(), ("host".into(), Some(5901)));
        assert_eq!(split("[::1]:17702").unwrap(), ("::1".into(), Some(17702)));
        assert_eq!(split("fe80::1").unwrap(), ("fe80::1".into(), None));
        assert!(split("host:x").is_err());
    }

    /// A fake VNC server, a fake RDP server and a fake display manager, each
    /// on a port of its own: each is recognized on its port.
    #[test]
    fn each_protocol_on_its_own_port() {
        let vnc = TcpListener::bind("127.0.0.1:0").unwrap();
        let vnc_port = vnc.local_addr().unwrap().port();
        // Servers take every connection: all three probes come to the port given.
        std::thread::spawn(move || {
            for mut s in vnc.incoming().flatten() {
                let _ = s.write_all(b"RFB 003.008\n");
            }
        });
        let rdp = TcpListener::bind("127.0.0.1:0").unwrap();
        let rdp_port = rdp.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut s in rdp.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut cr = [0u8; 11];
                    // Either request: the negotiating one is longer; its first 11 bytes do.
                    if s.read_exact(&mut cr).is_ok() {
                        let _ = s.write_all(&[3, 0, 0, 11, 6, 0xd0, 0, 0, 0, 0, 0]);
                    }
                });
            }
        });
        let dm = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dm_port = dm.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            if let Ok((_, from)) = dm.recv_from(&mut buf) {
                let mut w = vec![0, 1, 0, 5, 0, 0];
                for s in [&b""[..], b"aix43", b"Willing"] {
                    w.extend((s.len() as u16).to_be_bytes());
                    w.extend(s);
                }
                let len = (w.len() - 6) as u16;
                w[4..6].copy_from_slice(&len.to_be_bytes());
                let _ = dm.send_to(&w, from);
            }
        });
        let vnc = detect(&format!("127.0.0.1:{vnc_port}")).unwrap();
        assert_eq!(vnc.iter().map(|f| f.protocol).collect::<Vec<_>>(), [Protocol::Vnc]);
        assert_eq!(vnc[0].address, format!("vnc://127.0.0.1::{vnc_port}"));
        let rdp = detect(&format!("127.0.0.1:{rdp_port}")).unwrap();
        assert_eq!(rdp.iter().map(|f| f.protocol).collect::<Vec<_>>(), [Protocol::Rdp]);
        assert_eq!(rdp[0].address, format!("rdp://127.0.0.1:{rdp_port}"));
        let dm = detect(&format!("127.0.0.1:{dm_port}")).unwrap();
        assert_eq!(dm.iter().map(|f| f.protocol).collect::<Vec<_>>(), [Protocol::X11]);
        assert_eq!(dm[0].address, format!("xdmcp://127.0.0.1:{dm_port}"));
        assert!(dm[0].label.contains("aix43"));
    }

    /// A fake server that counts the RDP probes it's sent; `answer`: as
    /// RDP, else as Windows XP refusing us, which resets the connection
    /// (closing with the request unread sends a reset).
    fn counting_server(answer: bool) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let seen = seen.clone();
                std::thread::spawn(move || {
                    if answer {
                        // Only RDP requests: detection's VNC probe comes to this port too.
                        let mut cr = [0u8; 11];
                        if s.read_exact(&mut cr).is_ok() {
                            seen.fetch_add(1, Ordering::SeqCst);
                            let _ = s.write_all(&[3, 0, 0, 11, 6, 0xd0, 0, 0, 0, 0, 0]);
                        }
                    } else {
                        seen.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(200));
                    }
                });
            }
        });
        (at, count)
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(3)
    }

    #[test]
    fn rdp_is_asked_once_a_minute() {
        let (at, count) = counting_server(true);
        assert!(is_rdp(at, soon()));
        assert!(is_rdp(at, soon()));
        assert!(detect(&at.to_string()).unwrap().iter().any(|f| f.protocol == Protocol::Rdp));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_reset_is_rdp_refusing_for_now() {
        let (at, count) = counting_server(false);
        assert!(is_rdp(at, soon()));
        // Not asked again, whether in the same detection or the next.
        assert!(is_rdp(at, soon()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn nothing_answers() {
        // A port nothing listens on.
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(detect(&format!("127.0.0.1:{free}")).unwrap().is_empty());
    }
}
