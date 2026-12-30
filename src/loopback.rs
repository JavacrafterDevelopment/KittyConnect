//! Listening on this PC only, the way TailCat looks for it.
//!
//! The official TailCat hands each connection from a friend to
//! `localhost:<port>`, and tries `::1` before `127.0.0.1`. So a server that
//! listens only on 127.0.0.1 gets each connection after a refused try on `::1`
//! (about 300 ms on Windows, where a refusal is slow), and a different program
//! listening on `[::1]` at the same port number would get the friend instead.
//! These listen on both, at the same port: on `::1` too whenever this PC has
//! IPv6, and never on a port another program already has on either.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::code::Proto;

/// A free port on 127.0.0.1, with its `[::1]` twin if this PC has IPv6.
pub fn listen() -> io::Result<(TcpListener, Option<TcpListener>)> {
    let mut last = None;
    for _ in 0..20 {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = v4.local_addr()?.port();
        match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
            Ok(v6) => return Ok((v4, Some(v6))),
            // Someone else has [::1] at this number: try another.
            Err(e) if e.kind() == ErrorKind::AddrInUse => last = Some(e),
            // No IPv6 here: TailCat only tries 127.0.0.1 then.
            Err(_) => return Ok((v4, None)),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(ErrorKind::AddrInUse, "no free port")))
}

/// Port `port` on 127.0.0.1, with its `[::1]` twin if this PC has IPv6 (a
/// fixed port a saved code names).
pub fn listen_at(port: u16) -> io::Result<(TcpListener, Option<TcpListener>)> {
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
        Ok(v6) => Ok((v4, Some(v6))),
        Err(e) if e.kind() == ErrorKind::AddrInUse => Err(e),
        Err(_) => Ok((v4, None)),
    }
}

/// "Share on my network" for a joined port: listens on every address of this
/// PC at `port` and passes each connection to 127.0.0.1:`to` (where TailCat's
/// near end is). Only the ports picked are shared this way; TailCat itself,
/// and KittyConnect's own check port beside them, stay on 127.0.0.1.
pub struct LanRelay {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl LanRelay {
    pub fn start(port: u16, to: u16) -> io::Result<LanRelay> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                std::thread::spawn(move || {
                    if let Ok(near) = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, to)) {
                        pipe(conn, near);
                    }
                });
            }
        });
        Ok(LanRelay { port, stop })
    }
}

impl Drop for LanRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the accept loop so it sees the flag and the port closes.
        let _ = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)),
            std::time::Duration::from_millis(300),
        );
    }
}

/// "Share on my network" for one joined port.
pub enum Shared {
    #[allow(dead_code)] // held so it runs; dropping it stops it
    Tcp(LanRelay),
    #[allow(dead_code)]
    Udp(UdpRelay),
}

/// Shares port `port` on every address of this PC, for what it carries.
pub fn share_on_lan(port: u16, to: u16, proto: Proto) -> io::Result<Vec<Shared>> {
    let mut out = Vec::new();
    if proto.tcp() {
        out.push(Shared::Tcp(LanRelay::start(port, to)?));
    }
    if proto.udp() {
        out.push(Shared::Udp(UdpRelay::start(port, to)?));
    }
    Ok(out)
}

/// [`LanRelay`] for UDP. Each device that sends gets its own socket to
/// 127.0.0.1:`to`, so TailCat (and the game at the far end) tells them apart,
/// and answers go back to the device they're for.
pub struct UdpRelay {
    port: u16,
    stop: Arc<AtomicBool>,
}

/// A device that hasn't sent or been sent anything in this long is forgotten
/// (as TailCat's own UDP flows are).
const UDP_IDLE: Duration = Duration::from_secs(180);
/// The most devices (well, sockets on them) relayed at once.
const UDP_FLOWS: usize = 256;

struct UdpFlow {
    near: UdpSocket,
    /// Milliseconds after the relay started when it was last used.
    last: AtomicU64,
    done: AtomicBool,
}

impl UdpRelay {
    pub fn start(port: u16, to: u16) -> io::Result<UdpRelay> {
        let sock = Arc::new(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let now = move || started.elapsed().as_millis() as u64;
            let mut flows: HashMap<SocketAddr, Arc<UdpFlow>> = HashMap::new();
            let mut buf = vec![0u8; 65535];
            while !flag.load(Ordering::Relaxed) {
                // Windows reports an earlier answer that couldn't be delivered
                // as an error here; the socket is still fine.
                let Ok((n, from)) = sock.recv_from(&mut buf) else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                if flows.get(&from).is_none_or(|f| f.done.load(Ordering::Relaxed)) {
                    flows.retain(|_, f| !f.done.load(Ordering::Relaxed));
                    if flows.len() >= UDP_FLOWS {
                        continue;
                    }
                    let Ok(near) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else { continue };
                    if near.connect((Ipv4Addr::LOCALHOST, to)).is_err() {
                        continue;
                    }
                    near.set_read_timeout(Some(Duration::from_millis(500))).ok();
                    let flow = Arc::new(UdpFlow { near, last: AtomicU64::new(now()), done: AtomicBool::new(false) });
                    flows.insert(from, flow.clone());
                    // Weak, so the port closes as soon as the relay stops.
                    let (sock, flag) = (Arc::downgrade(&sock), flag.clone());
                    std::thread::spawn(move || {
                        let mut buf = vec![0u8; 65535];
                        while !flag.load(Ordering::Relaxed) {
                            match flow.near.recv(&mut buf) {
                                Ok(n) => {
                                    flow.last.store(now(), Ordering::Relaxed);
                                    let Some(sock) = sock.upgrade() else { break };
                                    let _ = sock.send_to(&buf[..n], from);
                                }
                                Err(_) if now().saturating_sub(flow.last.load(Ordering::Relaxed)) > UDP_IDLE.as_millis() as u64 => break,
                                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                                Err(_) => std::thread::sleep(Duration::from_millis(1)),
                            }
                        }
                        flow.done.store(true, Ordering::Relaxed);
                    });
                }
                let flow = &flows[&from];
                flow.last.store(now(), Ordering::Relaxed);
                let _ = flow.near.send(&buf[..n]);
            }
        });
        Ok(UdpRelay { port, stop })
    }
}

