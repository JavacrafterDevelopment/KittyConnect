//! A member's connection to a room. The host connects over loopback; everyone
//! else connects over **TailCat (TCP)** for names, chat, channels, control
//! and file attachments, and over **TailCat (UDP)** for voice, screen share
//! video, screen share audio, NACKs and reports.
//!
//! Two TCP connections per member: the main one (names, chat, control) and one
//! for attachments, so a download never queues in front of chat. Voice and
//! screen video attach dynamically onto a dedicated UDP socket (`media`),
//! with no TCP fallback.

use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use super::audio::Mixer;
use super::media;
use super::wire::{self, Out};
use super::VoipEvent;
use crate::UserEvent;

/// Where an attachment being fetched should go: the user's folder (a download)
/// or memory (an inline preview, never written to disk).
#[derive(Clone)]
pub struct Fetch {
    pub dir: PathBuf,
    pub preview: bool,
}

/// Files over the host's limit that this member has posted: they stay on this
/// PC and are streamed to the room each time someone downloads one.
#[derive(Default)]
pub struct Offers {
    /// By upload id: the file and the size it had when it was posted.
    files: Mutex<HashMap<u32, (PathBuf, u64)>>,
    /// Streams the room has called off (their downloader left).
    cancelled: Mutex<std::collections::HashSet<u32>>,
}

/// The files connection's sender, while it's up.
#[derive(Default)]
pub struct Sides {
    files: Mutex<Option<SyncSender<Out>>>,
}

pub struct Conn {
    pub tx: SyncSender<Out>,
    pub mixer: Arc<Mixer>,
    pub fetches: Arc<Mutex<HashMap<u32, Fetch>>>,
    /// Voice and screen video out (UDP). Populated once the UDP media tunnel is
    /// ready (immediately for the host over loopback; after the room sends its
    /// TailCat UDP address for joined members).
    media: Arc<Mutex<Option<media::Sender>>>,
    media_started: Arc<AtomicBool>,
    /// What's being watched, shared with the media thread.
    pub link: Arc<media::Link>,
    /// The sound of the share being watched.
    pub shared_sound: Arc<super::share_audio::ShareAudio>,
    sides: Arc<Sides>,
    offers: Arc<Offers>,
    /// The room keeps big files on their senders' PCs (newer hosts say so in their welcome).
    room_offers: Arc<AtomicBool>,
    /// The room keeps only photos and videos with the host (from 0.20.5).
    room_media: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    keepalive_stop: Arc<(Mutex<bool>, Condvar)>,
}

impl Conn {
    pub fn send(&self, v: Value) {
        let _ = self.tx.try_send(Out::Frame(wire::json(&v)));
    }

    /// Current UDP media sender (voice & screen share), if attached.
    pub fn media_sender(&self) -> Option<media::Sender> {
        self.media.lock().unwrap().clone()
    }

    /// Attaches the dedicated UDP socket (to `127.0.0.1:udp_port`) for voice
    /// and screen sharing. Safe to call repeatedly; only attaches once.
    pub fn attach_media(
        &self,
        udp_port: u16,
        id: u16,
        key: String,
        gen: u64,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<(), String> {
        if self.media_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Err(e) = attach_media_inner(
            udp_port,
            id,
            key,
            self.media.clone(),
            self.mixer.clone(),
            self.shared_sound.clone(),
            self.link.clone(),
            self.tx.clone(),
            gen,
            proxy,
        ) {
            self.media_started.store(false, Ordering::Release);
            return Err(e);
        }
        Ok(())
    }

    fn files_tx(&self) -> SyncSender<Out> {
        self.sides.files.lock().unwrap().clone().unwrap_or_else(|| self.tx.clone())
    }

    /// Asks the room for an attachment; it arrives in chunks on the files
    /// connection (or the main one).
    pub fn fetch(&self, aid: u32, to: Fetch) {
        self.fetches.lock().unwrap().insert(aid, to);
        self.send(json!({ "t": "attach.get", "aid": aid }));
    }

    /// Sends a file into chat from its own thread, waiting for room in the
    /// queue (never dropping chunks), with progress as it goes.
    pub fn upload(
        &self,
        tid: u32,
        path: PathBuf,
        channel: u16,
        text: String,
        reply_to: Option<u64>,
        gen: u64,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        let tx = self.files_tx();
        let (offers, room_offers) = (self.offers.clone(), self.room_offers.load(Ordering::Relaxed));
        let room_media = self.room_media.load(Ordering::Relaxed);
        std::thread::spawn(move || {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            let fail = |e: String| emit(&proxy, gen, VoipEvent::Upload { tid, name: name.clone(), sent: 0, size: 0, error: Some(e) });
            let mut f = match File::open(&path) {
                Ok(f) => f,
                Err(e) => return fail(format!("Couldn't open {name}: {e}")),
            };
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            // What the host keeps: photos and videos up to the limit, or on an
            // older host (0.20.4 and before) any file up to 100 MB.
            const OLD_LIMIT: u64 = 100 * 1024 * 1024;
            let to_host = if room_media {
                super::server::is_media(&name) && size <= super::server::MAX_ATTACHMENT
            } else {
                size <= OLD_LIMIT
            };
            if !to_host {
                if !room_offers {
                    return fail(format!(
                        "{name} is too big. This room's host has an older Portside, which takes files up to {} MB.",
                        OLD_LIMIT / 1024 / 1024
                    ));
                }
                // Not kept by the host: only its name and size are posted,
                // and it's sent from here when someone downloads it.
                drop(f);
                offers.files.lock().unwrap().insert(tid, (path.clone(), size));
                let mut offer = json!({ "t": "attach.offer", "tid": tid, "name": name, "size": size, "channel": channel, "text": text });
                if let Some(rid) = reply_to {
                    offer["replyTo"] = json!(rid);
                }
                if tx.send(Out::Frame(wire::json(&offer))).is_err() {
                    offers.files.lock().unwrap().remove(&tid);
                    return fail("Not connected to the room.".into());
                }
                return emit(&proxy, gen, VoipEvent::Upload { tid, name, sent: size, size, error: None });
            }
            let begin = json!({ "t": "attach.begin", "tid": tid, "name": name, "size": size });
            if tx.send(Out::Frame(wire::json(&begin))).is_err() {
                return fail("Not connected to the room.".into());
            }
            let mut buf = vec![0u8; wire::FILE_CHUNK];
            let (mut sent, mut last) = (0u64, Instant::now());
            loop {
                let n = match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => return fail(format!("Couldn't read {name}: {e}")),
                };
                if tx.send(Out::Frame(wire::binary(wire::FILE, &tid.to_be_bytes(), &buf[..n]))).is_err() {
                    return fail("Lost the room while sending.".into());
                }
                sent += n as u64;
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    emit(&proxy, gen, VoipEvent::Upload { tid, name: name.clone(), sent, size, error: None });
                }
            }
            let mut end = json!({ "t": "attach.end", "tid": tid, "channel": channel, "text": text });
            if let Some(rid) = reply_to {
                end["replyTo"] = json!(rid);
            }
            let _ = tx.send(Out::Frame(wire::json(&end)));
            emit(&proxy, gen, VoipEvent::Upload { tid, name, sent, size, error: None });
        });
    }
}

/// An attachment arriving from the room.
struct Incoming {
    sink: Sink,
    size: u64,
    got: u64,
    preview: bool,
    last: Instant,
}

/// Where an arriving attachment goes.
enum Sink {
    /// A download the user asked for: a part file next to where it'll be saved.
    Disk { file: File, part: PathBuf, target: PathBuf },
    /// An inline image preview: memory only.
    Memory(Vec<u8>),
}

impl Sink {
    fn write(&mut self, bytes: &[u8], size: u64) -> bool {
        match self {
            Sink::Disk { file, .. } => file.write_all(bytes).is_ok(),
            Sink::Memory(buf) => {
                if (buf.len() + bytes.len()) as u64 > size {
                    return false;
                }
                buf.extend_from_slice(bytes);
                true
            }
        }
    }

    /// Throws away what arrived.
    fn discard(self) {
        if let Sink::Disk { file, part, .. } = self {
            drop(file);
            let _ = std::fs::remove_file(&part);
        }
    }
}

