//! Length-prefixed frames over TCP (optionally TLS), a room relay, and a client.
//!
//! A relay address is `host:port` for plain TCP, `tls://host[:port]` for TLS (port
//! 443 unless given), or `wss://host[:port]` for a relay behind a web host that only
//! passes HTTPS (WebSocket over TLS, see [`crate::ws`]). Room traffic is end-to-end encrypted with the room key either way;
//! TLS also hides which rooms you use, and gets through networks that only let web
//! traffic out.

use crate::peer::{Frame, Peer};
use crate::crdt::{short_id, Actor};
use crate::room::{Listing, PublicSession, RoomId};
use crate::tls::ServerTls;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_FRAME: usize = 256 * 1024 * 1024;
/// Short codes point at their room for this long after they're claimed.
const CODE_LIFETIME_SECS: u64 = 30 * 24 * 3600;
/// Each code lookup waits this long, so guessing codes is slow.
const LOOKUP_DELAY: Duration = Duration::from_millis(250);
/// Most sessions in the public list at once, and most returned by one search.
const MAX_LISTINGS: usize = 2000;
const MAX_BROWSE: usize = 200;
/// Live frames (audio, MIDI) aren't sent to a client whose oldest undelivered frame has
/// waited this much longer than its connection's own round trip: late audio is no use,
/// and sending it only keeps everything after it late too.
const LIVE_LAG_LIMIT: Duration = Duration::from_millis(250);
/// How often a client says how much it has received.
const ACK_EVERY: Duration = Duration::from_millis(20);
/// Round trips this recent decide a connection's own delay.
const TRIP_WINDOW: Duration = Duration::from_secs(10);
/// Most undelivered messages tracked per client.
const MAX_MARKS: usize = 65_536;
/// A new connection has this long to finish TLS and say which room it wants.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Default port of a plain relay.
pub const PLAIN_PORT: u16 = 7447;
/// Default port of a TLS relay.
pub const TLS_PORT: u16 = 443;

// ---- relay addresses -----------------------------------------------------------

/// Where a relay is, and how to talk to it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RelayAddr {
    pub tls: bool,
    /// Through a WebSocket (`wss://`, or `ws://` without TLS).
    pub ws: bool,
    /// A host name or IP address; an IPv6 address without brackets.
    pub host: String,
    pub port: u16,
}

impl RelayAddr {
    /// Reads `host:port`, `host` (plain, port 7447), `tls://host[:port]` (port 443),
    /// `wss://host[:port]` (port 443), `ws://host[:port]` (port 80), `[::1]:7447`, and the
    /// same after `farwire://`, `farwires://` (TLS) or `farwire+wss://`. A relay's web
    /// address (`https://host`, as a web host like Render shows it) is its WebSocket:
    /// `https://` reads as `wss://`, `http://` as `ws://`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let lower = s.to_ascii_lowercase();
        const SCHEMES: [(&str, bool, bool); 10] = [
            ("tls://", true, false),
            ("farwires://", true, false),
            ("wss://", true, true),
            ("farwire+wss://", true, true),
            ("ws://", false, true),
            ("farwire+ws://", false, true),
            ("https://", true, true),
            ("http://", false, true),
            ("tcp://", false, false),
            ("farwire://", false, false),
        ];
        let (tls, ws, rest) = match SCHEMES.iter().find(|(p, ..)| lower.starts_with(p)) {
            Some((p, tls, ws)) => (*tls, *ws, &s[p.len()..]),
            None => (false, false, s),
        };
        let rest = rest.split('/').next().unwrap_or("");
        let default_port = match (tls, ws) {
            (true, _) => TLS_PORT,
            (false, true) => 80,
            (false, false) => PLAIN_PORT,
        };
        let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or_else(|| format!("`{s}`: missing `]`"))?;
            match after.strip_prefix(':') {
                Some(p) => (h, p.parse().map_err(|_| format!("`{p}` isn't a port number"))?),
                None if after.is_empty() => (h, default_port),
                None => return Err(format!("`{s}` isn't a relay address")),
            }
        } else if rest.matches(':').count() > 1 {
            (rest, default_port) // a bare IPv6 address
        } else {
            match rest.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().map_err(|_| format!("`{p}` isn't a port number"))?),
                None => (rest, default_port),
            }
        };
        if host.is_empty() {
            return Err("the relay address has no host".into());
        }
        if host.chars().any(|c| c.is_whitespace() || c == '#' || c == '?') {
            return Err(format!("`{host}` isn't a host name"));
        }
        Ok(Self { tls, ws, host: host.to_string(), port })
    }

    /// How it's written in settings: `host:port`, `tls://host[:port]` or `wss://host[:port]`.
    pub fn to_string(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        match (self.tls, self.ws, self.port) {
            (true, false, TLS_PORT) => format!("tls://{host}"),
            (true, false, p) => format!("tls://{host}:{p}"),
            (true, true, TLS_PORT) => format!("wss://{host}"),
            (true, true, p) => format!("wss://{host}:{p}"),
            (false, true, 80) => format!("ws://{host}"),
            (false, true, p) => format!("ws://{host}:{p}"),
            (false, false, p) => format!("{host}:{p}"),
        }
    }

    /// True for this computer only: `localhost`, 127.x.x.x, `::1`.
    pub fn is_loopback(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost") || self.host.parse::<IpAddr>().map_or(false, |ip| ip.is_loopback())
    }

    /// True for addresses only reachable on a local network (or this computer).
    pub fn is_private(&self) -> bool {
        if self.is_loopback() || self.host.to_ascii_lowercase().ends_with(".local") {
            return true;
        }
        match self.host.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local() || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1])),
            Ok(IpAddr::V6(ip)) => (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80,
            Err(_) => false,
        }
    }

    fn socket_addrs(&self) -> io::Result<Vec<SocketAddr>> {
        Ok((self.host.as_str(), self.port).to_socket_addrs()?.collect())
    }
}