impl Drop for UdpRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the relay so it sees the flag and the port closes.
        if let Ok(s) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) {
            let _ = s.send_to(&[], (Ipv4Addr::LOCALHOST, self.port));
        }
    }
}

/// For tests: a relay on some free port, and that port. Picking a port and
/// then listening on it can race other tests doing the same at once, so it
/// tries again.
#[cfg(test)]
pub fn lan_relay_anywhere(to: u16) -> (LanRelay, u16) {
    for _ in 0..50 {
        let port = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap().local_addr().unwrap().port();
        if let Ok(r) = LanRelay::start(port, to) {
            return (r, port);
        }
    }
    panic!("no free port for a relay");
}

/// Copies both ways until either side is done.
fn pipe(a: std::net::TcpStream, b: std::net::TcpStream) {
    use std::net::Shutdown;
    a.set_nodelay(true).ok();
    b.set_nodelay(true).ok();
    let (Ok(mut a2), Ok(mut b2)) = (a.try_clone(), b.try_clone()) else { return };
    let up = std::thread::spawn(move || {
        let mut a = a;
        let mut b = b;
        let _ = io::copy(&mut a, &mut b);
        let _ = b.shutdown(Shutdown::Write);
    });
    let _ = io::copy(&mut b2, &mut a2);
    let _ = a2.shutdown(Shutdown::Write);
    let _ = up.join();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[test]
    fn a_lan_relay_passes_both_ways_and_closes() {
        let far = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = far.local_addr().unwrap().port();
        let (relay, port) = lan_relay_anywhere(to);
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        c.write_all(b"ping").unwrap();
        let (mut s, _) = far.accept().unwrap();
        let mut b = [0u8; 4];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"ping");
        s.write_all(b"pong").unwrap();
        c.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"pong");
        drop(relay);
        // The port is free again (another test could grab it for a moment).
        let freed = (0..20).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        });
        assert!(freed, "the port is free again");
    }

    #[test]
    fn a_udp_relay_keeps_devices_apart_and_closes() {
        // Answers each packet with who sent it, as the far end sees it.
        let far = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = far.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            while let Ok((n, from)) = far.recv_from(&mut b) {
                let _ = far.send_to(format!("{}:{n}", from.port()).as_bytes(), from);
            }
        });
        let port = crate::free_port_for(Proto::Udp).unwrap();
        let relay = share_on_lan(port, to, Proto::Udp).unwrap();
        assert_eq!(relay.len(), 1);
        let device = || {
            let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            s.connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s
        };
        let ask = |s: &UdpSocket, n: usize| {
            s.send(&vec![1u8; n]).unwrap();
            let mut b = [0u8; 64];
            let got = s.recv(&mut b).unwrap();
            let text = String::from_utf8_lossy(&b[..got]).to_string();
            let (from, size) = text.split_once(':').unwrap();
            assert_eq!(size, n.to_string(), "packets arrive whole");
            from.to_string()
        };
        let (a, b) = (device(), device());
        let from_a = ask(&a, 1024);
        assert_ne!(from_a, ask(&b, 10), "two devices are two players");
        assert_eq!(from_a, ask(&a, 1), "and each stays the same one");
        drop(relay);
        let freed = (0..30).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
        });
        assert!(freed, "the port is free again");
    }

    #[test]
    fn both_loopbacks_reach_the_same_port() {
        let (v4, v6) = listen().unwrap();
        let port = v4.local_addr().unwrap().port();
        assert!(v4.local_addr().unwrap().ip().is_loopback());
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        c.write_all(b"4").unwrap();
        let mut b = [0u8; 1];
        v4.accept().unwrap().0.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"4");
        if let Some(v6) = v6 {
            assert_eq!(v6.local_addr().unwrap().port(), port);
            assert!(v6.local_addr().unwrap().ip().is_loopback());
            let mut c = TcpStream::connect((Ipv6Addr::LOCALHOST, port)).unwrap();
            c.write_all(b"6").unwrap();
            v6.accept().unwrap().0.read_exact(&mut b).unwrap();
            assert_eq!(&b, b"6");
        }
    }
}
