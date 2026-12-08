//! UDP through the official TailCat.
//!
//! The official `tailcat` command line forwards TCP only (its `serve` takes
//! UDP just for the exit-node and perf services). Voice, screen video and
//! games need UDP, so Portside carries their datagrams inside TCP connections
//! through the same tunnel: the same WireGuard encryption, the same hybrid
//! (post-quantum) handshake, the same official program as everything else.
//! The bridge has a port of its own inside the tunnel, [`TUNNEL_PORT`]:
//!
//! ```text
//! joiner: room or game ──UDP──▶ 127.0.0.1:<local>  (Join)
//!         ──TCP──▶ tailcat forward <addr> <local>:<port> 0:1023
//!                         ═══ WireGuard tunnel ═══
//! host:   tailcat serve <port>,1023:127.0.0.1:<bridge>
//!         ──TCP──▶ 127.0.0.1:<bridge>  (Host)  ──UDP──▶ 127.0.0.1:<port>
//! ```
//!
//! On the joiner's PC the bridge takes UDP on the same port that `tailcat
//! forward` takes TCP on, so a room or a game sends both to one port, as it
//! did with the old `kc-voip` helper. Each local UDP sender (a member's
//! socket, a game's socket) gets its own TCP connection, and on the host each
//! connection gets its own UDP socket, so the room or the game still tells
//! senders apart by the address their packets come from.
//!
//! A connection opens with [`MAGIC`] from the joiner; the host answers with
//! [`MAGIC`] once its UDP socket is ready, and only then does the joiner send.
//! After that both ways carry datagrams as `[length: u16 BE][bytes]`. Nothing
//! waits for a slow tunnel: a datagram that finds its connection's queue full
//! is dropped, as the network would drop it, rather than piling up behind it.
//!
//! What this costs: inside TCP, one lost packet holds up the ones behind it
//! until it's resent, where plain UDP would lose only that packet. On a
//! direct path that's rare; on a lossy one, voice can stutter where it
//! would have crackled. That's why VOIP is temporarily unavailable
//! ([`crate::voip::AVAILABLE`]): today the bridge carries game sessions'
//! UDP, and voice rooms' only in the encryption check.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The bridge's port inside the tunnel. Below 1024, so it can never be a
/// room's port (the system hands out higher ones) or a game's (the game API
/// takes 1024 to 65535).
pub const TUNNEL_PORT: u16 = 1023;
/// The first bytes each way on a bridge connection.
pub const MAGIC: &[u8; 8] = b"PSUDP/1\n";
/// Datagrams waiting for one connection; more are dropped.
const QUEUE: usize = 256;
/// A flow nobody has used for this long ends. Rooms send something every
/// few seconds, so only a member who has gone reaches it.
const FLOW_IDLE: Duration = Duration::from_secs(180);
/// After a flow fails, packets from the same sender wait this long before
/// another try.
const RETRY_AFTER: Duration = Duration::from_secs(3);
/// How long the host gets to answer a new connection (the tunnel may still
/// be coming up).
const ANSWER_WAIT: Duration = Duration::from_secs(60);
/// How often blocking reads look up to see if they should stop.
const TICK: Duration = Duration::from_millis(500);