/// Streams a file kept on this PC to the room, for download `rid`.
fn push_offer(file: Option<(PathBuf, u64)>, rid: u32, out: SyncSender<Out>, offers: Arc<Offers>) {
    let fail = |out: &SyncSender<Out>| {
        let _ = out.send(Out::Frame(wire::json(&json!({ "t": "attach.push.err", "rid": rid }))));
    };
    let Some((path, size)) = file else { return fail(&out) };
    let f = match File::open(&path) {
        Ok(f) if f.metadata().map(|m| m.len()).unwrap_or(0) == size => f,
        // Gone, or changed since it was posted.
        _ => return fail(&out),
    };
    let mut f = f.take(size);
    let mut buf = vec![0u8; wire::FILE_CHUNK];
    loop {
        if offers.cancelled.lock().unwrap().remove(&rid) {
            return;
        }
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return fail(&out),
        };
        if out.send(Out::Frame(wire::binary(wire::RELAY, &rid.to_be_bytes(), &buf[..n]))).is_err() {
            return;
        }
    }
    let _ = out.send(Out::Frame(wire::json(&json!({ "t": "attach.push.done", "rid": rid }))));
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        let (mu, cv) = &*self.keepalive_stop;
        *mu.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        self.link.stop();
        if let Some(tx) = self.sides.files.lock().unwrap().take() {
            let _ = tx.try_send(Out::Close);
        }
        let _ = self.tx.try_send(Out::Close);
        self.offers.files.lock().unwrap().clear();
    }
}

fn spawn_keepalive(
    tx: SyncSender<Out>,
    alive: Arc<AtomicBool>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    every: Duration,
) {
    let _ = std::thread::Builder::new().name("voip-keepalive".into()).spawn(move || {
        let (mu, cv) = &*stop;
        let mut stopped = mu.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped && alive.load(Ordering::Relaxed) {
            let (guard, wait) = cv.wait_timeout(stopped, every).unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if *stopped || !alive.load(Ordering::Relaxed) {
                break;
            }
            if wait.timed_out() {
                let _ = tx.try_send(Out::Frame(wire::json(&json!({ "t": "ping", "n": 0 }))));
            }
        }
    });
}

fn emit(proxy: &EventLoopProxy<UserEvent>, gen: u64, ev: VoipEvent) {
    let _ = proxy.send_event(UserEvent::Voip(gen, ev));
}

#[allow(clippy::too_many_arguments)]
fn attach_media_inner(
    udp_port: u16,
    id: u16,
    key: String,
    slot: Arc<Mutex<Option<media::Sender>>>,
    mixer: Arc<Mixer>,
    shared_sound: Arc<super::share_audio::ShareAudio>,
    link: Arc<media::Link>,
    keys: SyncSender<Out>,
    gen: u64,
    proxy: EventLoopProxy<UserEvent>,
) -> Result<(), String> {
    let udp = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, udp_port)))
        .map_err(|e| format!("Couldn't open a socket for voice: {e}"))?;
    let sender = udp
        .try_clone()
        .map(media::Sender::new)
        .map_err(|e| format!("Couldn't clone the voice socket: {e}"))?;
    *slot.lock().unwrap() = Some(sender);
    let (ep, eg) = (proxy.clone(), gen);
    media::run_member(
        udp,
        id,
        key,
        mixer,
        shared_sound,
        link,
        move |sharer| {
            let _ = keys.try_send(Out::Frame(wire::json(&json!({ "t": "keyframe", "id": sharer }))));
        },
        move |ev| emit(&ep, eg, ev),
    );
    Ok(())
}

/// What one connection receives. Both connections handle every kind of
/// frame, so it doesn't matter which one the room sends something on; an
/// attachment always arrives whole on one of them.
struct Reader {
    fetches: Arc<Mutex<HashMap<u32, Fetch>>>,
    incoming: HashMap<u32, Incoming>,
    offers: Arc<Offers>,
    sides: Arc<Sides>,
    main: SyncSender<Out>,
    proxy: EventLoopProxy<UserEvent>,
    gen: u64,
}

impl Drop for Reader {
    fn drop(&mut self) {
        for inc in self.incoming.drain().map(|(_, i)| i) {
            inc.sink.discard();
        }
    }
}

impl Reader {
    fn emit(&self, ev: VoipEvent) {
        emit(&self.proxy, self.gen, ev);
    }

