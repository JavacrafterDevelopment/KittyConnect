//! VOIP: a Discord-style room with multiple text channels, voice channels,
//! screen sharing, and file attachments, hosted on one PC and joined through a
//! single room code.
//!
//! Transport split:
//! - **Official TailCat (TCP, `--hybrid --psk=true`)**: room control, presence,
//!   text channels (messages, replies, edits, deletes, reactions, pins, typing)
//!   and file attachments (`Role::VoipHost` / `Role::VoipJoin`).
//! - **`kc-voip --udp` (UDP, `--hybrid --psk=true`)**: voice, screen share
//!   video, screen share audio, NACKs and bitrate reports
//!   (`Role::VoipMediaHost` / `Role::VoipMediaJoin`). Its address travels
//!   inside the encrypted TCP room tunnel so users still only ever share one
//!   code.

pub mod aec;
pub mod audio;
pub mod client;
pub mod crypt;
pub mod find;
pub mod hist;
pub mod media;
pub mod moves;
pub mod server;
pub mod share_audio;
pub mod wire;

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::code::{self, Kind};
use crate::tailcat::{self, Link, Proc, Role, TcEvent};
use crate::{Log, UserEvent};

pub enum VoipEvent {
    Welcome(Value),
    Message(Value),
    Speaking(Vec<u16>),
    Level { level: f32, talking: bool },
    Failed(String),
    /// A whole frame of someone's screen share, for the page to decode.
    Video { from: u16, key: bool, ts: u64, data: Vec<u8> },
    /// How voice and video are connected: "connecting", "ok", "lost" or "failed".
    Media(&'static str),
    /// A watcher's report on our screen share.
    VideoReport { watcher: u16, report: media::Report },
    /// What can be shared natively (or why nothing can).
    Sources(Result<Vec<crate::capture::Source>, String>),
    /// News from our native screen share (its frames go straight out).
    Share(ShareNews),
    /// One of our own frames, for the page's preview.
    Preview { key: bool, ts: u64, data: Vec<u8> },
    /// A picture of a screen or window (and its app's icon), for the picker.
    Thumb { id: String, thumb: crate::capture::Thumb },
    Upload { tid: u32, name: String, sent: u64, size: u64, error: Option<String> },
    Fetching { aid: u32, got: u64, size: u64 },
    Fetched { aid: u32, result: Result<std::path::PathBuf, String>, preview: bool },
}

/// What a direct message is bound to: who sent it to whom, so the room can't
/// pass one along to anyone else or back to its sender.
pub(crate) fn direct_aad(from: u16, to: u16) -> Vec<u8> {
    let mut a = b"direct".to_vec();
    a.extend_from_slice(&from.to_be_bytes());
    a.extend_from_slice(&to.to_be_bytes());
    a
}

/// What a native share tells the app (its frames and sound don't come this way).
pub enum ShareNews {
    Started { w: u32, h: u32, fps: u32, codec: String, encoder: String, hardware: bool, audio: bool },
    Paused(bool),
    AudioFailed(String),
    Ended(String),
}

/// Numbering and layering of our outgoing screen video. Shared by the page's
/// encoder (on the main thread) and the native one (on its own thread).
#[derive(Default)]
struct VideoOut {
    /// Numbers our screen share's frames; carries on across shares, so a
    /// watcher never mistakes a new share for an old one.
    frame_no: u32,
    /// Which frame each of our frames builds on (frame-rate layers).
    chain: media::LayerChain,
    /// Our outgoing video fell behind; when we last asked for a key frame.
    gap: Option<Instant>,
}

impl VideoOut {
    /// One encoded frame, cut into datagrams and paced out to the room. When
    /// the link is backed up the frame is dropped rather than queued (so the
    /// stream stays live). Returns true when the encoder should make a key
    /// frame: a base-layer frame couldn't go out, so what follows can't be
    /// decoded until one does.
    fn send(&mut self, m: &media::Sender, key: bool, layer: u8, ts: u64, data: &[u8]) -> bool {
        if data.len() > media::MAX_PIECES * media::PIECE {
            return key;
        }
        if let Some(asked) = self.gap {
            if !key {
                // Ask again if the key frame we asked for didn't make it either.
                let again = asked.elapsed() > Duration::from_secs(1);
                if again {
                    self.gap = Some(Instant::now());
                }
                return again;
            }
        }
        // A frame whose base never went out can't be decoded: a higher layer
        // waits for its next base; the base layer needs a key frame.
        let Some(back) = self.chain.back(self.frame_no, key, layer) else {
            return layer == 0 && self.start_gap();
        };
        // A frame's number is only used once it's queued, so watchers never
        // wait for one that was never sent.
        // Sealed end to end as a whole frame, then cut into pieces.
        let data = m.seal_frame(data);
        if data.len() > media::MAX_PIECES * media::PIECE {
            return key;
        }
        if m.video(key, media::layered_pieces(self.frame_no, key, layer, back, ts, &data)) {
            self.chain.sent(self.frame_no, key, layer);
            self.frame_no = self.frame_no.wrapping_add(1);
            self.gap = None;
            return false;
        }
        // The link is backed up. A higher layer just loses this frame (and
        // what builds on it); the base layer needs a key frame.
        self.chain.lost(layer);
        layer == 0 && self.start_gap()
    }

    /// Starts waiting for a key frame. True the first time (ask the encoder).
    fn start_gap(&mut self) -> bool {
        let first = self.gap.is_none();
        if first {
            self.gap = Some(Instant::now());
        }
        first
    }

