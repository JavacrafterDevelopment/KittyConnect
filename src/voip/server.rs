//! The room a VOIP host runs: text channels (like Discord: `#general` plus
//! any channels the host adds, with replies, reactions, edits, deletes, pins,
//! typing indicators and file attachments), voice channels, screen shares, and
//! the list of who's here.
//!
//! Transport split:
//! - **TCP** listens on `127.0.0.1` and `[::1]` (`port`) and is exposed through
//!   the **official TailCat** (`tailcat serve --hybrid --psk=true`), carrying
//!   names, text chat, channels, control messages and file attachments (`wire`).
//! - **UDP** listens on `127.0.0.1` (`udp_port`) and is exposed through
//!   `kc-voip serve --udp`, carrying voice, screen share video, screen share
//!   audio, NACKs and bitrate reports (`media`) from members who registered
//!   their UDP address with the key from their welcome.
//!
//! The host joins their own room over loopback (both TCP and UDP), which never
//! leaves the PC.
//!
//! Voice is relayed, not mixed: each speaker's packets go to everyone else in
//! their voice channel, and each member mixes what they receive. Screen video
//! goes only to the members watching that share (a member can watch up to
//! [`MAX_WATCH`] at once), and the room keeps the last second of it
//! to resend pieces a watcher missed. Each watcher (from 0.9) gets only the
//! frame-rate layers their connection keeps up with, so one slow connection
//! doesn't lower the picture for the others (see `media::Thinning`).
//!
//! The host (the member who presented the host token) can manage text and voice
//! channels, move members, mute anyone for everyone, and disconnect them.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::media;
use super::wire::{self, Out};

const HISTORY: usize = 200;
const MAX_NAME: usize = 32;
const MAX_TOPIC: usize = 200;
const MAX_PINS: usize = 50;
const MAX_REACTIONS: usize = 16;
/// Members ping every 30 seconds; one that's silent this long is gone.
const IDLE: Duration = Duration::from_secs(100);
const QUEUE: usize = 512;
/// Attachment chunks waiting for one member (2 MB).
const FILES_QUEUE: usize = 64;
/// A sharer is asked for a key frame at most this often because of drops.
const KEY_RETRY: Duration = Duration::from_secs(1);
/// The room protocol version members must speak:
/// 5 = official TailCat TCP for chat/files + dedicated `kc-voip --udp` media
///     tunnel + Discord-style multi-channel chat features.
/// 6 = end-to-end encrypted between members (see `crypt`): chat, files,
///     voice, screen video and sound reach the room only sealed; DMs;
///     disappearing messages.
/// 7 = saved rooms at fixed addresses (0.20.9): a room can be peeked at,
///     moves to another open copy of itself, and members follow. Saved
///     rooms turn away anything older; temporary rooms still take 6.
pub const PROTOCOL: u64 = 7;
/// The oldest protocol a temporary room (and a room we join) still takes.
pub const MIN_PROTOCOL: u64 = 6;
/// Sealed text (base64) from a member: a message with its reply and file
/// details (up to 2000 characters of text, as before).
const MAX_SEALED: usize = 12_000;
/// A sealed key message (base64): a member's room keys for a newcomer.
const MAX_KEY_MSG: usize = 4096;
/// A sealed screen share label (base64).
const MAX_LABEL_SEALED: usize = 400;
/// The biggest sealed direct message (a batch of remote control input).
const MAX_DIRECT: usize = 16_000;
/// Disappearing message timers on offer, in seconds (0: off).
pub const TIMERS: [u64; 6] = [0, 300, 3600, 86_400, 604_800, 30];
/// DMs kept per pair of members (like a channel's [`HISTORY`]).
const DM_HISTORY: usize = 200;
/// How much of each screen share the room keeps, to resend missed pieces.
const VIDEO_KEEP: Duration = Duration::from_secs(1);
const VIDEO_KEEP_BYTES: usize = 8 * 1024 * 1024;
/// Shares one member can watch at once.
pub const MAX_WATCH: usize = 4;
/// Voice channels in one room.
const MAX_CHANNELS: usize = 8;
/// Text channels in one room.
const MAX_TEXT_CHANNELS: usize = 12;
/// A sharer's preview picture for the others' tiles (base64 JPEG).
const MAX_THUMB: usize = 96 * 1024;
/// Ringing again waits this long.
const RING_AGAIN: Duration = Duration::from_secs(8);
/// Typing broadcasts are throttled per member.
const TYPING_EVERY: Duration = Duration::from_secs(2);
/// The voice channel everyone starts in.
pub const GENERAL: u16 = 1;
/// The default text channel (`#general`), always present.
pub const TEXT_GENERAL: u16 = 1;
/// Photos and videos up to this size are sent to the host and kept in its
/// memory (never on disk) while the room is open, so they can show and play
/// in chat. Every other file, and bigger photos and videos, stays on the
/// sender's PC and is streamed through the room only when someone downloads it.
pub const MAX_ATTACHMENT: u64 = 250 * 1024 * 1024;
/// All the photos and videos kept in the host's memory for one room together.
const MAX_ROOM_FILES: u64 = 1024 * 1024 * 1024;
/// Files kept on their senders' PCs, offered in one room at once.
const MAX_OFFERS: usize = 200;
/// Saved room history passed between two members, sealed with their pair
/// key (base64): one batch of records (see `voip::hist`).
pub const MAX_HIST: usize = 600_000;

/// A side connection's sender, numbered so a closing connection only detaches
/// itself (not a newer one that replaced it).
type Side = Option<(u64, SyncSender<Out>)>;
static NEXT_SIDE: AtomicU64 = AtomicU64::new(1);

struct Member {
    id: u16,
    name: String,
    host: bool,
    voice: bool,
    muted: bool,
    deaf: bool,
    /// Muted for everyone by the host: their voice isn't relayed.
    server_muted: bool,
    path: String,
    rtt: Option<u32>,
    /// Set while they're sharing their screen: size, frame rate, codec.
    screen: Option<Value>,
    /// The members whose screens they're watching (from 0.15 several; before, one).
    watching: Vec<u16>,
    /// Which voice channel they're in (or will be, when they join voice).
    channel: u16,
    /// The latest small picture of their share, for the others' tiles.
    thumb: Option<String>,
    /// When they last rang someone.
    rang: Option<Instant>,
    /// When they last sent a typing event.
    typed: Option<Instant>,
    /// When this sharer was last asked for a key frame.
    key_asked: Option<Instant>,
    /// Lets this member's files connection and UDP address attach to them.
    key: String,
    tx: SyncSender<Out>,
    files_tx: Side,
    /// Where their UDP (voice and video) comes from, once registered.
    udp: Option<SocketAddr>,
    /// The last second of their screen share.
    video: VideoBuffer,
    /// They understand frame-rate layers (0.9 and later), so they can be sent
    /// fewer frames when they fall behind. Older members get every frame.
    layers: bool,
    /// What they're sent of each share they're watching.
    thin: HashMap<u16, media::Thinning>,
    /// Their end-to-end public keys (base64 X25519 and ML-KEM-768), passed on
    /// to everyone so members can make keys the room never has.
    e2e_x: String,
    e2e_k: String,
    /// Saved rooms: whether this member also saved the room's hub and can host
    /// if the current host leaves, plus their fixed room address (once ready).
    can_host: bool,
    room_code: Option<String>,
}

impl Member {
    fn watches(&self, sharer: u16) -> bool {
        self.watching.contains(&sharer)
    }

    fn unwatch(&mut self, sharer: u16) {
        self.watching.retain(|w| *w != sharer);
        self.thin.remove(&sharer);
    }

    fn files(&self) -> SyncSender<Out> {
        self.files_tx.as_ref().map(|s| s.1.clone()).unwrap_or_else(|| self.tx.clone())
    }

    /// Closes all their connections, after anything already queued.
    fn close(&self) {
        if let Some((_, t)) = &self.files_tx {
            let _ = t.try_send(Out::Close);
        }
        let _ = self.tx.try_send(Out::Close);
    }
}

/// Recent pieces of one screen share, as sent to watchers, for resending.
#[derive(Default)]
struct VideoBuffer {
    frames: VecDeque<SentFrame>,
    bytes: usize,
}

struct SentFrame {
    frame: u32,
    at: Instant,
    pieces: Vec<Option<Vec<u8>>>,
}

impl VideoBuffer {
    fn keep(&mut self, frame: u32, idx: u16, count: u16, datagram: &[u8]) {
        let now = Instant::now();
        if !self.frames.iter().any(|f| f.frame == frame) {
            self.frames.push_back(SentFrame { frame, at: now, pieces: vec![None; count as usize] });
        }
        let f = self.frames.iter_mut().rev().find(|f| f.frame == frame).unwrap();
        if let Some(slot) = f.pieces.get_mut(idx as usize).filter(|p| p.is_none()) {
            *slot = Some(datagram.to_vec());
            self.bytes += datagram.len();
        }
        while self.frames.front().is_some_and(|f| now.duration_since(f.at) > VIDEO_KEEP) || self.bytes > VIDEO_KEEP_BYTES {
            let Some(old) = self.frames.pop_front() else { break };
            self.bytes -= old.pieces.iter().flatten().map(Vec::len).sum::<usize>();
        }
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
}

struct Attachment {
    data: Held,
    name: String,
    size: u64,
}

/// Where an attachment's bytes are.
enum Held {
    /// In the host's memory.
    Memory(Arc<Vec<u8>>),
    /// On the PC of member `owner`, who sent it as upload `tid`. `resume`:
    /// their Portside can send it from part way (0.21.4+).
    Sender { owner: u16, tid: u32, resume: bool },
}

/// A download of a file kept on its sender's PC, under way: the sender
/// streams it to the room, which passes it on to `to`.
struct Relay {
    aid: u32,
    owner: u16,
    to: SyncSender<Out>,
    size: u64,
    got: u64,
}

struct TextChannel {
    id: u16,
    /// Its permanent id in a saved room (32 hex digits; empty otherwise), so
    /// saved history knows which channel a message was in.
    uid: String,
    name: String,
    topic: String,
    history: VecDeque<Value>,
    /// Disappearing messages: each new message goes after this many seconds (0: off).
    ttl: u64,
}

/// DMs between two members (sealed with their pair key; the room can't read them).
#[derive(Default)]
struct Dm {
    history: VecDeque<Value>,
    ttl: u64,
}

/// Where a message goes: a text channel, or the DMs of two members (lower id first).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Channel(u16),
    Dm(u16, u16),
}