    /// Handles one frame. False once the room has said it's closed.
    fn frame(&mut self, kind: u8, body: Vec<u8>) -> bool {
        match kind {
            wire::FILE if body.len() >= 4 => {
                let aid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                if let Some(inc) = self.incoming.get_mut(&aid) {
                    inc.got += (body.len() - 4) as u64;
                    if !inc.sink.write(&body[4..], inc.size) {
                        let inc = self.incoming.remove(&aid).unwrap();
                        inc.sink.discard();
                        self.emit(VoipEvent::Fetched { aid, result: Err("Couldn't write the file.".into()), preview: inc.preview });
                    } else if inc.last.elapsed() > Duration::from_millis(200) {
                        inc.last = Instant::now();
                        let (got, size) = (inc.got, inc.size);
                        self.emit(VoipEvent::Fetching { aid, got, size });
                    }
                }
            }
            wire::JSON => {
                let Ok(v) = serde_json::from_slice::<Value>(&body) else { return true };
                match v["t"].as_str().unwrap_or("") {
                    "attach.start" => {
                        let aid = v["aid"].as_u64().unwrap_or(0) as u32;
                        let Some(to) = self.fetches.lock().unwrap().remove(&aid) else { return true };
                        let name = v["name"].as_str().unwrap_or("file");
                        let size = v["size"].as_u64().unwrap_or(0);
                        let new = |sink| Incoming { sink, size, got: 0, preview: to.preview, last: Instant::now() };
                        if to.preview {
                            if size > super::server::MAX_ATTACHMENT {
                                self.emit(VoipEvent::Fetched { aid, result: Err("Too big to show in chat.".into()), preview: true });
                                return true;
                            }
                            self.incoming.insert(aid, new(Sink::Memory(Vec::with_capacity(size as usize))));
                            return true;
                        }
                        let rel = crate::share::safe_relative(name).and_then(|p| p.file_name().map(PathBuf::from));
                        let target = crate::share::unique(&to.dir.join(rel.unwrap_or_else(|| PathBuf::from("attachment"))));
                        let _ = std::fs::create_dir_all(&to.dir);
                        let part = target.with_extension("kcpart");
                        match File::create(&part) {
                            Ok(file) => {
                                self.incoming.insert(aid, new(Sink::Disk { file, part, target }));
                            }
                            Err(e) => self.emit(VoipEvent::Fetched { aid, result: Err(format!("Couldn't save: {e}")), preview: false }),
                        }
                    }
                    "attach.done" => {
                        let aid = v["aid"].as_u64().unwrap_or(0) as u32;
                        if let Some(inc) = self.incoming.remove(&aid) {
                            let result = if inc.got != inc.size {
                                inc.sink.discard();
                                Err("The download was cut short.".into())
                            } else {
                                match inc.sink {
                                    Sink::Disk { file, part, target } => {
                                        drop(file);
                                        std::fs::rename(&part, &target).map(|_| target).map_err(|e| e.to_string())
                                    }
                                    Sink::Memory(data) => {
                                        super::keep_preview(self.gen, aid, data);
                                        Ok(PathBuf::new())
                                    }
                                }
                            };
                            self.emit(VoipEvent::Fetched { aid, result, preview: inc.preview });
                        }
                    }
                    "attach.missing" => {
                        let aid = v["aid"].as_u64().unwrap_or(0) as u32;
                        let preview = self.fetches.lock().unwrap().remove(&aid).is_some_and(|f| f.preview);
                        let why = v["error"].as_str().unwrap_or("That file is no longer in the room.").to_string();
                        self.emit(VoipEvent::Fetched { aid, result: Err(why), preview });
                    }
                    "attach.pull" => {
                        // Someone is downloading a file kept on this PC.
                        let tid = v["tid"].as_u64().unwrap_or(0) as u32;
                        let rid = v["rid"].as_u64().unwrap_or(0) as u32;
                        let file = self.offers.files.lock().unwrap().get(&tid).cloned();
                        let out = self.sides.files.lock().unwrap().clone().unwrap_or_else(|| self.main.clone());
                        let offers = self.offers.clone();
                        std::thread::spawn(move || push_offer(file, rid, out, offers));
                    }
                    "attach.cancel" => {
                        let rid = v["rid"].as_u64().unwrap_or(0) as u32;
                        self.offers.cancelled.lock().unwrap().insert(rid);
                    }
                    "channel.ok" | "pong" if is_ignored_frame(&v) => {}
                    t => {
                        let closed = t == "closed";
                        self.emit(VoipEvent::Message(v));
                        if closed {
                            return false;
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }
}

fn is_ignored_frame(v: &Value) -> bool {
    matches!(v["t"].as_str(), Some("channel.ok"))
        || (v["t"].as_str() == Some("pong") && v["n"].as_u64() == Some(0))
}

/// Connects to the room over TCP on 127.0.0.1:`tcp_port`, retrying while the
/// official TailCat tunnel comes up (the first connection can take a few
/// seconds). When `direct_udp_port` is given (the host connecting over
/// loopback), the UDP media socket attaches immediately; joined members attach
/// UDP via [`Conn::attach_media`] once the room sends its `kc-voip --udp`
/// address inside the TCP tunnel.
pub fn connect(
    tcp_port: u16,
    direct_udp_port: Option<u16>,
    name: String,
    host_token: Option<String>,
    settings: Arc<super::audio::Settings>,
    gen: u64,
    proxy: EventLoopProxy<UserEvent>,
) -> Conn {
    let (tx, rx) = sync_channel::<Out>(512);
    let mixer = Arc::new(Mixer::with_settings(settings));
    let alive = Arc::new(AtomicBool::new(true));
    let fetches: Arc<Mutex<HashMap<u32, Fetch>>> = Arc::default();
    let sides: Arc<Sides> = Arc::default();
    let offers: Arc<Offers> = Arc::default();
    let room_offers = Arc::new(AtomicBool::new(false));
    let room_media = Arc::new(AtomicBool::new(false));
    let (of, ro, rm, main_tx) = (offers.clone(), room_offers.clone(), room_media.clone(), tx.clone());
    let link: Arc<media::Link> = Arc::default();
    let shared_sound: Arc<super::share_audio::ShareAudio> = Arc::default();
    let media: Arc<Mutex<Option<media::Sender>>> = Arc::default();
    let media_started = Arc::new(AtomicBool::new(false));
    let keepalive_stop = Arc::new((Mutex::new(false), Condvar::new()));
    let ss = shared_sound.clone();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, tcp_port));
    let (m, a, fx, sd, lk, keys, ka_tx, ks, mslot, mstart) = (
        mixer.clone(),
        alive.clone(),
        fetches.clone(),
        sides.clone(),
        link.clone(),
        tx.clone(),
        tx.clone(),
        keepalive_stop.clone(),
        media.clone(),
        media_started.clone(),
    );
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(75);
        // "layers": this version understands frame-rate layers (see media::Thinning).
        let hello = json!({ "t": "hello", "v": super::server::PROTOCOL, "layers": true, "name": name, "host": host_token });
        let (mut stream, welcome) = loop {
            if !a.load(Ordering::Relaxed) {
                return;
            }
            if Instant::now() > deadline {
                emit(&proxy, gen, VoipEvent::Failed(
                    "Couldn't reach the room. Check the code, and that the host still has it open.".into(),
                ));
                return;
            }
            match try_join_attempt(addr, &hello) {
                JoinAttempt::Welcome(s, w) => break (s, w),
                JoinAttempt::Closed(why) => {
                    emit(&proxy, gen, VoipEvent::Failed(why));
                    return;
                }
                JoinAttempt::Retry => std::thread::sleep(Duration::from_secs(1)),
            }
        };
        let Some((id, key)) = udp_room(&welcome) else {
            emit(&proxy, gen, VoipEvent::Failed(
                "The host has an older Portside. Ask them to update (the Launcher can do it), then join again.".into(),
            ));
            return;
        };
        ro.store(welcome["offers"] == true, Ordering::Relaxed);
        rm.store(welcome["mediaOnly"] == true, Ordering::Relaxed);
        let Ok(w) = stream.try_clone() else { return };
        wire::writer(w, rx);

        // The files connection, before the room shows, so even the first
        // image previews come on it.
        if let Some(s) = open_side(addr, id as u64, key, "files") {
            let reader = Reader {
                fetches: fx.clone(),
                incoming: HashMap::new(),
                offers: of.clone(),
                sides: sd.clone(),
                main: main_tx.clone(),
                proxy: proxy.clone(),
                gen,
            };
            side(s, 64, &sd.files, reader, a.clone(), sd.clone());
        }

        // Host attaches its loopback UDP media socket straight away.
        if let Some(uport) = direct_udp_port {
            if !mstart.swap(true, Ordering::AcqRel) {
                if let Err(e) = attach_media_inner(uport, id, key.to_string(), mslot, m.clone(), ss, lk, keys, gen, proxy.clone()) {
                    mstart.store(false, Ordering::Release);
                    emit(&proxy, gen, VoipEvent::Media("failed"));
                    emit(&proxy, gen, VoipEvent::Message(json!({ "t": "media.err", "error": e })));
                }
            }
        }
        emit(&proxy, gen, VoipEvent::Welcome(welcome));
        // Every connected member (especially the room host, who skips UI link
        // pings, and anyone paused in a modal dialog) keeps the 100s server and
        // client TCP read timeouts alive while only UDP voice/video is flowing.
        spawn_keepalive(ka_tx, a.clone(), ks.clone(), Duration::from_secs(25));

        // Speaking lights: who the mixer heard lately, sent only on change.
        let (sm, sa, sp) = (m.clone(), a.clone(), proxy.clone());
        std::thread::spawn(move || {
            let mut last: Vec<u16> = Vec::new();
            while sa.load(Ordering::Relaxed) {
                let now = sm.speaking();
                if now != last {
                    emit(&sp, gen, VoipEvent::Speaking(now.clone()));
                    last = now;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        });

        stream.set_read_timeout(Some(Duration::from_secs(100))).ok();
        let mut reader = Reader { fetches: fx, incoming: HashMap::new(), offers: of, sides: sd.clone(), main: main_tx, proxy: proxy.clone(), gen };
        loop {
            match wire::read(&mut stream) {
                Ok((kind, body)) => {
                    if !reader.frame(kind, body) {
                        break;
                    }
                }
                Err(_) => {
                    if a.load(Ordering::Relaxed) {
                        emit(&proxy, gen, VoipEvent::Failed("Lost the connection to the room.".into()));
                    }
                    break;
                }
            }
        }
        a.store(false, Ordering::Relaxed);
        *ks.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        ks.1.notify_all();
        if let Some(tx) = sd.files.lock().unwrap().take() {
            let _ = tx.try_send(Out::Close);
        }
    });
    Conn { tx, mixer, fetches, media, media_started, link, shared_sound, sides, offers, room_offers, room_media, alive, keepalive_stop }
}

/// Our member id and key, if the room speaks our split TCP/UDP protocol.
fn udp_room(welcome: &Value) -> Option<(u16, &str)> {
    let id = welcome["you"].as_u64().filter(|v| *v <= u16::MAX as u64)? as u16;
    let key = welcome["key"].as_str().filter(|k| !k.is_empty())?;
    let ver = welcome["v"].as_u64().unwrap_or(0);
    (welcome["udp"] == true && ver >= super::server::PROTOCOL).then_some((id, key))
}

/// This member's UDP socket for voice and video: on 127.0.0.1, connected to
/// the room's UDP port (or the local end of the `kc-voip --udp` tunnel).
pub fn udp_socket(room: SocketAddr) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    s.connect(room)?;
    Ok(s)
}

/// Opens a side connection and waits for the room to accept it.
fn open_side(addr: SocketAddr, id: u64, key: &str, kind: &str) -> Option<TcpStream> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.write_all(&wire::json(&json!({ "t": "channel", "kind": kind, "id": id, "key": key }))).ok()?;
    match wire::read(&mut s) {
        Ok((wire::JSON, body)) => {
            let v: Value = serde_json::from_slice(&body).ok()?;
            (v["t"] == "channel.ok").then_some(s)
        }
        _ => None,
    }
}

/// Runs an accepted files connection: its writer, and a reader until it or
/// the member's main connection closes. Afterwards attachments go back to
/// the main connection.
fn side(mut s: TcpStream, cap: usize, slot: &Mutex<Option<SyncSender<Out>>>, mut reader: Reader, alive: Arc<AtomicBool>, sides: Arc<Sides>) {
    let Ok(w) = s.try_clone() else { return };
    let (tx, rx) = sync_channel::<Out>(cap);
    wire::writer(w, rx);
    *slot.lock().unwrap() = Some(tx);
    std::thread::spawn(move || {
        // Quiet is normal here; the main connection decides when the room is gone.
        s.set_read_timeout(Some(Duration::from_secs(30))).ok();
        while alive.load(Ordering::Relaxed) {
            match wire::read(&mut s) {
                Ok((kind, body)) => {
                    if !reader.frame(kind, body) {
                        break;
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => continue,
                Err(_) => break,
            }
        }
        if let Some(tx) = sides.files.lock().unwrap().take() {
            let _ = tx.try_send(Out::Close);
        }
    });
}

enum JoinAttempt {
    Welcome(TcpStream, Value),
    Closed(String),
    Retry,
}

fn try_join_attempt(addr: SocketAddr, hello: &Value) -> JoinAttempt {
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) else {
        return JoinAttempt::Retry;
    };
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(20))).ok();
    if s.write_all_frame(hello).is_none() {
        return JoinAttempt::Retry;
    }
    match wire::read(&mut s) {
        Ok((wire::JSON, body)) => {
            let Ok(v) = serde_json::from_slice::<Value>(&body) else {
                return JoinAttempt::Retry;
            };
            match v["t"].as_str() {
                Some("welcome") => JoinAttempt::Welcome(s, v),
                Some("closed") => JoinAttempt::Closed(
                    v["reason"].as_str().unwrap_or("The room closed the connection.").to_string(),
                ),
                _ => JoinAttempt::Retry,
            }
        }
        _ => JoinAttempt::Retry,
    }
}