    /// A new share starts from a key frame; nothing builds on the old one.
    fn new_share(&mut self) {
        self.chain = media::LayerChain::default();
        self.gap = None;
    }
}

/// Our native screen share while it runs.
struct NativeShare {
    share: crate::capture::Share,
    /// What's shared: "screen:<n>" or "window:<n>".
    source: String,
    /// What the room was told (size, codec...), once the encoder started.
    info: Option<Value>,
    label: String,
    audio: bool,
    paused: bool,
    max: u32,
    preview: Arc<AtomicBool>,
}

/// How long "X took over the room" shows after we leave a room we hosted.
const HANDOVER_NOTICE: Duration = Duration::from_secs(30);
const CHAT_KEEP: usize = 1200;
/// How long joining a room may take before it's given up on.
const JOIN_WAIT: Duration = Duration::from_secs(45);
/// A file whose message hasn't opened yet (its sender's key hasn't come).
const NO_KEY: &str = "This file's key hasn't arrived yet. Try again in a moment.";
/// How often a sharer sends the room a new preview of their share.
const SHARE_THUMB_EVERY: Duration = Duration::from_secs(4);

/// While a native share runs: its picture, small, to the room now and then.
fn share_thumbs(id: &str, control: &crate::capture::Control, tx: &std::sync::mpsc::SyncSender<wire::Out>, sealing: &client::Sealing) {
    let ids = [id.to_string()];
    while !control.stopped() {
        crate::capture::thumbnails(&ids, false, &mut |_, t| {
            if let Some(img) = t.image {
                // Sealed end to end, like the share itself.
                let img = sealing.seal_thumb(&img);
                let _ = tx.try_send(wire::Out::Frame(wire::json(&json!({ "t": "thumb", "img": img }))));
            }
        });
        let until = Instant::now() + SHARE_THUMB_EVERY;
        while Instant::now() < until && !control.stopped() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
/// Photos up to this size are fetched into memory as soon as they're posted,
/// to show inline. Bigger photos, and videos, are fetched when clicked.
const PREVIEW_MAX: u64 = 25 * 1024 * 1024;

/// Inline image previews, by room generation and attachment id. Kept in
/// memory only, never written to disk, and dropped when the room closes.
static PREVIEWS: Mutex<std::collections::BTreeMap<(u64, u32), Arc<Vec<u8>>>> = Mutex::new(std::collections::BTreeMap::new());

/// An inline image preview of the room `gen`, for the page.
pub fn preview(gen: u64, aid: u32) -> Option<Arc<Vec<u8>>> {
    PREVIEWS.lock().unwrap_or_else(|e| e.into_inner()).get(&(gen, aid)).cloned()
}

fn keep_preview(gen: u64, aid: u32, data: Vec<u8>) {
    PREVIEWS.lock().unwrap_or_else(|e| e.into_inner()).insert((gen, aid), Arc::new(data));
}

fn forget_previews(gen: u64) {
    PREVIEWS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(g, _), _| *g != gen);
}

struct UploadState {
    tid: u32,
    name: String,
    sent: u64,
    size: u64,
    error: Option<String>,
    done: bool,
}

#[derive(Clone)]
struct DownloadState {
    st: &'static str,
    got: u64,
    size: u64,
    path: Option<std::path::PathBuf>,
    error: String,
    peers: usize,
    direct_peers: usize,
    from_peers: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Hosting,
    Joined,
}

pub struct Voip {
    gen: u64,
    mode: Mode,
    /// "off" | "starting" | "live" | "ended"
    st: &'static str,
    /// When joining started: a room that hasn't answered in [`JOIN_WAIT`] is given up on.
    joining_since: Option<Instant>,
    /// The code of a room we couldn't reach, for Try again.
    pub retry: Option<String>,
    error: String,
    pub notice: String,
    /// When a notice that stops being true goes (someone took over the room
    /// we left: once they leave too, it would wrongly say they have it).
    notice_until: Option<(Instant, String)>,
    room: String,
    my_name: String,
    my_key: String,
    me: u16,
    code: Option<String>,
    server: Option<server::RoomServer>,
    /// Official TailCat TCP tunnel (text chat, control, file attachments).
    proc: Option<Proc>,
    /// Dedicated `kc-voip --udp` tunnel (voice, screen share video & audio).
    media_proc: Option<Proc>,
    media_link: Link,
    media_error: String,
    media_addr: Option<String>,
    proxy: Option<EventLoopProxy<UserEvent>>,
    conn: Option<client::Conn>,
    engine: Option<audio::Engine>,
    meter_stop: Option<Arc<AtomicBool>>,
    members: Vec<Value>,
    chat: VecDeque<Value>,
    speaking: Vec<u16>,
    in_voice: bool,
    muted: bool,
    deaf: bool,
    voice_error: String,
    devices: String,
    input_device: Option<String>,
    output_device: Option<String>,
    input_devices: Vec<String>,
    output_devices: Vec<String>,
    /// The mic test (Settings → Voice), while it runs: the engine and its meter.
    test: Option<(audio::Engine, Arc<AtomicBool>)>,
    /// When the picked mic or speakers were last looked for, while a call
    /// is using the default because they weren't plugged in.
    device_check: Option<Instant>,
    link: Link,
    ping_n: u64,
    pings: HashMap<u64, Instant>,
    log: Log,
    is_host: bool,
    /// A message from the host to you ("muted you for everyone").
    room_notice: String,
    sharing: Option<Value>,
    /// Our outgoing screen video's numbering (both encoders).
    out: Arc<Mutex<VideoOut>>,
    /// The native share, while there is one.
    native: Option<NativeShare>,
    /// What the native picker last listed, to start one of them.
    sources: Vec<crate::capture::Source>,
    sources_error: String,
    /// The picker's previews are being made (one batch at a time).
    thumbs_busy: Arc<AtomicBool>,
    share_error: String,
    share_notice: String,
    /// The sound of the shares we're watching.
    player: Option<share_audio::Player>,
    /// Each share's volume (1 when not set) and whether we muted it; ours only.
    share_volume: HashMap<u16, f32>,
    share_muted: std::collections::HashSet<u16>,
    /// Our screen share's bitrate, following what watchers report.
    rate: Option<media::RateControl>,
    /// How voice and video are connected (see [`VoipEvent::Media`]).
    media: &'static str,
    /// The shares we're watching (up to `server::MAX_WATCH`).
    watching: Vec<u16>,
    /// The voice channel we're in, or join next.
    channel: u16,
    /// The room's voice channels, as it last listed them.
    channels: Vec<Value>,
    /// The room's text channels (`#general` and host-created channels).
    text_channels: Vec<Value>,
    /// Which text channel or DM the user is viewing (where dropped files go).
    active: client::Tgt,
    /// Each DM's disappearing timer (seconds; 0 or missing: off), by the other member.
    dm_timers: HashMap<u16, u64>,
    /// The timers the room offers.
    timers: Vec<u64>,
    next_tid: u32,
    uploads: Vec<UploadState>,
    downloads: HashMap<u32, DownloadState>,
    /// Where each download is going.
    download_dirs: HashMap<u32, std::path::PathBuf>,
    /// Downloads cut off when the room connection went, by the file's
    /// fingerprint: they carry on by themselves once back in the room.
    resume_wanted: HashMap<String, std::path::PathBuf>,
    previews: HashMap<u32, bool>,
    /// Photos and videos being fetched into memory because they were clicked
    /// (to show or play in chat).
    loads: HashMap<u32, DownloadState>,
    gains: HashMap<u16, f32>,
    /// Voice settings from the gear menu; kept for the whole run.
    audio: Arc<audio::Settings>,
    /// Saved room history: the encrypted store, and the room we're in if
    /// it's a saved one (see [`hist`]).
    pub hist: hist::Hist,
    /// Saved rooms finding each other, joining up and carrying on (see [`moves`]).
    mv: moves::Moves,
    /// The room passes sealed direct messages between two members (0.21.2+ hosts).
    direct_ok: bool,
    /// Direct messages that came (opened), for remote control and Swap Folders.
    directs: Vec<(u16, Value)>,
    /// Whether we were muted when we deafened, to put back when we undeafen.
    muted_before_deaf: bool,
    /// Our profile picture (a small JPEG, base64; empty: none). It goes to
    /// each member sealed to them alone, so the host never sees it.
    my_pic: String,
    /// Everyone else's pictures, by member id.
    pics: HashMap<u16, String>,
    /// Who has our current picture.
    pic_sent: std::collections::HashSet<u16>,
    /// The page needs the pictures again.
    pics_dirty: bool,
}

/// The longest profile picture (base64): a 96 px JPEG fits easily, and a
/// direct message carries it with room to spare.
pub const MAX_PIC: usize = 9_000;

/// A profile picture we'll show: base64 of a JPEG, not too big.
pub fn valid_pic(b64: &str) -> bool {
    b64.len() <= MAX_PIC && b64.starts_with("/9j/") && b64.len() % 4 == 0 && b64.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
}

impl Default for Voip {
    fn default() -> Self {
        Voip {
            gen: 0,
            mode: Mode::Off,
            st: "off",
            joining_since: None,
            retry: None,
            error: String::new(),
            notice: String::new(),
            notice_until: None,
            room: String::new(),
            my_name: String::new(),
            my_key: String::new(),
            me: 0,
            code: None,
            server: None,
            proc: None,
            media_proc: None,
            media_link: Link::default(),
            media_error: String::new(),
            media_addr: None,
            proxy: None,
            conn: None,
            engine: None,
            meter_stop: None,
            members: Vec::new(),
            chat: VecDeque::new(),
            speaking: Vec::new(),
            in_voice: false,
            muted: false,
            deaf: false,
            voice_error: String::new(),
            devices: String::new(),
            // The mic and speakers picked last time, remembered on this PC.
            input_device: saved_device("inputDevice"),
            output_device: saved_device("outputDevice"),
            input_devices: Vec::new(),
            output_devices: Vec::new(),
            test: None,
            device_check: None,
            link: Link::default(),
            ping_n: 0,
            pings: HashMap::new(),
            log: Log::default(),
            is_host: false,
            room_notice: String::new(),
            sharing: None,
            out: Arc::default(),
            native: None,
            sources: Vec::new(),
            sources_error: String::new(),
            thumbs_busy: Arc::default(),
            share_error: String::new(),
            share_notice: String::new(),
            player: None,
            share_volume: HashMap::new(),
            share_muted: Default::default(),
            rate: None,
            media: "off",
            watching: Vec::new(),
            channel: server::GENERAL,
            channels: Vec::new(),
            text_channels: Vec::new(),
            active: client::Tgt::Channel(server::TEXT_GENERAL),
            dm_timers: HashMap::new(),
            timers: Vec::new(),
            next_tid: 1,
            uploads: Vec::new(),
            downloads: HashMap::new(),
            download_dirs: HashMap::new(),
            resume_wanted: HashMap::new(),
            previews: HashMap::new(),
            loads: HashMap::new(),
            gains: HashMap::new(),
            audio: Arc::default(),
            hist: hist::Hist::default(),
            mv: moves::Moves::default(),
            direct_ok: false,
            directs: Vec::new(),
            muted_before_deaf: false,
            my_pic: if cfg!(test) { String::new() } else { crate::prefs::load("avatar").as_str().filter(|p| valid_pic(p)).unwrap_or("").to_string() },
            pics: HashMap::new(),
            pic_sent: Default::default(),
            pics_dirty: true,
        }
    }
}

/// A device name saved in settings.json ("voice"), if any.
fn saved_device(key: &str) -> Option<String> {
    if cfg!(test) {
        return None;
    }
    crate::prefs::load("voice")[key].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn clean_name(name: &str) -> Result<String, String> {
    let n = server::clean(name, 32);
    if n.is_empty() {
        Err("Pick your name first (top right).".into())
    } else {
        Ok(n)
    }
}

impl Voip {
    pub fn is_live(&self) -> bool {
        self.st == "live"
    }

    pub fn has_code(&self) -> bool {
        self.code.is_some()
    }

    pub fn is_host(&self) -> bool {
        self.is_host
    }

    pub fn status_error(&self) -> Option<&str> {
        if !self.error.is_empty() {
            Some(&self.error)
        } else if self.st == "ended" && !self.notice.is_empty() {
            Some(&self.notice)
        } else {
            None
        }
    }

    pub fn active_target(&self) -> client::Tgt {
        self.active
    }

    pub fn select_target(&mut self, t: client::Tgt) {
        self.active = match t {
            client::Tgt::Channel(ch) if self.text_channels.is_empty() || self.text_channels.iter().any(|c| c["id"].as_u64() == Some(ch as u64)) => t,
            client::Tgt::Dm(id) if self.members.iter().any(|m| m["id"] == id) && id != self.me => t,
            _ => client::Tgt::Channel(server::TEXT_GENERAL),
        };
    }

    fn active_channel(&self) -> u16 {
        match self.active {
            client::Tgt::Channel(c) => c,
            client::Tgt::Dm(_) => 0,
        }
    }

    fn reset(&mut self) {
        // Downloads under way carry on when we're back in this room.
        if let (Some(c), true) = (&self.conn, crate::share::resume_on()) {
            for (aid, d) in &self.downloads {
                if d.st == "downloading" {
                    if let (Some(fp), Some(dir)) = (c.file_id(*aid), self.download_dirs.get(aid)) {
                        self.resume_wanted.insert(fp, dir.clone());
                    }
                }
            }
        }
        self.download_dirs.clear();
        self.hist.leave_room();
        self.mv.reset();
        self.stop_voice();
        self.conn = None;
        self.server = None;
        self.media_proc = None;
        self.proc = None;
        self.mode = Mode::Off;
        self.code = None;
        self.joining_since = None;
        self.my_key.clear();
        self.media_addr = None;
        self.media_error.clear();
        self.media_link = Link::default();
        self.members.clear();
        self.speaking.clear();
        self.pings.clear();
        self.muted_before_deaf = false;
        if !self.pics.is_empty() || !self.pic_sent.is_empty() {
            self.pics.clear();
            self.pic_sent.clear();
            self.pics_dirty = true;
        }
        self.link = Link::default();
        forget_previews(self.gen);
        self.is_host = false;
        self.room_notice.clear();
        self.sharing = None;
        self.native = None;
        self.player = None;
        self.share_error.clear();
        self.share_notice.clear();
        self.out.lock().unwrap().new_share();
        self.rate = None;
        self.media = "off";
        self.watching.clear();
        self.channel = server::GENERAL;
        self.channels.clear();
        self.text_channels.clear();
        self.active = client::Tgt::Channel(server::TEXT_GENERAL);
        self.dm_timers.clear();
        self.timers.clear();
        self.uploads.clear();
        self.downloads.clear();
        self.previews.clear();
        self.loads.clear();
        self.gains.clear();
        self.direct_ok = false;
        self.directs.clear();
        self.gen += 1;
    }

    /// Starts a room on this PC and joins it. Text chat and file sharing are
    /// exposed via official TailCat (TCP); voice and screen sharing via
    /// `kc-voip --udp` (UDP).
    pub fn host(&mut self, room: &str, name: &str, proxy: &EventLoopProxy<UserEvent>) {
        self.mv.find = None;
        self.host_with(None, room, name, None, proxy);
    }

    /// `fixed`: our fixed address for a saved room (port, TailCat's key file,
    /// code), so whoever opens it finds it there.
    fn host_with(
        &mut self,
        saved: Option<&crate::roomhist::SavedRoom>,
        room: &str,
        name: &str,
        fixed: Option<(u16, std::path::PathBuf, String)>,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        self.reset();
        self.proxy = Some(proxy.clone());
        self.error.clear();
        self.notice.clear();
        self.chat.clear();
        self.log = Log::default();
        let name = match clean_name(name) {
            Ok(n) => n,
            Err(e) => return self.error = e,
        };
        let started = match saved {
            Some(s) => server::RoomServer::start_saved(s, fixed.as_ref().map(|f| f.0)),
            None => server::RoomServer::start(room),
        };
        let srv = match started {
            Ok(s) => s,
            Err(e) => return self.error = e,
        };
        // 1. Official TailCat TCP tunnel for text channels, room control & file attachments.
        let fixed = fixed.filter(|f| f.0 == srv.port && saved.is_some());
        let key = fixed.as_ref().map_or_else(|| "--key=new".to_string(), |f| format!("--key={}", f.1.display()));
        self.mv.fixed = fixed.map(|f| f.2);
        let tcp_args = vec!["serve".into(), key, srv.port.to_string()];
        match tailcat::spawn(Role::VoipHost, &tcp_args, proxy) {
            Ok(p) => self.proc = Some(p),
            Err(e) => return self.error = e,
        }
        // 2. Dedicated kc-voip UDP-only tunnel for voice & screen sharing.
        //    If kc-voip fails to start, keep the room open so TCP chat & files still work.
        let udp_args = vec!["serve".into(), "--udp".into(), "--key=new".into(), srv.udp_port.to_string()];
        match tailcat::spawn(Role::VoipMediaHost, &udp_args, proxy) {
            Ok(p) => {
                self.media_proc = Some(p);
                self.media = "connecting";
            }
            Err(e) => {
                self.log.push(format!("[UDP] {e}"));
                self.media_error = e;
                self.media = "failed";
            }
        }
        self.conn = Some(client::connect(
            srv.port,
            Some(srv.udp_port),
            name.clone(),
            Some(srv.host_token.clone()),
            self.audio.clone(),
            self.gen,
            proxy.clone(),
        ));
        self.server = Some(srv);
        self.my_name = name;
        self.mode = Mode::Hosting;
        self.st = "starting";
        self.refresh_devices();
    }

    /// Joins someone else's room through official TailCat (TCP) and attaches
    /// the dedicated `kc-voip --udp` media tunnel once announced by the room.
    pub fn join(&mut self, input: &str, name: &str, proxy: &EventLoopProxy<UserEvent>) {
        self.mv.find = None;
        self.reset();
        self.proxy = Some(proxy.clone());
        self.error.clear();
        self.notice.clear();
        self.chat.clear();
        self.log = Log::default();
        let name = match clean_name(name) {
            Ok(n) => n,
            Err(e) => return self.error = e,
        };
        let c = match code::parse(input) {
            Ok(c) if c.kind == Kind::Voip => c,
            Ok(c) if c.kind == Kind::File => return self.error = "That's a file share code. Paste it in the File Share tab.".into(),
            Ok(c) if c.kind == Kind::Mount => return self.error = "That's a mount code. Paste it in the Mounts tab.".into(),
            Ok(c) if c.kind == Kind::Hub => return self.error = "That's a hub code. Paste it in the Hub tab.".into(),
            Ok(_) => return self.error = "That's a port code. Ask for the room code (it starts with kitty:voip:).".into(),
            Err(e) => return self.error = e,
        };
        let local = match crate::free_port() {
            Ok(p) => p,
            Err(e) => return self.error = e,
        };
        let args = vec!["forward".into(), c.addr.clone(), format!("{local}:{}", c.ports[0])];
        match tailcat::spawn(Role::VoipJoin, &args, proxy) {
            Ok(p) => self.proc = Some(p),
            Err(e) => return self.error = e,
        }
        self.conn = Some(client::connect(local, None, name.clone(), None, self.audio.clone(), self.gen, proxy.clone()));
        self.code = Some(code::voip(c.ports[0], &c.addr));
        self.joining_since = Some(Instant::now());
        self.retry = None;
        self.my_name = name;
        self.mode = Mode::Joined;
        self.st = "starting";
        self.media = "connecting";
        self.refresh_devices();
    }

    /// Starts the joiner's `kc-voip forward --udp` tunnel and attaches the UDP
    /// voice/video socket to it once the room announces its media address over
    /// the encrypted TCP tunnel.
    fn start_join_media(&mut self, remote_port: u16, addr: String) {
        if self.mode != Mode::Joined || self.media_proc.is_some() || remote_port == 0 {
            return;
        }
        if !tailcat::has_psk(&addr) || !tailcat::is_hybrid(&addr) {
            self.media = "failed";
            self.media_error = "The room's voice/video address was missing its encryption key.".into();
            return;
        }
        let Some(proxy) = self.proxy.clone() else { return };
        let Some(conn) = &self.conn else { return };
        if self.me == 0 || self.my_key.is_empty() {
            return;
        }
        let local_udp = match UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|s| s.local_addr().map(|a| a.port())) {
            Ok(p) => p,
            Err(e) => {
                self.media = "failed";
                self.media_error = format!("Couldn't pick a local UDP port for voice: {e}");
                return;
            }
        };
        let args = vec!["forward".into(), "--udp".into(), addr.clone(), format!("{local_udp}:{remote_port}")];
        match tailcat::spawn(Role::VoipMediaJoin, &args, &proxy) {
            Ok(p) => {
                self.media_proc = Some(p);
                self.media_addr = Some(addr);
                self.media_error.clear();
                self.media = "connecting";
            }
            Err(e) => {
                self.log.push(format!("[UDP] {e}"));
                self.media = "failed";
                self.media_error = e;
                return;
            }
        }
        if let Err(e) = conn.attach_media(local_udp, self.me, self.my_key.clone(), self.gen, proxy) {
            self.media = "failed";
            self.media_error = e;
        }
    }

    /// The room's code and name while we're in it, to invite people from the Hub.
    pub fn invite_code(&self) -> Option<(String, String)> {
        let code = self.code.clone().filter(|_| self.is_live())?;
        let title = if self.room.is_empty() { "Voice room".to_string() } else { self.room.clone() };
        Some((code, title))
    }

    pub fn is_on(&self) -> bool {
        self.mode_name() != "off"
    }

    pub fn is_hosting(&self) -> bool {
        matches!(self.mode, Mode::Hosting)
    }

    fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Off => "off",
            Mode::Hosting => "host",
            Mode::Joined => "join",
        }
    }