pub(crate) struct Room {
    name: String,
    members: Vec<Member>,
    /// Voice channels: id and name. Never empty; [`GENERAL`] is always there.
    channels: Vec<(u16, String)>,
    next_channel: u16,
    /// Text channels: [`TEXT_GENERAL`] (`#general`) is always there.
    text_channels: Vec<TextChannel>,
    next_text_channel: u16,
    /// The room's UDP media tunnel: `(udp_port, kc-voip address)` once ready.
    media_port: u16,
    media_addr: Option<String>,
    next_id: u16,
    next_msg: u64,
    attachments: HashMap<u32, Attachment>,
    next_attachment: u32,
    /// Bytes of attachments in memory (and uploads on their way).
    stored: u64,
    relays: HashMap<u32, Relay>,
    next_relay: u32,
    /// DMs, by the two members (lower id first).
    dms: HashMap<(u16, u16), Dm>,
    /// A saved room: its permanent id, its hub, and the signing key of
    /// whoever saved it first (members keep its history, see `roomhist`).
    saved: Option<Saved>,
}

/// What makes a room a saved one. The room passes it on; only members
/// (in the hub it belongs to) can do anything with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    pub id: String,
    pub hub: String,
    pub owner: String,
}

impl Saved {
    fn json(&self) -> Value {
        json!({ "id": self.id, "hub": self.hub, "owner": self.owner })
    }
}

/// For tests: runs the disappearing-messages sweep as if it were `at`.
#[cfg(test)]
pub(crate) fn expire_now(room: &mut Room, at: u64) {
    expire(room, at);
}

pub struct RoomServer {
    /// TCP port (official TailCat: chat, channels, control, file attachments).
    pub port: u16,
    /// UDP port (`kc-voip --udp`: voice, screen share video and sound).
    pub udp_port: u16,
    /// Lets the host's own connection be marked as the host. It never leaves
    /// this PC: the host connects over loopback.
    pub host_token: String,
    stop: Arc<AtomicBool>,
    pub(crate) room: Arc<Mutex<Room>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The host's proof and each member's voice key: from the OS's secure random source.
fn token() -> String {
    crate::peers::secret()
}

/// Printable, trimmed, length-capped text from a member.
pub fn clean(s: &str, max: usize) -> String {
    let s: String = s.chars().filter(|c| !c.is_control() || *c == '\n').collect();
    s.trim().chars().take(max).collect()
}

/// Discord-style text channel name: lowercase, spaces become hyphens.
pub fn clean_text_channel(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.trim().chars() {
        if c.is_control() {
            continue;
        }
        if c.is_whitespace() || c == '_' || c == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else if c.is_alphanumeric() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        }
        if out.chars().count() >= 32 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

pub fn is_image(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".png", ".apng", ".jpg", ".jpeg", ".jfif", ".gif", ".webp", ".bmp", ".avif", ".ico"].iter().any(|e| n.ends_with(e))
}

/// Videos the app's web view can play in chat.
pub fn is_video(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [".mp4", ".m4v", ".mov", ".webm", ".ogv"].iter().any(|e| n.ends_with(e))
}

/// Photos and videos: the only files the host keeps (in memory).
pub fn is_media(name: &str) -> bool {
    is_image(name) || is_video(name)
}

impl RoomServer {
    pub fn start(name: &str) -> Result<RoomServer, String> {
        RoomServer::open(name, None, None)
    }

    /// Opens a saved room again: its name, id, text channels (with their
    /// permanent ids, topics and timers) and voice channels.
    /// `port`: our fixed room port in its hub, if we have one (another port
    /// is picked if something else has it).
    pub fn start_saved(room: &crate::roomhist::SavedRoom, port: Option<u16>) -> Result<RoomServer, String> {
        RoomServer::open(&room.name, Some(room), port)
    }

    fn open(name: &str, saved: Option<&crate::roomhist::SavedRoom>, fixed: Option<u16>) -> Result<RoomServer, String> {
        // TCP listens on both 127.0.0.1 and [::1] because the official TailCat
        // tries ::1 before 127.0.0.1 when proxying to localhost:<port>.
        let (v4, v6) = match fixed.and_then(|p| crate::loopback::listen_at(p).ok()) {
            Some(l) => l,
            None => crate::loopback::listen().map_err(|e| format!("Couldn't open the room: {e}"))?,
        };
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        // UDP listens on its own 127.0.0.1 port for kc-voip --udp.
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("Couldn't open the room for voice: {e}"))?;
        let udp_port = udp.local_addr().map_err(|e| e.to_string())?.port();
        let name = clean(name, 40);
        let room = Arc::new(Mutex::new(Room {
            name: if name.is_empty() { "Hangout".into() } else { name },
            members: Vec::new(),
            channels: vec![(GENERAL, "General".into())],
            next_channel: GENERAL + 1,
            text_channels: vec![TextChannel {
                id: TEXT_GENERAL,
                uid: String::new(),
                name: "general".into(),
                topic: String::new(),
                history: VecDeque::new(),
                ttl: 0,
            }],
            next_text_channel: TEXT_GENERAL + 1,
            media_port: udp_port,
            media_addr: None,
            next_id: 1,
            next_msg: 1,
            attachments: HashMap::new(),
            next_attachment: 1,
            stored: 0,
            relays: HashMap::new(),
            next_relay: 1,
            dms: HashMap::new(),
            saved: None,
        }));
        if let Some(sr) = saved {
            let mut r = room.lock().unwrap();
            restore(&mut r, sr);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let host_token = token();
        let (ur, us) = (room.clone(), stop.clone());
        std::thread::spawn(move || serve_udp(udp, &ur, &us));
        // Disappearing messages go when their time is up.
        let (er, es) = (room.clone(), stop.clone());
        std::thread::spawn(move || {
            while !es.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(500));
                if let Ok(mut r) = er.lock() {
                    expire(&mut r, now());
                }
            }
        });
        for listener in std::iter::once(v4).chain(v6) {
            let (r, s, t) = (room.clone(), stop.clone(), host_token.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if s.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (r, t) = (r.clone(), t.clone());
                    std::thread::spawn(move || serve_member(stream, &r, &t));
                }
            });
        }
        Ok(RoomServer { port, udp_port, host_token, stop, room })
    }

    /// Publishes the room's `kc-voip --udp` address so joined members can open
    /// their UDP media tunnel for voice and screen sharing.
    /// This copy of a saved room is joining another open copy (at `code`,
    /// `host`'s): everyone here hears where to go before it closes.
    pub fn send_moved(&self, code: &str, host: &str) {
        if let Ok(r) = self.room.lock() {
            broadcast(&r, &json!({ "t": "moved", "code": code, "host": host }));
        }
    }

    /// The move waits for a quiet moment in voice (`on`), or not any more.
    pub fn send_moving(&self, host: &str, on: bool) {
        if let Ok(r) = self.room.lock() {
            broadcast(&r, &json!({ "t": "moving", "host": host, "on": on }));
        }
    }

    /// Cleanly hands a saved room over to the next eligible member when the host
    /// leaves, returning `(id, name, room_code)`. Prefers members who have saved
    /// the hub and published a fixed room address, then any member who saved the
    /// hub, then falls back to the lowest non-host member for older clients.
    pub fn hand_over(&self) -> Option<(u16, String, String)> {
        let r = self.room.lock().ok()?;
        r.saved.as_ref()?;
        let next = r
            .members
            .iter()
            .filter(|m| !m.host && m.can_host && m.room_code.is_some())
            .min_by_key(|m| m.id)
            .or_else(|| r.members.iter().filter(|m| !m.host && m.can_host).min_by_key(|m| m.id))
            .or_else(|| r.members.iter().filter(|m| !m.host).min_by_key(|m| m.id))?;
        let code = next.room_code.clone().unwrap_or_default();
        let name = next.name.clone();
        let id = next.id;
        broadcast(&r, &json!({ "t": "handover", "to": id, "code": code, "host": name }));
        Some((id, name, code))
    }

    pub fn set_media(&self, addr: String) {
        if let Ok(mut r) = self.room.lock() {
            r.media_addr = Some(addr.clone());
            let msg = json!({ "t": "media", "port": r.media_port, "addr": addr });
            broadcast(&r, &msg);
        }
    }
}

impl Drop for RoomServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let closed = wire::json(&json!({ "t": "closed", "reason": "The host ended the room." }));
        if let Ok(mut room) = self.room.lock() {
            for m in room.members.drain(..) {
                let _ = m.tx.try_send(Out::Frame(closed.clone()));
                m.close();
            }
            // Attachments only live as long as the room.
            room.attachments.clear();
            room.relays.clear();
            room.dms.clear();
            room.stored = 0;
        }
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_millis(300));
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv6Addr::LOCALHOST, self.port)), Duration::from_millis(300));
    }
}