/// A TCP listener and a UDP socket on the same 127.0.0.1 port.
pub fn pair() -> io::Result<(TcpListener, UdpSocket)> {
    let mut last = io::Error::other("no free port");
    for _ in 0..20 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        match UdpSocket::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(udp) => return Ok((listener, udp)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The local port `tailcat forward` picked for the bridge, from the line it
/// prints for each port it forwards:
/// `# forwarding 127.0.0.1:51234 -> remote localhost:1023`.
pub fn forwarded_port(line: &str) -> Option<u16> {
    let rest = line.split("forwarding ").nth(1)?;
    let (local, remote) = rest.split_once(" -> remote ")?;
    let remote_port = remote.trim().rsplit(':').next()?.parse::<u16>().ok()?;
    if remote_port != TUNNEL_PORT {
        return None;
    }
    local.trim().parse::<SocketAddr>().ok().map(|a| a.port()).filter(|p| *p != 0)
}

/// One datagram as it goes on a bridge connection.
fn frame(datagram: &[u8]) -> Option<Vec<u8>> {
    let len = u16::try_from(datagram.len()).ok()?;
    let mut out = Vec::with_capacity(2 + datagram.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(datagram);
    Some(out)
}

/// Reads one datagram into `buf`, returning its length.
fn read_frame(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut head = [0u8; 2];
    r.read_exact(&mut head)?;
    let len = u16::from_be_bytes(head) as usize;
    r.read_exact(&mut buf[..len])?;
    Ok(len)
}

/// A thread that writes queued frames to `stream`, so no sender ever waits
/// on the tunnel. Ends when the queue's last sender goes, or a write fails.
fn writer(mut stream: TcpStream) -> SyncSender<Vec<u8>> {
    let (tx, rx) = sync_channel::<Vec<u8>>(QUEUE);
    std::thread::spawn(move || {
        for f in rx {
            if stream.write_all(&f).is_err() {
                break;
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
    });
    tx
}

/// Queues a datagram. False once the connection has gone.
fn queue(tx: &SyncSender<Vec<u8>>, datagram: &[u8]) -> bool {
    let Some(f) = frame(datagram) else { return true };
    !matches!(tx.try_send(f), Err(TrySendError::Disconnected(_)))
}

/// The open connections of one bridge, so they all close with it.
#[derive(Default)]
struct Conns {
    next: AtomicU64,
    open: Mutex<HashMap<u64, TcpStream>>,
}

impl Conns {
    fn add(&self, s: &TcpStream) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if let Ok(c) = s.try_clone() {
            self.open.lock().unwrap().insert(id, c);
        }
        id
    }

    fn remove(&self, id: u64) {
        if let Some(s) = self.open.lock().unwrap().remove(&id) {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    fn close_all(&self) {
        for (_, s) in self.open.lock().unwrap().drain() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// The host's end: takes bridge connections on 127.0.0.1 (from `tailcat
/// serve`, which maps [`TUNNEL_PORT`] here) and hands each one's datagrams
/// to UDP 127.0.0.1:`target` from a socket of its own. Stops when dropped.
pub struct Host {
    /// Where the bridge listens (TCP, 127.0.0.1).
    pub port: u16,
    target: u16,
    stop: Arc<AtomicBool>,
    conns: Arc<Conns>,
}

impl Host {
    pub fn start(target: u16) -> io::Result<Host> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let conns = Arc::new(Conns::default());
        let (s, c) = (stop.clone(), conns.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if s.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (s, c) = (s.clone(), c.clone());
                std::thread::spawn(move || host_flow(stream, target, &s, &c));
            }
        });
        Ok(Host { port, target, stop, conns })
    }

    /// What `tailcat serve` is given: the port itself (TCP), and the bridge
    /// at [`TUNNEL_PORT`]. Nothing else is reachable through the tunnel.
    pub fn serve_spec(&self) -> String {
        format!("{},{TUNNEL_PORT}:127.0.0.1:{}", self.target, self.port)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.conns.close_all();
        // Wakes the listener so it sees the stop.
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_millis(300));
    }
}

fn host_flow(mut stream: TcpStream, target: u16, stop: &AtomicBool, conns: &Conns) {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut hello = [0u8; 8];
    if stream.read_exact(&mut hello).is_err() || &hello != MAGIC || stop.load(Ordering::Relaxed) {
        return;
    }
    let Ok(udp) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|u| u.connect((Ipv4Addr::LOCALHOST, target)).map(|_| u)) else {
        return;
    };
    udp.set_read_timeout(Some(TICK)).ok();
    if stream.write_all(MAGIC).is_err() {
        return;
    }
    let Ok(w) = stream.try_clone() else { return };
    let id = conns.add(&stream);
    let tx = writer(w);
    let done = Arc::new(AtomicBool::new(false));
    // The room or game → the joiner.
    let (d, u) = (done.clone(), udp.try_clone());
    std::thread::spawn(move || {
        let Ok(u) = u else { return };
        let mut buf = vec![0u8; 65536];
        while !d.load(Ordering::Relaxed) {
            match u.recv(&mut buf) {
                Ok(n) => {
                    if !queue(&tx, &buf[..n]) {
                        break;
                    }
                }
                // A timeout (time to look at `done`), or on Windows an ICMP
                // "unreachable" from an earlier send; the socket is fine.
                Err(_) => continue,
            }
        }
    });
    // The joiner → the room or game. Quiet for FLOW_IDLE: they've gone.
    stream.set_read_timeout(Some(FLOW_IDLE)).ok();
    let mut buf = vec![0u8; 65536];
    while !stop.load(Ordering::Relaxed) {
        match read_frame(&mut stream, &mut buf) {
            Ok(n) => {
                let _ = udp.send(&buf[..n]);
            }
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Relaxed);
    conns.remove(id);
}

/// The joiner's end: takes UDP on 127.0.0.1 (the socket it's given, on the
/// port `tailcat forward` takes TCP on) and carries each sender's datagrams
/// through its own connection to the bridge's forwarded port, once
/// [`Join::set_tunnel_port`] says which that is. Stops when dropped.
pub struct Join {
    inner: Arc<JoinInner>,
}

struct JoinInner {
    udp: UdpSocket,
    /// The local end of `tailcat forward`'s mapping to [`TUNNEL_PORT`]; 0
    /// until it's listening. Datagrams before then are dropped.
    tunnel: AtomicU16,
    stop: AtomicBool,
    flows: Mutex<HashMap<SocketAddr, Flow>>,
    conns: Conns,
}

struct Flow {
    /// Set once the host has answered; until then datagrams are dropped.
    tx: Option<SyncSender<Vec<u8>>>,
    last: Instant,
    /// When it failed or ended, for [`RETRY_AFTER`].
    ended: Option<Instant>,
}

impl Join {
    pub fn start(udp: UdpSocket) -> Join {
        udp.set_read_timeout(Some(TICK)).ok();
        let inner = Arc::new(JoinInner {
            udp,
            tunnel: AtomicU16::new(0),
            stop: AtomicBool::new(false),
            flows: Mutex::default(),
            conns: Conns::default(),
        });
        let i = inner.clone();
        std::thread::spawn(move || read_local(&i));
        Join { inner }
    }

    /// The local port `tailcat forward` listens on for the bridge (see
    /// [`forwarded_port`]).
    pub fn set_tunnel_port(&self, port: u16) {
        self.inner.tunnel.store(port, Ordering::Relaxed);
    }

    pub fn is_ready(&self) -> bool {
        self.inner.tunnel.load(Ordering::Relaxed) != 0
    }
}

impl Drop for Join {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        self.inner.conns.close_all();
    }
}

fn read_local(j: &Arc<JoinInner>) {
    let mut buf = vec![0u8; 65536];
    let mut swept = Instant::now();
    while !j.stop.load(Ordering::Relaxed) {
        if swept.elapsed() > Duration::from_secs(30) {
            swept = Instant::now();
            let now = Instant::now();
            j.flows.lock().unwrap().retain(|_, f| match f.ended {
                Some(t) => now.duration_since(t) < RETRY_AFTER,
                None => now.duration_since(f.last) < FLOW_IDLE,
            });
        }
        // A timeout (time to look at `stop`), or on Windows an ICMP
        // "unreachable" from an earlier send; the socket is fine.
        let Ok((n, src)) = j.udp.recv_from(&mut buf) else { continue };
        let tunnel = j.tunnel.load(Ordering::Relaxed);
        if tunnel == 0 || !src.ip().is_loopback() {
            continue;
        }
        let mut flows = j.flows.lock().unwrap();
        let now = Instant::now();
        match flows.get_mut(&src) {
            Some(f) if f.ended.is_none() => {
                f.last = now;
                if let Some(tx) = &f.tx {
                    if !queue(tx, &buf[..n]) {
                        f.tx = None;
                        f.ended = Some(now);
                    }
                }
            }
            Some(f) if f.ended.is_some_and(|t| now.duration_since(t) < RETRY_AFTER) => {}
            _ => {
                // A new sender, or one whose flow ended a while ago: connect.
                // This packet is dropped, as it would be while a tunnel's
                // flow opens; senders keep sending.
                flows.insert(src, Flow { tx: None, last: now, ended: None });
                let j = j.clone();
                std::thread::spawn(move || join_flow(&j, src, tunnel));
            }
        }
    }
}

fn join_flow(j: &JoinInner, src: SocketAddr, tunnel: u16) {
    let ended = |j: &JoinInner| {
        if let Some(f) = j.flows.lock().unwrap().get_mut(&src) {
            f.tx = None;
            f.ended = Some(Instant::now());
        }
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, tunnel)), Duration::from_secs(5)) else {
        return ended(j);
    };
    let id = j.conns.add(&stream);
    if j.stop.load(Ordering::Relaxed) {
        j.conns.remove(id);
        return;
    }
    stream.set_nodelay(true).ok();
    // The host answers once the tunnel is up and its socket is ready; an
    // older Portside that doesn't serve the bridge never does.
    stream.set_read_timeout(Some(ANSWER_WAIT)).ok();
    let mut answer = [0u8; 8];
    let answered = stream.write_all(MAGIC).is_ok() && stream.read_exact(&mut answer).is_ok() && &answer == MAGIC;
    let w = stream.try_clone();
    match (answered, w) {
        (true, Ok(w)) => {
            let tx = writer(w);
            if let Some(f) = j.flows.lock().unwrap().get_mut(&src) {
                f.tx = Some(tx);
            }
        }
        _ => {
            j.conns.remove(id);
            return ended(j);
        }
    }
    // The host → this sender. The host ends the connection when its side
    // goes quiet; ours ends it when ours does (see read_local's sweep).
    stream.set_read_timeout(Some(FLOW_IDLE + Duration::from_secs(30))).ok();
    let mut buf = vec![0u8; 65536];
    while !j.stop.load(Ordering::Relaxed) {
        match read_frame(&mut stream, &mut buf) {
            Ok(n) => {
                let _ = j.udp.send_to(&buf[..n], src);
            }
            Err(_) => break,
        }
    }
    j.conns.remove(id);
    ended(j);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(port: u16) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    fn recv(u: &UdpSocket, within: Duration) -> Option<(Vec<u8>, SocketAddr)> {
        u.set_read_timeout(Some(within)).unwrap();
        let mut buf = [0u8; 65536];
        u.recv_from(&mut buf).ok().map(|(n, a)| (buf[..n].to_vec(), a))
    }

    /// Sends until something comes back: the first packets of a new flow
    /// are dropped while it connects, as a tunnel's would be.
    fn send_until(from: &UdpSocket, to: SocketAddr, what: &[u8], at: &UdpSocket) -> Option<(Vec<u8>, SocketAddr)> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            from.send_to(what, to).unwrap();
            if let Some(got) = recv(at, Duration::from_millis(100)) {
                return Some(got);
            }
        }
        None
    }

    #[test]
    fn reads_the_port_tailcat_forward_picked() {
        assert_eq!(forwarded_port("# forwarding 127.0.0.1:51234 -> remote localhost:1023"), Some(51234));
        assert_eq!(forwarded_port("# forwarding 127.0.0.1:51234 -> remote localhost:8080"), None);
        assert_eq!(forwarded_port("# forwarding 127.0.0.1:0 -> remote localhost:1023"), None);
        assert_eq!(forwarded_port("2026/12/07 10:00:00 dial remote target localhost:1023: timeout"), None);
        assert_eq!(forwarded_port("# Selected bootstrap relay region 302, San Francisco"), None);
    }

    #[test]
    fn frames_round_trip() {
        let mut wire = Vec::new();
        for d in [&b""[..], b"hi", &[7u8; 1400], &[1u8; 65535]] {
            wire.extend(frame(d).unwrap());
        }
        assert!(frame(&[0u8; 65536]).is_none(), "too big for one frame");
        let (mut r, mut buf) = (&wire[..], vec![0u8; 65536]);
        for want in [0, 2, 1400, 65535] {
            assert_eq!(read_frame(&mut r, &mut buf).unwrap(), want);
        }
        assert!(read_frame(&mut r, &mut buf).is_err());
    }

    #[test]
    fn the_serve_spec_names_only_the_port_and_the_bridge() {
        let h = Host::start(50211).unwrap();
        assert_eq!(h.serve_spec(), format!("50211,1023:127.0.0.1:{}", h.port));
    }

    /// Two senders on the joiner's PC, through the bridge (here a plain
    /// loopback hop stands in for TailCat, which only carries the TCP), to a
    /// UDP server on the host's: it sees each from its own address, and its
    /// answers go back to the right one.
    #[test]
    fn carries_udp_both_ways_and_keeps_senders_apart() {
        let target = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = Host::start(target.local_addr().unwrap().port()).unwrap();
        let (_tcp, udp) = pair().unwrap();
        let at = udp.local_addr().unwrap();
        let join = Join::start(udp);
        assert!(!join.is_ready());
        join.set_tunnel_port(host.port);
        assert!(join.is_ready());

        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (got, from_a) = send_until(&a, at, b"from a", &target).expect("a's datagram reaches the host");
        assert_eq!(got, b"from a");
        let (got, from_b) = send_until(&b, at, b"from b", &target).expect("b's datagram reaches the host");
        assert_eq!(got, b"from b");
        assert_ne!(from_a, from_b, "each sender has its own address at the host");
        assert!(from_a.ip().is_loopback() && from_b.ip().is_loopback());

        // Once a flow is up, nothing is lost on the way, in order, big or small.
        let reader = target.try_clone().unwrap();
        let seen = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some((d, from)) = recv(&reader, Duration::from_millis(800)) {
                if d.len() == 1204 {
                    assert_eq!(from, from_a);
                    seen.push(u32::from_be_bytes([d[0], d[1], d[2], d[3]]));
                }
            }
            seen
        });
        for i in 0..200u32 {
            a.send_to(&[&i.to_be_bytes()[..], &[9u8; 1200]].concat(), at).unwrap();
            std::thread::sleep(Duration::from_micros(300));
        }
        assert_eq!(seen.join().unwrap(), (0..200).collect::<Vec<_>>());

        // Answers go back to whoever sent from that address.
        target.send_to(b"to a", from_a).unwrap();
        target.send_to(b"to b", from_b).unwrap();
        assert_eq!(recv(&a, Duration::from_secs(3)).map(|x| x.0).as_deref(), Some(&b"to a"[..]));
        assert_eq!(recv(&b, Duration::from_secs(3)).map(|x| x.0).as_deref(), Some(&b"to b"[..]));
        // Bigger than any link's MTU, but under macOS's default UDP limit
        // (net.inet.udp.maxdgram, 9216), which refuses larger sends.
        let big = vec![5u8; 9_000];
        target.send_to(&big, from_a).unwrap();
        assert_eq!(recv(&a, Duration::from_secs(3)).map(|x| x.0), Some(big));

        // Closing the host's end ends its flows: the joiner's are told.
        drop(host);
        std::thread::sleep(Duration::from_millis(500));
        let f = join.inner.flows.lock().unwrap();
        assert!(f.values().all(|f| f.ended.is_some() && f.tx.is_none()));
    }

    /// The far end doesn't answer the bridge (an older Portside, where the
    /// port isn't served): nothing gets through, and nothing hangs.
    #[test]
    fn a_host_without_the_bridge_gets_nothing() {
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (_tcp, udp) = pair().unwrap();
        let at = udp.local_addr().unwrap();
        let join = Join::start(udp);
        join.set_tunnel_port(silent.local_addr().unwrap().port());
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        a.send_to(b"hello?", at).unwrap();
        let (mut c, _) = silent.accept().unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut hello = [0u8; 8];
        c.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, MAGIC);
        // Without an answer the datagrams aren't sent on.
        a.send_to(b"still there?", at).unwrap();
        let mut more = [0u8; 1];
        assert!(c.read(&mut more).is_err(), "nothing but the hello");
        drop(join);
    }

    /// Only a bridge connection is taken: anything else is closed.
    #[test]
    fn the_host_takes_only_the_bridge() {
        let target = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let host = Host::start(target.local_addr().unwrap().port()).unwrap();
        let mut c = TcpStream::connect(local(host.port)).unwrap();
        c.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 8];
        assert!(matches!(c.read(&mut buf), Ok(0) | Err(_)), "closed without an answer");
        assert!(recv(&target, Duration::from_millis(300)).is_none());
    }

    #[test]
    fn a_pair_shares_one_port() {
        let (t, u) = pair().unwrap();
        assert_eq!(t.local_addr().unwrap().port(), u.local_addr().unwrap().port());
        assert!(t.local_addr().unwrap().ip().is_loopback());
    }
}