/// Two addresses name the same relay.
pub fn same_relay(a: &str, b: &str) -> bool {
    match (RelayAddr::parse(a), RelayAddr::parse(b)) {
        (Ok(a), Ok(b)) => a.tls == b.tls && a.ws == b.ws && a.port == b.port && a.host.eq_ignore_ascii_case(&b.host),
        _ => a.trim() == b.trim(),
    }
}

// ---- frames --------------------------------------------------------------------

pub fn encode(frame: &Frame) -> Vec<u8> {
    let body = bincode::serialize(frame).expect("frame serializes");
    with_len(&body)
}

fn with_len(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn read_raw(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(body)
}

/// Writes one frame (tests and tools; clients use [`Client`]).
pub fn write_frame(stream: &mut impl Write, frame: &Frame) -> io::Result<()> {
    stream.write_all(&encode(frame))
}

/// Reads one frame, with how many bytes it took on the wire.
pub fn read_frame_counted(stream: &mut impl Read) -> io::Result<(Frame, u64)> {
    let body = read_raw(stream)?;
    let frame = bincode::deserialize(&body).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad frame"))?;
    Ok((frame, body.len() as u64 + 4))
}

pub fn read_frame(stream: &mut impl Read) -> io::Result<Frame> {
    let body = read_raw(stream)?;
    bincode::deserialize(&body).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad frame"))
}

/// Frames the relay keeps for people who join later.
fn is_kept(frame: &Frame) -> bool {
    matches!(frame, Frame::Op(_) | Frame::Blob { .. } | Frame::BlobPart { .. } | Frame::Sealed { persist: true, .. } | Frame::Door(_))
}

// ---- connections -----------------------------------------------------------------

/// A connection split in two, so one thread can read while another writes.
struct Conn {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    /// Another handle on the socket, for timeouts and closing it.
    socket: TcpStream,
}

impl Conn {
    fn plain(socket: TcpStream) -> io::Result<Self> {
        Ok(Self { reader: Box::new(socket.try_clone()?), writer: Box::new(socket.try_clone()?), socket })
    }

    fn dial(addr: &RelayAddr, timeout: Duration) -> io::Result<Self> {
        let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{} did not resolve", addr.host));
        for a in addr.socket_addrs()? {
            match TcpStream::connect_timeout(&a, timeout) {
                Ok(s) => {
                    s.set_nodelay(true)?;
                    s.set_read_timeout(Some(timeout.max(Duration::from_secs(5))))?;
                    s.set_write_timeout(Some(Duration::from_secs(10)))?;
                    let mut conn = if addr.tls {
                        let socket = s.try_clone()?;
                        let (r, w) = crate::tls::connect(s, &addr.host)?;
                        Self { reader: Box::new(r), writer: Box::new(w), socket }
                    } else {
                        Self::plain(s)?
                    };
                    if addr.ws {
                        let (r, w) = crate::ws::connect(conn.reader, conn.writer, &addr.host, addr.port, addr.tls)?;
                        conn = Self { reader: Box::new(r), writer: Box::new(w), socket: conn.socket };
                    }
                    return Ok(conn);
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn open(addr: &str, timeout: Duration) -> io::Result<Self> {
        let parsed = RelayAddr::parse(addr).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        Self::dial(&parsed, timeout)
    }
}

// ---- the relay ---------------------------------------------------------------------

struct Member {
    id: u64,
    pipe: Arc<Pipe>,
}

/// How far behind one client is: what the relay has queued for it against what the
/// client says it has received (`Frame::Received`). Clients that never say can't be
/// measured and are never held back.
#[derive(Default)]
struct Flow {
    queued: u64,
    acked: u64,
    acking: bool,
    /// For messages not yet received: bytes queued up to the end of each, and when it was queued.
    marks: std::collections::VecDeque<(u64, Instant)>,
    /// Recent round trips (when measured, how long): the fastest is the path's own delay.
    trips: std::collections::VecDeque<(Instant, Duration)>,
    /// Live frames not sent because the client was behind.
    dropped: u64,
    /// (when, bytes acked by then), over the last second: how fast the line delivers.
    deliveries: std::collections::VecDeque<(Instant, u64)>,
    /// Recent delivery rates in bytes per second, the best of which is the line's speed.
    rates: std::collections::VecDeque<(Instant, f64)>,
}

impl Flow {
    fn queued(&mut self, len: usize, now: Instant) {
        self.queued += len as u64;
        if self.acking {
            if self.marks.len() >= MAX_MARKS {
                self.marks.pop_front();
            }
            self.marks.push_back((self.queued, now));
        }
    }

    fn ack(&mut self, bytes: u64, now: Instant) {
        if bytes > self.queued {
            return; // can't have received more than was sent
        }
        self.acking = true;
        self.acked = self.acked.max(bytes);
        let mut newest = None;
        while let Some(&(end, at)) = self.marks.front() {
            if end > self.acked {
                break;
            }
            newest = Some(at);
            self.marks.pop_front();
        }
        if let Some(at) = newest {
            self.trips.push_back((now, now.duration_since(at)));
        }
        self.deliveries.push_back((now, self.acked));
        while self.deliveries.front().map_or(false, |(t, _)| now.duration_since(*t) > RATE_SPAN) {
            self.deliveries.pop_front();
        }
        if let (Some(&(t0, b0)), Some(&(t1, b1))) = (self.deliveries.front(), self.deliveries.back()) {
            let span = t1.duration_since(t0).as_secs_f64();
            if span >= 0.2 {
                self.rates.push_back((now, (b1 - b0) as f64 / span));
            }
        }
        while self.rates.len() > 1 && self.rates.front().map_or(false, |(t, _)| now.duration_since(*t) > TRIP_WINDOW) {
            self.rates.pop_front();
        }
        while self.trips.len() > 1 && self.trips.front().map_or(false, |(t, _)| now.duration_since(*t) > TRIP_WINDOW) {
            self.trips.pop_front();
        }
    }

    /// Whether a big message may go now without queueing up more than the line delivers
    /// in a round trip plus `BULK_LAG`. Unknown speeds start small and grow as acks show more.
    fn bulk_room(&self, now: Instant) -> bool {
        if self.lag(now) >= BULK_LAG {
            return false;
        }
        let rate = self.rates.iter().map(|(_, r)| *r).fold(0.0, f64::max);
        let base = self.trips.iter().map(|(_, d)| *d).min().unwrap_or(Duration::ZERO);
        let window = (rate * (base + BULK_LAG).as_secs_f64()) as u64;
        self.queued - self.acked < window.max(BULK_WINDOW_MIN)
    }

    /// How much longer than the connection's own round trip the oldest undelivered message has waited.
    fn lag(&self, now: Instant) -> Duration {
        let Some(&(_, at)) = self.marks.front() else { return Duration::ZERO };
        let base = self.trips.iter().map(|(_, d)| *d).min().unwrap_or(Duration::ZERO);
        now.duration_since(at).saturating_sub(base)
    }
}

// ---- one connection's outgoing side ---------------------------------------------------

/// Which line a message waits in.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Class {
    /// Acks: tiny, sent first.
    Control,
    /// Live audio and MIDI: next, unless it's already too late to be any use.
    Live,
    /// Everything else (session changes, finished takes), in order. Big pieces only go
    /// while the line has room, so they never hold live audio up.
    Kept,
}

impl Class {
    fn of(frame: &Frame) -> Class {
        match frame {
            Frame::Received { .. } => Class::Control,
            Frame::Sealed { persist: false, .. } | Frame::Audio { .. } | Frame::Live { .. } | Frame::Midi { .. } => Class::Live,
            _ => Class::Kept,
        }
    }
}

#[derive(Default)]
struct Outbox {
    control: std::collections::VecDeque<Arc<Vec<u8>>>,
    live: std::collections::VecDeque<(Instant, Arc<Vec<u8>>)>,
    kept: std::collections::VecDeque<Arc<Vec<u8>>>,
    /// No more messages; with `flush`, what's kept is still written first.
    closed: bool,
    flush: bool,
    /// Without acks to measure the line by: when the next big piece may go.
    next_bulk: Option<Instant>,
}

/// One connection's outgoing messages, written by their own thread in order of
/// priority, and what the other end says it has received.
struct Pipe {
    out: Mutex<Outbox>,
    ready: std::sync::Condvar,
    flow: Mutex<Flow>,
    /// Bytes read from the other end on this connection, told to it every `ACK_EVERY`.
    received: AtomicU64,
    /// Send acks: always for a client; for the relay, once the client has acked (so it
    /// understands them: older plugins would drop the connection at an unknown frame).
    ack: AtomicBool,
    /// The writer has stopped (the connection failed or was closed).
    done: AtomicBool,
}

/// Messages longer than this are pieces of finished takes: they wait for room on the line.
const BULK_MIN: usize = 2 * 1024;
/// Big pieces go only while what's in flight has waited less than this beyond the round trip.
const BULK_LAG: Duration = Duration::from_millis(30);
/// Bytes a connection of unknown speed may have in flight; grows as acks show the speed.
const BULK_WINDOW_MIN: u64 = 8 * 1024;
/// How far back delivery speed is measured.
const RATE_SPAN: Duration = Duration::from_secs(1);
/// Without acks, big pieces go at most this fast (bytes per second).
const BULK_FALLBACK_RATE: f64 = 256_000.0;
/// Live messages waiting at most; older ones are dropped first.
const LIVE_QUEUE: usize = 1024;
/// Kept messages a connection may fall behind by before it is given up on (it reconnects).
/// Takes go in 4 KB pieces, so this is hours of audio.
const KEPT_QUEUE: usize = 1 << 20;

impl Pipe {
    fn new(ack: bool) -> Arc<Pipe> {
        Arc::new(Pipe {
            out: Mutex::default(),
            ready: std::sync::Condvar::new(),
            flow: Mutex::default(),
            received: AtomicU64::new(0),
            ack: AtomicBool::new(ack),
            done: AtomicBool::new(false),
        })
    }

    /// Queues a message. False if the connection is closed, or (kept messages) too far behind.
    fn push(&self, class: Class, msg: Arc<Vec<u8>>) -> bool {
        self.push_with_limit(class, msg, true)
    }

    fn push_with_limit(&self, class: Class, msg: Arc<Vec<u8>>, limit: bool) -> bool {
        let mut o = self.out.lock().unwrap();
        if o.closed || self.done.load(Ordering::Relaxed) {
            return false;
        }
        match class {
            Class::Control => o.control.push_back(msg),
            Class::Live => {
                if o.live.len() >= LIVE_QUEUE {
                    o.live.pop_front();
                }
                o.live.push_back((Instant::now(), msg));
            }
            Class::Kept => {
                if limit && o.kept.len() >= KEPT_QUEUE {
                    return false;
                }
                o.kept.push_back(msg);
            }
        }
        drop(o);
        self.ready.notify_one();
        true
    }

    /// Stops the writer; with `flush`, after writing what's kept.
    fn close(&self, flush: bool) {
        let mut o = self.out.lock().unwrap();
        o.closed = true;
        o.flush = flush;
        drop(o);
        self.ready.notify_one();
    }

    /// The other end says how much it has received.
    fn acked(&self, bytes: u64) {
        self.flow.lock().unwrap().ack(bytes, Instant::now());
    }

    /// The next message to write, waiting for one; None once closed.
    fn next(&self, last_ack: &mut (Instant, u64)) -> Option<Arc<Vec<u8>>> {
        let mut o = self.out.lock().unwrap();
        loop {
            let now = Instant::now();
            if o.closed && !(o.flush && !o.kept.is_empty()) {
                return None;
            }
            if self.ack.load(Ordering::Relaxed) && now.duration_since(last_ack.0) >= ACK_EVERY {
                let got = self.received.load(Ordering::Relaxed);
                if got > last_ack.1 {
                    *last_ack = (now, got);
                    return Some(Arc::new(encode(&Frame::Received { bytes: got })));
                }
            }
            if let Some(m) = o.control.pop_front() {
                return Some(m);
            }
            let (lag, measured, room) = {
                let f = self.flow.lock().unwrap();
                (f.lag(now), f.acking, f.bulk_room(now))
            };
            while let Some((at, m)) = o.live.pop_front() {
                if o.closed || now.duration_since(at) > LIVE_LAG_LIMIT || lag > LIVE_LAG_LIMIT {
                    // Too late to be any use, and sending it would only make what follows late too.
                    self.flow.lock().unwrap().dropped += 1;
                    continue;
                }
                return Some(m);
            }
            if let Some(m) = o.kept.front() {
                let len = m.len();
                let go = len <= BULK_MIN
                    || o.closed
                    || if measured { room } else { o.next_bulk.map_or(true, |t| now >= t) };
                if go {
                    if len > BULK_MIN && !measured {
                        o.next_bulk = Some(now + Duration::from_secs_f64(len as f64 / BULK_FALLBACK_RATE));
                    }
                    return o.kept.pop_front();
                }
            }
            // Nothing that may go now: wait for more, or for the line to clear.
            let wait = if o.kept.is_empty() { ACK_EVERY } else { Duration::from_millis(5) };
            o = self.ready.wait_timeout(o, wait).unwrap().0;
        }
    }

    /// Writes until closed or the connection fails, then shuts `socket` (so the reader stops too).
    fn run(self: Arc<Self>, mut writer: Box<dyn Write + Send>, socket: Option<TcpStream>) {
        let mut last_ack = (Instant::now(), 0u64);
        while let Some(msg) = self.next(&mut last_ack) {
            if writer.write_all(&msg).and_then(|_| writer.flush()).is_err() {
                break;
            }
            self.flow.lock().unwrap().queued(msg.len(), Instant::now());
        }
        self.done.store(true, Ordering::Relaxed);
        if let Some(s) = socket {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[derive(Default)]
struct Room {
    members: Vec<Member>,
    /// Ops and lossless blobs (with length prefix), replayed to anyone who joins later.
    log: Vec<Arc<Vec<u8>>>,
    seen: HashSet<[u8; 32]>,
    file: Option<File>,
}

impl Room {
    fn open(data_dir: Option<&Path>, name: &str) -> Room {
        let mut room = Room::default();
        let Some(dir) = data_dir else { return room };
        let path = dir.join(format!("{}.log", hex(name.as_bytes())));
        if let Ok(f) = File::open(&path) {
            let mut r = BufReader::new(f);
            while let Ok(raw) = read_raw(&mut r) {
                if room.seen.insert(*blake3::hash(&raw).as_bytes()) {
                    room.log.push(Arc::new(with_len(&raw)));
                }
            }
        }
        room.file = OpenOptions::new().create(true).append(true).open(&path).ok();
        room
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Short code -> room id, with the time each was claimed.
struct Directory {
    codes: HashMap<String, (RoomId, u64)>,
    file: Option<File>,
}

impl Directory {
    fn open(data_dir: Option<&Path>) -> Self {
        let mut codes = HashMap::new();
        let mut file = None;
        if let Some(dir) = data_dir {
            let path = dir.join("codes.log");
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    let mut parts = line.split_whitespace();
                    if let (Some(code), Some(room), Some(at)) = (parts.next(), parts.next(), parts.next()) {
                        if let (Some(room), Ok(at)) = (crate::room::parse_room_hex(room), at.parse()) {
                            codes.insert(code.to_string(), (room, at));
                        }
                    }
                }
            }
            file = OpenOptions::new().create(true).append(true).open(&path).ok();
        }
        Self { codes, file }
    }

    fn live(&self, code: &str) -> Option<RoomId> {
        self.codes.get(code).filter(|(_, at)| now_secs().saturating_sub(*at) < CODE_LIFETIME_SECS).map(|(r, _)| *r)
    }

    fn claim(&mut self, code: &str, room: RoomId) -> bool {
        match self.live(code) {
            Some(existing) => existing == room,
            None => {
                let at = now_secs();
                self.codes.insert(code.to_string(), (room, at));
                if let Some(f) = self.file.as_mut() {
                    let _ = writeln!(f, "{code} {} {at}", hex(&room));
                }
                true
            }
        }
    }
}

/// A session in the public list, and the connections keeping it there.
struct PublicEntry {
    host: Actor,
    session: PublicSession,
    since: u64,
    holders: Vec<u64>,
}

/// The public list. Only in memory: a listing lasts while its host is connected, so
/// there is nothing to keep across a restart, and the list never shows dead sessions.
#[derive(Default)]
struct Listings {
    by_room: HashMap<RoomId, PublicEntry>,
}

impl Listings {
    /// Lists (or updates) `room` for connection `conn`. One listing per host: listing
    /// another room takes their earlier one down.
    fn put(&mut self, conn: u64, room: RoomId, host: Actor, l: &Listing) -> bool {
        self.by_room.retain(|r, e| *r == room || e.host != host);
        if !self.by_room.contains_key(&room) && self.by_room.len() >= MAX_LISTINGS {
            return false;
        }
        let e = self.by_room.entry(room).or_insert_with(|| PublicEntry {
            host,
            session: PublicSession { code: String::new(), title: String::new(), tags: Vec::new(), host_name: String::new(), host: String::new(), people: 0, listed_secs: 0 },
            since: now_secs(),
            holders: Vec::new(),
        });
        e.session = PublicSession {
            code: l.code.clone(),
            title: l.title.clone(),
            tags: l.tags.clone(),
            host_name: l.host_name.clone(),
            host: short_id(&host),
            people: l.people.min(1000),
            listed_secs: 0,
        };
        if !e.holders.contains(&conn) {
            e.holders.push(conn);
        }
        true
    }

    /// The connection is gone or asked to unlist: its listings go once nobody holds them.
    fn release(&mut self, conn: u64) {
        for e in self.by_room.values_mut() {
            e.holders.retain(|h| *h != conn);
        }
        self.by_room.retain(|_, e| !e.holders.is_empty());
    }

    /// Matching sessions, busiest first, then the longest listed.
    fn browse(&self, query: &str) -> Vec<PublicSession> {
        let now = now_secs();
        let mut out: Vec<(u64, PublicSession)> = self
            .by_room
            .values()
            .filter(|e| e.session.matches(query))
            .map(|e| (e.since, PublicSession { listed_secs: now.saturating_sub(e.since), ..e.session.clone() }))
            .collect();
        out.sort_by(|a, b| b.1.people.cmp(&a.1.people).then(a.0.cmp(&b.0)).then(a.1.code.cmp(&b.1.code)));
        out.into_iter().take(MAX_BROWSE).map(|(_, s)| s).collect()
    }
}

/// `%20`, `+` and the like in a query string.
fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("x"), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A relay: every frame from one member of a room goes to the others. It cannot forge
/// session changes, because ops are signed by their authors, and it cannot read them,
/// because they're sealed with the room key. With a data directory, rooms survive restarts.
///
/// One relay can serve several listeners (plain and TLS, loopback and network) at once.
pub struct Relay {
    rooms: Mutex<HashMap<String, Room>>,
    directory: Mutex<Directory>,
    listings: Mutex<Listings>,
    data_dir: Option<PathBuf>,
    next_id: AtomicU64,
    per_ip: Mutex<HashMap<IpAddr, usize>>,
    max_per_ip: AtomicUsize,
}

impl Relay {
    pub fn new(data_dir: Option<PathBuf>) -> Arc<Self> {
        if let Some(dir) = &data_dir {
            let _ = std::fs::create_dir_all(dir);
        }
        Arc::new(Self {
            rooms: Mutex::default(),
            directory: Mutex::new(Directory::open(data_dir.as_deref())),
            listings: Mutex::default(),
            data_dir,
            next_id: AtomicU64::new(0),
            per_ip: Mutex::default(),
            max_per_ip: AtomicUsize::new(0),
        })
    }

    /// At most this many connections at once from one IP address (0: no limit).
    /// Connections from this computer are never limited.
    pub fn set_max_connections_per_ip(&self, n: usize) {
        self.max_per_ip.store(n, Ordering::Relaxed);
    }

    /// Accepts connections forever. With `tls`, every connection must speak TLS.
    pub fn serve(self: &Arc<Self>, listener: TcpListener, tls: Option<Arc<ServerTls>>) {
        for conn in listener.incoming() {
            let Ok(stream) = conn else { continue };
            let Some(guard) = self.admit(&stream) else { continue };
            let _ = stream.set_nodelay(true);
            let relay = self.clone();
            let tls = tls.as_ref().map(|t| t.current());
            let _ = thread::Builder::new().name("farwire-relay-client".into()).spawn(move || {
                let _guard = guard;
                let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                let conn = match tls {
                    None => Conn::plain(stream),
                    Some(cfg) => stream.try_clone().and_then(|socket| {
                        let (r, w) = crate::tls::accept(stream, cfg)?;
                        Ok(Conn { reader: Box::new(r), writer: Box::new(w), socket })
                    }),
                };
                if let Ok(conn) = conn {
                    relay.serve_client(conn);
                }
            });
        }
    }

    /// Accepts WebSocket connections forever, on plain HTTP: put TLS in front (a web
    /// host's proxy does). Other web requests get a short page, so health checks pass.
    /// With `trust_forwarded`, the per-address limit counts the address the proxy reports
    /// in `X-Forwarded-For` rather than the proxy's own.
    pub fn serve_ws(self: &Arc<Self>, listener: TcpListener, trust_forwarded: bool) {
        for conn in listener.incoming() {
            let Ok(stream) = conn else { continue };
            let _ = stream.set_nodelay(true);
            let relay = self.clone();
            let _ = thread::Builder::new().name("farwire-relay-ws".into()).spawn(move || {
                let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                let Ok(conn) = Conn::plain(stream) else { return };
                let peer = conn.socket.peer_addr().ok().map(|a| a.ip());
                let Ok(crate::ws::Incoming::Socket(r, w, forwarded)) = crate::ws::accept(conn.reader, conn.writer, trust_forwarded, &|target| relay.web(target)) else {
                    let _ = conn.socket.shutdown(std::net::Shutdown::Both);
                    return;
                };
                let Some(ip) = forwarded.or(peer) else { return };
                let Some(_guard) = relay.admit_ip(ip) else {
                    let _ = conn.socket.shutdown(std::net::Shutdown::Both);
                    return;
                };
                relay.serve_client(Conn { reader: Box::new(r), writer: Box::new(w), socket: conn.socket });
            });
        }
    }

    /// The public sessions matching `query`.
    pub fn browse(&self, query: &str) -> Vec<PublicSession> {
        let query: String = query.chars().take(200).collect();
        self.listings.lock().unwrap().browse(&query)
    }

    /// Web requests on the WebSocket port: `GET /sessions` (optionally `?q=words`) lists
    /// the public sessions as JSON, so a web page can show them.
    fn web(&self, target: &str) -> Option<String> {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path.trim_end_matches('/') != "/sessions" {
            return None;
        }
        let q = query.split('&').find_map(|kv| kv.strip_prefix("q=")).map(url_decode).unwrap_or_default();
        let list: Vec<String> = self.browse(&q).iter().map(PublicSession::to_json).collect();
        Some(format!("{{\"sessions\":[{}]}}", list.join(",")))
    }

    /// A host's listing for the room this connection is in: checked, then kept while the connection lasts.
    fn list(&self, conn: u64, room: &str, l: &Listing) {
        let Some(room_id) = crate::room::parse_room_hex(room) else { return };
        let Ok(host) = crate::room::verify_listing(&room_id, l) else { return };
        // The code must be this room's, so nobody can put someone else's session in the list.
        if self.directory.lock().unwrap().live(&l.code) != Some(room_id) {
            return;
        }
        self.listings.lock().unwrap().put(conn, room_id, host, l);
    }

    /// Counts the connection against its address, or turns it away.
    fn admit(self: &Arc<Self>, stream: &TcpStream) -> Option<IpGuard> {
        self.admit_ip(stream.peer_addr().ok()?.ip())
    }

    fn admit_ip(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        let max = self.max_per_ip.load(Ordering::Relaxed);
        let mut per_ip = self.per_ip.lock().unwrap();
        let n = per_ip.entry(ip).or_insert(0);
        if max > 0 && *n >= max && !ip.is_loopback() {
            return None;
        }
        *n += 1;
        Some(IpGuard { relay: self.clone(), ip })
    }

    fn serve_client(&self, mut conn: Conn) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let room = match read_frame(&mut conn.reader) {
            Ok(Frame::Hello { room }) => room,
            Ok(Frame::Register { code, room }) => {
                let ok = crate::room::normalize_code(&code).map_or(false, |c| self.directory.lock().unwrap().claim(&c, room));
                let _ = conn.writer.write_all(&encode(&Frame::Registered { ok }));
                let _ = conn.writer.flush();
                return;
            }
            Ok(Frame::Browse { query }) => {
                let _ = conn.writer.write_all(&encode(&Frame::Sessions { sessions: self.browse(&query) }));
                let _ = conn.writer.flush();
                return;
            }
            Ok(Frame::Lookup { code }) => {
                thread::sleep(LOOKUP_DELAY);
                let room = crate::room::normalize_code(&code).and_then(|c| self.directory.lock().unwrap().live(&c));
                let _ = conn.writer.write_all(&encode(&Frame::Resolved { room }));
                let _ = conn.writer.flush();
                return;
            }
            _ => return,
        };
        let _ = conn.socket.set_read_timeout(None);
        let Conn { mut reader, writer, socket } = conn;

        // One writer thread per client, so a slow client never stalls the room. When it
        // stops (the socket failed or the room dropped this client) it closes the socket,
        // so the client notices and reconnects.
        let pipe = Pipe::new(false);
        let p = pipe.clone();
        let closer = socket.try_clone().ok();
        let _ = thread::Builder::new().name("farwire-relay-writer".into()).spawn(move || p.run(writer, closer));

        {
            let mut rooms = self.rooms.lock().unwrap();
            let r = rooms.entry(room.clone()).or_insert_with(|| Room::open(self.data_dir.as_deref(), &room));
            let backlog = r.log.clone();
            // Replay without holding the lock if the backlog is bigger than the queue.
            // The whole history goes first, however long it is.
            for msg in backlog {
                pipe.push_with_limit(Class::Kept, msg, false);
            }
            r.members.push(Member { id, pipe: pipe.clone() });
        }

        while let Ok(raw) = read_raw(&mut reader) {
            pipe.received.fetch_add(raw.len() as u64 + 4, Ordering::Relaxed);
            let kind = bincode::deserialize::<Frame>(&raw);
            match &kind {
                Ok(Frame::Listing(l)) => {
                    self.list(id, &room, l);
                    continue;
                }
                Ok(Frame::Unlist) => {
                    self.listings.lock().unwrap().release(id);
                    continue;
                }
                Ok(Frame::Received { bytes }) => {
                    // It understands acks: tell it what has arrived from it, too.
                    pipe.ack.store(true, Ordering::Relaxed);
                    pipe.acked(*bytes);
                    continue;
                }
                _ => {}
            }
            let keep = kind.as_ref().map_or(false, is_kept);
            let relayed = keep || matches!(kind, Ok(Frame::Audio { .. }) | Ok(Frame::Live { .. }) | Ok(Frame::Sealed { .. }));
            if !relayed {
                continue;
            }
            let mut rooms = self.rooms.lock().unwrap();
            let Some(r) = rooms.get_mut(&room) else { break };
            let msg = Arc::new(with_len(&raw));
            if keep {
                // Clients resend everything they authored after reconnecting; store it once.
                if !r.seen.insert(*blake3::hash(&raw).as_bytes()) {
                    continue;
                }
                if let Some(f) = r.file.as_mut() {
                    let _ = f.write_all(&msg).and_then(|_| f.flush());
                }
                r.log.push(msg.clone());
            }
            let class = if keep { Class::Kept } else { Class::Live };
            r.members.retain(|m| {
                if m.id == id {
                    return true;
                }
                // Live messages it's too far behind for are dropped by its writer. If it
                // can't keep up with what's kept, drop it: it will reconnect and replay.
                if m.pipe.push(class, msg.clone()) {
                    return true;
                }
                m.pipe.close(false);
                false
            });
        }
        if let Some(r) = self.rooms.lock().unwrap().get_mut(&room) {
            r.members.retain(|m| m.id != id);
        }
        pipe.close(false);
        self.listings.lock().unwrap().release(id);
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
}

struct IpGuard {
    relay: Arc<Relay>,
    ip: IpAddr,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut per_ip = self.relay.per_ip.lock().unwrap();
        if let Some(n) = per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                per_ip.remove(&self.ip);
            }
        }
    }
}

/// Runs a plain relay on `listener` forever. See [`Relay`].
pub fn run_relay(listener: TcpListener, data_dir: Option<PathBuf>) {
    Relay::new(data_dir).serve(listener, None)
}

// ---- moving a room ---------------------------------------------------------------

/// Copies everything relay `from` keeps for `room` (session changes, finished takes,
/// knocks) to relay `to`, and waits until `to` has all of it. Afterwards the room can
/// carry on at `to`: people who join there later get its whole history.
/// Returns how many frames were copied.
pub fn copy_room(from: &str, to: &str, room: &str) -> io::Result<usize> {
    let frames = room_history(from, room)?;
    let hashes: HashSet<[u8; 32]> = frames.iter().map(|raw| *blake3::hash(raw).as_bytes()).collect();
    let mut sender = Conn::open(to, Duration::from_secs(5))?;
    sender.writer.write_all(&encode(&Frame::Hello { room: room.into() }))?;
    // Read whatever `to` already has (and anything live) so the socket never backs up.
    let mut drain = sender.reader;
    let _ = sender.socket.set_read_timeout(None);
    thread::spawn(move || while read_raw(&mut drain).is_ok() {});
    for raw in &frames {
        sender.writer.write_all(&with_len(raw))?;
    }
    sender.writer.flush()?;
    // A second connection gets the room's history from `to`: once it has everything we
    // sent, the copy is complete.
    let deadline = Instant::now() + Duration::from_secs(30).max(Duration::from_millis(frames.iter().map(|f| f.len() as u64).sum::<u64>() / 50_000));
    let result = loop {
        let there = room_history(to, room)?;
        let have: HashSet<[u8; 32]> = there.iter().map(|raw| *blake3::hash(raw).as_bytes()).collect();
        if hashes.is_subset(&have) {
            break Ok(frames.len());
        }
        if Instant::now() > deadline {
            break Err(io::Error::new(io::ErrorKind::TimedOut, format!("{to} didn't take the whole session")));
        }
        thread::sleep(Duration::from_millis(200));
    };
    let _ = sender.socket.shutdown(std::net::Shutdown::Both);
    result
}

/// What a relay keeps for a room, as raw frames. The relay sends it all straight away
/// when someone joins; it's done when nothing more that would be kept arrives for a moment.
fn room_history(relay: &str, room: &str) -> io::Result<Vec<Vec<u8>>> {
    let mut conn = Conn::open(relay, Duration::from_secs(5))?;
    conn.writer.write_all(&encode(&Frame::Hello { room: room.into() }))?;
    conn.writer.flush()?;
    let _ = conn.socket.set_read_timeout(None);
    let (tx, rx) = channel();
    let mut reader = conn.reader;
    thread::spawn(move || {
        while let Ok(raw) = read_raw(&mut reader) {
            if tx.send(raw).is_err() {
                break;
            }
        }
    });
    let mut out = Vec::new();
    let quiet = Duration::from_millis(600);
    let give_up = Instant::now() + Duration::from_secs(120);
    let mut last_kept = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(raw) => {
                if bincode::deserialize::<Frame>(&raw).map_or(false, |f| is_kept(&f)) {
                    out.push(raw);
                    last_kept = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_kept.elapsed() > quiet || Instant::now() > give_up {
            break;
        }
    }
    let _ = conn.socket.shutdown(std::net::Shutdown::Both);
    Ok(out)
}

// ---- the client --------------------------------------------------------------------

pub struct Client {
    /// Written by its own thread: live audio first, finished takes as the line allows,
    /// and every `ACK_EVERY` how much has arrived, so the relay can hold live audio back
    /// when it's piling up on the way here.
    pipe: Arc<Pipe>,
    socket: TcpStream,
    pub incoming: Receiver<Frame>,
}

impl Client {
    pub fn connect(addr: &str, room: &str) -> io::Result<Self> {
        Self::connect_timeout(addr, room, Duration::from_secs(5))
    }

    pub fn connect_timeout(addr: &str, room: &str, timeout: Duration) -> io::Result<Self> {
        let mut conn = Conn::open(addr, timeout)?;
        conn.writer.write_all(&encode(&Frame::Hello { room: room.into() }))?;
        conn.writer.flush()?;
        conn.socket.set_read_timeout(None)?;
        let _ = conn.socket.set_write_timeout(Some(Duration::from_secs(30)));
        let mut reader = conn.reader;
        let (tx, incoming) = channel();
        let pipe = Pipe::new(true);
        let p = pipe.clone();
        thread::spawn(move || {
            while let Ok(raw) = read_raw(&mut reader) {
                p.received.fetch_add(raw.len() as u64 + 4, Ordering::Relaxed);
                let Ok(frame) = bincode::deserialize(&raw) else { break };
                if let Frame::Received { bytes } = frame {
                    p.acked(bytes); // how much of what we sent has reached the relay
                    continue;
                }
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        let p = pipe.clone();
        let closer = conn.socket.try_clone().ok();
        thread::Builder::new().name("farwire-client-writer".into()).spawn(move || p.run(conn.writer, closer))?;
        Ok(Self { pipe, socket: conn.socket, incoming })
    }

    /// Checks that a relay answers, and how long a round trip takes.
    pub fn ping(addr: &str) -> io::Result<Duration> {
        let start = Instant::now();
        match Self::one_shot(addr, &Frame::Register { code: String::new(), room: [0; 32] })? {
            Frame::Registered { .. } => Ok(start.elapsed()),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "that isn't a farwire relay")),
        }
    }

    /// Claims a short code for a room on this relay. `false` if the code is taken.
    pub fn register(addr: &str, code: &str, room: RoomId) -> io::Result<bool> {
        match Self::one_shot(addr, &Frame::Register { code: code.to_string(), room })? {
            Frame::Registered { ok } => Ok(ok),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    /// The relay's public sessions matching `query` (empty: all of them).
    pub fn browse(addr: &str, query: &str) -> io::Result<Vec<PublicSession>> {
        // Long enough for a relay on a free plan to wake up.
        match Self::one_shot_timeout(addr, &Frame::Browse { query: query.to_string() }, Duration::from_secs(75)) {
            Ok(Frame::Sessions { sessions }) => Ok(sessions),
            Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
            // A relay from before public sessions closes the connection instead.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Err(io::Error::new(io::ErrorKind::Unsupported, "this relay doesn't list public sessions yet (it needs updating)"))
            }
            Err(e) => Err(e),
        }
    }

    /// Asks the relay which room a short code belongs to.
    pub fn lookup(addr: &str, code: &str) -> io::Result<Option<RoomId>> {
        match Self::one_shot(addr, &Frame::Lookup { code: code.to_string() })? {
            Frame::Resolved { room } => Ok(room),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    fn one_shot(addr: &str, request: &Frame) -> io::Result<Frame> {
        Self::one_shot_timeout(addr, request, Duration::from_secs(5))
    }

    fn one_shot_timeout(addr: &str, request: &Frame, timeout: Duration) -> io::Result<Frame> {
        let mut conn = Conn::open(addr, timeout)?;
        conn.writer.write_all(&encode(request))?;
        conn.writer.flush()?;
        let reply = read_frame(&mut conn.reader);
        let _ = conn.socket.shutdown(std::net::Shutdown::Both);
        reply
    }

    /// Queues a frame for the relay: live audio goes ahead of everything else.
    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        if self.pipe.push(Class::of(frame), Arc::new(encode(frame))) {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the connection to the relay is closed"))
        }
    }

    /// Sends everything the peer has queued and feeds it everything that has arrived.
    /// Returns an error once the connection is gone.
    pub fn sync(&mut self, peer: &mut Peer) -> io::Result<()> {
        for frame in peer.outbox.drain(..) {
            self.send(&frame)?;
        }
        loop {
            match self.incoming.try_recv() {
                Ok(frame) => peer.handle(frame),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "relay closed the connection"))
                }
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // What's kept (a finished take) is still written; then the writer closes the socket.
        if self.pipe.done.load(Ordering::Relaxed) {
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
        } else {
            self.pipe.close(true);
        }
    }
}