/// Sets up a saved room as it was: the first text channel is `#general`
/// (whatever it's called now), the first voice channel General.
fn restore(r: &mut Room, sr: &crate::roomhist::SavedRoom) {
    r.saved = Some(Saved { id: sr.id.clone(), hub: sr.hub.clone(), owner: sr.owner.clone() });
    for (i, c) in sr.chans.iter().take(MAX_TEXT_CHANNELS).enumerate() {
        let ttl = if TIMERS.contains(&c.ttl) { c.ttl } else { 0 };
        let name = clean_text_channel(&c.name);
        let tc = TextChannel { id: 0, uid: c.uid.clone(), name: if name.is_empty() { "channel".into() } else { name }, topic: clean(&c.topic, MAX_TOPIC), history: VecDeque::new(), ttl };
        if i == 0 {
            let general = &mut r.text_channels[0];
            *general = TextChannel { id: TEXT_GENERAL, ..tc };
        } else {
            let id = r.next_text_channel;
            r.next_text_channel += 1;
            r.text_channels.push(TextChannel { id, ..tc });
        }
    }
    if r.text_channels[0].uid.is_empty() {
        r.text_channels[0].uid = crate::roomhist::new_uid();
    }
    for (i, v) in sr.voice.iter().take(MAX_CHANNELS).enumerate() {
        let name = clean(v, 32);
        if name.is_empty() {
            continue;
        }
        if i == 0 {
            r.channels[0].1 = name;
        } else {
            let id = r.next_channel;
            r.next_channel += 1;
            r.channels.push((id, name));
        }
    }
}

fn send(tx: &SyncSender<Out>, bytes: Vec<u8>) {
    // A member who can't keep up loses frames rather than stalling the room.
    if let Err(TrySendError::Full(_)) = tx.try_send(Out::Frame(bytes)) {}
}

fn text_channels_json(room: &Room) -> Value {
    json!(room
        .text_channels
        .iter()
        .map(|c| {
            let mut v = json!({ "id": c.id, "name": c.name, "topic": c.topic, "ttl": c.ttl });
            if !c.uid.is_empty() {
                v["uid"] = json!(c.uid);
            }
            v
        })
        .collect::<Vec<_>>())
}

/// A timer from a member: one of [`TIMERS`], or off.
fn timer(v: &Value) -> u64 {
    v.as_u64().filter(|t| TIMERS.contains(t)).unwrap_or(0)
}

/// "5 minutes", "1 hour"...: for the chat's notes.
pub fn timer_text(ttl: u64) -> String {
    match ttl {
        30 => "30 seconds".into(),
        300 => "5 minutes".into(),
        3600 => "1 hour".into(),
        86_400 => "24 hours".into(),
        604_800 => "7 days".into(),
        t => format!("{t} seconds"),
    }
}

/// Where member `me` sends `msg`: the DMs with "dm" (someone still here),
/// otherwise a text channel ("channel", or `#general`).
fn target(room: &Room, me: u16, msg: &Value) -> Option<Target> {
    if let Some(to) = msg["dm"].as_u64().map(|t| t as u16) {
        if to == me || !room.members.iter().any(|m| m.id == to) {
            return None;
        }
        return Some(Target::Dm(me.min(to), me.max(to)));
    }
    Some(Target::Channel(resolve_text_channel(room, msg["channel"].as_u64())))
}

fn history_mut(room: &mut Room, t: Target) -> Option<&mut VecDeque<Value>> {
    match t {
        Target::Channel(ch) => room.text_channels.iter_mut().find(|c| c.id == ch).map(|c| &mut c.history),
        Target::Dm(a, b) => Some(&mut room.dms.entry((a, b)).or_default().history),
    }
}

fn history(room: &Room, t: Target) -> Option<&VecDeque<Value>> {
    match t {
        Target::Channel(ch) => room.text_channels.iter().find(|c| c.id == ch).map(|c| &c.history),
        Target::Dm(a, b) => room.dms.get(&(a, b)).map(|d| &d.history),
    }
}

fn ttl_of(room: &Room, t: Target) -> u64 {
    match t {
        Target::Channel(ch) => room.text_channels.iter().find(|c| c.id == ch).map_or(0, |c| c.ttl),
        Target::Dm(a, b) => room.dms.get(&(a, b)).map_or(0, |d| d.ttl),
    }
}

/// Says where a message is: its channel, or (for DMs) the other member,
/// which depends on who's reading.
fn place(msg: &mut Value, t: Target, reader: u16) {
    match t {
        Target::Channel(ch) => msg["channel"] = json!(ch),
        Target::Dm(a, b) => msg["dm"] = json!(if reader == a { b } else { a }),
    }
}

/// Sends `msg` to everyone it's for: the whole room, or the two in a DM.
fn deliver(room: &Room, t: Target, msg: &Value) {
    match t {
        Target::Channel(_) => {
            let mut m = msg.clone();
            place(&mut m, t, 0);
            broadcast(room, &m);
        }
        Target::Dm(a, b) => {
            for o in room.members.iter().filter(|o| o.id == a || o.id == b) {
                let mut m = msg.clone();
                place(&mut m, t, o.id);
                send(&o.tx, wire::json(&m));
            }
        }
    }
}

/// Frees what a message kept in the host's memory (its photo or video).
fn drop_files(room: &mut Room, msg: &Value) {
    if let Some(aid) = msg["file"]["aid"].as_u64() {
        if let Some(a) = room.attachments.remove(&(aid as u32)) {
            if matches!(a.data, Held::Memory(_)) {
                room.stored = room.stored.saturating_sub(a.size);
            }
        }
    }
}

/// Removes every message whose time is up, everywhere, and tells whoever had it.
fn expire(room: &mut Room, now: u64) {
    let due = |m: &Value| m["expires"].as_u64().is_some_and(|e| e <= now);
    let mut gone: Vec<(Target, Value)> = Vec::new();
    for c in room.text_channels.iter_mut() {
        if c.history.iter().any(due) {
            let t = Target::Channel(c.id);
            gone.extend(c.history.iter().filter(|m| due(m)).map(|m| (t, m.clone())));
            c.history.retain(|m| !due(m));
        }
    }
    for (&(a, b), d) in room.dms.iter_mut() {
        if d.history.iter().any(due) {
            let t = Target::Dm(a, b);
            gone.extend(d.history.iter().filter(|m| due(m)).map(|m| (t, m.clone())));
            d.history.retain(|m| !due(m));
        }
    }
    for (t, m) in gone {
        drop_files(room, &m);
        deliver(room, t, &json!({ "t": "chat.delete", "id": m["id"], "expired": true }));
    }
}

fn media_json(room: &Room) -> Value {
    match &room.media_addr {
        Some(addr) => json!({ "port": room.media_port, "addr": addr }),
        None => Value::Null,
    }
}

fn all_history(room: &Room) -> Vec<Value> {
    let mut out = Vec::new();
    for tc in &room.text_channels {
        out.extend(tc.history.iter().cloned().map(|mut m| {
            place(&mut m, Target::Channel(tc.id), 0);
            m
        }));
    }
    out.sort_by_key(|m| m["id"].as_u64().unwrap_or(0));
    out
}

fn resolve_text_channel(room: &Room, wanted: Option<u64>) -> u16 {
    if let Some(cid) = wanted.map(|c| c as u16) {
        if room.text_channels.iter().any(|c| c.id == cid) {
            return cid;
        }
    }
    TEXT_GENERAL
}

fn members_json(room: &Room) -> Value {
    json!({
        "t": "members",
        "room": room.name,
        "members": room.members.iter().map(|m| json!({
            "id": m.id, "name": m.name, "host": m.host, "voice": m.voice,
            "muted": m.muted, "deaf": m.deaf, "smuted": m.server_muted,
            "path": m.path, "rtt": m.rtt, "screen": m.screen,
            "channel": m.channel,
            "canHost": m.can_host,
            "roomCode": m.room_code,
            "watchers": if m.screen.is_some() { room.members.iter().filter(|o| o.watches(m.id)).count() } else { 0 },
        })).collect::<Vec<_>>(),
        "channels": room.channels.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
        "textChannels": text_channels_json(room),
        "saved": room.saved.as_ref().map(Saved::json),
    })
}

fn broadcast(room: &Room, v: &Value) {
    let bytes = wire::json(v);
    for m in &room.members {
        send(&m.tx, bytes.clone());
    }
}

/// A note from the room in a channel or DM ("Bo joined the room"). The room
/// writes these itself, so they're the only messages it can read.
fn system_at(room: &mut Room, t: Target, text: String) {
    let msg = json!({ "t": "chat", "id": room.next_msg, "system": true, "text": text, "ts": now() });
    room.next_msg += 1;
    push_history(room, t, msg.clone());
    deliver(room, t, &msg);
}

fn system_in(room: &mut Room, channel: u16, text: String) {
    system_at(room, Target::Channel(channel), text);
}

fn system(room: &mut Room, text: String) {
    system_in(room, TEXT_GENERAL, text);
}

fn push_history(room: &mut Room, t: Target, msg: Value) {
    let max = if matches!(t, Target::Dm(..)) { DM_HISTORY } else { HISTORY };
    let mut dropped = None;
    if let Some(h) = history_mut(room, t) {
        if h.len() >= max {
            dropped = h.pop_front();
        }
        h.push_back(msg);
    }
    if let Some(old) = dropped {
        drop_files(room, &old);
    }
}

/// The message being replied to, if it's still there. (Its text and author
/// travel sealed with the reply: the room can't read them.)
fn reply_to(room: &Room, t: Target, reply_id: Option<u64>) -> Option<u64> {
    let rid = reply_id?;
    history(room, t)?.iter().any(|m| m["id"].as_u64() == Some(rid) && m["system"] != true).then_some(rid)
}

/// Sealed text from a member, if it's what sealed text looks like.
fn sealed(msg: &Value) -> Option<String> {
    msg["enc"].as_str().filter(|e| crate::voip::crypt::is_b64(e, MAX_SEALED)).map(str::to_string)
}

/// Asks a sharer for a key frame: always when `now` (a new viewer), otherwise
/// at most once per `KEY_RETRY`, so a struggling viewer can't flood them.
fn ask_key(room: &mut Room, sharer: u16, now: bool) {
    let Some(s) = room.members.iter_mut().find(|m| m.id == sharer && m.screen.is_some()) else { return };
    if !now && s.key_asked.is_some_and(|t| t.elapsed() < KEY_RETRY) {
        return;
    }
    s.key_asked = Some(Instant::now());
    send(&s.tx, wire::json(&json!({ "t": "keyframe" })));
}