#[cfg(test)]
fn try_join(addr: SocketAddr, hello: &Value) -> Option<(TcpStream, Value)> {
    match try_join_attempt(addr, hello) {
        JoinAttempt::Welcome(s, v) => Some((s, v)),
        _ => None,
    }
}

trait WriteFrame {
    fn write_all_frame(&mut self, v: &Value) -> Option<()>;
}

impl WriteFrame for TcpStream {
    fn write_all_frame(&mut self, v: &Value) -> Option<()> {
        self.write_all(&wire::json(v)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::server::{RoomServer, PROTOCOL};
    use super::*;

    fn hello(name: &str, host: Option<&str>) -> Value {
        json!({ "t": "hello", "v": PROTOCOL, "layers": true, "name": name, "host": host })
    }

    fn next_json(s: &mut TcpStream, t: &str) -> Value {
        loop {
            let (kind, body) = wire::read(s).unwrap();
            if kind == wire::JSON {
                let v: Value = serde_json::from_slice(&body).unwrap();
                if v["t"] == t {
                    return v;
                }
            }
        }
    }

    fn send_raw(s: &mut TcpStream, bytes: Vec<u8>) {
        s.write_all(&bytes).unwrap();
    }

    /// A member's UDP socket, registered with the room.
    fn udp_member(port: u16, welcome: &Value) -> UdpSocket {
        let u = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).unwrap();
        u.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        u.send(&media::register(welcome["you"].as_u64().unwrap() as u16, welcome["key"].as_str().unwrap())).unwrap();
        let mut b = [0u8; 16];
        let n = u.recv(&mut b).unwrap();
        assert_eq!(&b[..n], &[media::REGISTERED]);
        u
    }

    /// One slow watcher among several: the room sends them fewer frames (the
    /// top frame-rate layer goes), while a watcher who keeps up, and one on an
    /// older version, still get every frame.
    #[test]
    fn a_slow_watcher_gets_fewer_frames_and_no_one_else_does() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut sam, ws) = try_join(addr, &hello("Sam", Some(&room.host_token))).unwrap();
        let (mut fast, wf) = try_join(addr, &hello("Fast", None)).unwrap();
        let (mut slow, wl) = try_join(addr, &hello("Slow", None)).unwrap();
        // An older version doesn't say it understands layers.
        let (mut old, wo) = try_join(addr, &json!({ "t": "hello", "v": PROTOCOL, "name": "Old" })).unwrap();
        let sam_id = ws["you"].as_u64().unwrap() as u16;
        let (us, uf, ul, uo) = (
            udp_member(room.udp_port, &ws),
            udp_member(room.udp_port, &wf),
            udp_member(room.udp_port, &wl),
            udp_member(room.udp_port, &wo),
        );
        sam.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "vp8" })).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        for s in [&mut fast, &mut slow, &mut old] {
            s.write_all_frame(&json!({ "t": "watch", "id": sam_id })).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));

        // Frames in three layers (0,2,1,2, ...), one piece each.
        let mut chain = media::LayerChain::default();
        let mut send = |frames: std::ops::Range<u32>| {
            for f in frames {
                let (key, layer) = (f == 0, [0, 2, 1, 2][(f % 4) as usize]);
                let back = chain.back(f, key, layer).unwrap();
                chain.sent(f, key, layer);
                for p in media::layered_pieces(f, key, layer, back, f as u64 * 33_333, &[f as u8; 500]) {
                    us.send(&p).unwrap();
                }
            }
        };
        let frames_got = |u: &UdpSocket| -> Vec<u32> {
            let mut got = Vec::new();
            while let Some(d) = udp_within(u, media::VIDEO, Duration::from_millis(400)) {
                got.push(media::u32_at(&d, 3));
            }
            got
        };
        send(0..4);
        for u in [&uf, &ul, &uo] {
            assert_eq!(frames_got(u), vec![0, 1, 2, 3]);
        }
        // Slow (and Old) say they're falling well behind.
        let behind = media::Report { loss: 0.0, delay_ms: 900, shown: 10, dropped: 0 };
        for _ in 0..2 {
            ul.send(&behind.datagram(sam_id)).unwrap();
            uo.send(&behind.datagram(sam_id)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        send(4..12);
        assert_eq!(frames_got(&uf), (4..12).collect::<Vec<_>>(), "a watcher who keeps up gets everything");
        assert_eq!(frames_got(&ul), vec![4, 6, 8, 10], "the slow one loses only the top layer");
        assert_eq!(frames_got(&uo), (4..12).collect::<Vec<_>>(), "an older version gets everything, as before");
        let _ = (&mut fast, &mut slow, &mut old);
    }

    /// The next datagram of `kind`, waiting up to `within`. Windows reports
    /// an earlier datagram's "port unreachable" on the next receive as a
    /// connection reset; that isn't an answer, so it keeps waiting.
    fn udp_within(u: &UdpSocket, kind: u8, within: Duration) -> Option<Vec<u8>> {
        let until = std::time::Instant::now() + within;
        let mut b = vec![0u8; 2048];
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            u.set_read_timeout(Some(left)).unwrap();
            match u.recv(&mut b) {
                Ok(n) if b[0] == kind => return Some(b[..n].to_vec()),
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => return None,
            }
        }
    }

    /// The next datagram of `kind`, which should come: up to 3 seconds, so a
    /// busy test machine doesn't fail it.
    fn next_udp(u: &UdpSocket, kind: u8) -> Option<Vec<u8>> {
        udp_within(u, kind, Duration::from_secs(3))
    }

    /// True if no datagram of `kind` comes within half a second.
    fn no_udp(u: &UdpSocket, kind: u8) -> bool {
        udp_within(u, kind, Duration::from_millis(500)).is_none()
    }

    /// A real room over loopback: two members, a chat message, and voice
    /// relayed from one to the other over UDP.
    #[test]
    fn room_end_to_end() {
        let room = RoomServer::start("Test room").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut a, wa) = try_join(addr, &hello("Ann", Some(&room.host_token))).unwrap();
        let (mut b, wb) = try_join(addr, &hello("Ann", None)).unwrap();
        assert_eq!(wa["room"], "Test room");
        assert_eq!(wb["name"], "Ann 2", "duplicate names get a number");
        assert_eq!(wa["udp"], true, "voice and video go over UDP");
        assert_ne!(room.port, room.udp_port, "TCP and UDP bind their own ports");

        let members = next_json(&mut a, "members");
        assert!(members["members"][0]["host"].as_bool().unwrap());

        a.write_all_frame(&json!({ "t": "chat", "text": "hi there" })).unwrap();
        let mut msg = next_json(&mut b, "chat");
        while msg["system"] == true {
            msg = next_json(&mut b, "chat");
        }
        assert_eq!(msg["text"], "hi there");
        assert_eq!(msg["name"], "Ann");

        // Both join voice; A's packet reaches B over UDP, tagged with A's id.
        let (ua, ub) = (udp_member(room.udp_port, &wa), udp_member(room.udp_port, &wb));
        a.write_all_frame(&json!({ "t": "voice", "on": true })).unwrap();
        b.write_all_frame(&json!({ "t": "voice", "on": true })).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let opus = vec![0x48u8; 120]; // stands in for an Opus packet
        ua.send(&media::voice(7, &opus)).unwrap();
        let got = next_udp(&ub, media::VOICE).expect("voice relayed over UDP");
        assert_eq!(media::u16_at(&got, 1), wa["you"].as_u64().unwrap() as u16);
        assert_eq!(media::u32_at(&got, 3), 7);
        assert_eq!(&got[7..], &opus[..]);
        assert!(no_udp(&ua, media::VOICE), "nobody hears themselves");

        // Ping answers with the same number.
        b.write_all_frame(&json!({ "t": "ping", "n": 42 })).unwrap();
        assert_eq!(next_json(&mut b, "pong")["n"], 42);

        // Ending the room tells everyone.
        drop(room);
        assert_eq!(next_json(&mut b, "closed")["t"], "closed");
    }

    /// From 0.15: voice channels (voice only reaches the same channel, the host
    /// moves people), watching two shares at once with viewer counts, ringing
    /// someone into voice, and sharers' preview pictures.
    #[test]
    fn channels_several_streams_rings_and_previews() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut h, wh) = try_join(addr, &hello("Host", Some(&room.host_token))).unwrap();
        let (mut a, wa) = try_join(addr, &hello("Ann", None)).unwrap();
        let (mut b, wb) = try_join(addr, &hello("Bo", None)).unwrap();
        let (hid, aid, bid) = (wh["you"].as_u64().unwrap() as u16, wa["you"].as_u64().unwrap() as u16, wb["you"].as_u64().unwrap() as u16);
        let (uh, ua, ub) = (udp_member(room.udp_port, &wh), udp_member(room.udp_port, &wa), udp_member(room.udp_port, &wb));

        // A second channel; Ann and the host in General, Bo in it.
        h.write_all_frame(&json!({ "t": "channels", "action": "add", "name": "Raid" })).unwrap();
        let raid = loop {
            let m = next_json(&mut b, "members");
            if let Some(c) = m["channels"].as_array().unwrap().iter().find(|c| c["name"] == "Raid") {
                break c["id"].as_u64().unwrap();
            }
        };
        // Only the host can make channels.
        a.write_all_frame(&json!({ "t": "channels", "action": "add", "name": "Nope" })).unwrap();
        h.write_all_frame(&json!({ "t": "voice", "on": true })).unwrap();
        a.write_all_frame(&json!({ "t": "voice", "on": true, "channel": 1 })).unwrap();
        b.write_all_frame(&json!({ "t": "voice", "on": true, "channel": raid })).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        ua.send(&media::voice(1, &[1; 60])).unwrap();
        assert_eq!(media::u16_at(&next_udp(&uh, media::VOICE).unwrap(), 1), aid, "same channel hears it");
        assert!(no_udp(&ub, media::VOICE), "another channel doesn't");
        // The host moves Ann to Raid: now Bo hears her and the host doesn't.
        h.write_all_frame(&json!({ "t": "mod", "action": "move", "id": aid, "channel": raid })).unwrap();
        assert!(next_json(&mut a, "notice")["text"].as_str().unwrap().contains("moved you to Raid"));
        ua.send(&media::voice(2, &[2; 60])).unwrap();
        assert_eq!(media::u32_at(&next_udp(&ub, media::VOICE).unwrap(), 3), 2);
        assert!(no_udp(&uh, media::VOICE));
        let members = loop {
            let m = next_json(&mut h, "members");
            if m["channels"].as_array().unwrap().len() == 2 && m["members"].as_array().unwrap().iter().any(|x| x["id"] == aid && x["channel"] == raid) {
                break m;
            }
        };
        assert!(!members["channels"].as_array().unwrap().iter().any(|c| c["name"] == "Nope"));

        // Ann and Bo both share; the host watches both at once.
        a.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "vp8" })).unwrap();
        b.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "vp8" })).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        h.write_all_frame(&json!({ "t": "watch", "ids": [aid, bid], "id": bid })).unwrap();
        next_json(&mut a, "keyframe");
        next_json(&mut b, "keyframe");
        for (u, n) in [(&ua, 1u32), (&ub, 2)] {
            for p in media::video_pieces(n, true, 1, &[n as u8; 100]) {
                u.send(&p).unwrap();
            }
        }
        let froms: Vec<u16> = (0..2).map(|_| media::u16_at(&next_udp(&uh, media::VIDEO).unwrap(), 1)).collect();
        assert!(froms.contains(&aid) && froms.contains(&bid), "{froms:?}");
        let counts = loop {
            let m = next_json(&mut a, "members");
            let w: Vec<u64> = m["members"].as_array().unwrap().iter().filter(|x| x["id"] == aid || x["id"] == bid).map(|x| x["watchers"].as_u64().unwrap()).collect();
            if w == [1, 1] {
                break w;
            }
        };
        assert_eq!(counts, [1, 1]);

        // Previews: from a sharer only, to everyone.
        a.write_all_frame(&json!({ "t": "thumb", "img": "QUJD" })).unwrap();
        let t = next_json(&mut b, "thumb");
        assert_eq!((t["id"].as_u64().unwrap() as u16, t["img"].as_str().unwrap()), (aid, "QUJD"));
        h.write_all_frame(&json!({ "t": "thumb", "img": "WFla" })).unwrap();

        // Ringing: the one rung hears who, and in which channel.
        h.write_all_frame(&json!({ "t": "ring", "id": bid })).unwrap();
        let r = next_json(&mut b, "ring");
        assert_eq!((r["from"].as_u64().unwrap() as u16, r["name"].as_str().unwrap()), (hid, "Host"));
        // Not again straight away.
        h.write_all_frame(&json!({ "t": "ring", "id": bid })).unwrap();
        b.write_all_frame(&json!({ "t": "ping", "n": 5 })).unwrap();
        loop {
            let (kind, body) = wire::read(&mut b).unwrap();
            let v: Value = if kind == wire::JSON { serde_json::from_slice(&body).unwrap() } else { continue };
            assert_ne!(v["t"], "ring", "rung twice");
            assert!(!(v["t"] == "thumb" && v["img"] == "WFla"), "a non-sharer's preview went out");
            if v["t"] == "pong" {
                break;
            }
        }
        // Removing Raid sends its people back to General.
        h.write_all_frame(&json!({ "t": "channels", "action": "remove", "channel": raid })).unwrap();
        loop {
            let m = next_json(&mut h, "members");
            if m["channels"].as_array().unwrap().len() == 1 {
                assert!(m["members"].as_array().unwrap().iter().all(|x| x["channel"] == 1));
                break;
            }
        }
    }

    /// Older clients (before split TCP/UDP & multi-channel protocol) are turned
    /// away with a clear message telling them to update.
    #[test]
    fn old_clients_are_told_to_update() {
        let room = RoomServer::start("Test").unwrap();
        for v in 1..PROTOCOL {
            let mut s = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, room.port))).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all_frame(&json!({ "t": "hello", "v": v, "name": "Old" })).unwrap();
            let bye = next_json(&mut s, "closed");
            assert!(bye["reason"].as_str().unwrap().contains("newer Portside"));
        }
    }

    /// Voice and video only come from an address registered with the right
    /// member key; anything else on the PC is ignored.
    #[test]
    fn udp_needs_registering_with_the_members_key() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let udp_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.udp_port));
        let (mut a, wa) = try_join(addr, &hello("Ann", None)).unwrap();
        let (mut b, wb) = try_join(addr, &hello("Bo", None)).unwrap();
        let ub = udp_member(room.udp_port, &wb);
        a.write_all_frame(&json!({ "t": "voice", "on": true })).unwrap();
        b.write_all_frame(&json!({ "t": "voice", "on": true })).unwrap();
        std::thread::sleep(Duration::from_millis(150));

        // A stranger's socket, and one with Ann's id but Bo's key.
        let stranger = udp_socket(udp_addr).unwrap();
        stranger.send(&media::voice(1, &[1; 50])).unwrap();
        stranger.send(&media::register(wa["you"].as_u64().unwrap() as u16, wb["key"].as_str().unwrap())).unwrap();
        assert!(no_udp(&stranger, media::REGISTERED), "a wrong key isn't accepted");
        stranger.send(&media::voice(2, &[2; 50])).unwrap();
        assert!(no_udp(&ub, media::VOICE), "unregistered voice isn't relayed");

        // Ann registered: her voice gets through.
        let ua = udp_member(room.udp_port, &wa);
        ua.send(&media::voice(3, &[3; 50])).unwrap();
        assert_eq!(media::u32_at(&next_udp(&ub, media::VOICE).unwrap(), 3), 3);
    }

    /// Attachments, screen video to watchers only (with resends and reports),
    /// and the host's mute and kick.
    #[test]
    fn room_files_screen_and_host_controls() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut host, wh) = try_join(addr, &hello("Hana", Some(&room.host_token))).unwrap();
        let (mut ben, wb) = try_join(addr, &hello("Ben", None)).unwrap();
        let (mut cy, wc) = try_join(addr, &hello("Cy", None)).unwrap();
        assert_eq!(wh["host"], true);
        assert_eq!(wb["host"], false);
        let ben_id = wb["you"].as_u64().unwrap();
        let cy_id = wc["you"].as_u64().unwrap() as u16;

        // Ben attaches a file on his files connection; it shows in chat for
        // everyone; Cy downloads it on hers.
        let mut ben_files = open_side(addr, ben_id, wb["key"].as_str().unwrap(), "files").unwrap();
        let mut cy_files = open_side(addr, cy_id as u64, wc["key"].as_str().unwrap(), "files").unwrap();
        assert!(open_side(addr, ben_id, wc["key"].as_str().unwrap(), "files").is_none(), "someone else's key is refused");
        assert!(open_side(addr, ben_id, wb["key"].as_str().unwrap(), "video").is_none(), "video has no TCP connection");
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        // Only photos and videos go to the host; anything else is refused there
        // (a newer app offers it from the sender's PC instead).
        ben_files.write_all_frame(&json!({ "t": "attach.begin", "tid": 9, "name": "notes.zip", "size": 10 })).unwrap();
        let refused = next_json(&mut ben_files, "attach.err");
        assert_eq!(refused["tid"], 9);
        assert!(refused["error"].as_str().unwrap().contains("photos and videos"));
        ben_files.write_all_frame(&json!({ "t": "attach.begin", "tid": 1, "name": "pic.png", "size": payload.len() })).unwrap();
        for chunk in payload.chunks(wire::FILE_CHUNK) {
            send_raw(&mut ben_files, wire::binary(wire::FILE, &1u32.to_be_bytes(), chunk));
        }
        ben_files.write_all_frame(&json!({ "t": "attach.end", "tid": 1, "text": "look" })).unwrap();
        assert_eq!(next_json(&mut ben_files, "attach.ok")["tid"], 1);
        let mut msg = next_json(&mut cy, "chat");
        while msg["file"].is_null() {
            msg = next_json(&mut cy, "chat");
        }
        assert_eq!(msg["file"]["image"], true);
        assert_eq!(msg["text"], "look");
        let aid = msg["file"]["aid"].as_u64().unwrap();
        cy.write_all_frame(&json!({ "t": "attach.get", "aid": aid })).unwrap();
        assert_eq!(next_json(&mut cy_files, "attach.start")["size"], payload.len());
        let mut got = Vec::new();
        loop {
            let (kind, body) = wire::read(&mut cy_files).unwrap();
            if kind == wire::FILE {
                got.extend_from_slice(&body[4..]);
            } else if kind == wire::JSON && serde_json::from_slice::<Value>(&body).unwrap()["t"] == "attach.done" {
                break;
            }
        }
        assert_eq!(got, payload);

        // Ben shares his screen; only Cy watches, so only Cy gets the pieces,
        // and Ben is asked for a key frame when Cy starts watching.
        let (ub, uc, uh) = (udp_member(room.udp_port, &wb), udp_member(room.udp_port, &wc), udp_member(room.udp_port, &wh));
        ben.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "vp8" })).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        cy.write_all_frame(&json!({ "t": "watch", "id": ben_id })).unwrap();
        next_json(&mut ben, "keyframe");
        let frame: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let pieces = media::video_pieces(5, true, 123, &frame);
        assert_eq!(pieces.len(), 3);
        for p in &pieces {
            ub.send(p).unwrap();
        }
        let mut asm = media::Assembler::new(ben_id as u16, Instant::now());
        let mut out = Vec::new();
        for _ in 0..3 {
            out.extend(asm.datagram(&next_udp(&uc, media::VIDEO).expect("a piece for the watcher"), Instant::now()));
        }
        assert_eq!(out.len(), 1);
        assert!(out[0].key);
        assert_eq!(out[0].ts, 123);
        assert_eq!(out[0].data, frame);
        assert!(no_udp(&uh, media::VIDEO), "the host isn't watching");

        // Cy asks for piece 1 again (a NACK); the room resends it from its buffer.
        let mut nack = vec![media::NACK];
        nack.extend_from_slice(&(ben_id as u16).to_be_bytes());
        nack.extend_from_slice(&5u32.to_be_bytes());
        nack.extend_from_slice(&1u16.to_be_bytes());
        // Asked again if nothing comes, as a real watcher does: on a busy
        // Windows machine a single loopback datagram (the NACK or its answer)
        // can be dropped, which once failed a release build.
        let again = (0..5)
            .find_map(|_| {
                uc.send(&nack).unwrap();
                udp_within(&uc, media::VIDEO, Duration::from_secs(1))
            })
            .expect("resent");
        assert_eq!(media::u16_at(&again, 2 + 5), 1, "piece 1");
        // Only what was asked for (a late answer to an earlier ask is piece 1 too).
        while let Some(more) = udp_within(&uc, media::VIDEO, Duration::from_millis(500)) {
            assert_eq!(media::u16_at(&more, 2 + 5), 1, "only what was asked for");
        }
        // The host isn't watching Ben, so the room won't resend to them.
        uh.send(&nack).unwrap();
        assert!(no_udp(&uh, media::VIDEO));

        // The share's sound goes to its watchers only, tagged with the sharer.
        ub.send(&media::share_audio(9, &[7; 120])).unwrap();
        let snd = next_udp(&uc, media::SHARE_AUDIO).expect("the watcher hears the share");
        assert_eq!((media::u16_at(&snd, 1), media::u32_at(&snd, 3)), (ben_id as u16, 9));
        assert_eq!(&snd[7..], &[7; 120][..]);
        assert!(no_udp(&uh, media::SHARE_AUDIO), "the host isn't watching");
        assert!(no_udp(&ub, media::SHARE_AUDIO), "the sharer doesn't hear it back");
        // Someone not sharing can't send share sound.
        uh.send(&media::share_audio(1, &[1; 50])).unwrap();
        assert!(no_udp(&uc, media::SHARE_AUDIO));
        // What the screen message says about it reaches everyone.
        ben.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "avc1.640028", "audio": true, "paused": true, "label": "Minecraft" })).unwrap();
        // (Earlier member lists may still be queued; take the one with it.)
        let me = loop {
            let members = next_json(&mut cy, "members");
            let me = members["members"].as_array().unwrap().iter().find(|m| m["id"] == ben_id).unwrap().clone();
            if me["screen"]["label"] == "Minecraft" {
                break me;
            }
        };
        assert_eq!((me["screen"]["audio"].clone(), me["screen"]["paused"].clone(), me["screen"]["label"].clone()), (json!(true), json!(true), json!("Minecraft")));

        // Cy's report reaches Ben, tagged with Cy's id.
        uc.send(&asm.report()).unwrap();
        let (from, _) = media::Report::decode(&next_udp(&ub, media::REPORT).expect("report to the sharer")).unwrap();
        assert_eq!(from, cy_id);

        // Only the host can moderate: Cy's attempt does nothing.
        cy.write_all_frame(&json!({ "t": "mod", "action": "mute", "id": ben_id })).unwrap();
        // The host mutes Ben for everyone: Ben is told, the room is told, and his voice stops.
        for (s, on) in [(&mut ben, true), (&mut cy, true)] {
            s.write_all_frame(&json!({ "t": "voice", "on": on })).unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        ub.send(&media::voice(1, &[5; 40])).unwrap();
        assert!(next_udp(&uc, media::VOICE).is_some(), "Cy hears Ben before the mute");
        host.write_all_frame(&json!({ "t": "mod", "action": "mute", "id": ben_id })).unwrap();
        assert!(next_json(&mut ben, "notice")["text"].as_str().unwrap().contains("muted you"));
        let mut sys = next_json(&mut cy, "chat");
        while !sys["text"].as_str().unwrap_or("").contains("for everyone") {
            sys = next_json(&mut cy, "chat");
        }
        assert_eq!(sys["text"], "Hana muted Ben for everyone");
        ub.send(&media::voice(2, &[5; 40])).unwrap();
        assert!(no_udp(&uc, media::VOICE), "muted for everyone: not relayed");
        // Earlier member updates may still be queued; the newest shows the mute.
        host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        loop {
            let members = next_json(&mut host, "members");
            let ben_row = members["members"].as_array().unwrap().iter().find(|m| m["id"] == ben_id).cloned();
            if ben_row.is_some_and(|r| r["smuted"] == true) {
                break;
            }
        }

        // And disconnects him: Ben gets the reason, everyone sees why he left.
        host.write_all_frame(&json!({ "t": "mod", "action": "kick", "id": ben_id })).unwrap();
        assert!(next_json(&mut ben, "closed")["reason"].as_str().unwrap().contains("disconnected you"));
        let mut sys = next_json(&mut cy, "chat");
        while !sys["text"].as_str().unwrap_or("").contains("disconnected") {
            sys = next_json(&mut cy, "chat");
        }
        assert_eq!(sys["text"], "Ben was disconnected by the host");
        ub.send(&media::voice(3, &[5; 40])).unwrap();
        assert!(no_udp(&uc, media::VOICE), "a kicked member's UDP is ignored");

    }

    /// A file over the host's memory limit stays on its sender's PC: only its
    /// name and size are posted, and it's streamed through the room only when
    /// someone downloads it. Nobody else can feed that stream, and the file
    /// goes when its sender leaves.
    #[test]
    fn big_files_stay_with_their_sender() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (ann, wa) = try_join(addr, &hello("Ann", None)).unwrap();
        let (mut bo, wb) = try_join(addr, &hello("Bo", None)).unwrap();
        assert_eq!(wa["offers"], true);
        assert_eq!(wa["mediaOnly"], true);
        let ann_id = wa["you"].as_u64().unwrap();
        let bo_id = wb["you"].as_u64().unwrap();
        let mut ann_files = open_side(addr, ann_id, wa["key"].as_str().unwrap(), "files").unwrap();
        let mut bo_files = open_side(addr, bo_id, wb["key"].as_str().unwrap(), "files").unwrap();

        // Claimed size over the limit: nothing is sent up front.
        let size = super::super::server::MAX_ATTACHMENT + 1;
        ann_files.write_all_frame(&json!({ "t": "attach.offer", "tid": 7, "name": "big.mkv", "size": size, "text": "movie" })).unwrap();
        assert_eq!(next_json(&mut ann_files, "attach.ok")["tid"], 7);
        let mut msg = next_json(&mut bo, "chat");
        while msg["file"].is_null() {
            msg = next_json(&mut bo, "chat");
        }
        assert_eq!((msg["file"]["size"].as_u64(), msg["file"]["onSender"].clone()), (Some(size), json!(true)));
        let aid = msg["file"]["aid"].as_u64().unwrap();

        // Bo clicks Download: Ann's PC is asked for it.
        bo.write_all_frame(&json!({ "t": "attach.get", "aid": aid })).unwrap();
        assert_eq!(next_json(&mut bo_files, "attach.start")["size"].as_u64(), Some(size));
        let pull = next_json(&mut ann_files, "attach.pull");
        assert_eq!(pull["tid"], 7);
        let rid = pull["rid"].as_u64().unwrap() as u32;

        // Bo can't feed his own download.
        send_raw(&mut bo_files, wire::binary(wire::RELAY, &rid.to_be_bytes(), b"forged"));
        // A short stand-in for the file; done early, Bo sees it cut short.
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i % 253) as u8).collect();
        for chunk in payload.chunks(wire::FILE_CHUNK) {
            send_raw(&mut ann_files, wire::binary(wire::RELAY, &rid.to_be_bytes(), chunk));
        }
        ann_files.write_all_frame(&json!({ "t": "attach.push.done", "rid": rid })).unwrap();
        let mut got = Vec::new();
        loop {
            let (kind, body) = wire::read(&mut bo_files).unwrap();
            if kind == wire::FILE {
                assert_eq!(u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as u64, aid);
                got.extend_from_slice(&body[4..]);
            } else if kind == wire::JSON && serde_json::from_slice::<Value>(&body).unwrap()["t"] == "attach.done" {
                break;
            }
        }
        assert_eq!(got, payload, "only Ann's bytes, in order");

        // Ann leaves: her file goes with her.
        drop(ann_files);
        drop(ann);
        let mut sys = next_json(&mut bo, "chat");
        while !sys["text"].as_str().unwrap_or("").contains("left") {
            sys = next_json(&mut bo, "chat");
        }
        bo.write_all_frame(&json!({ "t": "attach.get", "aid": aid })).unwrap();
        assert_eq!(next_json(&mut bo_files, "attach.missing")["aid"].as_u64(), Some(aid));
    }

    /// The sender's side streams the file as it was posted, and stops when
    /// the room calls it off; a file that changed since isn't sent.
    #[test]
    fn offered_files_stream_from_the_sender() {
        let path = std::env::temp_dir().join(format!("kc-offer-{}.bin", std::process::id()));
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 249) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let offers: Arc<Offers> = Arc::default();
        let (tx, rx) = sync_channel::<Out>(1024);
        push_offer(Some((path.clone(), data.len() as u64)), 9, tx.clone(), offers.clone());
        let mut got = Vec::new();
        let mut done = false;
        while let Ok(Out::Frame(f)) = rx.try_recv() {
            match f[0] {
                wire::RELAY => {
                    assert_eq!(&f[5..9], &9u32.to_be_bytes());
                    got.extend_from_slice(&f[9..]);
                }
                wire::JSON => done = serde_json::from_slice::<Value>(&f[5..]).unwrap()["t"] == "attach.push.done",
                _ => {}
            }
        }
        assert!(done);
        assert_eq!(got, data);

        // Changed since it was posted: refused rather than sent.
        push_offer(Some((path.clone(), 5)), 10, tx.clone(), offers.clone());
        let Ok(Out::Frame(f)) = rx.try_recv() else { panic!("a reply") };
        assert_eq!(serde_json::from_slice::<Value>(&f[5..]).unwrap()["t"], "attach.push.err");

        // Called off: nothing more is sent.
        offers.cancelled.lock().unwrap().insert(11);
        push_offer(Some((path.clone(), data.len() as u64)), 11, tx, offers);
        assert!(rx.try_recv().is_err());
        let _ = std::fs::remove_file(&path);
    }

    /// Discord-style text channels, replies, edits, deletes, reactions, pins,
    /// typing indicators, room rename, and dedicated UDP media announcement.
    #[test]
    fn discord_chat_channels_and_media_announcement() {
        let room = RoomServer::start("Link share").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut host, wh) = try_join(addr, &hello("Host", Some(&room.host_token))).unwrap();
        let (mut peer, wp) = try_join(addr, &hello("Alex", None)).unwrap();
        assert_eq!(wh["textChannels"][0]["name"], "general");
        assert!(wp["media"].is_null(), "media not yet published");

        // Publish UDP media tunnel address: existing members get a broadcast,
        // and new members get it directly in their welcome.
        room.set_media("abcd1234.p5".into());
        let med = next_json(&mut peer, "media");
        assert_eq!(med["port"], room.udp_port);
        assert_eq!(med["addr"], "abcd1234.p5");
        let (_late, wl) = try_join(addr, &hello("Late", None)).unwrap();
        assert_eq!(wl["media"]["port"], room.udp_port);
        assert_eq!(wl["media"]["addr"], "abcd1234.p5");

        // Host creates and edits a text channel (#minecraft); non-host cannot.
        peer.write_all_frame(&json!({ "t": "tchannels", "action": "add", "name": "Blocked" })).unwrap();
        host.write_all_frame(&json!({ "t": "tchannels", "action": "add", "name": "Minecraft!", "topic": "SMP coords" })).unwrap();
        let mc_id = loop {
            let m = next_json(&mut peer, "members");
            if let Some(c) = m["textChannels"].as_array().unwrap().iter().find(|c| c["name"] == "minecraft") {
                assert_eq!(c["topic"], "SMP coords");
                break c["id"].as_u64().unwrap();
            }
        };
        host.write_all_frame(&json!({ "t": "tchannels", "action": "edit", "channel": mc_id, "name": "mc-chat", "topic": "Updated" })).unwrap();
        loop {
            let m = next_json(&mut peer, "members");
            if m["textChannels"].as_array().unwrap().iter().any(|c| c["id"] == mc_id && c["name"] == "mc-chat" && c["topic"] == "Updated") {
                break;
            }
        }

        // Chat + reply + edit + react + pin + typing + delete in the new channel.
        host.write_all_frame(&json!({ "t": "typing", "channel": mc_id })).unwrap();
        let typ = next_json(&mut peer, "typing");
        assert_eq!((typ["channel"].as_u64().unwrap(), typ["name"].as_str().unwrap()), (mc_id, "Host"));

        host.write_all_frame(&json!({ "t": "chat", "channel": mc_id, "text": "Meet at spawn" })).unwrap();
        let m1 = loop {
            let m = next_json(&mut peer, "chat");
            if m["system"] != true && m["channel"] == mc_id {
                break m;
            }
        };
        let mid1 = m1["id"].as_u64().unwrap();

        peer.write_all_frame(&json!({ "t": "chat", "channel": mc_id, "text": "On my way!", "replyTo": mid1 })).unwrap();
        let m2 = loop {
            let m = next_json(&mut host, "chat");
            if m["system"] != true && m["channel"] == mc_id && m["replyTo"] == mid1 {
                break m;
            }
        };
        let mid2 = m2["id"].as_u64().unwrap();
        assert_eq!(m2["replyAuthor"], "Host");
        assert_eq!(m2["replyText"], "Meet at spawn");

        // Edit (author only).
        peer.write_all_frame(&json!({ "t": "chat.edit", "channel": mc_id, "id": mid2, "text": "On my way with food!" })).unwrap();
        let ed = next_json(&mut host, "chat.edit");
        assert_eq!((ed["id"].as_u64().unwrap(), ed["text"].as_str().unwrap()), (mid2, "On my way with food!"));

        // React (toggle on & off).
        host.write_all_frame(&json!({ "t": "chat.react", "channel": mc_id, "id": mid2, "emoji": "🔥" })).unwrap();
        let rx1 = next_json(&mut peer, "chat.react");
        assert_eq!(rx1["reactions"]["🔥"].as_array().unwrap().len(), 1);
        host.write_all_frame(&json!({ "t": "chat.react", "channel": mc_id, "id": mid2, "emoji": "🔥" })).unwrap();
        let rx2 = next_json(&mut peer, "chat.react");
        assert!(rx2["reactions"]["🔥"].is_null());

        // Pin.
        host.write_all_frame(&json!({ "t": "chat.pin", "channel": mc_id, "id": mid1, "pin": true })).unwrap();
        let pin = next_json(&mut peer, "chat.pin");
        assert_eq!((pin["id"].as_u64().unwrap(), pin["pinned"].as_bool().unwrap()), (mid1, true));

        // Delete (host can delete peer's message).
        host.write_all_frame(&json!({ "t": "chat.delete", "channel": mc_id, "id": mid2 })).unwrap();
        let del = next_json(&mut peer, "chat.delete");
        assert_eq!(del["id"].as_u64().unwrap(), mid2);

        // Room rename.
        host.write_all_frame(&json!({ "t": "room.rename", "name": "Game Night" })).unwrap();
        loop {
            let m = next_json(&mut peer, "members");
            if m["room"] == "Game Night" {
                break;
            }
        }

        // Remove text channel (and verify general cannot be removed).
        host.write_all_frame(&json!({ "t": "tchannels", "action": "remove", "channel": 1 })).unwrap();
        host.write_all_frame(&json!({ "t": "tchannels", "action": "remove", "channel": mc_id })).unwrap();
        loop {
            let m = next_json(&mut peer, "members");
            let tcs = m["textChannels"].as_array().unwrap();
            if tcs.len() == 1 {
                assert_eq!(tcs[0]["id"], 1);
                break;
            }
        }

        drop(room);
    }

    /// A new member joining a room hosted by an older Portside is told why it
    /// can't work, instead of joining a silent room.
    #[test]
    fn an_old_host_is_detected() {
        let room = RoomServer::start("Test").unwrap();
        let (_, w) = try_join(SocketAddr::from((Ipv4Addr::LOCALHOST, room.port)), &hello("Ann", None)).unwrap();
        assert!(udp_room(&w).is_some());
        // What a 0.5 room says: no "udp".
        let old = json!({ "t": "welcome", "you": 1, "name": "Ann", "room": "Old", "history": [], "host": false, "key": "k" });
        assert!(udp_room(&old).is_none());
        // What a pre-split room says: udp true but no v: 5.
        let v3 = json!({ "t": "welcome", "you": 1, "name": "Ann", "room": "Old", "history": [], "host": false, "key": "k", "udp": true });
        assert!(udp_room(&v3).is_none());
    }

    /// Between a member and the room, drops every `nth` VIDEO datagram on its
    /// way to the member: a lossy link, for real.
    fn lossy_link(room: u16, nth: usize) -> u16 {
        let front = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = front.local_addr().unwrap().port();
        let back = udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, room))).unwrap();
        let member: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
        let (f2, m2) = (front.try_clone().unwrap(), member.clone());
        let b2 = back.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut b = vec![0u8; 2048];
            while let Ok((n, src)) = f2.recv_from(&mut b) {
                *m2.lock().unwrap() = Some(src);
                let _ = b2.send(&b[..n]);
            }
        });
        std::thread::spawn(move || {
            let mut b = vec![0u8; 2048];
            let mut video = 0;
            loop {
                let Ok(n) = back.recv(&mut b) else { continue };
                if b[0] == media::VIDEO {
                    video += 1;
                    if video % nth == 0 {
                        continue; // lost on the way
                    }
                }
                if let Some(to) = *member.lock().unwrap() {
                    let _ = front.send_to(&b[..n], to);
                }
            }
        });
        port
    }

    /// A screen share end to end, through a link that loses one video
    /// datagram in ten: the sharer's paced sender, the room, and the watcher's
    /// media thread together. Every frame still arrives whole and in order
    /// (missing pieces are asked for again), and the watcher's reports reach
    /// the sharer with the loss in them.
    #[test]
    fn a_screen_share_survives_a_lossy_link() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let udp_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.udp_port));
        let (mut ann, wa) = try_join(addr, &hello("Ann", None)).unwrap();
        let (mut bo, wb) = try_join(addr, &hello("Bo", None)).unwrap();
        let ann_id = wa["you"].as_u64().unwrap() as u16;

        let (events, got) = std::sync::mpsc::channel::<(char, VoipEvent)>();
        let start = |who: char, sock: UdpSocket, w: &Value| {
            let link: Arc<media::Link> = Arc::default();
            let tx = events.clone();
            media::run_member(
                sock,
                w["you"].as_u64().unwrap() as u16,
                w["key"].as_str().unwrap().to_string(),
                Arc::new(Mixer::default()),
                Arc::default(),
                link.clone(),
                |_| {},
                move |ev| {
                    let _ = tx.send((who, ev));
                },
            );
            link
        };
        let ann_sock = udp_socket(udp_addr).unwrap();
        let sender = media::Sender::new(ann_sock.try_clone().unwrap());
        let ann_link = start('a', ann_sock, &wa);
        let bo_link = start('b', udp_socket(SocketAddr::from((Ipv4Addr::LOCALHOST, lossy_link(room.udp_port, 10)))).unwrap(), &wb);

        let wait = |what: &dyn Fn(char, &VoipEvent) -> bool| loop {
            let (who, ev) = got.recv_timeout(Duration::from_secs(5)).expect("timed out");
            if what(who, &ev) {
                return ev;
            }
        };
        // Both registered, in either order.
        let up = std::cell::RefCell::new(std::collections::HashSet::new());
        while up.borrow().len() < 2 {
            wait(&|who, ev| matches!(ev, VoipEvent::Media("ok")) && up.borrow_mut().insert(who));
        }

        ann.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "vp8" })).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        bo_link.watch(&[ann_id]);
        bo.write_all_frame(&json!({ "t": "watch", "id": ann_id })).unwrap();
        next_json(&mut ann, "keyframe");

        // 30 frames: a 60 KB key frame, then 8 KB deltas, at 30 fps.
        sender.set_rate(media::Sender::pace_for(4_000_000));
        let frames: Vec<Vec<u8>> = (0..30u32).map(|n| (0..if n == 0 { 60_000 } else { 8_000 }).map(|i| (i as u32 * 7 + n) as u8).collect()).collect();
        // Stamped with when they really went out, as the encoder's capture
        // times are: a busy test machine sleeps longer than asked, and made-up
        // times would read as the watcher falling behind.
        let start = Instant::now();
        let mut stamps = Vec::new();
        for (n, f) in frames.iter().enumerate() {
            let ts = start.elapsed().as_micros() as u64;
            stamps.push(ts);
            assert!(sender.video(n == 0, media::video_pieces(n as u32, n == 0, ts, f)));
            std::thread::sleep(Duration::from_millis(33));
        }
        for (n, f) in frames.iter().enumerate() {
            match wait(&|who, ev| who == 'b' && matches!(ev, VoipEvent::Video { .. })) {
                VoipEvent::Video { from, key, ts, data } => {
                    assert_eq!((from, key, ts), (ann_id, n == 0, stamps[n]), "frame {n} in order");
                    assert!(data == *f, "frame {n} whole");
                }
                _ => unreachable!(),
            }
        }
        match wait(&|who, ev| who == 'a' && matches!(ev, VoipEvent::VideoReport { report, .. } if report.shown > 0)) {
            VoipEvent::VideoReport { watcher, report } => {
                assert_eq!(watcher, wb["you"].as_u64().unwrap() as u16);
                assert!(report.loss > 0.02, "the loss shows in the report: {report:?}");
            }
            _ => unreachable!(),
        }
        ann_link.stop();
        bo_link.stop();
    }

    #[test]
    fn keepalive_pings_idle_room_without_forwarding_pong_events() {
        let room = RoomServer::start("Keepalive").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut s, _) = try_join(addr, &hello("Host", Some(&room.host_token))).unwrap();

        let (tx, rx) = sync_channel::<Out>(16);
        let alive = Arc::new(AtomicBool::new(true));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        spawn_keepalive(tx, alive.clone(), stop.clone(), Duration::from_millis(25));

        let frame = rx.recv_timeout(Duration::from_secs(2)).expect("keepalive ping sent");
        let Out::Frame(bytes) = frame else { panic!("expected wire frame") };
        assert_eq!(bytes[0], wire::JSON);
        let ping_json: Value = serde_json::from_slice(&bytes[5..]).unwrap();
        assert_eq!(ping_json["t"], "ping");
        assert_eq!(ping_json["n"], 0);
        // wire::writer flushes subsequent 25ms keepalive pings on the socket; confirm the server answers pong n=0.
        let w = s.try_clone().unwrap();
        wire::writer(w, rx);
        let pong = next_json(&mut s, "pong");
        assert_eq!(pong["n"], 0);

        // Verify keepalive pong n=0 is filtered while UI link-check pongs (n >= 1) still forward.
        assert!(is_ignored_frame(&pong));
        assert!(!is_ignored_frame(&json!({ "t": "pong", "n": 1 })));

        // Signalling stop terminates the keepalive worker cleanly.
        alive.store(false, Ordering::Relaxed);
        *stop.0.lock().unwrap() = true;
        stop.1.notify_all();
    }
}
