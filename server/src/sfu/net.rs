//! Sockets for WebRTC media: one UDP socket and an ICE-TCP listener (RFC 4571 framing)
//! on the same port, for networks that block UDP.
//!
//! The TCP listener faces the internet and every connection costs a file descriptor of
//! the process that also serves HTTP, SQLite and ffmpeg. So connections are capped in
//! total and per remote address, must open with STUN within seconds, and are closed
//! when they go silent. The engine also closes a connection whose first STUN request
//! belongs to no session, and those of a session that ends. A live browser never notices: it speaks STUN first and sends
//! consent checks every ~5 s plus RTCP all the time.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use str0m::net::{Protocol, Transmit};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::util::is_local_ip;

pub enum TcpEvent {
    Opened(SocketAddr, mpsc::Sender<Vec<u8>>),
    Frame(SocketAddr, Vec<u8>),
    Closed(SocketAddr),
}

pub struct Net {
    pub udp: UdpSocket,
    pub tcp_rx: mpsc::Receiver<TcpEvent>,
    tcp_out: HashMap<SocketAddr, mpsc::Sender<Vec<u8>>>,
    /// Address of our host candidate; used as the destination of received packets.
    pub local: SocketAddr,
    send_errors: u64,
}

impl Net {
    /// `max_viewers_per_ip` is `MediaConfig::max_viewers_per_ip`; it sets the ICE-TCP per-address cap.
    pub async fn bind(port: u16, local: SocketAddr, max_viewers_per_ip: usize) -> io::Result<Self> {
        let bind: SocketAddr = ([0, 0, 0, 0], port).into();
        let udp = UdpSocket::bind(bind).await?;
        let listener = TcpListener::bind(bind).await?;
        let (tx, tcp_rx) = mpsc::channel(4096);
        let policy = TcpPolicy::new(max_viewers_per_ip);
        tracing::debug!(?policy, "ice-tcp limits");
        tokio::spawn(accept_loop(listener, tx, policy));
        Ok(Net { udp, tcp_rx, tcp_out: HashMap::new(), local, send_errors: 0 })
    }

    pub fn on_tcp_opened(&mut self, addr: SocketAddr, tx: mpsc::Sender<Vec<u8>>) {
        self.tcp_out.insert(addr, tx);
    }

    pub fn on_tcp_closed(&mut self, addr: SocketAddr) {
        self.tcp_out.remove(&addr);
    }

    /// Closes an ICE-TCP connection: its writer sees the queue end, the connection task
    /// exits and frees its slot, and `TcpEvent::Closed` follows.
    pub fn close_tcp(&mut self, addr: SocketAddr) {
        self.tcp_out.remove(&addr);
    }