/// The room's UDP: voice and screen video, from registered members only.
fn serve_udp(sock: UdpSocket, room: &Mutex<Room>, stop: &AtomicBool) {
    sock.set_read_timeout(Some(Duration::from_millis(500))).ok();
    let mut buf = vec![0u8; 65536];
    while !stop.load(Ordering::Relaxed) {
        // A timeout, or on Windows an ICMP "unreachable" from sending to a
        // member who has gone, reported as an error; the socket is still fine.
        let Ok((n, src)) = sock.recv_from(&mut buf) else { continue };
        if n == 0 || n > 1500 {
            continue;
        }
        let mut r = room.lock().unwrap();
        datagram(&mut r, &sock, src, &buf[..n]);
    }
}

fn datagram(r: &mut Room, sock: &UdpSocket, src: SocketAddr, d: &[u8]) {
    if d[0] == media::REGISTER {
        if d.len() < 4 {
            return;
        }
        let id = media::u16_at(d, 1);
        let key = &d[3..];
        let Some(m) = r.members.iter_mut().find(|m| m.id == id && !m.key.is_empty() && m.key.as_bytes() == key) else { return };
        m.udp = Some(src);
        // An address belongs to one member at a time.
        for o in r.members.iter_mut().filter(|o| o.id != id && o.udp == Some(src)) {
            o.udp = None;
        }
        let _ = sock.send_to(&[media::REGISTERED], src);
        return;
    }
    // Everything else only from a registered address.
    let Some(me) = r.members.iter().position(|m| m.udp == Some(src)) else { return };
    let id = r.members[me].id;
    match d[0] {
        media::VOICE if d.len() > 5 => {
            let m = &r.members[me];
            if !m.voice || m.muted || m.server_muted {
                return;
            }
            let mut out = Vec::with_capacity(d.len() + 2);
            out.push(media::VOICE);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&d[1..]);
            let ch = m.channel;
            for o in r.members.iter().filter(|o| o.id != id && o.voice && !o.deaf && o.channel == ch) {
                if let Some(a) = o.udp {
                    let _ = sock.send_to(&out, a);
                }
            }
        }
        media::VIDEO => relay_video(r, sock, me, d),
        // A share's sound: to the members watching it who aren't deafened.
        media::SHARE_AUDIO if d.len() > 5 => {
            if r.members[me].screen.is_none() {
                return;
            }
            let mut out = Vec::with_capacity(d.len() + 2);
            out.push(media::SHARE_AUDIO);
            out.extend_from_slice(&id.to_be_bytes());
            out.extend_from_slice(&d[1..]);
            for o in r.members.iter().filter(|o| o.watches(id) && !o.deaf) {
                if let Some(a) = o.udp {
                    let _ = sock.send_to(&out, a);
                }
            }
        }
        media::NACK if d.len() >= 7 => {
            let sharer = media::u16_at(d, 1);
            let frame = media::u32_at(d, 3);
            let Some(to) = r.members[me].udp.filter(|_| r.members[me].watches(sharer)) else { return };
            let Some(s) = r.members.iter().find(|m| m.id == sharer) else { return };
            let Some(f) = s.video.frames.iter().find(|f| f.frame == frame) else { return };
            let wanted: Vec<usize> = d[7..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as usize).collect();
            if wanted.is_empty() {
                for p in f.pieces.iter().flatten() {
                    let _ = sock.send_to(p, to);
                }
            } else {
                for p in wanted.into_iter().filter_map(|i| f.pieces.get(i)).flatten() {
                    let _ = sock.send_to(p, to);
                }
            }
        }
        media::REPORT if d.len() >= 11 => {
            let sharer = media::u16_at(d, 1);
            if !r.members[me].watches(sharer) {
                return;
            }
            // How this watcher is doing decides what they're sent.
            if let Some((_, report)) = media::Report::decode(d).filter(|_| r.members[me].layers) {
                r.members[me].thin.entry(sharer).or_default().report(&report);
            }
            if let Some(a) = r.members.iter().find(|m| m.id == sharer && m.screen.is_some()).and_then(|m| m.udp) {
                let mut out = d[..11].to_vec();
                out[1..3].copy_from_slice(&id.to_be_bytes());
                let _ = sock.send_to(&out, a);
            }
        }
        _ => {}
    }
}

/// One piece of a member's screen share: to each member watching it, and into
/// the buffer for resending.
fn relay_video(room: &mut Room, sock: &UdpSocket, me: usize, d: &[u8]) {
    if room.members[me].screen.is_none() {
        return;
    }
    let Some((frame, idx, count)) = media::video_head(d) else { return };
    let (key, layer) = media::video_layer(d);
    let id = room.members[me].id;
    let mut out = Vec::with_capacity(d.len() + 2);
    out.push(media::VIDEO);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&d[1..]);
    for o in room.members.iter_mut().filter(|o| o.watches(id)) {
        // Only the layers this watcher keeps up with.
        if o.layers && !o.thin.entry(id).or_default().pass(frame, key, layer) {
            continue;
        }
        if let Some(a) = o.udp {
            let _ = sock.send_to(&out, a);
        }
    }
    room.members[me].video.keep(frame, idx, count, &out);
}

/// An attachment on its way up from a member, gathered in memory.
struct Upload {
    data: Vec<u8>,
    name: String,
    size: u64,
}

/// A chunk of an upload. Gathered outside the room lock.
fn file_chunk(room: &Mutex<Room>, uploads: &mut HashMap<u32, Upload>, body: &[u8], reply: &SyncSender<Out>) {
    if body.len() < 4 {
        return;
    }
    let tid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    let Some(u) = uploads.get_mut(&tid) else { return };
    if (u.data.len() + body.len() - 4) as u64 > u.size {
        let u = uploads.remove(&tid).unwrap();
        if let Ok(mut r) = room.lock() {
            r.stored = r.stored.saturating_sub(u.size);
        }
        send(reply, wire::json(&json!({ "t": "attach.err", "tid": tid, "error": "The file was bigger than it said." })));
        return;
    }
    u.data.extend_from_slice(&body[4..]);
}

/// Uploads cut off when their connection closed.
fn drop_uploads(room: &Mutex<Room>, uploads: HashMap<u32, Upload>) {
    let size: u64 = uploads.values().map(|u| u.size).sum();
    if let Ok(mut r) = room.lock() {
        r.stored = r.stored.saturating_sub(size);
    }
}

/// A chunk of a file kept on its sender's PC, from member `me` on its way
/// to whoever is downloading it. Passed on outside the room lock, waiting for
/// room in the downloader's queue, so a slow downloader slows the sender
/// rather than losing pieces.
fn relay_chunk(room: &Mutex<Room>, me: u16, body: &[u8], reply: &SyncSender<Out>) {
    if body.len() < 4 {
        return;
    }
    let rid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    let (to, aid) = {
        let mut r = room.lock().unwrap();
        let Some(rl) = r.relays.get_mut(&rid).filter(|rl| rl.owner == me) else { return };
        rl.got += (body.len() - 4) as u64;
        if rl.got > rl.size {
            // More than it said: the downloader sees it cut short.
            let rl = r.relays.remove(&rid).unwrap();
            finish_relay(rl);
            send(reply, wire::json(&json!({ "t": "attach.cancel", "rid": rid })));
            return;
        }
        (rl.to.clone(), rl.aid)
    };
    if to.send(Out::Frame(wire::binary(wire::FILE, &aid.to_be_bytes(), &body[4..]))).is_err() {
        // The downloader left: the sender can stop.
        room.lock().unwrap().relays.remove(&rid);
        send(reply, wire::json(&json!({ "t": "attach.cancel", "rid": rid })));
    }
}

/// Tells the downloader a relayed file is over. Complete if every byte came;
/// otherwise their app reports it as cut short.
fn finish_relay(rl: Relay) {
    let done = wire::json(&json!({ "t": "attach.done", "aid": rl.aid }));
    // Behind the chunks already queued, without holding up the caller.
    std::thread::spawn(move || {
        let _ = rl.to.send(Out::Frame(done));
    });
}

/// Member `id` has left: the files they kept on their PC go with them.
fn forget_member_files(r: &mut Room, id: u16) {
    r.attachments.retain(|_, a| !matches!(a.data, Held::Sender { owner, .. } if owner == id));
    let gone: Vec<u32> = r.relays.iter().filter(|(_, rl)| rl.owner == id).map(|(rid, _)| *rid).collect();
    for rid in gone {
        if let Some(rl) = r.relays.remove(&rid) {
            finish_relay(rl);
        }
    }
}

/// Member `id` has left: their DMs go (nobody could read them any more).
fn forget_dms(r: &mut Room, id: u16) {
    let gone: Vec<(u16, u16)> = r.dms.keys().filter(|(a, b)| *a == id || *b == id).copied().collect();
    for k in gone {
        if let Some(d) = r.dms.remove(&k) {
            for m in &d.history {
                drop_files(r, m);
            }
        }
    }
}