    /// For the Connections list: the room, everyone in it, and how we reach it.
    pub fn connection(&self) -> Option<Value> {
        if !self.is_on() {
            return None;
        }
        Some(json!({
            "st": self.st,
            "retry": self.retry.is_some(),
            "mode": self.mode_name(),
            "room": self.room,
            "me": self.me,
            "members": self.members,
            "link": self.link.json(),
            "mediaLink": self.media_link.json(),
            "media": self.media,
            "mediaError": self.media_error,
        }))
    }

    fn stop_hosting(&mut self, hand_over: bool) -> Option<(String, String)> {
        if self.mode != Mode::Hosting || self.server.is_none() {
            return None;
        }
        let room_name = self.room.clone();
        let others = self.members.len() > 1;
        if hand_over && self.saved_room().is_some() {
            if let Some((_, next_name, _)) = self.server.as_ref().and_then(|s| s.hand_over()) {
                // Keep our room and TailCat alive long enough for members to
                // receive the handover notice before tearing down.
                let (server, proc, media) = (self.server.take(), self.proc.take(), self.media_proc.take());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    drop(server);
                    std::thread::sleep(Duration::from_millis(500));
                    drop(proc);
                    drop(media);
                });
                return Some((next_name, room_name));
            }
        }
        // Drop RoomServer while TailCat is still open so `"closed"` flushes to peers.
        let (server, proc, media) = (self.server.take(), self.proc.take(), self.media_proc.take());
        drop(server);
        if others {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                drop(proc);
                drop(media);
            });
        } else {
            drop(proc);
            drop(media);
        }
        None
    }

    pub fn leave(&mut self) -> bool {
        self.mv.find = None;
        self.mv.after = None;
        self.mv.following = None;
        let handed = self.stop_hosting(true);
        self.reset();
        self.st = "off";
        self.chat.clear();
        if let Some((next, room)) = handed {
            let room = if room.is_empty() { "the saved room".to_string() } else { room };
            self.notice = format!("{next} took over {room}, so everyone else stays in it.");
            self.notice_until = Some((Instant::now() + HANDOVER_NOTICE, self.notice.clone()));
            return true;
        }
        false
    }

    fn end(&mut self, why: String) {
        self.end_with(why, true);
    }

    fn end_with(&mut self, why: String, allow_follow: bool) {
        if allow_follow && self.st == "starting" {
            if let Some(f) = self.mv.following.take() {
                let opened = self.hist.take_opened();
                self.reset();
                self.st = "ended";
                self.follow(f.room, opened, false, f.voice);
                return;
            }
        }
        // A saved room kept here carries on, at whoever's next in line.
        let follow = if allow_follow { self.plan_follow() } else { None };
        self.reset();
        self.st = "ended";
        self.notice = why;
        if let Some((room, opened, next, voice)) = follow {
            self.follow(room, opened, next, voice);
        }
    }

    // --------------------------------------------------- direct messages

    /// Sends `payload` sealed to one member only (remote control, Swap
    /// Folders). False if it can't go: no room, an older host, or no pair key yet.
    pub fn direct(&self, to: u16, payload: &Value) -> bool {
        let Some(c) = self.conn.as_ref().filter(|_| self.direct_ok && self.is_live()) else { return false };
        let plain = serde_json::to_vec(payload).unwrap_or_default();
        let Some(enc) = c.sealing.crypt.seal_dm(to, &direct_aad(self.me, to), &plain) else { return false };
        c.send(json!({ "t": "direct", "to": to, "enc": enc }));
        true
    }

    /// The direct messages that came since last asked.
    pub fn take_directs(&mut self) -> Vec<(u16, Value)> {
        std::mem::take(&mut self.directs)
    }

    /// Whether the room passes direct messages (its host has 0.21.2 or newer).
    pub fn direct_ok(&self) -> bool {
        self.direct_ok
    }

    /// Our id in the room (0 when not in one).
    pub fn me(&self) -> u16 {
        self.me
    }

    /// A member's name, if they're in the room.
    pub fn member_name(&self, id: u16) -> Option<String> {
        self.members.iter().find(|m| m["id"] == id).map(|m| m["name"].as_str().unwrap_or("Someone").to_string())
    }

    /// Whether a member is sharing their screen (any kind).
    pub fn member_sharing(&self, id: u16) -> bool {
        self.members.iter().any(|m| m["id"] == id && !m["screen"].is_null())
    }

    /// Our native share's source while it's going: "screen:<n>" or "window:<n>".
    /// (A share from the page's own picker isn't one: None, and `sharing_any` says so.)
    pub fn native_source(&self) -> Option<&str> {
        self.native.as_ref().map(|n| n.source.as_str())
    }

    pub fn sharing_any(&self) -> bool {
        self.native.is_some() || self.sharing.is_some()
    }

    /// The shares we're watching.
    pub fn watching(&self) -> &[u16] {
        &self.watching
    }

    // --------------------------------------------------- Discord chat & rooms

    /// What goes sealed with a reply: who and what it answers, from our copy
    /// (the room can't read the original to quote it).
    fn reply_payload(&self, payload: &mut Value, reply_to: Option<u64>) {
        let Some(orig) = reply_to.and_then(|rid| self.chat.iter().find(|m| m["id"].as_u64() == Some(rid) && m["system"] != true)) else { return };
        let text = orig["text"].as_str().unwrap_or("");
        payload["replyAuthor"] = orig["name"].clone();
        payload["replyText"] = json!(if !text.is_empty() {
            server::clean(text, 120)
        } else if let Some(f) = orig["file"]["name"].as_str() {
            format!("Attachment: {f}")
        } else {
            "Message".into()
        });
    }

    /// In a saved room: the signed record that goes sealed with a new
    /// message, so members keeping its history can save it. Never for DMs or
    /// channels with disappearing messages on.
    fn hist_record(&mut self, to: client::Tgt, text: &str, file: &str, reply_to: Option<u64>) -> Option<Value> {
        let client::Tgt::Channel(ch) = to else { return None };
        let tc = self.text_channels.iter().find(|c| c["id"].as_u64() == Some(ch as u64))?;
        if tc["ttl"].as_u64().unwrap_or(0) > 0 {
            return None;
        }
        let chan = hist::Hist::chan_uid(&self.text_channels, ch)?;
        // What it replies to, by its permanent id; a file's name never goes in.
        let reply = reply_to.and_then(|rid| self.chat.iter().find(|m| m["id"].as_u64() == Some(rid))).and_then(|o| {
            let uid = o["uid"].as_str()?.to_string();
            let t = o["text"].as_str().unwrap_or("");
            let quote = if !t.is_empty() { server::clean(t, 120) } else if !o["file"].is_null() { "Attachment".into() } else { "Message".into() };
            Some((uid, o["name"].as_str().unwrap_or("").to_string(), quote))
        });
        let name = self.my_name.clone();
        self.hist.sign_msg(&chan, &name, text, file, reply)
    }

    /// Sends a message, sealed end to end, to a text channel or a DM.
    pub fn chat(&mut self, to: client::Tgt, text: &str, reply_to: Option<u64>) {
        let text = server::clean(text, 2000);
        if text.is_empty() {
            return;
        }
        let mut payload = json!({ "text": text });
        self.reply_payload(&mut payload, reply_to);
        if let Some(h) = self.hist_record(to, &text, "", reply_to) {
            payload["h"] = h;
        }
        let Some(c) = &self.conn else { return };
        let Some(enc) = c.sealing.seal_chat(to, &payload) else {
            self.room_notice = "Still setting up encryption with them. Try again in a moment.".into();
            return;
        };
        let mut msg = json!({ "t": "chat", "enc": enc });
        to.put(&mut msg);
        if let Some(rid) = reply_to {
            msg["replyTo"] = json!(rid);
        }
        c.send(msg);
    }

    pub fn edit_chat(&mut self, to: client::Tgt, id: u64, text: &str) {
        if let Some(c) = &self.conn {
            let text = server::clean(text, 2000);
            // Keep what it was replying to (it's sealed with the text).
            let mut payload = json!({ "text": text });
            if let Some(orig) = self.chat.iter().find(|m| m["id"].as_u64() == Some(id)) {
                payload["replyAuthor"] = orig["replyAuthor"].clone();
                payload["replyText"] = orig["replyText"].clone();
                // A saved message: the edit is signed for everyone's history.
                if let Some(h) = orig["uid"].as_str().map(str::to_string).and_then(|u| self.hist.sign_edit(&u, &text)) {
                    payload["h"] = h;
                }
            }
            if let Some(enc) = c.sealing.seal_chat(to, &payload) {
                let mut msg = json!({ "t": "chat.edit", "id": id, "enc": enc });
                to.put(&mut msg);
                c.send(msg);
            }
        }
    }

    pub fn delete_chat(&mut self, to: client::Tgt, id: u64) {
        let Some(c) = &self.conn else { return };
        let mut msg = json!({ "t": "chat.delete", "id": id });
        to.put(&mut msg);
        c.send(msg);
        // A saved message: our signed delete keeps it gone from everyone's
        // history (ours, or anyone's if we own the room).
        let orig = self.chat.iter().find(|m| m["id"].as_u64() == Some(id));
        let (uid, mine) = (orig.and_then(|m| m["uid"].as_str()).map(str::to_string), orig.is_some_and(|m| m["from"] == self.me));
        if let Some(uid) = uid {
            if mine || self.hist.am_owner() {
                let crypt = c.sealing.crypt.clone();
                for m in self.hist.local("d", &uid, false, &crypt) {
                    c.send(m);
                }
            }
        }
    }

    pub fn react_chat(&self, to: client::Tgt, id: u64, emoji: &str) {
        if let Some(c) = &self.conn {
            let emoji = emoji.trim();
            if !emoji.is_empty() {
                let mut msg = json!({ "t": "chat.react", "id": id, "emoji": emoji });
                to.put(&mut msg);
                c.send(msg);
            }
        }
    }

    pub fn pin_chat(&mut self, to: client::Tgt, id: u64, pin: bool) {
        let Some(c) = &self.conn else { return };
        let mut msg = json!({ "t": "chat.pin", "id": id, "pin": pin });
        to.put(&mut msg);
        c.send(msg);
        if let Some(uid) = self.chat.iter().find(|m| m["id"].as_u64() == Some(id)).and_then(|m| m["uid"].as_str()).map(str::to_string) {
            let crypt = c.sealing.crypt.clone();
            for m in self.hist.local("p", &uid, pin, &crypt) {
                c.send(m);
            }
        }
    }


    /// The active text channel's saved messages the room no longer has.
    fn history_view(&self) -> Vec<Value> {
        let chan = hist::Hist::chan_uid(&self.text_channels, self.active_channel());
        let live: std::collections::HashSet<String> = self.chat.iter().filter_map(|m| m["uid"].as_str().map(str::to_string)).collect();
        self.hist.view(chan.as_deref(), &live)
    }

    /// The room we're in, if it's a saved one: its id and hub.
    pub fn saved_room(&self) -> Option<(String, String)> {
        self.hist.room().map(|r| (r.id.clone(), r.hub.clone()))
    }

    /// The room says whether it's saved, and its channels: saved history follows.
    fn hist_room(&mut self, saved: &Value) {
        let r = hist::RoomRef::from_json(saved);
        let (room, tcs, vcs) = (self.room.clone(), self.text_channels.clone(), self.channels.clone());
        self.hist.on_room(r, &room, &tcs, &vcs);
    }

    /// A chat message (opened): its saved record is checked and kept.
    fn hist_chat(&mut self, m: &mut Value) {
        let chan = m["channel"].as_u64().and_then(|ch| hist::Hist::chan_uid(&self.text_channels, ch as u16));
        self.hist.on_chat(m, chan);
        if let Some(o) = m.as_object_mut() {
            o.remove("h");
        }
    }

    pub fn typing(&self, to: client::Tgt) {
        if let Some(c) = &self.conn {
            let mut msg = json!({ "t": "typing" });
            to.put(&mut msg);
            c.send(msg);
        }
    }

    /// A DM's disappearing timer (either of the two can set it).
    pub fn dm_timer(&self, peer: u16, ttl: u64) {
        if let Some(c) = &self.conn {
            c.send(json!({ "t": "dm.timer", "dm": peer, "ttl": ttl }));
        }
    }

    /// Host's text channel changes: "add" (name, topic), "edit" (channel, name, topic),
    /// or "remove" (channel).
    pub fn text_channels(&self, msg: &Value) {
        let Some(c) = self.conn.as_ref().filter(|_| self.is_host) else { return };
        let action = msg["action"].as_str().unwrap_or("");
        if matches!(action, "add" | "edit" | "remove") {
            c.send(json!({
                "t": "tchannels",
                "action": action,
                "channel": msg["channel"],
                "name": msg["name"],
                "topic": msg["topic"],
                "ttl": msg["ttl"],
            }));
        }
    }

    pub fn rename_room(&self, name: &str) {
        let Some(c) = self.conn.as_ref().filter(|_| self.is_host) else { return };
        let name = name.trim();
        if !name.is_empty() {
            c.send(json!({ "t": "room.rename", "name": name }));
        }
    }

    // --------------------------------------------------------- audio devices

    pub fn refresh_devices(&mut self) {
        let (ins, outs) = audio::list_devices();
        self.input_devices = ins;
        self.output_devices = outs;
    }

    /// Picks input/output audio devices (None / empty = system default). If
    /// currently in voice, seamlessly hot-swaps the audio streams without
    /// leaving the voice channel.
    pub fn set_devices(&mut self, input: Option<String>, output: Option<String>, proxy: &EventLoopProxy<UserEvent>) {
        if let Some(i) = input {
            self.input_device = if i.trim().is_empty() { None } else { Some(i.trim().to_string()) };
        }
        if let Some(o) = output {
            self.output_device = if o.trim().is_empty() { None } else { Some(o.trim().to_string()) };
        }
        crate::prefs::save("voice", json!({ "inputDevice": self.input_device, "outputDevice": self.output_device }));
        self.refresh_devices();
        // The stream's sound moves to the new speakers too.
        if self.player.take().is_some() {
            self.follow_share_sound();
        }
        if self.test.is_some() {
            self.mic_test(true, proxy);
        }
        if self.in_voice {
            if let Some(s) = self.meter_stop.take() {
                s.store(true, Ordering::Relaxed);
            }
            self.engine = None;
            self.voice_error.clear();
            if let Err(e) = self.start_voice_engine(proxy) {
                self.voice_error = e;
            }
        }
    }

    fn start_voice_engine(&mut self, proxy: &EventLoopProxy<UserEvent>) -> Result<(), String> {
        let Some(conn) = &self.conn else {
            return Err("Not connected to the room.".into());
        };
        let Some(out) = conn.media_sender() else {
            return Err(if !self.media_error.is_empty() {
                self.media_error.clone()
            } else if self.media == "connecting" {
                "Voice UDP tunnel is still connecting — try again in a moment.".into()
            } else {
                "Voice couldn't open its UDP connection.".into()
            });
        };
        let engine = audio::Engine::start(
            conn.mixer.clone(),
            out,
            self.muted,
            self.input_device.clone(),
            self.output_device.clone(),
        )?;
        conn.mixer.set_deaf(self.deaf);
        self.devices = format!("{} · {}", engine.mic_name, engine.speaker_name);
        if engine.mic_name.starts_with("No microphone") || engine.mic_name.starts_with("Microphone unavailable") {
            self.voice_error = format!("{}. You can still listen.", engine.mic_name);
        }
        // The level meter and the "you're talking" light.
        let stop = Arc::new(AtomicBool::new(false));
        let (s, lvl, talk, gen, p) = (stop.clone(), engine.level.clone(), engine.talking.clone(), self.gen, proxy.clone());
        std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let level = f32::from_bits(lvl.load(Ordering::Relaxed));
                let talking = talk.load(Ordering::Relaxed);
                let _ = p.send_event(UserEvent::Voip(gen, VoipEvent::Level { level, talking }));
                std::thread::sleep(Duration::from_millis(120));
            }
        });
        self.meter_stop = Some(stop);
        self.engine = Some(engine);
        Ok(())
    }

    /// Joins voice (in `channel`, if given), moves to another channel, or leaves.
    pub fn voice(&mut self, on: bool, channel: Option<u16>, proxy: &EventLoopProxy<UserEvent>) {
        if self.conn.is_none() || !self.is_live() {
            return;
        }
        if let Some(ch) = channel {
            self.channel = ch;
            // Already talking: just change channel.
            if on && self.engine.is_some() {
                if let Some(conn) = &self.conn {
                    conn.mixer.clear();
                    conn.send(json!({ "t": "voice", "on": true, "channel": ch }));
                }
                return;
            }
        }
        if !on {
            self.stop_voice();
            return;
        }
        if self.engine.is_some() {
            return;
        }
        self.voice_error.clear();
        // The mic test stops: the call has the mic now.
        self.mic_test(false, proxy);
        match self.start_voice_engine(proxy) {
            Ok(()) => {
                self.in_voice = true;
                if let Some(conn) = &self.conn {
                    conn.send(json!({ "t": "voice", "on": true, "channel": self.channel }));
                    conn.send(json!({ "t": "mute", "muted": self.muted || self.deaf, "deaf": self.deaf }));
                }
            }
            Err(e) => self.voice_error = e,
        }
    }

    fn stop_voice(&mut self) {
        if let Some(s) = self.meter_stop.take() {
            s.store(true, Ordering::Relaxed);
        }
        self.engine = None;
        if let Some(c) = &self.conn {
            c.mixer.clear();
            if self.in_voice {
                c.send(json!({ "t": "voice", "on": false }));
            }
        }
        self.in_voice = false;
    }

    pub fn set_mute(&mut self, muted: bool, deaf: bool) {
        self.muted = muted || deaf;
        self.deaf = deaf;
        if let Some(e) = &self.engine {
            e.muted.store(self.muted, Ordering::Relaxed);
        }
        if let Some(c) = &self.conn {
            c.mixer.set_deaf(deaf);
            c.shared_sound.set_deaf(deaf);
            c.send(json!({ "t": "mute", "muted": self.muted, "deaf": deaf }));
        }
    }

    /// The mute button (or its keybind): unmutes, undeafening too if deafened.
    pub fn toggle_mute(&mut self) {
        if self.deaf {
            self.muted_before_deaf = false;
            self.set_mute(false, false);
        } else {
            self.set_mute(!self.muted, false);
        }
    }

    /// The deafen button (or its keybind): back from deafened, you're muted
    /// again only if you were before.
    pub fn toggle_deaf(&mut self) {
        if self.deaf {
            let muted = std::mem::take(&mut self.muted_before_deaf);
            self.set_mute(muted, false);
        } else {
            self.muted_before_deaf = self.muted;
            self.set_mute(true, true);
        }
    }

    // --------------------------------------------------- profile pictures

    /// A new profile picture (empty: none). Everyone in the room gets it again.
    pub fn set_pic(&mut self, b64: &str) {
        let b64 = if valid_pic(b64) { b64 } else { "" };
        if b64 == self.my_pic {
            return;
        }
        self.my_pic = b64.to_string();
        self.pic_sent.clear();
        self.pics_dirty = true;
        self.send_pics();
    }

    /// The page reloaded: it needs the pictures again.
    pub fn pics_again(&mut self) {
        self.pics_dirty = true;
    }

    /// Sends our picture to whoever in the room doesn't have it yet, each
    /// sealed with the pair key we share with them (the host can't open it).
    /// Someone whose pair key isn't there yet gets it on a later try.
    fn send_pics(&mut self) {
        if !self.direct_ok || !self.is_live() {
            return;
        }
        let want: Vec<u16> = self
            .members
            .iter()
            .filter_map(|m| m["id"].as_u64().map(|i| i as u16))
            .filter(|i| *i != self.me && !self.pic_sent.contains(i))
            .collect();
        if want.is_empty() {
            return;
        }
        let msg = json!({ "k": "avatar", "img": self.my_pic });
        for to in want {
            if self.direct(to, &msg) {
                self.pic_sent.insert(to);
            }
        }
    }

    /// The pictures, for the page, when they changed.
    pub fn take_pics(&mut self) -> Option<Value> {
        if !std::mem::take(&mut self.pics_dirty) {
            return None;
        }
        let others: serde_json::Map<String, Value> = self.pics.iter().map(|(id, p)| (id.to_string(), json!(p))).collect();
        Some(json!({ "type": "pics", "me": self.my_pic, "others": others }))
    }

    /// Push to talk: the key went down (true) or up. The mic follows at once.
    pub fn push_to_talk(&self, held: bool) {
        self.audio.set_ptt_held(held);
    }

    /// Settings → Voice: start (or restart) or stop the mic test. Not while
    /// in a call (the mic is busy, and the room would hear you twice).
    pub fn mic_test(&mut self, on: bool, proxy: &EventLoopProxy<UserEvent>) {
        if let Some((_, stop)) = self.test.take() {
            stop.store(true, Ordering::Relaxed);
        }
        if !on || self.in_voice {
            return;
        }
        match audio::Engine::mic_test(self.audio.clone(), self.input_device.clone(), self.output_device.clone()) {
            Ok(engine) => {
                self.voice_error.clear();
                self.devices = format!("{} · {}", engine.mic_name, engine.speaker_name);
                let stop = Arc::new(AtomicBool::new(false));
                let (s, lvl, talk, gen, p) = (stop.clone(), engine.level.clone(), engine.talking.clone(), self.gen, proxy.clone());
                std::thread::spawn(move || {
                    while !s.load(Ordering::Relaxed) {
                        let level = f32::from_bits(lvl.load(Ordering::Relaxed));
                        let talking = talk.load(Ordering::Relaxed);
                        let _ = p.send_event(UserEvent::Voip(gen, VoipEvent::Level { level, talking }));
                        std::thread::sleep(Duration::from_millis(120));
                    }
                });
                self.test = Some((engine, stop));
            }
            Err(e) => self.voice_error = format!("Mic test: {e}"),
        }
    }

    /// The picked mic or speakers by name, when they're picked but not plugged in.
    fn missing_devices(&self) -> Vec<String> {
        let mut gone = Vec::new();
        if let Some(i) = self.input_device.as_ref().filter(|i| !self.input_devices.is_empty() && !self.input_devices.contains(i)) {
            gone.push(i.clone());
        }
        if let Some(o) = self.output_device.as_ref().filter(|o| !self.output_devices.is_empty() && !self.output_devices.contains(o)) {
            gone.push(o.clone());
        }
        gone
    }

    /// In a call on the default mic or speakers because the picked ones
    /// weren't plugged in: every few seconds, look again, and switch back
    /// to them once they're there.
    fn check_devices(&mut self, proxy: &EventLoopProxy<UserEvent>) -> bool {
        if !self.in_voice || self.engine.is_none() || (self.input_device.is_none() && self.output_device.is_none()) {
            self.device_check = None;
            return false;
        }
        let Some(engine) = &self.engine else { return false };
        let mic_ok = self.input_device.as_ref().is_none_or(|i| i == engine.mic_name.trim());
        let out_ok = self.output_device.as_ref().is_none_or(|o| o == engine.speaker_name.trim());
        if mic_ok && out_ok {
            self.device_check = None;
            return false;
        }
        if self.device_check.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return false;
        }
        self.device_check = Some(Instant::now());
        self.refresh_devices();
        let back = (!mic_ok && self.input_device.as_ref().is_some_and(|i| self.input_devices.contains(i)))
            || (!out_ok && self.output_device.as_ref().is_some_and(|o| self.output_devices.contains(o)));
        if back {
            self.set_devices(None, None, proxy);
        }
        back
    }

    // ------------------------------------------------------- screen share

    /// The page has started or stopped capturing; tell the room.
    pub fn screen(&mut self, info: Option<Value>) {
        let Some(c) = &self.conn else { return };
        match info {
            Some(i) => {
                // What's shared (a window's app) is sealed like chat.
                let label = c.sealing.seal_label(i["label"].as_str().unwrap_or(""));
                c.send(json!({
                    "t": "screen", "on": true, "w": i["w"], "h": i["h"], "fps": i["fps"], "codec": i["codec"],
                    "audio": i["audio"], "paused": i["paused"], "labelEnc": label,
                }));
                // The chosen quality's bitrate is the most it will ever use.
                let max = i["bitrate"].as_u64().unwrap_or(4_500_000).clamp(300_000, 50_000_000) as u32;
                if let Some(m) = c.media_sender() {
                    m.set_rate(media::Sender::pace_for(max));
                }
                self.rate = Some(media::RateControl::new(max));
                // A new share starts from a key frame; nothing builds on the old one.
                self.out.lock().unwrap().new_share();
                self.sharing = Some(i);
            }
            None => {
                c.send(json!({ "t": "screen", "on": false }));
                self.sharing = None;
                self.rate = None;
            }
        }
    }

    /// One encoded frame from the page's encoder. `layer` is its frame-rate
    /// layer (0 without layers). Returns true when the encoder should make a
    /// key frame (see [`VideoOut::send`]).
    pub fn video(&mut self, key: bool, layer: u8, ts: u64, data: &[u8]) -> bool {
        if self.sharing.is_none() || self.native.is_some() {
            return false;
        }
        let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) else { return false };
        self.out.lock().unwrap().send(&m, key, layer, ts, data)
    }

    // ------------------------------------------------- native screen share

    /// Lists what can be shared, off the main thread (macOS may ask for
    /// permission first). The answer comes back as [`VoipEvent::Sources`].
    pub fn list_sources(&self, proxy: &EventLoopProxy<UserEvent>) {
        let (p, gen) = (proxy.clone(), self.gen);
        std::thread::spawn(move || {
            let r = crate::capture::sources();
            let _ = p.send_event(UserEvent::Voip(gen, VoipEvent::Sources(r)));
        });
    }

    /// Pictures of what the picker lists, made off the main thread; each comes
    /// back as [`VoipEvent::Thumb`]. Asked again every few seconds while the
    /// picker is open (so the pictures are live); a batch still running makes
    /// the next ask wait for the one after. They only go to the page.
    pub fn thumbnails(&self, ids: &[String], icons: bool, proxy: &EventLoopProxy<UserEvent>) {
        let ids: Vec<String> = ids.iter().filter(|id| self.sources.iter().any(|s| &s.id == *id)).take(64).cloned().collect();
        if ids.is_empty() || self.thumbs_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let (p, gen, busy) = (proxy.clone(), self.gen, self.thumbs_busy.clone());
        std::thread::spawn(move || {
            crate::capture::thumbnails(&ids, icons, &mut |id, thumb| {
                let _ = p.send_event(UserEvent::Voip(gen, VoipEvent::Thumb { id: id.to_string(), thumb }));
            });
            busy.store(false, Ordering::Release);
        });
    }

    /// Starts sharing natively, from the picker's choices.
    pub fn share(&mut self, msg: &Value, proxy: &EventLoopProxy<UserEvent>) {
        use crate::capture::{self, Audio, Hint, Out};
        self.share_error.clear();
        self.share_notice.clear();
        if self.native.is_some() || self.sharing.is_some() || !self.is_live() {
            return;
        }
        let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) else {
            self.share_error = if !self.media_error.is_empty() {
                self.media_error.clone()
            } else {
                "Screen share UDP tunnel isn't ready yet — try again in a moment.".into()
            };
            return;
        };
        let id = msg["source"].as_str().unwrap_or("");
        let Some(source) = self.sources.iter().find(|s| s.id == id).cloned() else {
            return self.share_error = "That screen or window isn't there any more. Pick again.".into();
        };
        let fps = msg["fps"].as_u64().unwrap_or(30).clamp(5, 120) as u32;
        let max_h = msg["height"].as_u64().map(|h| h as u32);
        let bitrate = msg["bitrate"].as_u64().unwrap_or(6_000_000).clamp(300_000, 50_000_000) as u32;
        let audio = match msg["audio"].as_str() {
            Some("app") if !source.screen => Audio::App,
            Some("system") => Audio::System,
            _ => Audio::Off,
        };
        let hint = match msg["hint"].as_str() {
            Some("text") => Hint::Text,
            Some("motion") => Hint::Motion,
            _ => Hint::Detail,
        };
        let label = if source.screen { String::new() } else if source.app.is_empty() { source.title.clone() } else { source.app.clone() };
        let preview = Arc::new(AtomicBool::new(msg["preview"] == true));
        let source_id = source.id.clone();
        let opts = capture::Options { source, max_h, fps, bitrate, audio, hint };

        // Frames and sound go straight from the capture thread onto the
        // room's UDP socket (127.0.0.1, into the kc-voip --udp tunnel); only news
        // comes through the app.
        let (p, gen, out, pv) = (proxy.clone(), self.gen, self.out.clone(), preview.clone());
        let control: Arc<Mutex<Option<Arc<capture::Control>>>> = Arc::default();
        let ctl = control.clone();
        let news = move |n: ShareNews| {
            let _ = p.send_event(UserEvent::Voip(gen, VoipEvent::Share(n)));
        };
        let p2 = proxy.clone();
        let sink: capture::Sink = Arc::new(move |o| match o {
            Out::Video { key, ts, data } => {
                let again = out.lock().unwrap().send(&m, key, 0, ts, &data);
                if again {
                    if let Some(c) = ctl.lock().unwrap().as_ref() {
                        c.want_key();
                    }
                }
                if pv.load(Ordering::Relaxed) {
                    let _ = p2.send_event(UserEvent::Voip(gen, VoipEvent::Preview { key, ts, data }));
                }
            }
            Out::Audio { seq, opus } => m.urgent(media::share_audio(seq, &opus)),
            Out::Started { w, h, fps, codec, encoder, hardware, audio } => news(ShareNews::Started { w, h, fps, codec, encoder, hardware, audio }),
            Out::Paused(on) => news(ShareNews::Paused(on)),
            Out::AudioFailed(why) => news(ShareNews::AudioFailed(why)),
            Out::Ended(why) => news(ShareNews::Ended(why)),
        });
        match capture::start(opts, sink) {
            Ok(share) => {
                *control.lock().unwrap() = Some(share.control.clone());
                // A small picture of it every few seconds, for the others' tiles
                // (over the room's TCP connection, inside the official TailCat tunnel).
                if let Some(c) = &self.conn {
                    let (tx, ctl, id, se) = (c.tx.clone(), share.control.clone(), source_id.clone(), c.sealing.clone());
                    std::thread::spawn(move || share_thumbs(&id, &ctl, &tx, &se));
                }
                self.out.lock().unwrap().new_share();
                self.native = Some(NativeShare { share, source: source_id.clone(), info: None, label, audio: false, paused: false, max: bitrate, preview });
            }
            Err(e) => self.share_error = e,
        }
    }

    /// Stops our screen share, native or the page's.
    pub fn unshare(&mut self) {
        let was_native = self.native.take().is_some();
        if was_native {
            self.screen(None);
        }
    }

    pub fn set_preview(&self, on: bool) {
        if let Some(n) = &self.native {
            n.preview.store(on, Ordering::Relaxed);
            if on {
                n.share.key_frame();
            }
        }
    }

    /// One stream's sound, for us only: its volume (0..2) and/or muted.
    pub fn set_share_volume(&mut self, id: u16, volume: Option<f32>, muted: Option<bool>) {
        if let Some(v) = volume {
            self.share_volume.insert(id, v.clamp(0.0, 2.0));
        }
        match muted {
            Some(true) => {
                self.share_muted.insert(id);
            }
            Some(false) => {
                self.share_muted.remove(&id);
            }
            None => {}
        }
        self.apply_share_gain(id);
    }

    fn apply_share_gain(&self, id: u16) {
        if let Some(c) = &self.conn {
            let g = if self.share_muted.contains(&id) { 0.0 } else { self.share_volume.get(&id).copied().unwrap_or(1.0) };
            c.shared_sound.set_gain(id, g);
        }
    }

    /// Asks someone in the room to come into voice (they hear a ring).
    pub fn ring(&self, id: u16) {
        if let Some(c) = &self.conn {
            c.send(json!({ "t": "ring", "id": id }));
        }
    }

    /// The host's voice channel changes: "add" (name), "rename" (channel,
    /// name), "remove" (channel), or "move" someone (id, channel).
    pub fn channels(&self, msg: &Value) {
        let Some(c) = self.conn.as_ref().filter(|_| self.is_host) else { return };
        let action = msg["action"].as_str().unwrap_or("");
        match action {
            "add" | "rename" | "remove" => c.send(json!({ "t": "channels", "action": action, "name": msg["name"], "channel": msg["channel"] })),
            "move" => c.send(json!({ "t": "mod", "action": "move", "id": msg["id"], "channel": msg["channel"] })),
            _ => {}
        }
    }

    /// Tells the room what we're sharing now.
    fn announce_native(&mut self) {
        let Some(n) = &self.native else { return };
        let Some(mut info) = n.info.clone() else { return };
        info["audio"] = json!(n.audio);
        info["paused"] = json!(n.paused);
        info["label"] = json!(n.label);
        if let Some(c) = &self.conn {
            let label = c.sealing.seal_label(info["label"].as_str().unwrap_or(""));
            c.send(json!({
                "t": "screen", "on": true, "w": info["w"], "h": info["h"], "fps": info["fps"], "codec": info["codec"],
                "audio": info["audio"], "paused": info["paused"], "labelEnc": label,
            }));
        }
        self.sharing = Some(info);
    }

    fn on_share(&mut self, n: ShareNews) {
        match n {
            ShareNews::Started { w, h, fps, codec, encoder, hardware, audio } => {
                let Some(ns) = self.native.as_mut() else { return };
                let max = ns.max;
                ns.audio = audio;
                ns.info = Some(json!({
                    "w": w, "h": h, "fps": fps, "codec": codec, "bitrate": max, "native": true,
                    "encoder": encoder, "hardware": hardware,
                }));
                if let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) {
                    m.set_rate(media::Sender::pace_for(max));
                }
                self.rate = Some(media::RateControl::new(max));
                self.announce_native();
            }
            ShareNews::Paused(on) => {
                if let Some(ns) = self.native.as_mut() {
                    ns.paused = on;
                }
                self.announce_native();
            }
            ShareNews::AudioFailed(why) => {
                if let Some(ns) = self.native.as_mut() {
                    ns.audio = false;
                }
                self.share_notice = format!("Sharing without sound: {why}");
                self.announce_native();
            }
            ShareNews::Ended(why) => {
                if self.native.is_some() {
                    self.unshare();
                    self.share_error = why;
                }
            }
        }
    }

    /// Starts or stops watching one share; the others carry on.
    pub fn watch(&mut self, id: u16, on: bool) {
        let mut ids = self.watching.clone();
        ids.retain(|w| *w != id);
        if on {
            ids.push(id);
            // The oldest makes room.
            while ids.len() > server::MAX_WATCH {
                ids.remove(0);
            }
        }
        self.set_watching(ids);
    }

    /// Watches exactly these shares.
    pub fn set_watching(&mut self, ids: Vec<u16>) {
        let ids: Vec<u16> = ids.into_iter().filter(|i| *i != self.me).take(server::MAX_WATCH).collect();
        for gone in self.watching.iter().filter(|w| !ids.contains(w)) {
            if let Some(c) = &self.conn {
                c.shared_sound.clear(*gone);
            }
        }
        self.watching = ids;
        if let Some(c) = &self.conn {
            c.link.watch(&self.watching);
            // "id" for rooms from before 0.15, which watch one at a time.
            c.send(json!({ "t": "watch", "ids": self.watching, "id": self.watching.last() }));
            c.shared_sound.set_deaf(self.deaf);
        }
        for id in self.watching.clone() {
            self.apply_share_gain(id);
        }
        self.follow_share_sound();
    }

    /// Plays the watched shares' sound while any has some.
    fn follow_share_sound(&mut self) {
        let has_sound = self.watching.iter().any(|w| self.members.iter().any(|m| m["id"] == *w && m["screen"]["audio"] == true));
        if !has_sound {
            self.player = None;
            return;
        }
        if self.player.is_some() {
            return;
        }
        if let Some(c) = &self.conn {
            match share_audio::Player::start(c.shared_sound.clone(), self.output_device.as_deref()) {
                Ok(p) => self.player = Some(p),
                Err(e) => self.share_notice = format!("Couldn't play the stream's sound: {e}"),
            }
        }
    }

    pub fn request_keyframe(&self, id: u16) {
        if id == self.me {
            // Our own preview: a key frame to start from.
            if let Some(n) = &self.native {
                n.share.key_frame();
            }
            return;
        }
        if let Some(c) = &self.conn {
            c.send(json!({ "t": "keyframe", "id": id }));
        }
    }

    // -------------------------------------------------------- attachments

    pub fn attach(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        to: client::Tgt,
        text: String,
        reply_to: Option<u64>,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        self.attach_with_swarm_ctx(paths, None, to, text, reply_to, proxy);
    }

    pub fn attach_with_swarm_ctx(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        swarm_ctx: Option<(String, Arc<crate::swarm::SwarmRegistry>)>,
        to: client::Tgt,
        text: String,
        reply_to: Option<u64>,
        proxy: &EventLoopProxy<UserEvent>,
    ) {
        let text = server::clean(&text, 2000);
        let mut first = json!({ "text": text });
        self.reply_payload(&mut first, reply_to);
        if self.conn.is_none() {
            return;
        }
        // Only register with the hub swarm for non-DM, non-disappearing channels.
        let allow_swarm = match to {
            client::Tgt::Channel(ch) => self.channel_allows_swarm(ch),
            client::Tgt::Dm(_) => false,
        };
        let swarm_ctx = if allow_swarm { swarm_ctx } else { None };
        for (i, p) in paths.into_iter().enumerate() {
            let tid = self.next_tid;
            self.next_tid += 1;
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            // The typed message and reply target go with the first file.
            let mut payload = if i == 0 { first.clone() } else { json!({ "text": "" }) };
            // In a saved room, history keeps it as just its kind of file.
            let kind = crate::roomhist::file_kind(&name);
            let said = if i == 0 { text.clone() } else { String::new() };
            if let Some(h) = self.hist_record(to, &said, kind, if i == 0 { reply_to } else { None }) {
                payload["h"] = h;
            }
            self.uploads.push(UploadState { tid, name, sent: 0, size: 0, error: None, done: false });
            let Some(c) = &self.conn else { return };
            c.upload(tid, p, to, payload, if i == 0 { reply_to } else { None }, swarm_ctx.clone(), self.gen, proxy.clone());
        }
    }

    /// True if text channel `ch` exists and does NOT have disappearing messages enabled.
    pub fn channel_allows_swarm(&self, ch: u16) -> bool {
        self.text_channels
            .iter()
            .find(|c| c["id"].as_u64() == Some(ch as u64))
            .is_some_and(|tc| tc["ttl"].as_u64().unwrap_or(0) == 0)
    }

    /// True if decrypted attachment `aid` belongs to a non-DM, non-disappearing text channel.
    pub fn attachment_allows_swarm(&self, aid: u32) -> bool {
        let Some((_, _, _, Some(ch))) = self.attachment_meta(aid) else {
            return false;
        };
        self.channel_allows_swarm(ch)
    }

    pub fn generation(&self) -> u64 {
        self.gen
    }

    pub fn saved_room_label(&self) -> Option<(String, String)> {
        let (room_id, _) = self.saved_room()?;
        Some((room_id, self.room.clone()))
    }

    pub fn attachment_meta(&self, aid: u32) -> Option<(String, u64, Option<String>, Option<u16>)> {
        self.conn.as_ref()?.file_meta(aid)
    }

    pub fn mark_swarm_downloading(&mut self, aid: u32, size: u64) {
        self.downloads.insert(
            aid,
            DownloadState {
                st: "downloading",
                got: 0,
                size,
                path: None,
                error: String::new(),
                peers: 1,
                direct_peers: 0,
                from_peers: Vec::new(),
            },
        );
    }

    /// Clears the swarm `"downloading"` marker so `download()` can fall back to the
    /// normal room stream when no hub peer supplied the manifest. Returns `false` if
    /// the room generation changed (user left/switched rooms).
    pub fn clear_swarm_downloading(&mut self, aid: u32, gen: u64) -> bool {
        if gen != self.gen {
            return false;
        }
        if self.downloads.get(&aid).is_some_and(|d| d.st == "downloading") {
            self.downloads.remove(&aid);
        }
        true
    }

    pub fn on_swarm_progress(
        &mut self,
        aid: u32,
        gen: u64,
        got: u64,
        size: u64,
        peers: usize,
        direct_peers: usize,
        peer_names: Vec<String>,
    ) {
        if gen != self.gen {
            return;
        }
        if let Some(d) = self.downloads.get_mut(&aid) {
            d.st = "downloading";
            d.got = got;
            d.size = size;
            d.peers = peers;
            d.direct_peers = direct_peers;
            d.from_peers = peer_names;
        }
    }

    pub fn on_swarm_done(&mut self, aid: u32, gen: u64, result: Result<std::path::PathBuf, String>) {
        if gen != self.gen {
            return;
        }
        if let Some(d) = self.downloads.get_mut(&aid) {
            match result {
                Ok(p) => {
                    d.st = "done";
                    d.got = d.size;
                    d.path = Some(p);
                    d.error.clear();
                }
                Err(e) => {
                    d.st = "error";
                    d.error = e;
                }
            }
        }
    }

    pub fn download(&mut self, aid: u32, dir: std::path::PathBuf) {
        let Some(c) = &self.conn else { return };
        // One fetch of a file at a time.
        if self.downloads.get(&aid).is_some_and(|d| d.st == "downloading") || self.loads.get(&aid).is_some_and(|d| d.st == "downloading") {
            return;
        }
        if !c.fetch(aid, dir.clone(), false) {
            self.downloads.insert(
                aid,
                DownloadState {
                    st: "error",
                    got: 0,
                    size: 0,
                    path: None,
                    error: NO_KEY.into(),
                    peers: 0,
                    direct_peers: 0,
                    from_peers: Vec::new(),
                },
            );
            return;
        }
        self.download_dirs.insert(aid, dir);
        self.downloads.insert(
            aid,
            DownloadState {
                st: "downloading",
                got: 0,
                size: 0,
                path: None,
                error: String::new(),
                peers: 1,
                direct_peers: 0,
                from_peers: Vec::new(),
            },
        );
    }

    /// Fetches a photo or video into memory (never to disk) to show or play
    /// it in chat.
    pub fn load(&mut self, aid: u32) {
        let Some(c) = &self.conn else { return };
        if self.previews.get(&aid) == Some(&true)
            || self.loads.get(&aid).is_some_and(|d| d.st == "downloading")
            || self.downloads.get(&aid).is_some_and(|d| d.st == "downloading")
        {
            return;
        }
        if !c.fetch(aid, std::path::PathBuf::new(), true) {
            self.loads.insert(
                aid,
                DownloadState {
                    st: "error",
                    got: 0,
                    size: 0,
                    path: None,
                    error: NO_KEY.into(),
                    peers: 0,
                    direct_peers: 0,
                    from_peers: Vec::new(),
                },
            );
            return;
        }
        self.loads.insert(
            aid,
            DownloadState {
                st: "downloading",
                got: 0,
                size: 0,
                path: None,
                error: String::new(),
                peers: 1,
                direct_peers: 0,
                from_peers: Vec::new(),
            },
        );
    }

    pub fn download_path(&self, aid: u32) -> Option<std::path::PathBuf> {
        self.downloads.get(&aid).and_then(|d| d.path.clone())
    }

    fn maybe_preview(&mut self, msg: &Value) {
        let f = &msg["file"];
        if f["image"] != true || f["onSender"] == true || f["size"].as_u64().unwrap_or(u64::MAX) > PREVIEW_MAX {
            return;
        }
        let aid = f["aid"].as_u64().unwrap_or(0) as u32;
        if let (Some(c), false) = (&self.conn, self.previews.contains_key(&aid)) {
            if c.fetch(aid, std::path::PathBuf::new(), true) {
                self.previews.insert(aid, false);
            }
        }
    }

    /// From the gear menu: input volume, automatic or manual sensitivity,
    /// noise suppression, echo cancelling, output volume. Applies at once, in or out of voice.
    pub fn set_audio(&self, v: &Value) {
        let f = |k: &str, d: f64| v[k].as_f64().unwrap_or(d) as f32;
        self.audio.set(
            f("inputGain", 1.0),
            v["autoSensitivity"].as_bool().unwrap_or(true),
            f("thresholdDb", -50.0),
            v["noiseSuppression"].as_bool().unwrap_or(true),
            f("outputGain", 1.0),
        );
        self.audio.set_echo_cancellation(v["echoCancellation"].as_bool().unwrap_or(true));
        self.audio.set_ptt(v["pushToTalk"].as_bool().unwrap_or(false), v["pttRelease"].as_u64().unwrap_or(150) as u32);
        self.audio.set_duck(v["duck"].as_bool().unwrap_or(true), f("duckTo", 0.3), v["duckSelf"].as_bool().unwrap_or(false));
    }

    // ------------------------------------------------- volume and the host

    /// Someone's volume for me only (0 = muted for me, 1 = normal, 4 = 400%).
    pub fn set_volume(&mut self, id: u16, gain: f32) {
        self.gains.insert(id, gain);
        if let Some(c) = &self.conn {
            c.mixer.set_gain(id, gain);
        }
    }

    /// Host only: mute someone for everyone, or disconnect them. The room
    /// checks it's really the host asking.
    pub fn moderate(&self, action: &str, id: u16) {
        if let (Some(c), true, true) = (&self.conn, self.is_host, matches!(action, "mute" | "unmute" | "kick")) {
            c.send(json!({ "t": "mod", "action": action, "id": id }));
        }
    }

    pub fn on_tailcat(&mut self, role: Role, id: u64, ev: TcEvent) -> bool {
        // Official TailCat TCP tunnel (chat, control, file attachments).
        if matches!(role, Role::VoipHost | Role::VoipJoin) && self.proc.as_ref().map(|p| p.id) == Some(id) {
            match ev {
                TcEvent::Line(line) => {
                    if role == Role::VoipHost {
                        if let (Some(addr), Some(srv), false) = (tailcat::find_addr(&line), &self.server, tailcat::is_verbose(&line)) {
                            self.code = Some(code::voip(srv.port, &addr));
                        }
                    }
                    let changed = self.link.observe(&line);
                    if !tailcat::is_verbose(&line) || tailcat::keep_verbose(&line) {
                        self.log.push(line);
                    }
                    if changed {
                        self.report_status();
                    }
                }
                TcEvent::Exited => {
                    let why = crate::last_words(&self.log);
                    self.end(format!("TailCat stopped. {why}"));
                }
            }
            return true;
        }
        // Dedicated kc-voip UDP tunnel (voice & screen share). Failure here is
        // non-fatal: text chat & file sharing over official TailCat keep working.
        if matches!(role, Role::VoipMediaHost | Role::VoipMediaJoin) && self.media_proc.as_ref().map(|p| p.id) == Some(id) {
            match ev {
                TcEvent::Line(line) => {
                    if role == Role::VoipMediaHost {
                        if let (Some(addr), Some(srv), false) = (tailcat::find_addr(&line), &self.server, tailcat::is_verbose(&line)) {
                            self.media_addr = Some(addr.clone());
                            srv.set_media(addr);
                        }
                    }
                    self.media_link.observe(&line);
                    if !tailcat::is_verbose(&line) || tailcat::keep_verbose(&line) {
                        self.log.push(format!("[UDP] {line}"));
                    }
                }
                TcEvent::Exited => {
                    self.media_proc = None;
                    let why = crate::last_words(&self.log);
                    self.media = "failed";
                    self.media_error = format!("Voice/video UDP tunnel stopped. {why}");
                }
            }
            return true;
        }
        false
    }

    pub fn on_event(&mut self, gen: u64, ev: VoipEvent) -> Option<Value> {
        if gen != self.gen {
            return None;
        }
        let out = self.on_event_inner(ev);
        // New members, or a pair key that just came: they get our picture.
        self.send_pics();
        out
    }

    fn on_event_inner(&mut self, ev: VoipEvent) -> Option<Value> {
        match ev {
            VoipEvent::Welcome(w) => {
                self.st = "live";
                self.me = w["you"].as_u64().unwrap_or(0) as u16;
                self.my_name = w["name"].as_str().unwrap_or(&self.my_name).to_string();
                self.my_key = w["key"].as_str().unwrap_or("").to_string();
                self.room = w["room"].as_str().unwrap_or("Room").to_string();
                self.is_host = w["host"] == true;
                self.direct_ok = w["direct"] == true;
                self.channels = w["channels"].as_array().cloned().unwrap_or_default();
                self.text_channels = w["textChannels"].as_array().cloned().unwrap_or_default();
                self.active = client::Tgt::Channel(server::TEXT_GENERAL);
                self.timers = w["timers"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
                self.chat = w["history"].as_array().cloned().unwrap_or_default().into();
                for m in self.chat.clone() {
                    self.maybe_preview(&m);
                }
                // A saved room: its history loads, and what's in the room's
                // copy from before we came is kept too.
                self.mv.following = None;
                self.hist_room(&w["saved"]);
                let mut chat = std::mem::take(&mut self.chat);
                for m in chat.iter_mut() {
                    self.hist_chat(m);
                }
                self.chat = chat;
                self.report_saved_ready();
                if self.mode == Mode::Joined {
                    // First check right away, then every 30 seconds.
                    self.link.next_ping = Some(Instant::now());
                    if let (Some(port), Some(addr)) = (w["media"]["port"].as_u64(), w["media"]["addr"].as_str()) {
                        self.start_join_media(port as u16, addr.to_string());
                    }
                }
                None
            }
            VoipEvent::Message(m) => {
                match m["t"].as_str().unwrap_or("") {
                    "media" => {
                        if let (Some(port), Some(addr)) = (m["port"].as_u64(), m["addr"].as_str()) {
                            self.start_join_media(port as u16, addr.to_string());
                        }
                    }
                    "direct" => {
                        let from = m["from"].as_u64().unwrap_or(0) as u16;
                        let opened = self.conn.as_ref().zip(m["enc"].as_str()).and_then(|(c, enc)| {
                            c.sealing.crypt.open_dm(from, &direct_aad(from, self.me), enc)
                        });
                        if let Some(v) = opened.and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object) {
                            if v["k"] == "avatar" {
                                let img = v["img"].as_str().unwrap_or("");
                                let changed = if valid_pic(img) {
                                    self.pics.insert(from, img.to_string()).as_deref() != Some(img)
                                } else {
                                    self.pics.remove(&from).is_some()
                                };
                                self.pics_dirty |= changed;
                            } else if self.directs.len() < 256 {
                                self.directs.push((from, v));
                            }
                        }
                        // Not a change to the room: whoever handles it says what changed.
                        return Some(Value::Null);
                    }
                    "media.err" => {
                        self.media_error = m["error"].as_str().unwrap_or("").to_string();
                    }
                    "members" => {
                        if let Some(rname) = m["room"].as_str().filter(|s| !s.is_empty()) {
                            self.room = rname.to_string();
                        }
                        self.members = m["members"].as_array().cloned().unwrap_or_default();
                        self.channels = m["channels"].as_array().cloned().unwrap_or_default();
                        if let Some(tcs) = m["textChannels"].as_array() {
                            self.text_channels = tcs.clone();
                        }
                        self.hist_room(&m["saved"]);
                        self.select_target(self.active);
                        // DM timers of people who left.
                        let here: Vec<u64> = self.members.iter().filter_map(|x| x["id"].as_u64()).collect();
                        self.dm_timers.retain(|id, _| here.contains(&(*id as u64)));
                        // Pictures of people who left (an id can be someone else's later).
                        self.pic_sent.retain(|id| here.contains(&(*id as u64)));
                        let before = self.pics.len();
                        self.pics.retain(|id, _| here.contains(&(*id as u64)));
                        self.pics_dirty |= self.pics.len() != before;
                        // Stop watching shares that have ended.
                        let live: Vec<u16> = self.watching.iter().copied().filter(|w| self.members.iter().any(|x| x["id"] == *w && !x["screen"].is_null())).collect();
                        if live.len() != self.watching.len() {
                            for gone in self.watching.iter().filter(|w| !live.contains(w)) {
                                if let Some(c) = &self.conn {
                                    c.shared_sound.clear(*gone);
                                }
                            }
                            self.watching = live;
                            if let Some(c) = &self.conn {
                                c.link.watch(&self.watching);
                            }
                        }
                        // Our channel, as the room has it (the host may have moved us).
                        if let Some(ch) = self.members.iter().find(|x| x["id"] == self.me).and_then(|x| x["channel"].as_u64()) {
                            if ch as u16 != self.channel {
                                self.channel = ch as u16;
                                if let Some(c) = &self.conn {
                                    c.mixer.clear();
                                }
                            }
                        }
                        self.follow_share_sound();
                        self.on_members();
                    }
                    // The host of this saved room left and handed hosting to `to`.
                    "handover" => {
                        let to = m["to"].as_u64().unwrap_or(0) as u16;
                        let code = m["code"].as_str().unwrap_or("").to_string();
                        let host = m["host"].as_str().unwrap_or("").to_string();
                        self.on_handover(to, &code, &host);
                    }
                    // Our saved room joined another open copy of itself: follow.
                    "moved" => {
                        let (code, host) = (m["code"].as_str().unwrap_or("").to_string(), m["host"].as_str().unwrap_or("").to_string());
                        self.on_moved(&code, &host);
                    }
                    // It's about to, at the next quiet moment in voice.
                    "moving" => {
                        self.mv.note = (m["on"] == true).then(|| server::clean(m["host"].as_str().unwrap_or(""), 32));
                    }
                    "chat" => {
                        let mut m = m;
                        self.hist_chat(&mut m);
                        self.maybe_preview(&m);
                        if self.chat.len() >= CHAT_KEEP {
                            self.chat.pop_front();
                        }
                        self.chat.push_back(m);
                    }
                    "chat.edit" => {
                        // An edit that hasn't opened yet comes again once it does.
                        let mid = m["id"].as_u64();
                        if m["locked"] != true {
                            let uid = self.chat.iter().find(|c| c["id"].as_u64() == mid).and_then(|c| c["uid"].as_str()).map(str::to_string);
                            self.hist.on_edit(&m, uid.as_deref());
                        }
                        if let Some(msg) = self.chat.iter_mut().find(|c| c["id"].as_u64() == mid).filter(|_| m["locked"] != true) {
                            msg["text"] = m["text"].clone();
                            msg["edited"] = json!(true);
                        }
                    }
                    // A message that couldn't be opened when it came (its
                    // sender's key came after it), opened now.
                    "chat.unlock" => {
                        let mut opened = m["msg"].clone();
                        self.hist_chat(&mut opened);
                        let mid = opened["id"].as_u64();
                        if let Some(msg) = self.chat.iter_mut().find(|c| c["id"].as_u64() == mid) {
                            // Keep what changed since (reactions, pins).
                            for k in ["reactions", "pinned"] {
                                if !msg[k].is_null() {
                                    opened[k] = msg[k].clone();
                                }
                            }
                            *msg = opened.clone();
                            self.maybe_preview(&opened);
                        }
                    }
                    "dm.timer" => {
                        if let Some(peer) = m["dm"].as_u64() {
                            self.dm_timers.insert(peer as u16, m["ttl"].as_u64().unwrap_or(0));
                        }
                    }
                    "chat.delete" => {
                        let mid = m["id"].as_u64();
                        if let Some(uid) = self.chat.iter().find(|c| c["id"].as_u64() == mid).and_then(|c| c["uid"].as_str()).map(str::to_string) {
                            // A guest deleted theirs (or the host did): we kept it, so our
                            // signed delete keeps it gone from everyone's copy too.
                            if self.hist.is_guests(&uid) {
                                if let Some(c) = &self.conn {
                                    let crypt = c.sealing.crypt.clone();
                                    for o in self.hist.local("d", &uid, false, &crypt) {
                                        c.send(o);
                                    }
                                }
                            }
                            self.hist.forget(&uid);
                        }
                        self.chat.retain(|c| c["id"].as_u64() != mid);
                    }
                    // Saved room history from another member, sealed between us.
                    "hist" => {
                        let from = m["from"].as_u64().unwrap_or(0) as u16;
                        let Some(c) = &self.conn else { return None };
                        let crypt = c.sealing.crypt.clone();
                        let (out, _) = self.hist.on_hist(from, m["b"].as_str().unwrap_or(""), &crypt);
                        for o in out {
                            c.send(o);
                        }
                    }
                    "chat.react" => {
                        let mid = m["id"].as_u64();
                        if let Some(msg) = self.chat.iter_mut().find(|c| c["id"].as_u64() == mid) {
                            msg["reactions"] = m["reactions"].clone();
                        }
                    }
                    "chat.pin" => {
                        let mid = m["id"].as_u64();
                        if let Some(msg) = self.chat.iter_mut().find(|c| c["id"].as_u64() == mid) {
                            msg["pinned"] = m["pinned"].clone();
                        }
                    }
                    "typing" => {
                        return Some(json!({
                            "type": "voipTyping",
                            "channel": m["channel"],
                            "dm": m["dm"],
                            "id": m["id"],
                            "name": m["name"],
                        }));
                    }
                    "notice" => self.room_notice = m["text"].as_str().unwrap_or("").to_string(),
                    // Someone wants us in voice: the page rings and offers to join.
                    "ring" => {
                        return Some(json!({ "type": "voipRing", "from": m["from"], "name": m["name"], "channel": m["channel"] }));
                    }
                    // A sharer's latest preview, for their tile.
                    "thumb" => {
                        return Some(json!({ "type": "voipThumb", "id": m["id"], "img": m["img"] }));
                    }
                    "keyframe" => {
                        if let Some(n) = &self.native {
                            n.share.key_frame();
                            return Some(Value::Null);
                        }
                        return Some(json!({ "type": "keyframe" }));
                    }
                    "attach.ok" | "attach.err" => {
                        let tid = m["tid"].as_u64().unwrap_or(0) as u32;
                        if let Some(u) = self.uploads.iter_mut().find(|u| u.tid == tid) {
                            u.done = true;
                            u.error = m["error"].as_str().map(str::to_string);
                        }
                        // Finished uploads leave the list; failed ones stay to show why.
                        self.uploads.retain(|u| !(u.done && u.error.is_none()));
                    }
                    "pong" => {
                        let n = m["n"].as_u64().unwrap_or(0);
                        if let Some(t) = self.pings.remove(&n) {
                            self.link.ping_result(Ok(t.elapsed()));
                            self.report_status();
                        }
                    }
                    "closed" => {
                        let why = m["reason"].as_str().unwrap_or("The room was closed.").to_string();
                        self.end_with(why, m["kicked"] != true);
                    }
                    _ => {}
                }
                None
            }
            VoipEvent::Speaking(ids) => {
                self.speaking = ids;
                Some(self.live_json(None))
            }
            VoipEvent::Level { level, talking } => Some(self.live_json(Some((level, talking)))),
            VoipEvent::Video { from, key, ts, data } => {
                if !self.watching.contains(&from) {
                    return Some(Value::Null);
                }
                use base64::Engine as _;
                Some(json!({
                    "type": "video", "from": from, "key": key, "ts": ts,
                    "data": base64::engine::general_purpose::STANDARD.encode(&data),
                }))
            }
            VoipEvent::Sources(r) => {
                match r {
                    Ok(list) => {
                        self.sources = list;
                        self.sources_error.clear();
                    }
                    Err(e) => {
                        self.sources.clear();
                        self.sources_error = e;
                    }
                }
                Some(json!({
                    "type": "shareSources",
                    "sources": self.sources.iter().map(|s| s.json()).collect::<Vec<_>>(),
                    "audio": crate::capture::audio_modes(),
                    "error": self.sources_error,
                }))
            }
            VoipEvent::Share(n) => {
                self.on_share(n);
                None
            }
            VoipEvent::Preview { key, ts, data } => {
                if self.native.as_ref().is_none_or(|n| !n.preview.load(Ordering::Relaxed)) {
                    return Some(Value::Null);
                }
                use base64::Engine as _;
                Some(json!({
                    "type": "preview", "key": key, "ts": ts,
                    "data": base64::engine::general_purpose::STANDARD.encode(&data),
                }))
            }
            VoipEvent::Thumb { id, thumb } => {
                use base64::Engine as _;
                let b = |v: &Option<Vec<u8>>| v.as_ref().map(|d| base64::engine::general_purpose::STANDARD.encode(d));
                Some(json!({ "type": "shareThumb", "id": id, "img": b(&thumb.image), "icon": b(&thumb.icon) }))
            }
            VoipEvent::Media(state) => {
                // On host, keep "failed" if the external kc-voip UDP helper failed to start.
                if !(self.mode == Mode::Hosting && self.media_proc.is_none() && state == "ok") {
                    self.media = state;
                }
                None
            }
            VoipEvent::VideoReport { watcher, report } => {
                let (Some(rc), true) = (self.rate.as_mut(), self.sharing.is_some()) else { return Some(Value::Null) };
                match rc.report(watcher, report, Instant::now()) {
                    Some(bitrate) => {
                        if let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) {
                            m.set_rate(media::Sender::pace_for(bitrate));
                        }
                        if let Some(n) = &self.native {
                            n.share.set_bitrate(bitrate);
                            let fps = n.share.control.fps_now();
                            return Some(json!({ "type": "videoRate", "bitrate": bitrate, "fps": fps, "native": true }));
                        }
                        Some(json!({ "type": "videoRate", "bitrate": bitrate }))
                    }
                    None => Some(Value::Null),
                }
            }
            VoipEvent::Upload { tid, name, sent, size, error } => {
                if let Some(u) = self.uploads.iter_mut().find(|u| u.tid == tid) {
                    u.name = name;
                    u.sent = sent;
                    u.size = size;
                    if error.is_some() {
                        u.error = error;
                        u.done = true;
                    }
                }
                None
            }
            VoipEvent::Fetching { aid, got, size } => {
                let load = self.loads.get_mut(&aid).filter(|d| d.st == "downloading");
                if let Some(d) = load.or_else(|| self.downloads.get_mut(&aid)) {
                    d.got = got;
                    d.size = size;
                }
                None
            }
            VoipEvent::Fetched { aid, result, preview } => {
                if preview {
                    if let Some(d) = self.loads.get_mut(&aid) {
                        match &result {
                            Ok(_) => d.st = "done",
                            Err(e) => {
                                d.st = "error";
                                d.error = e.clone();
                            }
                        }
                    }
                    self.previews.insert(aid, result.is_ok());
                } else if let Some(d) = self.downloads.get_mut(&aid) {
                    match result {
                        Ok(p) => {
                            d.st = "done";
                            d.path = Some(p);
                        }
                        Err(e) => {
                            d.st = "error";
                            d.error = e;
                        }
                    }
                }
                None
            }
            VoipEvent::Failed(why) => {
                if self.st == "starting" {
                    if let Some(f) = self.mv.following.take() {
                        let opened = self.hist.take_opened();
                        self.reset();
                        self.st = "ended";
                        self.follow(f.room, opened, false, f.voice);
                        return None;
                    }
                    self.reset();
                    self.st = "off";
                    self.error = why;
                } else {
                    self.end(why);
                }
                None
            }
        }
    }

    /// The game API's view of the voice room we're in (None when we're in none).
    pub fn api_json(&self) -> Value {
        if !self.is_live() {
            return Value::Null;
        }
        json!({
            "room": self.room,
            "me": self.me,
            "host": self.is_host,
            "inVoice": self.in_voice,
            "muted": self.muted,
            "deaf": self.deaf,
            "channel": self.channel,
            "channels": self.channels,
            "members": self.members.iter().map(|m| json!({
                "id": m["id"], "name": m["name"], "host": m["host"], "voice": m["voice"],
                "muted": m["muted"], "deaf": m["deaf"], "channel": m["channel"],
                "sharing": !m["screen"].is_null(), "me": m["id"].as_u64() == Some(self.me as u64),
            })).collect::<Vec<_>>(),
        })
    }

    /// The small, frequent update: who's talking and the mic meter.
    fn live_json(&self, level: Option<(f32, bool)>) -> Value {
        json!({
            "type": "voipLive",
            "speaking": self.speaking,
            "me": self.me,
            "level": level.map(|l| l.0),
            "talking": level.map(|l| l.1),
        })
    }

    /// Tells the room how this member is connected, for everyone's list.
    fn report_status(&self) {
        if self.mode != Mode::Joined {
            return;
        }
        if let Some(c) = &self.conn {
            let l = self.link.json();
            c.send(json!({ "t": "status", "path": l["path"], "rtt": l["rtt"] }));
        }
    }

    /// Pings the room every 30 seconds; two misses after it has answered means
    /// it's gone. Returns true if anything changed.
    pub fn tick(&mut self) -> bool {
        // Disappearing messages: gone here too when their time is up, even
        // before the room says so.
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let before = self.chat.len();
        self.chat.retain(|m| m["expires"].as_u64().is_none_or(|e| e > now_s));
        let purged = self.chat.len() != before;
        // Saved room history: hellos to members of the hub, and merging.
        if let (Some(c), true) = (&self.conn, self.is_live()) {
            let members: Vec<u16> = self.members.iter().filter_map(|m| m["id"].as_u64()).map(|i| i as u16).collect();
            let crypt = c.sealing.crypt.clone();
            for o in self.hist.tick(&crypt, &members) {
                c.send(o);
            }
        }
        let mut moved = self.mv_tick();
        if self.notice_until.as_ref().is_some_and(|(t, _)| Instant::now() >= *t) {
            let (_, said) = self.notice_until.take().unwrap_or((Instant::now(), String::new()));
            if self.notice == said {
                self.notice.clear();
                moved = true;
            }
        }
        // A room that never answers: give up (and offer Try again) rather
        // than say "Connecting" forever.
        if self.mode == Mode::Joined && self.st == "starting" && self.joining_since.is_some_and(|t| t.elapsed() > JOIN_WAIT) {
            if let Some(f) = self.mv.following.take() {
                let opened = self.hist.take_opened();
                self.reset();
                self.st = "ended";
                self.follow(f.room, opened, false, f.voice);
                return true;
            }
            let code = self.code.clone();
            self.end("Couldn't reach the room within 45 seconds. The host may have closed it, or the connection is slow.".into());
            self.retry = code;
            return true;
        }
        if self.mode != Mode::Joined || !self.is_live() {
            return purged || moved;
        }
        let now = Instant::now();
        let mut changed = false;
        if let Some(p) = self.proxy.clone() {
            changed |= self.check_devices(&p);
        }
        // Back in the room after a drop: downloads that were cut off carry on.
        if !self.resume_wanted.is_empty() {
            let found: Vec<(u32, std::path::PathBuf)> = self
                .conn
                .as_ref()
                .map(|c| c.file_ids().into_iter().filter_map(|(aid, fp)| self.resume_wanted.get(&fp).map(|d| (aid, fp, d.clone()))).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .map(|(aid, fp, d)| {
                    self.resume_wanted.remove(&fp);
                    (aid, d)
                })
                .collect();
            for (aid, dir) in found {
                self.download(aid, dir);
                changed = true;
            }
        }
        let stale: Vec<u64> = self.pings.iter().filter(|(_, t)| t.elapsed() > Duration::from_secs(15)).map(|(n, _)| *n).collect();
        for n in stale {
            self.pings.remove(&n);
            changed = true;
            if self.link.ping_result(Err("timeout".into())) {
                self.end("The room stopped answering. The host may have closed it or gone offline.".into());
                return true;
            }
        }
        if self.pings.is_empty() && self.link.ping_due(now) {
            if let Some(c) = &self.conn {
                self.ping_n += 1;
                self.pings.insert(self.ping_n, now);
                self.link.ping_started();
                c.send(json!({ "t": "ping", "n": self.ping_n }));
            }
        }
        changed || purged || moved
    }

    pub fn shutdown(&mut self) -> bool {
        self.mv.find = None;
        self.mv.after = None;
        self.mv.following = None;
        let handed = self.stop_hosting(true).is_some();
        self.reset();
        handed
    }

    /// For the end-to-end check: events from two rooms in one process are
    /// told apart by generation.
    #[cfg(all(test, target_os = "linux"))]
    pub fn test_gen_base(&mut self, base: u64) {
        self.gen = base;
    }

    /// For the end-to-end check: the room's dedicated UDP media address.
    #[cfg(all(test, target_os = "linux"))]
    pub fn test_media_addr(&self) -> Option<String> {
        self.media_addr.clone()
    }

    /// For the end-to-end check: a room message, as the page would send it.
    #[cfg(all(test, target_os = "linux"))]
    pub fn test_send(&self, v: Value) {
        if let Some(c) = &self.conn {
            c.send(v);
        }
    }

    /// For the end-to-end check: one voice packet, exactly as the audio
    /// engine hands it to the media sender (there's no microphone here).
    #[cfg(all(test, target_os = "linux"))]
    pub fn test_voice(&self, seq: u32, opus: &[u8]) {
        if let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) {
            m.urgent(media::voice(seq, opus));
        }
    }

    /// For the end-to-end check: one packet of a screen share's sound, as
    /// the capture hands it to the media sender.
    #[cfg(all(test, target_os = "linux"))]
    pub fn test_share_audio(&self, seq: u32, opus: &[u8]) {
        if let Some(m) = self.conn.as_ref().and_then(|c| c.media_sender()) {
            m.urgent(media::share_audio(seq, opus));
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "st": self.st,
            "retry": self.retry.is_some(),
            "mode": self.mode_name(),
            "error": self.error,
            "notice": self.notice,
            "room": self.room,
            "name": self.my_name,
            "me": self.me,
            "code": self.code,
            "members": self.members,
            "chat": self.chat,
            "speaking": self.speaking,
            "inVoice": self.in_voice,
            "muted": self.muted,
            "deaf": self.deaf,
            "voiceError": self.voice_error,
            "media": self.media,
            "mediaLink": self.media_link.json(),
            "mediaError": self.media_error,
            "devices": self.devices,
            "inputDevice": self.input_device,
            "outputDevice": self.output_device,
            "inputDevices": self.input_devices,
            "outputDevices": self.output_devices,
            // Picked but not plugged in: the default is used instead.
            "missingDevices": self.missing_devices(),
            "micTest": self.test.is_some(),
            "pushToTalk": self.audio.ptt(),
            "pttHeld": self.audio.ptt_held(),
            "link": self.link.json(),
            "log": self.log.json(),
            "gen": self.gen,
            "isHost": self.is_host,
            "roomNotice": self.room_notice,
            "sharing": self.sharing,
            "sharingNative": self.native.is_some(),
            "shareStarting": self.native.as_ref().is_some_and(|n| n.info.is_none()),
            "shareError": self.share_error,
            "shareNotice": self.share_notice,
            "shareVolume": self.share_volume.iter().map(|(id, v)| (id.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "shareMuted": self.share_muted.iter().collect::<Vec<_>>(),
            "watching": self.watching,
            "channel": self.channel,
            "channels": self.channels,
            "textChannels": self.text_channels,
            // Saved room history: the active channel's saved messages (the
            // ones the room no longer has), and how history is set up.
            "history": self.history_view(),
            "hist": self.hist.json(),
            // Saved rooms: a search or move under way, who's connecting, who's offline.
            "mv": self.moves_json(),
            // Saved rooms: whose messages aren't being kept here yet, and why.
            "saving": self.saving_json(),
            "activeTextChannel": self.active_channel(),
            "activeDm": match self.active { client::Tgt::Dm(d) => json!(d), _ => Value::Null },
            "dmTimers": self.dm_timers.iter().map(|(id, t)| (id.to_string(), json!(t))).collect::<serde_json::Map<_, _>>(),
            "timers": self.timers,
            // End to end: each member's safety code with us (compare it with
            // theirs to rule out anyone in the middle), and who we can DM yet.
            "e2e": self.conn.as_ref().map(|c| {
                let ids: Vec<u16> = self.members.iter().filter_map(|m| m["id"].as_u64()).map(|i| i as u16).filter(|i| *i != self.me).collect();
                json!({
                    "safety": ids.iter().filter_map(|i| c.sealing.crypt.safety(*i).map(|s| (i.to_string(), json!(s)))).collect::<serde_json::Map<_, _>>(),
                    "paired": ids.iter().filter(|i| c.sealing.crypt.paired(**i)).collect::<Vec<_>>(),
                })
            }),
            "uploads": self.uploads.iter().map(|u| json!({
                "tid": u.tid, "name": u.name, "sent": u.sent, "size": u.size, "error": u.error,
            })).collect::<Vec<_>>(),
            "downloads": self.downloads.iter().map(|(aid, d)| (aid.to_string(), json!({
                "st": d.st, "got": d.got, "size": d.size, "error": d.error, "peers": d.peers, "directPeers": d.direct_peers, "fromPeers": d.from_peers,
            }))).collect::<serde_json::Map<_, _>>(),
            "loads": self.loads.iter().map(|(aid, d)| (aid.to_string(), json!({
                "st": d.st, "got": d.got, "size": d.size, "error": d.error,
            }))).collect::<serde_json::Map<_, _>>(),
            "previews": self.previews.iter().filter(|(_, ok)| **ok).map(|(aid, _)| *aid).collect::<Vec<_>>(),
            "gains": self.gains.iter().map(|(id, g)| (id.to_string(), json!(g))).collect::<serde_json::Map<_, _>>(),
        })
    }
}