    pub fn send(&mut self, t: &Transmit) {
        match t.proto {
            Protocol::Udp => {
                if let Err(e) = self.udp.try_send_to(&t.contents, t.destination) {
                    self.send_errors += 1;
                    if self.send_errors.is_power_of_two() {
                        tracing::debug!("udp send: {e} ({} total)", self.send_errors);
                    }
                }
            }
            Protocol::Tcp => {
                if let Some(tx) = self.tcp_out.get(&t.destination) {
                    // A full queue means the client cannot keep up: drop, RTX/NACK recover.
                    let _ = tx.try_send(t.contents.to_vec());
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// ICE-TCP limits

/// Simultaneous ICE-TCP connections. A browser may open one per TCP candidate (LAN and
/// public: two), so even 100 viewers joining at once (~200) fit, while the process
/// keeps most of a 1024 descriptor limit for HTTP, SQLite and ffmpeg.
const MAX_TCP_CONNS: usize = 256;
/// Per remote address, unless `MAX_VIEWERS_PER_IP` asks for more (see [`TcpPolicy::new`]).
const MAX_TCP_CONNS_PER_IP: usize = 16;
/// We are ICE-lite and passive, so the browser speaks first: its STUN binding request
/// comes right after the TCP handshake.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest silence (or stalled write) on an open connection. Browsers send ICE consent
/// checks every ~5 s and give up on a path after 30 s without answers themselves.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound for the opening STUN binding request (~100-200 bytes in practice). Lets
/// junk be rejected from its length prefix alone ("GE" of "GET" reads as 18245).
const MAX_FIRST_FRAME: usize = 1500;
/// Outgoing frames queued per connection before the engine starts dropping them.
const OUT_QUEUE: usize = 512;

#[derive(Debug, Clone, Copy)]
struct TcpPolicy {
    max_total: usize,
    /// `None`: no per-address cap, only `max_total`.
    max_per_ip: Option<usize>,
    first_frame: Duration,
    idle: Duration,
}

impl TcpPolicy {
    /// The per-address cap must never be tighter than the per-address viewer limit:
    /// on a VPS every viewer from the school shares the school's public IP and the
    /// admin sets `MAX_VIEWERS_PER_IP=0`, and ICE-TCP is exactly what those viewers
    /// fall back to when the school blocks UDP.
    fn new(max_viewers_per_ip: usize) -> Self {
        TcpPolicy {
            max_total: MAX_TCP_CONNS,
            max_per_ip: per_ip_cap(max_viewers_per_ip),
            first_frame: FIRST_FRAME_TIMEOUT,
            idle: IDLE_TIMEOUT,
        }
    }
}

/// Up to two TCP connections per allowed viewer, and never fewer than the default.
fn per_ip_cap(max_viewers_per_ip: usize) -> Option<usize> {
    match max_viewers_per_ip {
        0 => None,
        n => Some(MAX_TCP_CONNS_PER_IP.max(n.saturating_mul(2))),
    }
}

/// Open ICE-TCP connections, in total and per remote address.
#[derive(Debug, Default)]
struct ConnCounts {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

impl ConnCounts {
    /// Counts a new connection from `ip` unless that would exceed a cap. `local`
    /// addresses (school NAT, Wi-Fi) are exempt from the per-address cap.
    fn try_acquire(&mut self, ip: IpAddr, local: bool, policy: &TcpPolicy) -> bool {
        let from_ip = self.per_ip.get(&ip).copied().unwrap_or(0);
        let over_ip = !local && policy.max_per_ip.is_some_and(|cap| from_ip >= cap);
        if self.total >= policy.max_total || over_ip {
            return false;
        }
        self.total += 1;
        self.per_ip.insert(ip, from_ip + 1);
        true
    }

    fn release(&mut self, ip: IpAddr) {
        self.total = self.total.saturating_sub(1);
        if let Entry::Occupied(mut e) = self.per_ip.entry(ip) {
            *e.get_mut() -= 1;
            if *e.get() == 0 {
                e.remove();
            }
        }
    }
}

fn lock(counts: &Mutex<ConnCounts>) -> MutexGuard<'_, ConnCounts> {
    counts.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A counted connection. Dropping it frees the slot, however the connection ends.
struct ConnSlot {
    counts: Arc<Mutex<ConnCounts>>,
    ip: IpAddr,
}

impl ConnSlot {
    fn acquire(counts: &Arc<Mutex<ConnCounts>>, ip: IpAddr, policy: &TcpPolicy) -> Option<Self> {
        let ip = ip.to_canonical();
        let ok = lock(counts).try_acquire(ip, is_local_ip(ip), policy);
        ok.then(|| ConnSlot { counts: counts.clone(), ip })
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        lock(&self.counts).release(self.ip);
    }
}

// ---------------------------------------------------------------------------
// ICE-TCP connections

async fn accept_loop(listener: TcpListener, events: mpsc::Sender<TcpEvent>, policy: TcpPolicy) {
    let counts = Arc::new(Mutex::new(ConnCounts::default()));
    let mut rejected: u64 = 0;
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                let Some(slot) = ConnSlot::acquire(&counts, addr.ip(), &policy) else {
                    // Over a cap: close at once, so a flood costs no more than the accept.
                    drop(stream);
                    rejected += 1;
                    if rejected.is_power_of_two() {
                        tracing::warn!(%addr, rejected, "ice-tcp: connection limit reached, closing");
                    }
                    continue;
                };
                let _ = stream.set_nodelay(true);
                tokio::spawn(connection(stream, addr, events.clone(), policy, slot));
            }
            Err(e) => {
                tracing::warn!("ice-tcp accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connection(
    stream: TcpStream,
    addr: SocketAddr,
    events: mpsc::Sender<TcpEvent>,
    policy: TcpPolicy,
    _slot: ConnSlot,
) {
    let (mut rd, wr) = stream.into_split();

    // Silent sockets and junk (port scanners, HTTP/TLS probes) are closed before the
    // engine hears of them.
    let first = read_frame(&mut rd, MAX_FIRST_FRAME, policy.first_frame);
    let first = match timeout(policy.first_frame, first).await {
        Ok(Ok(frame)) if looks_like_stun(&frame) => frame,
        _ => return,
    };

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(OUT_QUEUE);
    if events.send(TcpEvent::Opened(addr, out_tx)).await.is_err() {
        return;
    }
    // From here on every path ends in `Closed`, so the engine drops `tcp_out` and `routes`.
    let mut writer = tokio::spawn(write_frames(wr, out_rx, policy.idle));
    let mut writer_done = false;
    let mut frame = first;
    loop {
        if events.send(TcpEvent::Frame(addr, frame)).await.is_err() {
            break;
        }
        frame = tokio::select! {
            r = read_frame(&mut rd, usize::MAX, policy.idle) => match r {
                Ok(frame) => frame,
                Err(_) => break,
            },
            // The peer stopped reading (or the engine let go of us): nothing to keep open.
            _ = &mut writer => {
                writer_done = true;
                break;
            }
        };
    }
    if !writer_done {
        writer.abort();
        let _ = writer.await;
    }
    let _ = events.send(TcpEvent::Closed(addr)).await;
}

#[derive(Debug)]
enum FrameError {
    Io,
    Timeout,
    /// Zero-length (never sent by ICE agents) or longer than allowed.
    Size,
}

/// Reads one RFC 4571 frame: a 2-byte big-endian length, then that many bytes. Each
/// part must arrive within `limit`, so a peer can neither sit idle nor hold the body
/// buffer by trickling bytes. The body is allocated only once its length is accepted.
async fn read_frame<R>(rd: &mut R, max_len: usize, limit: Duration) -> Result<Vec<u8>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut len = [0u8; 2];
    match timeout(limit, rd.read_exact(&mut len)).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => return Err(FrameError::Io),
        Err(_) => return Err(FrameError::Timeout),
    }
    let n = u16::from_be_bytes(len) as usize;
    if n == 0 || n > max_len {
        return Err(FrameError::Size);
    }
    let mut frame = vec![0u8; n];
    match timeout(limit, rd.read_exact(&mut frame)).await {
        Ok(Ok(_)) => Ok(frame),
        Ok(Err(_)) => Err(FrameError::Io),
        Err(_) => Err(FrameError::Timeout),
    }
}

async fn write_frames<W>(mut wr: W, mut out_rx: mpsc::Receiver<Vec<u8>>, limit: Duration)
where
    W: AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(2048);
    while let Some(frame) = out_rx.recv().await {
        buf.clear();
        buf.extend_from_slice(&(frame.len() as u16).to_be_bytes());
        buf.extend_from_slice(&frame);
        // A peer that has not read for this long is gone (its ICE consent expired too).
        match timeout(limit, wr.write_all(&buf)).await {
            Ok(Ok(())) => {}
            _ => break,
        }
    }
}

/// A STUN message (RFC 5389): at least the 20-byte header, and a first byte of 0x00
/// (requests, indications) or 0x01 (responses). RTP, DTLS, HTTP and TLS all differ.
fn looks_like_stun(frame: &[u8]) -> bool {
    frame.len() >= 20 && frame[0] <= 0x01
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::duplex;

    fn policy(max_total: usize, max_per_ip: Option<usize>) -> TcpPolicy {
        TcpPolicy {
            max_total,
            max_per_ip,
            first_frame: Duration::from_millis(300),
            idle: Duration::from_millis(400),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// RFC 4571 frame holding a STUN binding request header.
    fn stun_frame() -> Vec<u8> {
        let mut msg = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        msg.extend_from_slice(&[7u8; 12]);
        framed(&msg)
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u16).to_be_bytes().to_vec();
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn per_ip_cap_follows_viewer_limit() {
        assert_eq!(per_ip_cap(0), None);
        assert_eq!(per_ip_cap(1), Some(16));
        assert_eq!(per_ip_cap(8), Some(16));
        assert_eq!(per_ip_cap(20), Some(40));
        assert_eq!(per_ip_cap(usize::MAX), Some(usize::MAX));
    }

    #[test]
    fn caps_total_and_per_ip() {
        let p = policy(4, Some(2));
        let mut c = ConnCounts::default();
        let a = ip("93.184.216.34");
        let b = ip("2a00:1450:4010::66");
        assert!(c.try_acquire(a, false, &p));
        assert!(c.try_acquire(a, false, &p));
        assert!(!c.try_acquire(a, false, &p), "per-address cap");
        assert!(c.try_acquire(b, false, &p));
        assert!(c.try_acquire(b, false, &p));
        assert!(!c.try_acquire(ip("8.8.8.8"), false, &p), "global cap");
        assert_eq!(c.total, 4);

        c.release(a);
        assert!(c.try_acquire(a, false, &p), "a released slot can be reused");
        for _ in 0..2 {
            c.release(a);
            c.release(b);
        }
        assert_eq!(c.total, 0);
        assert!(c.per_ip.is_empty(), "no entries left behind");
    }

    #[test]
    fn local_addresses_skip_per_ip_cap_but_not_total() {
        let p = policy(5, Some(2));
        let mut c = ConnCounts::default();
        let school = ip("192.168.1.20");
        for _ in 0..5 {
            assert!(c.try_acquire(school, true, &p));
        }
        assert!(!c.try_acquire(school, true, &p));
    }

    #[test]
    fn no_per_ip_cap_when_unlimited() {
        let p = policy(50, None);
        let mut c = ConnCounts::default();
        let school_public = ip("93.184.216.34");
        for _ in 0..50 {
            assert!(c.try_acquire(school_public, false, &p));
        }
        assert!(!c.try_acquire(school_public, false, &p));
    }

    #[test]
    fn slot_releases_on_drop() {
        let p = policy(1, Some(1));
        let counts = Arc::new(Mutex::new(ConnCounts::default()));
        let mapped = ip("::ffff:93.184.216.34");
        let slot = ConnSlot::acquire(&counts, mapped, &p).unwrap();
        assert_eq!(slot.ip, ip("93.184.216.34"), "IPv4-mapped addresses count as IPv4");
        assert!(ConnSlot::acquire(&counts, ip("93.184.216.34"), &p).is_none());
        drop(slot);
        assert!(ConnSlot::acquire(&counts, ip("93.184.216.34"), &p).is_some());
        assert_eq!(lock(&counts).total, 0);
    }

    #[test]
    fn stun_detection() {
        assert!(looks_like_stun(&stun_frame()[2..]));
        let mut response = stun_frame()[2..].to_vec();
        response[0] = 0x01;
        assert!(looks_like_stun(&response));
        assert!(!looks_like_stun(&stun_frame()[2..19]), "shorter than a STUN header");
        assert!(!looks_like_stun(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(!looks_like_stun(&[0x16; 40]), "TLS / DTLS");
        assert!(!looks_like_stun(&[0x80; 40]), "RTP");
    }

    #[tokio::test]
    async fn read_frame_cases() {
        let limit = Duration::from_millis(100);
        let any = usize::MAX;

        let (mut client, mut server) = duplex(1024);
        client.write_all(&framed(b"hello")).await.unwrap();
        assert_eq!(read_frame(&mut server, any, limit).await.unwrap(), b"hello");

        client.write_all(&[0, 0]).await.unwrap();
        assert!(matches!(read_frame(&mut server, any, limit).await, Err(FrameError::Size)));

        // Rejected from the length prefix alone, without waiting for the body.
        client.write_all(b"GET / HTTP/1.1").await.unwrap();
        let t = Instant::now();
        assert!(matches!(read_frame(&mut server, MAX_FIRST_FRAME, limit).await, Err(FrameError::Size)));
        assert!(t.elapsed() < limit);
        let (mut client, mut server) = duplex(1024);

        // Idle: no length prefix.
        assert!(matches!(read_frame(&mut server, any, limit).await, Err(FrameError::Timeout)));

        // Slowloris: the length arrives, the body never completes.
        client.write_all(&[0xff, 0xff, 1, 2, 3]).await.unwrap();
        assert!(matches!(read_frame(&mut server, any, limit).await, Err(FrameError::Timeout)));

        drop(client);
        assert!(matches!(read_frame(&mut server, any, limit).await, Err(FrameError::Io)));
    }

    async fn start(p: TcpPolicy) -> (SocketAddr, mpsc::Receiver<TcpEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(accept_loop(listener, tx, p));
        (addr, rx)
    }

    /// Waits for the server to close `s`; returns how long that took.
    async fn closed_after(s: &mut TcpStream) -> Duration {
        let t = Instant::now();
        let mut buf = [0u8; 64];
        loop {
            match timeout(Duration::from_secs(5), s.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return t.elapsed(),
                Ok(Ok(_)) => {}
                Err(_) => panic!("connection was not closed"),
            }
        }
    }

    async fn next_event(rx: &mut mpsc::Receiver<TcpEvent>) -> TcpEvent {
        timeout(Duration::from_secs(5), rx.recv()).await.expect("no event").expect("channel closed")
    }

    #[tokio::test]
    async fn stun_session_opens_echoes_and_closes_when_idle() {
        let p = policy(8, Some(8));
        let (addr, mut rx) = start(p).await;
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(&stun_frame()).await.unwrap();

        // Like the engine's `tcp_out`, keep the sender alive for the whole connection.
        let (peer, _out) = match next_event(&mut rx).await {
            TcpEvent::Opened(peer, out) => {
                out.send(b"reply".to_vec()).await.unwrap();
                (peer, out)
            }
            _ => panic!("expected Opened"),
        };
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Frame(a, f) if a == peer && f == stun_frame()[2..]));
        let mut reply = [0u8; 7];
        s.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, &framed(b"reply")[..]);

        // Later frames need not be STUN (DTLS, RTP).
        s.write_all(&framed(&[0x80; 30])).await.unwrap();
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Frame(_, f) if f[0] == 0x80));

        let waited = closed_after(&mut s).await;
        assert!(waited >= p.idle - Duration::from_millis(50), "closed too early: {waited:?}");
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Closed(a) if a == peer));
    }

    #[tokio::test]
    async fn zero_length_frame_closes_and_reports_closed() {
        let (addr, mut rx) = start(policy(8, Some(8))).await;
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(&stun_frame()).await.unwrap();
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Opened(..)));
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Frame(..)));
        s.write_all(&[0, 0]).await.unwrap();
        assert!(closed_after(&mut s).await < Duration::from_millis(300));
        assert!(matches!(next_event(&mut rx).await, TcpEvent::Closed(_)));
    }

    #[tokio::test]
    async fn silent_or_non_stun_peers_never_reach_the_engine() {
        let p = policy(8, Some(8));
        let (addr, mut rx) = start(p).await;

        let mut silent = TcpStream::connect(addr).await.unwrap();
        let mut http = TcpStream::connect(addr).await.unwrap();
        http.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        // Short and well-framed, but DTLS rather than STUN.
        let mut dtls = TcpStream::connect(addr).await.unwrap();
        dtls.write_all(&framed(&[0x16; 40])).await.unwrap();

        assert!(closed_after(&mut http).await < Duration::from_millis(200));
        assert!(closed_after(&mut dtls).await < Duration::from_millis(200));
        let waited = closed_after(&mut silent).await;
        assert!(waited >= p.first_frame - Duration::from_millis(100), "closed too early: {waited:?}");
        assert!(rx.try_recv().is_err(), "the engine heard about a junk connection");
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_closed_at_once() {
        // Held connections must outlive any slow loopback connect below.
        let p = TcpPolicy { first_frame: Duration::from_secs(30), ..policy(3, Some(3)) };
        let (addr, _rx) = start(p).await;
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(TcpStream::connect(addr).await.unwrap());
        }
        let mut extra = TcpStream::connect(addr).await.unwrap();
        assert!(closed_after(&mut extra).await < Duration::from_millis(500));

        // A freed slot is usable again (the server notices the close almost at once).
        drop(held.pop());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut s = TcpStream::connect(addr).await.unwrap();
            // Still open after 200 ms: it got a slot and waits for its first frame.
            if timeout(Duration::from_millis(200), closed_after(&mut s)).await.is_err() {
                break;
            }
            assert!(Instant::now() < deadline, "slot was never released");
        }
    }
}