/// attach.begin / attach.end / attach.get from member `me`. Replies about an
/// upload go back on the connection it came on (`reply`); a download is
/// streamed on the member's files connection.
fn attachment(r: &mut Room, me: usize, msg: &Value, uploads: &mut HashMap<u32, Upload>, reply: &SyncSender<Out>) {
    let id = r.members[me].id;
    match msg["t"].as_str().unwrap_or("") {
        "attach.begin" => {
            let tid = msg["tid"].as_u64().unwrap_or(0) as u32;
            let size = msg["size"].as_u64().unwrap_or(0);
            let name = clean(msg["name"].as_str().unwrap_or("file"), 120);
            let err = if size == 0 {
                Some("That file is empty.".to_string())
            } else if !is_media(&name) {
                // Older apps send small files of every kind this way.
                Some("The host only keeps photos and videos now. Update Portside (the Launcher can do it) to send other files.".to_string())
            } else if size > MAX_ATTACHMENT {
                Some(format!("Photos and videos up to {} MB can be sent in chat.", MAX_ATTACHMENT / 1024 / 1024))
            } else if r.stored + size > MAX_ROOM_FILES {
                Some("This room has no room left for attachments.".to_string())
            } else {
                None
            };
            if let Some(error) = err {
                send(reply, wire::json(&json!({ "t": "attach.err", "tid": tid, "error": error })));
                return;
            }
            let mut data = Vec::new();
            if data.try_reserve_exact(size as usize).is_err() {
                send(reply, wire::json(&json!({ "t": "attach.err", "tid": tid, "error": "The host doesn't have the memory for that file." })));
                return;
            }
            r.stored += size;
            uploads.insert(tid, Upload { data, name, size });
        }
        "attach.offer" => {
            // Too big to keep in the host's memory: it stays on the sender's
            // PC, and only its name and size are posted.
            let tid = msg["tid"].as_u64().unwrap_or(0) as u32;
            let size = msg["size"].as_u64().unwrap_or(0);
            let name = clean(msg["name"].as_str().unwrap_or("file"), 120);
            let offers = r.attachments.values().filter(|a| matches!(a.data, Held::Sender { .. })).count();
            let err = if size == 0 {
                Some("That file is empty.")
            } else if offers >= MAX_OFFERS {
                Some("This room has too many large files waiting to be downloaded.")
            } else {
                None
            };
            if let Some(error) = err {
                send(reply, wire::json(&json!({ "t": "attach.err", "tid": tid, "error": error })));
                return;
            }
            let resume = msg["resume"] == true;
            post_attachment(r, me, msg, Held::Sender { owner: id, tid, resume }, name, size);
            send(reply, wire::json(&json!({ "t": "attach.ok", "tid": tid })));
        }
        "attach.end" => {
            let tid = msg["tid"].as_u64().unwrap_or(0) as u32;
            let Some(u) = uploads.remove(&tid) else { return };
            if u.data.len() as u64 != u.size {
                r.stored = r.stored.saturating_sub(u.size);
                send(reply, wire::json(&json!({ "t": "attach.err", "tid": tid, "error": "The upload was cut short." })));
                return;
            }
            post_attachment(r, me, msg, Held::Memory(Arc::new(u.data)), u.name, u.size);
            send(reply, wire::json(&json!({ "t": "attach.ok", "tid": tid })));
        }
        "attach.get" => {
            let aid = msg["aid"].as_u64().unwrap_or(0) as u32;
            let out = r.members[me].files();
            let Some(a) = r.attachments.get(&aid) else {
                send(&out, wire::json(&json!({ "t": "attach.missing", "aid": aid })));
                return;
            };
            let (name, size) = (a.name.clone(), a.size);
            // A download carrying on (0.21.4+): "from" is how many whole
            // sealed blocks the member already has. Started over if the file
            // can't be sent from part way (an older sender's Portside).
            let can_resume = match &a.data {
                Held::Memory(_) => true,
                Held::Sender { resume, .. } => *resume,
            };
            let mut from = msg["from"].as_u64().unwrap_or(0);
            let skip = from.checked_mul(super::crypt::SEALED_BLOCK).filter(|s| can_resume && *s < size).unwrap_or(0);
            if skip == 0 {
                from = 0;
            }
            let mut start = json!({ "t": "attach.start", "aid": aid, "name": name, "size": size });
            if from > 0 {
                start["from"] = json!(from);
            }
            match &a.data {
                Held::Memory(data) => {
                    let data = data.clone();
                    // Streamed from its own thread, waiting on the member's queue
                    // rather than dropping chunks the way voice does.
                    std::thread::spawn(move || {
                        if out.send(Out::Frame(wire::json(&start))).is_err() {
                            return;
                        }
                        for chunk in data[skip as usize..].chunks(wire::FILE_CHUNK) {
                            if out.send(Out::Frame(wire::binary(wire::FILE, &aid.to_be_bytes(), chunk))).is_err() {
                                return;
                            }
                        }
                        let _ = out.send(Out::Frame(wire::json(&json!({ "t": "attach.done", "aid": aid }))));
                    });
                }
                &Held::Sender { owner, tid, .. } => {
                    // Ask the sender's PC for it; the room passes it on.
                    let Some(sender) = r.members.iter().find(|m| m.id == owner).map(Member::files) else {
                        send(&out, wire::json(&json!({ "t": "attach.missing", "aid": aid, "error": "The sender left, so that file is gone." })));
                        return;
                    };
                    let rid = r.next_relay;
                    r.next_relay = r.next_relay.wrapping_add(1).max(1);
                    send(&out, wire::json(&start));
                    r.relays.insert(rid, Relay { aid, owner, to: out, size: size - skip, got: 0 });
                    let mut pull = json!({ "t": "attach.pull", "tid": tid, "rid": rid });
                    if from > 0 {
                        pull["from"] = json!(from);
                    }
                    send(&sender, wire::json(&pull));
                }
            }
        }
        "attach.push.done" | "attach.push.err" => {
            // The sender has sent all of a relayed file, or couldn't.
            let rid = msg["rid"].as_u64().unwrap_or(0) as u32;
            if r.relays.get(&rid).is_some_and(|rl| rl.owner == id) {
                finish_relay(r.relays.remove(&rid).unwrap());
            }
        }
        _ => {}
    }
}

/// Posts a new attachment in chat from member `me`, with the (sealed) text,
/// reply and file details that came with it.
fn post_attachment(r: &mut Room, me: usize, msg: &Value, data: Held, fname: String, size: u64) {
    let id = r.members[me].id;
    let Some(t) = target(r, id, msg) else { return };
    let aid = r.next_attachment;
    r.next_attachment += 1;
    let on_sender = matches!(data, Held::Sender { .. });
    r.attachments.insert(aid, Attachment { data, name: fname.clone(), size });
    let name = r.members[me].name.clone();
    let mut file = json!({ "aid": aid, "name": fname, "size": size, "image": is_image(&fname), "video": is_video(&fname) });
    if on_sender {
        file["onSender"] = json!(true);
    }
    let mut out = json!({ "t": "chat", "id": r.next_msg, "from": id, "name": name, "ts": now(), "file": file });
    if let Some(enc) = sealed(msg) {
        out["enc"] = json!(enc);
    }
    if let Some(rid) = reply_to(r, t, msg["replyTo"].as_u64()) {
        out["replyTo"] = json!(rid);
    }
    let ttl = ttl_of(r, t);
    if ttl > 0 {
        out["expires"] = json!(now() + ttl);
    }
    r.next_msg += 1;
    push_history(r, t, out.clone());
    deliver(r, t, &out);
}