#[cfg(test)]
mod pic_and_mute_tests {
    use super::*;

    #[test]
    fn mute_and_deafen_toggle_like_the_buttons() {
        let mut v = Voip::default();
        v.toggle_mute();
        assert!(v.muted && !v.deaf);
        v.toggle_mute();
        assert!(!v.muted);
        // Deafen mutes; undeafen puts the mic back as it was.
        v.toggle_deaf();
        assert!(v.muted && v.deaf);
        v.toggle_deaf();
        assert!(!v.muted && !v.deaf);
        v.toggle_mute();
        v.toggle_deaf();
        v.toggle_deaf();
        assert!(v.muted && !v.deaf, "muted before deafening stays muted after");
        // Unmuting while deafened undeafens too.
        v.toggle_deaf();
        v.toggle_mute();
        assert!(!v.muted && !v.deaf);
    }

    #[test]
    fn only_small_jpegs_are_pictures() {
        assert!(valid_pic("/9j/4AAQSkZJRgABAQ=="));
        assert!(!valid_pic(""));
        assert!(!valid_pic("iVBORw0KGgo="), "not a JPEG");
        assert!(!valid_pic("/9j/<script>"));
        assert!(!valid_pic(&format!("/9j/{}", "A".repeat(MAX_PIC))));
        let mut v = Voip::default();
        v.set_pic("/9j/4AAQSkZJRgABAQ==");
        assert_eq!(v.take_pics().unwrap()["me"], "/9j/4AAQSkZJRgABAQ==");
        assert!(v.take_pics().is_none(), "only when changed");
        v.set_pic("junk");
        assert_eq!(v.take_pics().unwrap()["me"], "");
    }
}