fn serve_member(stream: TcpStream, room: &Arc<Mutex<Room>>, host_token: &str) {
    let mut reader = stream;
    reader.set_read_timeout(Some(Duration::from_secs(30))).ok();
    reader.set_nodelay(true).ok();

    // The first frame must be a hello with a name, or a side connection.
    let Ok((wire::JSON, body)) = wire::read(&mut reader) else { return };
    let Ok(hello) = serde_json::from_slice::<Value>(&body) else { return };
    if hello["t"] == "channel" {
        return serve_side(reader, &hello, room);
    }
    // A moment's look from someone opening a saved room: is this it, and
    // how many are in it? (Nothing else about the room.)
    if hello["t"] == "peek" {
        let peeked = {
            let r = room.lock().unwrap();
            let host = r.members.iter().find(|m| m.host).map(|m| m.name.clone()).unwrap_or_default();
            let saved = r.saved.as_ref().map(|s| json!({ "id": s.id, "hub": s.hub }));
            json!({ "t": "peeked", "v": PROTOCOL, "saved": saved, "members": r.members.len(), "host": host })
        };
        let _ = reader.write_all(&wire::json(&peeked));
        return;
    }
    if hello["t"] != "hello" {
        return;
    }
    // From protocol 6 everything a member sends is sealed end to end, so
    // each member brings the public keys the others seal it with.
    let (ex, ek) = (hello["e2e"]["x"].as_str().unwrap_or(""), hello["e2e"]["k"].as_str().unwrap_or(""));
    let keys_ok = crate::voip::crypt::is_b64_of(ex, crate::voip::crypt::X_LEN) && crate::voip::crypt::is_b64_of(ek, crate::voip::crypt::EK_LEN);
    let saved_room = room.lock().unwrap().saved.is_some();
    let v = hello["v"].as_u64().unwrap_or(1);
    if saved_room && keys_ok && (MIN_PROTOCOL..PROTOCOL).contains(&v) {
        let bye = json!({ "t": "closed", "reason": "This saved room needs a newer Portside (0.20.9 or later). Update it (the Launcher can do it) and join again." });
        let _ = reader.write_all(&wire::json(&bye));
        return;
    }
    if v < MIN_PROTOCOL || !keys_ok {
        let bye = json!({ "t": "closed", "reason": "This room needs a newer Portside (end-to-end encrypted rooms, 0.20.6 or later). Update it (the Launcher can do it) and join again." });
        let _ = reader.write_all(&wire::json(&bye));
        return;
    }
    let (ex, ek) = (ex.to_string(), ek.to_string());
    let Ok(writer_stream) = reader.try_clone() else { return };
    let (tx, rx) = sync_channel::<Out>(QUEUE);
    wire::writer(writer_stream, rx);

    let id = {
        let mut r = room.lock().unwrap();
        let mut name = clean(hello["name"].as_str().unwrap_or(""), MAX_NAME);
        if name.is_empty() {
            name = "Guest".into();
        }
        let base = name.clone();
        let mut n = 2;
        while r.members.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
            name = format!("{base} {n}");
            n += 1;
        }
        let id = r.next_id;
        r.next_id = r.next_id.wrapping_add(1).max(1);
        let host = hello["host"].as_str().is_some_and(|t| crate::hub::same_secret(t, host_token));
        let key = token();
        r.members.push(Member {
            id,
            name: name.clone(),
            host,
            voice: false,
            muted: false,
            deaf: false,
            server_muted: false,
            path: if host { "host".into() } else { "unknown".into() },
            rtt: None,
            screen: None,
            watching: Vec::new(),
            channel: GENERAL,
            thumb: None,
            rang: None,
            typed: None,
            key_asked: None,
            key: key.clone(),
            tx: tx.clone(),
            files_tx: None,
            udp: None,
            video: VideoBuffer::default(),
            layers: hello["layers"] == true,
            thin: HashMap::new(),
            e2e_x: ex.clone(),
            e2e_k: ek.clone(),
            can_host: false,
            room_code: None,
        });
        // Everyone else's public keys, for the newcomer to make pair keys with.
        let pubs: Vec<Value> =
            r.members.iter().filter(|m| m.id != id).map(|m| json!({ "id": m.id, "x": m.e2e_x, "k": m.e2e_k })).collect();
        // "media": the room's dedicated kc-voip --udp tunnel for voice & screen share.
        let welcome = json!({
            "t": "welcome",
            "you": id,
            "name": name,
            "room": r.name,
            "history": all_history(&r),
            "textChannels": text_channels_json(&r),
            "channels": r.channels.iter().map(|(cid, cname)| json!({ "id": cid, "name": cname })).collect::<Vec<_>>(),
            "host": host,
            "key": key,
            "udp": true,
            // Files over MAX_ATTACHMENT can be offered from the sender's PC.
            "offers": true,
            // Only photos and videos (up to MAX_ATTACHMENT) are sent to the
            // host; everything else is offered from the sender's PC.
            "mediaOnly": true,
            // Members can send each other sealed direct messages (from 0.21.2).
            "direct": true,
            "media": media_json(&r),
            // End to end: everything members send is sealed between them.
            "e2e": true,
            "pubs": pubs,
            // A saved room: members in its hub keep its history.
            "saved": r.saved.as_ref().map(Saved::json),
            "timers": TIMERS,
            "v": PROTOCOL,
        });
        send(&tx, wire::json(&welcome));
        // The newcomer's public keys, to everyone else, before they're listed.
        let pubkeys = wire::json(&json!({ "t": "e2e.pub", "id": id, "x": ex, "k": ek }));
        for m in r.members.iter().filter(|m| m.id != id) {
            send(&m.tx, pubkeys.clone());
        }
        for m in r.members.iter().filter(|m| m.screen.is_some()) {
            if let Some(img) = &m.thumb {
                send(&tx, wire::json(&json!({ "t": "thumb", "id": m.id, "img": img })));
            }
        }
        let members = members_json(&r);
        broadcast(&r, &members);
        system(&mut r, format!("{name} joined the room"));
        id
    };

    let mut uploads: HashMap<u32, Upload> = HashMap::new();
    reader.set_read_timeout(Some(IDLE)).ok();
    loop {
        let Ok((kind, body)) = wire::read(&mut reader) else { break };

        // Attachments from a member without a files connection.
        if kind == wire::FILE {
            file_chunk(room, &mut uploads, &body, &tx);
            continue;
        }
        if kind == wire::RELAY {
            relay_chunk(room, id, &body, &tx);
            continue;
        }

        let mut r = room.lock().unwrap();
        let Some(me) = r.members.iter().position(|m| m.id == id) else { break };
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else { continue };
        match msg["t"].as_str().unwrap_or("") {
            "chat" => {
                // Sealed by the sender; the room only sees that it's there.
                let Some(enc) = sealed(&msg) else { continue };
                let Some(t) = target(&r, id, &msg) else { continue };
                let name = r.members[me].name.clone();
                let mut out = json!({ "t": "chat", "id": r.next_msg, "from": id, "name": name, "enc": enc, "ts": now() });
                if let Some(rid) = reply_to(&r, t, msg["replyTo"].as_u64()) {
                    out["replyTo"] = json!(rid);
                }
                let ttl = ttl_of(&r, t);
                if ttl > 0 {
                    out["expires"] = json!(now() + ttl);
                }
                r.next_msg += 1;
                push_history(&mut r, t, out.clone());
                deliver(&r, t, &out);
            }
            "chat.edit" => {
                let Some(t) = target(&r, id, &msg) else { continue };
                let mid = msg["id"].as_u64().unwrap_or(0);
                let Some(enc) = sealed(&msg) else { continue };
                let Some(h) = history_mut(&mut r, t) else { continue };
                let Some(m) = h.iter_mut().find(|m| m["id"].as_u64() == Some(mid) && m["system"] != true) else { continue };
                if m["from"].as_u64() != Some(id as u64) {
                    continue;
                }
                m["enc"] = json!(enc);
                m["edited"] = json!(true);
                deliver(&r, t, &json!({ "t": "chat.edit", "id": mid, "from": id, "enc": enc }));
            }
            "chat.delete" => {
                let Some(t) = target(&r, id, &msg) else { continue };
                let mid = msg["id"].as_u64().unwrap_or(0);
                // The host can delete in channels, not in other people's DMs.
                let is_host = r.members[me].host && matches!(t, Target::Channel(_));
                let Some(h) = history_mut(&mut r, t) else { continue };
                let Some(pos) = h.iter().position(|m| m["id"].as_u64() == Some(mid) && m["system"] != true) else { continue };
                if !is_host && h[pos]["from"].as_u64() != Some(id as u64) {
                    continue;
                }
                let Some(old) = h.remove(pos) else { continue };
                drop_files(&mut r, &old);
                deliver(&r, t, &json!({ "t": "chat.delete", "id": mid }));
            }
            "chat.react" => {
                let Some(t) = target(&r, id, &msg) else { continue };
                let mid = msg["id"].as_u64().unwrap_or(0);
                let emoji: String = msg["emoji"].as_str().unwrap_or("").trim().chars().filter(|c| !c.is_control()).take(16).collect();
                if emoji.is_empty() {
                    continue;
                }
                let Some(h) = history_mut(&mut r, t) else { continue };
                let Some(m) = h.iter_mut().find(|m| m["id"].as_u64() == Some(mid) && m["system"] != true) else { continue };
                if !m["reactions"].is_object() {
                    m["reactions"] = json!({});
                }
                let map = m["reactions"].as_object_mut().unwrap();
                if !map.contains_key(&emoji) && map.len() >= MAX_REACTIONS {
                    continue;
                }
                let arr = map.entry(emoji.clone()).or_insert_with(|| json!([])).as_array_mut().unwrap();
                let id_val = json!(id);
                if let Some(p) = arr.iter().position(|v| v == &id_val) {
                    arr.remove(p);
                } else {
                    arr.push(id_val);
                }
                if arr.is_empty() {
                    map.remove(&emoji);
                }
                let reactions = m["reactions"].clone();
                deliver(&r, t, &json!({ "t": "chat.react", "id": mid, "reactions": reactions }));
            }
            "chat.pin" => {
                let Some(t) = target(&r, id, &msg) else { continue };
                let mid = msg["id"].as_u64().unwrap_or(0);
                let pin = msg["pin"].as_bool().unwrap_or(true);
                let actor = r.members[me].name.clone();
                let mut changed = false;
                if let Some(h) = history_mut(&mut r, t) {
                    let current_pins = h.iter().filter(|m| m["pinned"] == true).count();
                    if let Some(m) = h.iter_mut().find(|m| m["id"].as_u64() == Some(mid) && m["system"] != true) {
                        let was = m["pinned"] == true;
                        if was != pin && (!pin || current_pins < MAX_PINS) {
                            m["pinned"] = json!(pin);
                            changed = true;
                        }
                    }
                }
                if changed {
                    deliver(&r, t, &json!({ "t": "chat.pin", "id": mid, "pinned": pin }));
                    if pin {
                        system_at(&mut r, t, format!("{actor} pinned a message."));
                    }
                }
            }
            "typing" => {
                if r.members[me].typed.is_some_and(|t| t.elapsed() < TYPING_EVERY) {
                    continue;
                }
                r.members[me].typed = Some(Instant::now());
                let Some(t) = target(&r, id, &msg) else { continue };
                let name = r.members[me].name.clone();
                let mut out = json!({ "t": "typing", "id": id, "name": name });
                match t {
                    Target::Channel(ch) => {
                        out["channel"] = json!(ch);
                        let bytes = wire::json(&out);
                        for o in r.members.iter().filter(|o| o.id != id) {
                            send(&o.tx, bytes.clone());
                        }
                    }
                    Target::Dm(a, b) => {
                        let other = if a == id { b } else { a };
                        out["dm"] = json!(id);
                        if let Some(o) = r.members.iter().find(|o| o.id == other) {
                            send(&o.tx, wire::json(&out));
                        }
                    }
                }
            }
            // Sealed between two members (remote control, a Swap Folder): passed
            // to that one member only. The room can't read or change it.
            "direct" => {
                let Some(enc) = msg["enc"].as_str().filter(|e| crate::voip::crypt::is_b64(e, MAX_DIRECT)) else { continue };
                let to = msg["to"].as_u64().unwrap_or(0) as u16;
                if to == id {
                    continue;
                }
                if let Some(o) = r.members.iter().find(|o| o.id == to) {
                    send(&o.tx, wire::json(&json!({ "t": "direct", "from": id, "enc": enc })));
                }
            }
            // A DM's disappearing timer: either of the two can set it.
            "dm.timer" => {
                let Some(t @ Target::Dm(a, b)) = target(&r, id, &msg) else { continue };
                let ttl = timer(&msg["ttl"]);
                let d = r.dms.entry((a, b)).or_default();
                if d.ttl == ttl {
                    continue;
                }
                d.ttl = ttl;
                let name = r.members[me].name.clone();
                deliver(&r, t, &json!({ "t": "dm.timer", "ttl": ttl }));
                let note = if ttl == 0 {
                    format!("{name} turned off disappearing messages.")
                } else {
                    format!("{name} turned on disappearing messages: new messages go after {}.", timer_text(ttl))
                };
                system_at(&mut r, t, note);
            }
            // Pair keys and sender keys, sealed between two members: the room
            // only passes them on, saying who they're from.
            "e2e.pair" | "e2e.key" => {
                let kind = msg["t"].as_str().unwrap_or("");
                let to = msg["to"].as_u64().unwrap_or(0) as u16;
                let (field, ok) = if kind == "e2e.pair" {
                    ("ct", msg["ct"].as_str().is_some_and(|c| crate::voip::crypt::is_b64_of(c, crate::voip::crypt::CT_LEN)))
                } else {
                    ("b", msg["b"].as_str().is_some_and(|b| crate::voip::crypt::is_b64(b, MAX_KEY_MSG)))
                };
                if !ok || to == id {
                    continue;
                }
                if let Some(o) = r.members.iter().find(|o| o.id == to) {
                    send(&o.tx, wire::json(&json!({ "t": kind, "from": id, field: msg[field] })));
                }
            }
            "voice" => {
                let on = msg["on"].as_bool().unwrap_or(false);
                // From 0.15: which channel (older members: the one they're in).
                let ch = msg["channel"].as_u64().map(|c| c as u16).filter(|c| r.channels.iter().any(|(id, _)| id == c));
                let moved = ch.is_some_and(|c| c != r.members[me].channel);
                if let Some(c) = ch {
                    r.members[me].channel = c;
                }
                if r.members[me].voice != on || moved {
                    r.members[me].voice = on;
                    let members = members_json(&r);
                    broadcast(&r, &members);
                }
            }
            // Asks someone in the room to come into voice: they hear a ring.
            "ring" => {
                let target = msg["id"].as_u64().unwrap_or(0) as u16;
                if r.members[me].rang.is_some_and(|t| t.elapsed() < RING_AGAIN) || target == id {
                    continue;
                }
                r.members[me].rang = Some(Instant::now());
                let (name, ch) = (r.members[me].name.clone(), r.members[me].channel);
                if let Some(t) = r.members.iter().find(|m| m.id == target) {
                    send(&t.tx, wire::json(&json!({ "t": "ring", "from": id, "name": name, "channel": ch })));
                }
            }
            // A small picture of the sharer's screen, for everyone's tiles.
            "thumb" => {
                let img = msg["img"].as_str().unwrap_or("");
                if r.members[me].screen.is_none() || img.len() > MAX_THUMB || !img.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)) {
                    continue;
                }
                r.members[me].thumb = Some(img.to_string());
                broadcast(&r, &json!({ "t": "thumb", "id": id, "img": img }));
            }
            "mute" => {
                r.members[me].muted = msg["muted"].as_bool().unwrap_or(false);
                r.members[me].deaf = msg["deaf"].as_bool().unwrap_or(false);
                let members = members_json(&r);
                broadcast(&r, &members);
            }
            "status" => {
                if !r.members[me].host {
                    let path = match msg["path"].as_str() {
                        Some("direct") => "direct",
                        Some("relay") => "relay",
                        _ => "unknown",
                    };
                    r.members[me].path = path.into();
                    r.members[me].rtt = msg["rtt"].as_u64().map(|v| v.min(60_000) as u32);
                    let members = members_json(&r);
                    broadcast(&r, &members);
                }
            }
            "ping" => {
                let n = msg["n"].as_u64().unwrap_or(0);
                send(&r.members[me].tx, wire::json(&json!({ "t": "pong", "n": n })));
            }

            // ------------------------------------------------- screen share
            "screen" => {
                let was = r.members[me].screen.is_some();
                if msg["on"].as_bool() == Some(true) {
                    let w = msg["w"].as_u64().unwrap_or(0).min(7680);
                    let h = msg["h"].as_u64().unwrap_or(0).min(4320);
                    let fps = msg["fps"].as_u64().unwrap_or(30).clamp(1, 120);
                    let codec = clean(msg["codec"].as_str().unwrap_or(""), 40);
                    // From 0.14: whether it has sound, whether the shared
                    // window is minimized, and what's being shared.
                    let audio = msg["audio"] == true;
                    let paused = msg["paused"] == true;
                    // What's shared (a window's app) is sealed like chat (from 0.20.6).
                    let label = msg["labelEnc"].as_str().filter(|l| crate::voip::crypt::is_b64(l, MAX_LABEL_SEALED)).unwrap_or("");
                    r.members[me].screen = Some(json!({ "w": w, "h": h, "fps": fps, "codec": codec, "audio": audio, "paused": paused, "labelEnc": label }));
                    if !was {
                        let name = r.members[me].name.clone();
                        system(&mut r, format!("{name} started sharing their screen"));
                    }
                } else {
                    r.members[me].screen = None;
                    r.members[me].thumb = None;
                    r.members[me].video.clear();
                    for o in r.members.iter_mut() {
                        o.unwatch(id);
                    }
                }
                let members = members_json(&r);
                broadcast(&r, &members);
            }
            "watch" => {
                // From 0.15 "ids", several at once; before, "id" (one or none).
                let mut wanted: Vec<u16> = match msg["ids"].as_array() {
                    Some(a) => a.iter().filter_map(|v| v.as_u64()).map(|v| v as u16).collect(),
                    None => msg["id"].as_u64().map(|v| v as u16).into_iter().collect(),
                };
                wanted.retain(|t| *t != id);
                wanted.dedup();
                wanted.truncate(MAX_WATCH);
                let before = std::mem::take(&mut r.members[me].watching);
                r.members[me].thin.retain(|s, _| wanted.contains(s));
                r.members[me].watching = wanted.clone();
                // A new viewer starts from a key frame.
                for t in wanted.iter().filter(|t| !before.contains(t)) {
                    ask_key(&mut r, *t, true);
                }
                // The viewer counts changed.
                if before.len() != wanted.len() || before.iter().any(|b| !wanted.contains(b)) {
                    let members = members_json(&r);
                    broadcast(&r, &members);
                }
            }
            "keyframe" => {
                if let Some(t) = msg["id"].as_u64().map(|v| v as u16) {
                    ask_key(&mut r, t, false);
                }
            }

            "attach.begin" | "attach.end" | "attach.get" | "attach.offer" | "attach.push.done" | "attach.push.err" => {
                attachment(&mut r, me, &msg, &mut uploads, &tx)
            }

            // Saved room history between two members, sealed with their pair
            // key: the room only passes it on, saying who it's from.
            "hist" => {
                let to = msg["to"].as_u64().unwrap_or(0) as u16;
                if to == id || !msg["b"].as_str().is_some_and(|b| crate::voip::crypt::is_b64(b, MAX_HIST)) {
                    continue;
                }
                if let Some(o) = r.members.iter().find(|o| o.id == to) {
                    send(&o.tx, wire::json(&json!({ "t": "hist", "from": id, "b": msg["b"] })));
                }
            }

            // ------------------------------------------------- host controls
            "room.rename" => {
                if !r.members[me].host {
                    continue;
                }
                let name = clean(msg["name"].as_str().unwrap_or(""), 40);
                if name.is_empty() || name == r.name {
                    continue;
                }
                r.name = name;
                let members = members_json(&r);
                broadcast(&r, &members);
            }
            "tchannels" => {
                if !r.members[me].host {
                    continue;
                }
                let host_name = r.members[me].name.clone();
                match msg["action"].as_str().unwrap_or("") {
                    "add" => {
                        let name = clean_text_channel(msg["name"].as_str().unwrap_or(""));
                        if name.is_empty() || r.text_channels.len() >= MAX_TEXT_CHANNELS {
                            continue;
                        }
                        let topic = clean(msg["topic"].as_str().unwrap_or(""), MAX_TOPIC);
                        let cid = r.next_text_channel;
                        r.next_text_channel = r.next_text_channel.wrapping_add(1).max(TEXT_GENERAL + 1);
                        let ttl = timer(&msg["ttl"]);
                        let uid = if r.saved.is_some() { crate::roomhist::new_uid() } else { String::new() };
                        r.text_channels.push(TextChannel { id: cid, uid, name: name.clone(), topic, history: VecDeque::new(), ttl });
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        system(&mut r, format!("{host_name} created #{name}"));
                    }
                    "edit" => {
                        let cid = msg["channel"].as_u64().unwrap_or(0) as u16;
                        let Some(tc) = r.text_channels.iter_mut().find(|c| c.id == cid) else { continue };
                        if let Some(raw_name) = msg["name"].as_str() {
                            let name = clean_text_channel(raw_name);
                            if !name.is_empty() {
                                tc.name = name;
                            }
                        }
                        if let Some(raw_topic) = msg["topic"].as_str() {
                            tc.topic = clean(raw_topic, MAX_TOPIC);
                        }
                        // Disappearing messages: for what's posted from now on.
                        let mut note = None;
                        if !msg["ttl"].is_null() {
                            let ttl = timer(&msg["ttl"]);
                            if ttl != tc.ttl {
                                tc.ttl = ttl;
                                note = Some(if ttl == 0 {
                                    format!("{host_name} turned off disappearing messages in #{}.", tc.name)
                                } else {
                                    format!("{host_name} turned on disappearing messages in #{}: new messages go after {}.", tc.name, timer_text(ttl))
                                });
                            }
                        }
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        if let Some(n) = note {
                            system_in(&mut r, cid, n);
                        }
                    }
                    "remove" => {
                        let cid = msg["channel"].as_u64().unwrap_or(0) as u16;
                        if cid == TEXT_GENERAL {
                            continue;
                        }
                        let Some(pos) = r.text_channels.iter().position(|c| c.id == cid) else { continue };
                        let removed = r.text_channels.remove(pos);
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        system(&mut r, format!("{host_name} removed #{}", removed.name));
                    }
                    _ => {}
                }
            }
            // A saved room's other copy joined this one: channels made in it
            // while the two were apart are added (never removed or renamed).
            "chans.merge" => {
                if r.saved.is_none() {
                    continue;
                }
                let who = r.members[me].name.clone();
                let mut added = Vec::new();
                for c in msg["text"].as_array().into_iter().flatten().take(MAX_TEXT_CHANNELS) {
                    let Some(uid) = c["uid"].as_str().filter(|u| crate::roomhist::is_uid(u)) else { continue };
                    let name = clean_text_channel(c["name"].as_str().unwrap_or(""));
                    if name.is_empty() || r.text_channels.len() >= MAX_TEXT_CHANNELS || r.text_channels.iter().any(|t| t.uid == uid) {
                        continue;
                    }
                    let cid = r.next_text_channel;
                    r.next_text_channel = r.next_text_channel.wrapping_add(1).max(TEXT_GENERAL + 1);
                    let topic = clean(c["topic"].as_str().unwrap_or(""), MAX_TOPIC);
                    let ttl = timer(&c["ttl"]);
                    r.text_channels.push(TextChannel { id: cid, uid: uid.into(), name: name.clone(), topic, history: VecDeque::new(), ttl });
                    added.push(format!("#{name}"));
                }
                for v in msg["voice"].as_array().into_iter().flatten().take(MAX_CHANNELS) {
                    let name = clean(v.as_str().unwrap_or(""), 32);
                    if name.is_empty() || r.channels.len() >= MAX_CHANNELS || r.channels.iter().any(|(_, n)| n.eq_ignore_ascii_case(&name)) {
                        continue;
                    }
                    let cid = r.next_channel;
                    r.next_channel = r.next_channel.wrapping_add(1).max(GENERAL + 1);
                    r.channels.push((cid, name.clone()));
                    added.push(name);
                }
                if !added.is_empty() {
                    let members = members_json(&r);
                    broadcast(&r, &members);
                    system(&mut r, format!("{who} brought over channels from their copy of the room: {}", added.join(", ")));
                }
            }
            "channels" => {
                if !r.members[me].host {
                    continue;
                }
                let host_name = r.members[me].name.clone();
                match msg["action"].as_str().unwrap_or("") {
                    "add" => {
                        let name = clean(msg["name"].as_str().unwrap_or(""), 32);
                        if name.is_empty() || r.channels.len() >= MAX_CHANNELS {
                            continue;
                        }
                        let cid = r.next_channel;
                        r.next_channel = r.next_channel.wrapping_add(1).max(GENERAL + 1);
                        r.channels.push((cid, name.clone()));
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        system(&mut r, format!("{host_name} made the voice channel {name}"));
                    }
                    "rename" => {
                        let cid = msg["channel"].as_u64().unwrap_or(0) as u16;
                        let name = clean(msg["name"].as_str().unwrap_or(""), 32);
                        let Some(c) = r.channels.iter_mut().find(|c| c.0 == cid).filter(|_| !name.is_empty()) else { continue };
                        c.1 = name;
                        let members = members_json(&r);
                        broadcast(&r, &members);
                    }
                    // Its people go back to General.
                    "remove" => {
                        let cid = msg["channel"].as_u64().unwrap_or(0) as u16;
                        if cid == GENERAL {
                            continue;
                        }
                        let Some(pos) = r.channels.iter().position(|c| c.0 == cid) else { continue };
                        let (_, name) = r.channels.remove(pos);
                        for m in r.members.iter_mut().filter(|m| m.channel == cid) {
                            m.channel = GENERAL;
                        }
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        system(&mut r, format!("{host_name} removed the voice channel {name}"));
                    }
                    _ => {}
                }
            }
            "mod" => {
                if !r.members[me].host {
                    continue;
                }
                // Moving someone (the host too) to another voice channel.
                if msg["action"] == "move" {
                    let target = msg["id"].as_u64().unwrap_or(0) as u16;
                    let cid = msg["channel"].as_u64().unwrap_or(0) as u16;
                    let Some(cname) = r.channels.iter().find(|c| c.0 == cid).map(|c| c.1.clone()) else { continue };
                    let host_name = r.members[me].name.clone();
                    let Some(t) = r.members.iter().position(|m| m.id == target && m.channel != cid) else { continue };
                    r.members[t].channel = cid;
                    let target_name = r.members[t].name.clone();
                    if target != id {
                        let notice = format!("{host_name} moved you to {cname}.");
                        send(&r.members[t].tx, wire::json(&json!({ "t": "notice", "text": notice })));
                    }
                    let members = members_json(&r);
                    broadcast(&r, &members);
                    system(&mut r, format!("{host_name} moved {target_name} to {cname}"));
                    continue;
                }
                let target = msg["id"].as_u64().unwrap_or(0) as u16;
                let Some(t) = r.members.iter().position(|m| m.id == target && !m.host) else { continue };
                let host_name = r.members[me].name.clone();
                let target_name = r.members[t].name.clone();
                match msg["action"].as_str().unwrap_or("") {
                    "mute" | "unmute" => {
                        let on = msg["action"] == "mute";
                        if r.members[t].server_muted == on {
                            continue;
                        }
                        r.members[t].server_muted = on;
                        let notice = if on {
                            format!("{host_name} muted you for everyone. Others can't hear you until they unmute you.")
                        } else {
                            format!("{host_name} unmuted you. Everyone can hear you again.")
                        };
                        send(&r.members[t].tx, wire::json(&json!({ "t": "notice", "text": notice })));
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        let verb = if on { "muted" } else { "unmuted" };
                        system(&mut r, format!("{host_name} {verb} {target_name} for everyone"));
                    }
                    "kick" => {
                        // Removed here and now, rather than when their reader notices
                        // the closed socket (on Windows a blocked read may not wake).
                        // Anything more they send finds no member and ends their thread.
                        let m = r.members.remove(t);
                        forget_member_files(&mut r, m.id);
                        forget_dms(&mut r, m.id);
                        let bye = json!({ "t": "closed", "reason": format!("{host_name} disconnected you from the room."), "kicked": true });
                        let _ = m.tx.try_send(Out::Frame(wire::json(&bye)));
                        m.close();
                        for o in r.members.iter_mut() {
                            o.unwatch(m.id);
                        }
                        let members = members_json(&r);
                        broadcast(&r, &members);
                        system(&mut r, format!("{target_name} was disconnected by the host"));
                    }
                    _ => {}
                }
            }
            "saved.ready" => {
                if r.saved.is_none() {
                    continue;
                }
                let code = crate::hubstore::clean_room(msg["code"].as_str().unwrap_or_default());
                let code = (!code.is_empty()).then_some(code);
                if !r.members[me].can_host || r.members[me].room_code != code {
                    r.members[me].can_host = true;
                    r.members[me].room_code = code;
                    let members = members_json(&r);
                    broadcast(&r, &members);
                }
            }
            _ => {}
        }
    }

    // Gone: a closed connection, garbage or silence past IDLE. (A kicked member
    // was already removed and announced.)
    let _ = reader.shutdown(Shutdown::Both);
    drop_uploads(room, uploads);
    let mut r = room.lock().unwrap();
    if let Some(pos) = r.members.iter().position(|m| m.id == id) {
        let m = r.members.remove(pos);
        forget_member_files(&mut r, id);
        forget_dms(&mut r, id);
        m.close();
        for o in r.members.iter_mut() {
            o.unwatch(id);
        }
        let members = members_json(&r);
        broadcast(&r, &members);
        system(&mut r, format!("{} left the room", m.name));
    }
}

/// A member's files connection: attachments up and down, so a download never
/// queues in front of chat. It lasts as long as the member does.
fn serve_side(mut reader: TcpStream, hello: &Value, room: &Arc<Mutex<Room>>) {
    if hello["kind"].as_str() != Some("files") {
        return;
    }
    let id = hello["id"].as_u64().unwrap_or(0) as u16;
    let key = hello["key"].as_str().unwrap_or("");
    let Ok(writer_stream) = reader.try_clone() else { return };
    let (tx, rx) = sync_channel::<Out>(FILES_QUEUE);
    let serial = NEXT_SIDE.fetch_add(1, Ordering::Relaxed);
    {
        let mut r = room.lock().unwrap();
        let Some(m) = r.members.iter_mut().find(|m| m.id == id && !key.is_empty() && m.key == key) else { return };
        // Queued before the connection is handed out, so it's the first thing sent.
        send(&tx, wire::json(&json!({ "t": "channel.ok" })));
        if let Some((_, old)) = m.files_tx.replace((serial, tx.clone())) {
            let _ = old.try_send(Out::Close);
        }
    }
    wire::writer(writer_stream, rx);

    let mut uploads: HashMap<u32, Upload> = HashMap::new();
    reader.set_read_timeout(Some(IDLE)).ok();
    loop {
        let (kind, body) = match wire::read(&mut reader) {
            Ok(f) => f,
            // Quiet is normal here (no files); the main connection decides
            // when the member is gone.
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if room.lock().unwrap().members.iter().any(|m| m.id == id) {
                    continue;
                }
                break;
            }
            Err(_) => break,
        };
        if kind == wire::FILE {
            file_chunk(room, &mut uploads, &body, &tx);
            continue;
        }
        if kind == wire::RELAY {
            relay_chunk(room, id, &body, &tx);
            continue;
        }
        let mut r = room.lock().unwrap();
        let Some(me) = r.members.iter().position(|m| m.id == id) else { break };
        if let Ok(msg) = serde_json::from_slice::<Value>(&body) {
            attachment(&mut r, me, &msg, &mut uploads, &tx);
        }
    }

    let _ = reader.shutdown(Shutdown::Both);
    drop_uploads(room, uploads);
    let _ = tx.try_send(Out::Close);
    // Back to the main connection, unless a newer files connection took over.
    let mut r = room.lock().unwrap();
    if let Some(m) = r.members.iter_mut().find(|m| m.id == id) {
        if m.files_tx.as_ref().is_some_and(|(s, _)| *s == serial) {
            m.files_tx = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean("  Bob\u{0007}  ", 32), "Bob");
        assert_eq!(clean(&"x".repeat(50), 32).len(), 32);
        assert!(is_image("Shot.PNG") && !is_image("a.zip"));
        assert!(is_video("clip.MP4") && is_media("x.webm") && !is_media("movie.mkv") && is_image("a.avif"));
    }
}
