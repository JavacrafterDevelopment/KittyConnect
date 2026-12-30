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
use std::io::{ErrorKind, Read, Write, Seek};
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
/// or memory (an inline preview, never written to disk), and its key.
#[derive(Clone)]
pub struct Fetch {
    pub dir: PathBuf,
    pub preview: bool,
    key: FileKey,
    /// Whole blocks already saved from an earlier try (0: from the start).
    from: u64,
}

/// A download's part file: beside where it'll be saved, named after the
/// file's key, so a later try (even after a restart) finds it and carries on.
fn part_path(dir: &std::path::Path, key: &FileKey) -> PathBuf {
    use sha2::{Digest, Sha256};
    let fp: String = Sha256::digest(key.key)[..6].iter().map(|b| format!("{b:02x}")).collect();
    let rel = crate::share::safe_relative(&key.name).and_then(|p| p.file_name().map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("attachment"));
    dir.join(format!("{}.{fp}.kcpart", rel.to_string_lossy()))
}

/// A file's own key and real name and size: they travel sealed inside its
/// chat message (the room only has a stand-in name and the sealed size).
#[derive(Clone)]
pub struct FileKey {
    key: [u8; 32],
    name: String,
    size: u64,
    swarm_id: Option<String>,
    /// Text channel id if sent in a channel, `None` for DMs.
    channel: Option<u16>,
}

/// Where a message goes, as the sender sees it: a text channel or a DM.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tgt {
    Channel(u16),
    Dm(u16),
}

impl Tgt {
    /// From the page's {"channel"} or {"dm"}.
    pub fn of(v: &Value) -> Tgt {
        match v["dm"].as_u64() {
            Some(d) if d > 0 => Tgt::Dm(d as u16),
            _ => Tgt::Channel(v["channel"].as_u64().unwrap_or(super::server::TEXT_GENERAL as u64) as u16),
        }
    }

    /// Adds "channel" or "dm" to a message for the room.
    pub fn put(self, v: &mut Value) {
        match self {
            Tgt::Channel(c) => v["channel"] = json!(c),
            Tgt::Dm(d) => v["dm"] = json!(d),
        }
    }
}

fn chat_aad(t: Tgt, from: u16, to: u16) -> Vec<u8> {
    let mut a = Vec::with_capacity(8);
    match t {
        Tgt::Channel(c) => {
            a.extend_from_slice(b"chat");
            a.extend_from_slice(&c.to_be_bytes());
            a.extend_from_slice(&from.to_be_bytes());
        }
        Tgt::Dm(_) => {
            a.extend_from_slice(b"dm");
            a.extend_from_slice(&from.to_be_bytes());
            a.extend_from_slice(&to.to_be_bytes());
        }
    }
    a
}

fn tagged(tag: &[u8], id: u16) -> Vec<u8> {
    let mut a = tag.to_vec();
    a.extend_from_slice(&id.to_be_bytes());
    a
}

/// A stand-in name for the room: just the kind of file (it decides whether a
/// photo or video is kept in memory and how it's shown), never the real name.
fn stand_in(name: &str) -> String {
    if super::server::is_media(name) {
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        format!("file.{ext}")
    } else {
        "file".into()
    }
}

/// Messages we can't open yet (their sender's key hasn't come), kept to try again.
const LOCKED_KEEP: usize = 1000;

/// A member's end-to-end side of the room: keys (see [`super::crypt`]), the
/// keys of files posted, and messages waiting for a key.
pub struct Sealing {
    pub crypt: Arc<super::crypt::Crypt>,
    files: Mutex<HashMap<u32, FileKey>>,
    locked: Mutex<Vec<Value>>,
}

impl Sealing {
    fn new() -> Sealing {
        Sealing { crypt: Arc::new(super::crypt::Crypt::new()), files: Mutex::default(), locked: Mutex::default() }
    }

    /// Seals a message's contents (text, reply, file details) for `t`. None
    /// for a DM whose pair key isn't made yet.
    pub fn seal_chat(&self, t: Tgt, payload: &Value) -> Option<String> {
        let me = self.crypt.me();
        let plain = serde_json::to_vec(payload).unwrap_or_default();
        match t {
            Tgt::Channel(_) => Some(self.crypt.seal_text(&chat_aad(t, me, 0), &plain)),
            Tgt::Dm(peer) => self.crypt.seal_dm(peer, &chat_aad(t, me, peer), &plain),
        }
    }

    /// Seals our screen share's label (the window's app) for the room.
    pub fn seal_label(&self, label: &str) -> String {
        self.crypt.seal_text(&tagged(b"label", self.crypt.me()), label.as_bytes())
    }

    /// Seals a preview picture of our share (base64 of the sealed JPEG).
    pub fn seal_thumb(&self, jpeg: &[u8]) -> String {
        self.crypt.seal_text(&tagged(b"thumb", self.crypt.me()), jpeg)
    }

    /// Opens a chat message or edit in place. False if it can't be opened yet
    /// (it's marked "locked" and kept to try again).
    fn open_chat(&self, m: &mut Value) -> bool {
        if m["system"] == true {
            return true;
        }
        let Some(enc) = m["enc"].as_str().map(str::to_string) else {
            // Only the room's own notes come unsealed; anything else is dropped.
            m["text"] = json!("");
            return true;
        };
        let me = self.crypt.me();
        let from = m["from"].as_u64().unwrap_or(0) as u16;
        let t = Tgt::of(m);
        let plain = match t {
            Tgt::Channel(_) => self.crypt.open_text(from, &chat_aad(t, from, 0), &enc),
            Tgt::Dm(peer) => self.crypt.open_dm(peer, &chat_aad(t, from, if from == me { peer } else { me }), &enc),
        };
        let Some(p) = plain.and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
            m["text"] = json!("");
            m["locked"] = json!(true);
            return false;
        };
        let text = p["text"].as_str().unwrap_or("");
        m["text"] = json!(super::server::clean(text, 2000));
        for k in ["replyAuthor", "replyText"] {
            if let Some(v) = p[k].as_str() {
                m[k] = json!(super::server::clean(v, 120));
            }
        }
        if let (Some(aid), Some(key)) = (m["file"]["aid"].as_u64(), p["file"]["key"].as_str().and_then(super::crypt::key_from_b64)) {
            let name = super::server::clean(p["file"]["name"].as_str().unwrap_or("file"), 120);
            let size = p["file"]["size"].as_u64().unwrap_or(0);
            let channel = match t {
                Tgt::Channel(ch) => Some(ch),
                Tgt::Dm(_) => None,
            };
            let swarm_id = channel
                .and_then(|_| p["file"]["swarm"].as_str())
                .filter(|s| crate::swarm::is_swarm_id(s))
                .map(str::to_string);
            m["file"]["name"] = json!(name);
            m["file"]["size"] = json!(size);
            if let Some(ref sw) = swarm_id {
                m["file"]["swarm"] = json!(sw);
            }
            self.files.lock().unwrap().insert(aid as u32, FileKey { key, name, size, swarm_id, channel });
        }
        // A saved room's record of it, signed by the sender (checked and
        // kept by `voip::hist`, if we keep this room's history).
        if p["h"].is_object() {
            m["h"] = p["h"].clone();
        }
        if let Some(o) = m.as_object_mut() {
            o.remove("enc");
            o.remove("locked");
        }
        true
    }

    /// Opens a message, or keeps it to try again once its key comes.
    fn open_or_keep(&self, m: &mut Value) {
        if !self.open_chat(m) {
            let mut l = self.locked.lock().unwrap();
            if l.len() >= LOCKED_KEEP {
                l.remove(0);
            }
            let mut raw = m.clone();
            raw["text"] = Value::Null;
            l.push(raw);
        }
    }

    /// A key came: what can be opened now.
    fn unlock(&self) -> Vec<Value> {
        let mut l = self.locked.lock().unwrap();
        let mut out = Vec::new();
        l.retain(|raw| {
            let mut m = raw.clone();
            if self.open_chat(&mut m) {
                out.push(m);
                false
            } else {
                true
            }
        });
        out
    }

    /// Opens a member list's sealed share labels.
    fn open_members(&self, v: &mut Value) {
        for m in v["members"].as_array_mut().into_iter().flatten() {
            let id = m["id"].as_u64().unwrap_or(0) as u16;
            if let Some(enc) = m["screen"]["labelEnc"].as_str().filter(|e| !e.is_empty()).map(str::to_string) {
                let label = self.crypt.open_text(id, &tagged(b"label", id), &enc).map(|b| String::from_utf8_lossy(&b).to_string());
                m["screen"]["label"] = json!(super::server::clean(&label.unwrap_or_default(), 60));
            }
            if let Some(o) = m["screen"].as_object_mut() {
                o.remove("labelEnc");
            }
        }
    }
}

/// Files over the host's limit that this member has posted: they stay on this
/// PC and are streamed to the room each time someone downloads one.
#[derive(Default)]
pub struct Offers {
    /// By upload id: the file, the size it had when it was posted, and its key.
    files: Mutex<HashMap<u32, (PathBuf, u64, [u8; 32])>>,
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
    /// End-to-end keys: everything this member sends is sealed with them.
    pub sealing: Arc<Sealing>,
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
            self.sealing.crypt.clone(),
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
    /// connection (or the main one). False if we don't have its key (its
    /// message hasn't opened).
    pub fn fetch(&self, aid: u32, dir: PathBuf, preview: bool) -> bool {
        let Some(key) = self.sealing.files.lock().unwrap().get(&aid).cloned() else { return false };
        // Part of it saved before: ask for the rest, in whole blocks.
        let from = if preview || !super::super::share::resume_on() {
            0
        } else {
            std::fs::metadata(part_path(&dir, &key)).map(|m| m.len() / super::crypt::BLOCK as u64).unwrap_or(0)
        };
        self.fetches.lock().unwrap().insert(aid, Fetch { dir, preview, key, from });
        let mut get = json!({ "t": "attach.get", "aid": aid });
        if from > 0 {
            get["from"] = json!(from);
        }
        self.send(get);
        true
    }

    /// Metadata for a decrypted room attachment: (name, size, optional swarm_id, optional channel_id).
    pub fn file_meta(&self, aid: u32) -> Option<(String, u64, Option<String>, Option<u16>)> {
        let f = self.sealing.files.lock().unwrap().get(&aid)?.clone();
        Some((f.name, f.size, f.swarm_id, f.channel))
    }

    /// A short fingerprint of a file's key, to know it again after reconnecting.
    pub fn file_id(&self, aid: u32) -> Option<String> {
        use sha2::{Digest, Sha256};
        let k = self.sealing.files.lock().unwrap().get(&aid)?.key;
        Some(Sha256::digest(k)[..8].iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Every file in the room's chat that we know the key of, by fingerprint.
    pub fn file_ids(&self) -> Vec<(u32, String)> {
        let aids: Vec<u32> = self.sealing.files.lock().unwrap().keys().copied().collect();
        aids.into_iter().filter_map(|a| self.file_id(a).map(|f| (a, f))).collect()
    }

    /// Sends a file into chat from its own thread, waiting for room in the
    /// queue (never dropping chunks), with progress as it goes.
    /// `payload` is what goes sealed with the file: the text, and the reply's
    /// author and text.
    ///
    /// When `swarm_ctx` is `Some((hub_id, registry))` (non-DM, non-disappearing
    /// channels while in a swarm-capable hub), the piece manifest is hashed on
    /// this background thread and registered as a hub swarm origin without
    /// blocking the UI thread.
    #[allow(clippy::too_many_arguments)]
    pub fn upload(
        &self,
        tid: u32,
        path: PathBuf,
        to: Tgt,
        payload: Value,
        reply_to: Option<u64>,
        swarm_ctx: Option<(String, Arc<crate::swarm::SwarmRegistry>)>,
        gen: u64,
        proxy: EventLoopProxy<UserEvent>,
    ) {
        let tx = self.files_tx();
        let (offers, room_offers) = (self.offers.clone(), self.room_offers.load(Ordering::Relaxed));
        let room_media = self.room_media.load(Ordering::Relaxed);
        let sealing = self.sealing.clone();
        std::thread::spawn(move || {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            let fail = |e: String| emit(&proxy, gen, VoipEvent::Upload { tid, name: name.clone(), sent: 0, size: 0, error: Some(e) });
            let mut f = match File::open(&path) {
                Ok(f) => f,
                Err(e) => return fail(format!("Couldn't open {name}: {e}")),
            };
            let meta = match f.metadata() {
                Ok(m) => m,
                Err(e) => return fail(format!("Couldn't read {name}: {e}")),
            };
            let size = meta.len();
            if size == 0 {
                return fail(format!("{name} is empty."));
            }
            // Optional hub swarm origin hashing — runs off the UI thread.
            let swarm_id = if let Some((hub_id, registry)) = swarm_ctx {
                let stop = AtomicBool::new(false);
                if let Ok(manifest) = crate::swarm::get_or_build_manifest(&path, &name, &stop) {
                    let sid = manifest.swarm_id.clone();
                    registry.register_origin(crate::swarm::OriginSource {
                        swarm_id: sid.clone(),
                        hub_id,
                        name: name.clone(),
                        size,
                        chunk_size: manifest.chunk_size,
                        path: path.clone(),
                        zip_entry: None,
                        mtime_nanos: crate::swarm::mtime_nanos(&meta),
                        manifest,
                        from_share: false,
                    });
                    Some(sid)
                } else {
                    None
                }
            } else {
                None
            };
            // Sealed with its own key, which goes (sealed) in its message
            // with its real name and size; the room only sees a stand-in name
            // and the sealed size.
            let key = super::crypt::file_key();
            let sealed = super::crypt::sealed_size(size);
            let mut payload = payload;
            let mut file_meta = json!({ "name": name, "size": size, "key": super::crypt::key_b64(&key) });
            if let Some(sw) = swarm_id {
                file_meta["swarm"] = json!(sw);
            }
            payload["file"] = file_meta;
            let Some(enc) = sealing.seal_chat(to, &payload) else {
                return fail("Still setting up encryption with them. Try again in a moment.".into());
            };
            // What the host keeps: photos and videos up to the limit.
            let to_host = room_media && super::server::is_media(&name) && sealed <= super::server::MAX_ATTACHMENT;
            if !to_host {
                if !room_offers {
                    return fail(format!("{name} is too big. This room's host has an older Portside."));
                }
                // Not kept by the host: it's posted, and sent from here
                // (sealed) when someone downloads it.
                drop(f);
                offers.files.lock().unwrap().insert(tid, (path.clone(), size, key));
                // "resume": this Portside can send it from part way, for a download that dropped.
                let mut offer = json!({ "t": "attach.offer", "tid": tid, "name": stand_in(&name), "size": sealed, "enc": enc, "resume": true });
                to.put(&mut offer);
                if let Some(rid) = reply_to {
                    offer["replyTo"] = json!(rid);
                }
                if tx.send(Out::Frame(wire::json(&offer))).is_err() {
                    offers.files.lock().unwrap().remove(&tid);
                    return fail("Not connected to the room.".into());
                }
                return emit(&proxy, gen, VoipEvent::Upload { tid, name, sent: size, size, error: None });
            }
            let begin = json!({ "t": "attach.begin", "tid": tid, "name": stand_in(&name), "size": sealed });
            if tx.send(Out::Frame(wire::json(&begin))).is_err() {
                return fail("Not connected to the room.".into());
            }
            let (mut sent, mut last) = (0u64, Instant::now());
            let ok = seal_file(&mut f, size, &key, |block| {
                if tx.send(Out::Frame(wire::binary(wire::FILE, &tid.to_be_bytes(), block))).is_err() {
                    return false;
                }
                sent = (sent + super::crypt::BLOCK as u64).min(size);
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    emit(&proxy, gen, VoipEvent::Upload { tid, name: name.clone(), sent, size, error: None });
                }
                true
            });
            if let Err(e) = ok {
                return fail(e.replace("{name}", &name));
            }
            let mut end = json!({ "t": "attach.end", "tid": tid, "enc": enc });
            to.put(&mut end);
            if let Some(rid) = reply_to {
                end["replyTo"] = json!(rid);
            }
            let _ = tx.send(Out::Frame(wire::json(&end)));
            emit(&proxy, gen, VoipEvent::Upload { tid, name, sent, size, error: None });
        });
    }
}

/// Reads `size` bytes of `f` in blocks, seals each with `key`, and hands them
/// to `out` (false from `out` stops it).
fn seal_file(f: &mut impl Read, size: u64, key: &[u8; 32], out: impl FnMut(&[u8]) -> bool) -> Result<(), String> {
    seal_file_from(f, size, key, 0, out)
}

/// The same from block `start` on (`f` already there), for a download
/// carrying on where it stopped.
fn seal_file_from(f: &mut impl Read, size: u64, key: &[u8; 32], start: u64, mut out: impl FnMut(&[u8]) -> bool) -> Result<(), String> {
    let mut buf = vec![0u8; super::crypt::BLOCK];
    let (mut done, mut idx) = ((start * super::crypt::BLOCK as u64).min(size), start);
    while done < size {
        let want = (size - done).min(super::crypt::BLOCK as u64) as usize;
        let mut got = 0;
        while got < want {
            match f.read(&mut buf[got..want]) {
                Ok(0) => return Err("{name} changed while it was being sent.".into()),
                Ok(n) => got += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("Couldn't read {{name}}: {e}")),
            }
        }
        done += want as u64;
        let sealed = super::crypt::seal_block(key, idx, done == size, &buf[..want]);
        idx += 1;
        if !out(&sealed) {
            return Err("Lost the room while sending.".into());
        }
    }
    Ok(())
}

/// An attachment arriving from the room.
struct Incoming {
    sink: Sink,
    size: u64,
    got: u64,
    preview: bool,
    last: Instant,
    /// Opens it as it comes (it was sealed by its sender).
    opener: super::crypt::FileOpener,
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

    /// Keeps what arrived of a download (closing the file), for later.
    fn keep(self) {
        if let Sink::Disk { file, .. } = self {
            let _ = file.sync_all();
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

/// Streams a file kept on this PC to the room, sealed, for download `rid`.
fn push_offer(file: Option<(PathBuf, u64, [u8; 32])>, rid: u32, from: u64, out: SyncSender<Out>, offers: Arc<Offers>) {
    let fail = |out: &SyncSender<Out>| {
        let _ = out.send(Out::Frame(wire::json(&json!({ "t": "attach.push.err", "rid": rid }))));
    };
    let Some((path, size, key)) = file else { return fail(&out) };
    let f = match File::open(&path) {
        Ok(f) if f.metadata().map(|m| m.len()).unwrap_or(0) == size => f,
        // Gone, or changed since it was posted.
        _ => return fail(&out),
    };
    let skip = from.saturating_mul(super::crypt::BLOCK as u64);
    if skip >= size {
        return fail(&out);
    }
    let mut f = f;
    if skip > 0 && f.seek(std::io::SeekFrom::Start(skip)).is_err() {
        return fail(&out);
    }
    let mut f = f.take(size - skip);
    let mut cancelled = false;
    let r = seal_file_from(&mut f, size, &key, from, |block| {
        if offers.cancelled.lock().unwrap().remove(&rid) {
            cancelled = true;
            return false;
        }
        out.send(Out::Frame(wire::binary(wire::RELAY, &rid.to_be_bytes(), block))).is_ok()
    });
    match r {
        Ok(()) => {
            let _ = out.send(Out::Frame(wire::json(&json!({ "t": "attach.push.done", "rid": rid }))));
        }
        Err(_) if cancelled => {}
        Err(_) => fail(&out),
    }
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
    crypt: Arc<super::crypt::Crypt>,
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
        .map(|s| media::Sender::new(s, Some(crypt.clone())))
        .map_err(|e| format!("Couldn't clone the voice socket: {e}"))?;
    *slot.lock().unwrap() = Some(sender);
    let (ep, eg) = (proxy.clone(), gen);
    media::run_member(
        udp,
        id,
        key,
        Some(crypt),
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
    sealing: Arc<Sealing>,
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
            // The connection went: a download's part stays, to carry on
            // from next time (see `part_path`); a preview just goes.
            if super::super::share::resume_on() {
                inc.sink.keep();
            } else {
                inc.sink.discard();
            }
        }
    }
}

impl Reader {
    fn emit(&self, ev: VoipEvent) {
        emit(&self.proxy, self.gen, ev);
    }

    /// Sends a key message to the room (on the main connection).
    fn send(&self, v: Value) {
        let _ = self.main.try_send(Out::Frame(wire::json(&v)));
    }

    /// Handles one frame. False once the room has said it's closed.
    fn frame(&mut self, kind: u8, body: Vec<u8>) -> bool {
        match kind {
            wire::FILE if body.len() >= 4 => {
                let aid = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                if let Some(inc) = self.incoming.get_mut(&aid) {
                    inc.got += (body.len() - 4) as u64;
                    let plain = inc.opener.push(&body[4..]);
                    if !plain.is_some_and(|p| inc.sink.write(&p, inc.size)) {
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
                        // The real name comes sealed in its message, not from the room.
                        let name = to.key.name.clone();
                        let size = v["size"].as_u64().unwrap_or(0);
                        if super::crypt::plain_size(size) != to.key.size {
                            self.emit(VoipEvent::Fetched { aid, result: Err("That file isn't the one that was sent.".into()), preview: to.preview });
                            return true;
                        }
                        // Carrying on from an earlier try, if the room sends from there.
                        let from = v["from"].as_u64().unwrap_or(0);
                        let resumed = if !to.preview && from > 0 && from == to.from {
                            super::crypt::FileOpener::starting_at(to.key.key, size, from)
                        } else {
                            None
                        };
                        let got = if resumed.is_some() { from * super::crypt::SEALED_BLOCK } else { 0 };
                        let saved = if resumed.is_some() { from * super::crypt::BLOCK as u64 } else { 0 };
                        let opener = resumed.unwrap_or_else(|| super::crypt::FileOpener::new(to.key.key, size));
                        let new = |sink| Incoming { sink, size, got, preview: to.preview, last: Instant::now(), opener };
                        if to.preview {
                            if size > super::server::MAX_ATTACHMENT {
                                self.emit(VoipEvent::Fetched { aid, result: Err("Too big to show in chat.".into()), preview: true });
                                return true;
                            }
                            self.incoming.insert(aid, new(Sink::Memory(Vec::with_capacity(to.key.size as usize))));
                            return true;
                        }
                        let rel = crate::share::safe_relative(&name).and_then(|p| p.file_name().map(PathBuf::from));
                        // The name it's saved under is picked when it's all there.
                        let target = to.dir.join(rel.unwrap_or_else(|| PathBuf::from("attachment")));
                        let _ = std::fs::create_dir_all(&to.dir);
                        let part = part_path(&to.dir, &to.key);
                        let opened = std::fs::OpenOptions::new().write(true).create(true).truncate(saved == 0).open(&part).and_then(|mut f| {
                            f.set_len(saved)?;
                            f.seek(std::io::SeekFrom::Start(saved))?;
                            Ok(f)
                        });
                        match opened {
                            Ok(file) => {
                                if saved > 0 {
                                    self.emit(VoipEvent::Fetching { aid, got, size });
                                }
                                self.incoming.insert(aid, new(Sink::Disk { file, part, target }));
                            }
                            Err(e) => self.emit(VoipEvent::Fetched { aid, result: Err(format!("Couldn't save: {e}")), preview: false }),
                        }
                    }
                    "attach.done" => {
                        let aid = v["aid"].as_u64().unwrap_or(0) as u32;
                        if let Some(inc) = self.incoming.remove(&aid) {
                            let result = if inc.got != inc.size || !inc.opener.done() {
                                inc.sink.discard();
                                Err("The download was cut short.".into())
                            } else {
                                match inc.sink {
                                    Sink::Disk { file, part, target } => {
                                        drop(file);
                                        let target = crate::share::unique(&target);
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
                        // From part way: they already have this many blocks.
                        let from = v["from"].as_u64().unwrap_or(0);
                        let file = self.offers.files.lock().unwrap().get(&tid).cloned();
                        let out = self.sides.files.lock().unwrap().clone().unwrap_or_else(|| self.main.clone());
                        let offers = self.offers.clone();
                        std::thread::spawn(move || push_offer(file, rid, from, out, offers));
                    }
                    "attach.cancel" => {
                        let rid = v["rid"].as_u64().unwrap_or(0) as u32;
                        self.offers.cancelled.lock().unwrap().insert(rid);
                    }
                    "channel.ok" | "pong" if is_ignored_frame(&v) => {}
                    // End-to-end keys, between members; the page never sees them.
                    "e2e.pub" => {
                        for m in self.sealing.crypt.add_peer(&v) {
                            self.send(m);
                        }
                    }
                    "e2e.pair" => {
                        let from = v["from"].as_u64().unwrap_or(0) as u16;
                        for m in self.sealing.crypt.on_pair(from, v["ct"].as_str().unwrap_or("")) {
                            self.send(m);
                        }
                    }
                    "e2e.key" => {
                        let from = v["from"].as_u64().unwrap_or(0) as u16;
                        if self.sealing.crypt.on_key(from, v["b"].as_str().unwrap_or("")) {
                            for m in self.sealing.unlock() {
                                if m["t"] == "chat.edit" {
                                    self.emit(VoipEvent::Message(m));
                                } else {
                                    self.emit(VoipEvent::Message(json!({ "t": "chat.unlock", "msg": m })));
                                }
                            }
                        }
                    }
                    "members" => {
                        let mut v = v;
                        for m in self.sealing.crypt.members(&v["members"]) {
                            self.send(m);
                        }
                        self.sealing.open_members(&mut v);
                        self.emit(VoipEvent::Message(v));
                    }
                    "chat" | "chat.edit" => {
                        let mut v = v;
                        self.sealing.open_or_keep(&mut v);
                        self.emit(VoipEvent::Message(v));
                    }
                    "thumb" => {
                        let id = v["id"].as_u64().unwrap_or(0) as u16;
                        let img = v["img"].as_str().and_then(|i| self.sealing.crypt.open_text(id, &tagged(b"thumb", id), i));
                        if let Some(img) = img {
                            use base64::Engine as _;
                            let img = base64::engine::general_purpose::STANDARD.encode(img);
                            self.emit(VoipEvent::Message(json!({ "t": "thumb", "id": id, "img": img })));
                        }
                    }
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
    let sealing = Arc::new(Sealing::new());
    let se = sealing.clone();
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
    let ducked = shared_sound.clone();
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
        // "e2e": our public keys, for the others to make keys with that the room never has.
        let hello = json!({ "t": "hello", "v": super::server::PROTOCOL, "layers": true, "name": name, "host": host_token, "e2e": se.crypt.hello() });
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
        let Some((id, key)) = udp_room(&welcome).filter(|_| welcome["e2e"] == true).map(|(i, k)| (i, k.to_string())) else {
            emit(&proxy, gen, VoipEvent::Failed(
                "The host has an older Portside, without end-to-end encrypted rooms. Ask them to update (the Launcher can do it), then join again.".into(),
            ));
            return;
        };
        let mut welcome = welcome;
        ro.store(welcome["offers"] == true, Ordering::Relaxed);
        rm.store(welcome["mediaOnly"] == true, Ordering::Relaxed);
        let Ok(w) = stream.try_clone() else { return };
        wire::writer(w, rx);
        // Pair keys with everyone already here, and the chat from before we
        // came, opened as far as we have keys (the rest opens as keys come).
        for m in se.crypt.welcome(id, &welcome["pubs"]) {
            let _ = main_tx.try_send(Out::Frame(wire::json(&m)));
        }
        if let Some(h) = welcome["history"].as_array_mut() {
            for m in h.iter_mut() {
                se.open_or_keep(m);
            }
        }

        // The files connection, before the room shows, so even the first
        // image previews come on it.
        if let Some(s) = open_side(addr, id as u64, &key, "files") {
            let reader = Reader {
                sealing: se.clone(),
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
                if let Err(e) = attach_media_inner(uport, id, key.to_string(), se.crypt.clone(), mslot, m.clone(), ss, lk, keys, gen, proxy.clone()) {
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
        // Auto-ducking follows the same voices: watched streams dip while
        // anyone talks and come back up half a second after.
        let (sm, sa, sp) = (m.clone(), a.clone(), proxy.clone());
        std::thread::spawn(move || {
            let mut last: Vec<u16> = Vec::new();
            let mut heard: Option<Instant> = None;
            while sa.load(Ordering::Relaxed) {
                let now = sm.speaking();
                if !now.is_empty() || sm.settings.duck_target(false) < 1.0 {
                    heard = Some(Instant::now());
                }
                let recent = heard.is_some_and(|t| t.elapsed() < super::share_audio::DUCK_HOLD);
                ducked.set_duck(if recent { sm.settings.duck_target(true) } else { 1.0 });
                if now != last {
                    emit(&sp, gen, VoipEvent::Speaking(now.clone()));
                    last = now;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });

        stream.set_read_timeout(Some(Duration::from_secs(100))).ok();
        let mut reader = Reader { sealing: se.clone(), fetches: fx, incoming: HashMap::new(), offers: of, sides: sd.clone(), main: main_tx, proxy: proxy.clone(), gen };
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
    Conn { tx, mixer, fetches, media, media_started, link, shared_sound, sides, offers, room_offers, room_media, alive, keepalive_stop, sealing }
}

/// Our member id and key, if the room speaks our split TCP/UDP protocol.
fn udp_room(welcome: &Value) -> Option<(u16, &str)> {
    let id = welcome["you"].as_u64().filter(|v| *v <= u16::MAX as u64)? as u16;
    let key = welcome["key"].as_str().filter(|k| !k.is_empty())?;
    let ver = welcome["v"].as_u64().unwrap_or(0);
    (welcome["udp"] == true && ver >= super::server::MIN_PROTOCOL).then_some((id, key))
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
    use super::super::server::{expire_now, RoomServer, PROTOCOL};
    use super::*;
    use crate::roomhist::{self, SavedRoom};

    fn hello(name: &str, host: Option<&str>) -> Value {
        json!({ "t": "hello", "v": PROTOCOL, "layers": true, "name": name, "host": host, "e2e": super::super::crypt::Crypt::new().hello() })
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
        // Like the real client, register again if no answer comes: a busy CI
        // runner (Windows) now and then loses a loopback datagram.
        u.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let reg = media::register(welcome["you"].as_u64().unwrap() as u16, welcome["key"].as_str().unwrap());
        let mut b = [0u8; 16];
        for _ in 0..6 {
            u.send(&reg).unwrap();
            if let Ok(n) = u.recv(&mut b) {
                assert_eq!(&b[..n], &[media::REGISTERED]);
                u.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                return u;
            }
        }
        panic!("the room never answered the UDP register");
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
        let (mut old, wo) =
            try_join(addr, &json!({ "t": "hello", "v": PROTOCOL, "name": "Old", "e2e": super::super::crypt::Crypt::new().hello() })).unwrap();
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

        // Plain text isn't taken (from 0.20.6 members only send it sealed).
        a.write_all_frame(&json!({ "t": "chat", "text": "hi there" })).unwrap();
        a.write_all_frame(&json!({ "t": "chat", "enc": "c2VhbGVk" })).unwrap();
        let mut msg = next_json(&mut b, "chat");
        while msg["system"] == true {
            msg = next_json(&mut b, "chat");
        }
        assert_eq!(msg["enc"], "c2VhbGVk", "passed on as it came");
        assert!(msg["text"].is_null(), "the plain one never went anywhere");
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
        for v in 1..super::super::server::MIN_PROTOCOL {
            let mut s = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, room.port))).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            s.write_all_frame(&json!({ "t": "hello", "v": v, "name": "Old" })).unwrap();
            let bye = next_json(&mut s, "closed");
            assert!(bye["reason"].as_str().unwrap().contains("newer Portside"));
        }
    }

    /// A saved room turns away 0.20.8 (protocol 6) and says to update; a
    /// temporary room still takes it.
    #[test]
    fn saved_rooms_ask_older_apps_to_update() {
        let saved = SavedRoom { id: roomhist::new_uid(), hub: crate::hubstore::new_id(), name: "Saved".into(), ..Default::default() };
        let room = RoomServer::start_saved(&saved, None).unwrap();
        let old = json!({ "t": "hello", "v": 6, "name": "Old", "e2e": super::super::crypt::Crypt::new().hello() });
        let mut s = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, room.port))).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all_frame(&old).unwrap();
        assert!(next_json(&mut s, "closed")["reason"].as_str().unwrap().contains("0.20.9"));
        let temp = RoomServer::start("Temp").unwrap();
        let (_s, w) = try_join(SocketAddr::from((Ipv4Addr::LOCALHOST, temp.port)), &old).unwrap();
        assert_eq!(w["t"], "welcome");
    }

    /// Two copies of a saved room join up: channels made in the one that
    /// moved, while they were apart, are added to the other (and nothing
    /// is removed or added twice). Its members hear where it went.
    #[test]
    fn a_saved_room_that_moves_brings_its_new_channels_and_tells_everyone() {
        let general = roomhist::new_uid();
        let saved = SavedRoom {
            id: roomhist::new_uid(),
            hub: crate::hubstore::new_id(),
            name: "Saved".into(),
            chans: vec![roomhist::Chan { uid: general.clone(), name: "general".into(), topic: String::new(), ttl: 0 }],
            voice: vec!["General".into()],
            ..Default::default()
        };
        let room = RoomServer::start_saved(&saved, None).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut kit, _) = try_join(addr, &hello("Kit", Some(&room.host_token))).unwrap();
        let (mut jo, _) = try_join(addr, &hello("Jo", None)).unwrap();
        let raid = roomhist::new_uid();
        jo.write_all_frame(&json!({ "t": "chans.merge",
            "text": [{ "uid": general, "name": "general" }, { "uid": raid, "name": "raid-plans", "topic": "Friday", "ttl": 0 }, { "uid": "nope", "name": "bad" }],
            "voice": ["General", "Lounge"] })).unwrap();
        let m = loop {
            let m = next_json(&mut kit, "members");
            if m["textChannels"].as_array().unwrap().len() > 1 {
                break m;
            }
        };
        let tcs = m["textChannels"].as_array().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!((tcs[1]["uid"].as_str(), tcs[1]["name"].as_str()), (Some(raid.as_str()), Some("raid-plans")));
        let vcs: Vec<&str> = m["channels"].as_array().unwrap().iter().filter_map(|c| c["name"].as_str()).collect();
        assert_eq!(vcs, ["General", "Lounge"]);
        // The host's copy joins another one: everyone hears where.
        room.send_moving("Sam", true);
        assert_eq!(next_json(&mut jo, "moving")["host"], "Sam");
        room.send_moved("kitty:voip:1:somewhere", "Sam");
        assert_eq!(next_json(&mut jo, "moved")["code"], "kitty:voip:1:somewhere");
        // A temporary room takes no channels this way.
        let temp = RoomServer::start("Temp").unwrap();
        let taddr = SocketAddr::from((Ipv4Addr::LOCALHOST, temp.port));
        let (mut t1, _) = try_join(taddr, &hello("A", Some(&temp.host_token))).unwrap();
        t1.write_all_frame(&json!({ "t": "chans.merge", "text": [{ "uid": roomhist::new_uid(), "name": "x" }] })).unwrap();
        t1.write_all_frame(&json!({ "t": "ping", "n": 9 })).unwrap();
        next_json(&mut t1, "pong");
        let (_t2, w) = try_join(taddr, &hello("B", None)).unwrap();
        assert_eq!(w["textChannels"].as_array().unwrap().len(), 1);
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
        ben_files.write_all_frame(&json!({ "t": "attach.end", "tid": 1, "enc": "bG9vaw==" })).unwrap();
        assert_eq!(next_json(&mut ben_files, "attach.ok")["tid"], 1);
        let mut msg = next_json(&mut cy, "chat");
        while msg["file"].is_null() {
            msg = next_json(&mut cy, "chat");
        }
        assert_eq!(msg["file"]["image"], true);
        assert_eq!(msg["enc"], "bG9vaw==");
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
        ben.write_all_frame(&json!({ "t": "screen", "on": true, "w": 1280, "h": 720, "fps": 30, "codec": "avc1.640028", "audio": true, "paused": true, "label": "Minecraft", "labelEnc": "TWluZWNyYWZ0" })).unwrap();
        // (Earlier member lists may still be queued; take the one with it.)
        let me = loop {
            let members = next_json(&mut cy, "members");
            let me = members["members"].as_array().unwrap().iter().find(|m| m["id"] == ben_id).unwrap().clone();
            if me["screen"]["labelEnc"] == "TWluZWNyYWZ0" {
                break me;
            }
        };
        assert_eq!((me["screen"]["audio"].clone(), me["screen"]["paused"].clone()), (json!(true), json!(true)));
        assert!(me["screen"]["label"].is_null(), "only the sealed label goes on");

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
        ann_files.write_all_frame(&json!({ "t": "attach.offer", "tid": 7, "name": "file", "size": size, "enc": "bW92aWU=" })).unwrap();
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
        let key = super::super::crypt::file_key();
        push_offer(Some((path.clone(), data.len() as u64, key)), 9, 0, tx.clone(), offers.clone());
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
        // It went sealed; only the key opens it.
        assert_ne!(&got[..1000], &data[..1000]);
        let mut o = super::super::crypt::FileOpener::new(key, got.len() as u64);
        assert_eq!(o.push(&got).unwrap(), data);

        // Changed since it was posted: refused rather than sent.
        push_offer(Some((path.clone(), 5, key)), 10, 0, tx.clone(), offers.clone());
        let Ok(Out::Frame(f)) = rx.try_recv() else { panic!("a reply") };
        assert_eq!(serde_json::from_slice::<Value>(&f[5..]).unwrap()["t"], "attach.push.err");

        // Called off: nothing more is sent.
        offers.cancelled.lock().unwrap().insert(11);
        push_offer(Some((path.clone(), data.len() as u64, key)), 11, 0, tx.clone(), offers.clone());
        assert!(rx.try_recv().is_err());

        // From part way (a download that dropped after one block): the rest,
        // sealed as block 1 on, opens to exactly the rest of the file.
        push_offer(Some((path.clone(), data.len() as u64, key)), 12, 1, tx, offers);
        let mut rest = Vec::new();
        while let Ok(Out::Frame(f)) = rx.try_recv() {
            if f[0] == wire::RELAY {
                rest.extend_from_slice(&f[9..]);
            }
        }
        let sealed = super::super::crypt::sealed_size(data.len() as u64);
        assert_eq!(rest.len() as u64, sealed - super::super::crypt::SEALED_BLOCK);
        let mut o = super::super::crypt::FileOpener::starting_at(key, sealed, 1).unwrap();
        assert_eq!(o.push(&rest).unwrap(), data[super::super::crypt::BLOCK..]);
        assert!(o.done());
        // Block 0's opener can't open them: the position is sealed in.
        assert!(super::super::crypt::FileOpener::new(key, sealed - super::super::crypt::SEALED_BLOCK).push(&rest).is_none());
        let _ = std::fs::remove_file(&path);
    }

    /// A download that dropped asks for the rest: the room passes "from" on
    /// to a sender who can, and starts over for one who can't (older apps).
    #[test]
    fn room_downloads_carry_on_from_part_way() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (_ann, wa) = try_join(addr, &hello("Ann", None)).unwrap();
        let (mut bo, wb) = try_join(addr, &hello("Bo", None)).unwrap();
        let ann_id = wa["you"].as_u64().unwrap();
        let bo_id = wb["you"].as_u64().unwrap();
        let mut ann_files = open_side(addr, ann_id, wa["key"].as_str().unwrap(), "files").unwrap();
        let mut bo_files = open_side(addr, bo_id, wb["key"].as_str().unwrap(), "files").unwrap();
        let size = super::super::server::MAX_ATTACHMENT + 1;
        let mut aids = Vec::new();
        for (tid, resume) in [(7, true), (8, false)] {
            let mut offer = json!({ "t": "attach.offer", "tid": tid, "name": "file", "size": size, "enc": "bW92aWU=" });
            if resume {
                offer["resume"] = json!(true);
            }
            ann_files.write_all_frame(&offer).unwrap();
            assert_eq!(next_json(&mut ann_files, "attach.ok")["tid"], tid);
            let mut msg = next_json(&mut bo, "chat");
            while msg["file"].is_null() {
                msg = next_json(&mut bo, "chat");
            }
            aids.push(msg["file"]["aid"].as_u64().unwrap());
        }
        // Can resume: both sides hear "from".
        bo.write_all_frame(&json!({ "t": "attach.get", "aid": aids[0], "from": 3 })).unwrap();
        assert_eq!(next_json(&mut bo_files, "attach.start")["from"], 3);
        let pull = next_json(&mut ann_files, "attach.pull");
        assert_eq!((pull["tid"].clone(), pull["from"].clone()), (json!(7), json!(3)));
        // An older sender: from the start.
        bo.write_all_frame(&json!({ "t": "attach.get", "aid": aids[1], "from": 3 })).unwrap();
        assert!(next_json(&mut bo_files, "attach.start")["from"].is_null());
        let pull = next_json(&mut ann_files, "attach.pull");
        assert_eq!(pull["tid"], 8);
        assert!(pull["from"].is_null());
        // Past the end: from the start.
        bo.write_all_frame(&json!({ "t": "attach.get", "aid": aids[0], "from": size })).unwrap();
        assert!(next_json(&mut bo_files, "attach.start")["from"].is_null());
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

        host.write_all_frame(&json!({ "t": "chat", "channel": mc_id, "enc": "TWVldA==" })).unwrap();
        let m1 = loop {
            let m = next_json(&mut peer, "chat");
            if m["system"] != true && m["channel"] == mc_id {
                break m;
            }
        };
        let mid1 = m1["id"].as_u64().unwrap();

        peer.write_all_frame(&json!({ "t": "chat", "channel": mc_id, "enc": "T24gbXkgd2F5", "replyTo": mid1 })).unwrap();
        let m2 = loop {
            let m = next_json(&mut host, "chat");
            if m["system"] != true && m["channel"] == mc_id && m["replyTo"] == mid1 {
                break m;
            }
        };
        let mid2 = m2["id"].as_u64().unwrap();
        // The quote of what it answers travels sealed with it; the room
        // can't read the original to quote it.
        assert!(m2["replyText"].is_null());

        // Edit (author only).
        host.write_all_frame(&json!({ "t": "chat.edit", "channel": mc_id, "id": mid2, "enc": "bm90IG1pbmU=" })).unwrap();
        peer.write_all_frame(&json!({ "t": "chat.edit", "channel": mc_id, "id": mid2, "enc": "Zm9vZA==" })).unwrap();
        let ed = next_json(&mut host, "chat.edit");
        assert_eq!((ed["id"].as_u64().unwrap(), ed["enc"].as_str().unwrap()), (mid2, "Zm9vZA=="));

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

    /// A member as the app is, end to end: its keys, and every frame the room
    /// sends it handled the way [`Reader`] does.
    struct Member {
        s: TcpStream,
        se: Sealing,
        id: u16,
        welcome: Value,
        rx: std::sync::mpsc::Receiver<Value>,
        /// Chat and the rest the page would see, opened.
        seen: Vec<Value>,
    }

    impl Member {
        fn join(addr: SocketAddr, name: &str, host: Option<&str>) -> Member {
            let se = Sealing::new();
            let mut h = hello(name, host);
            h["e2e"] = se.crypt.hello();
            let (mut s, mut welcome) = try_join(addr, &h).unwrap();
            let id = welcome["you"].as_u64().unwrap() as u16;
            for m in se.crypt.welcome(id, &welcome["pubs"]) {
                s.write_all_frame(&m).unwrap();
            }
            let mut seen = Vec::new();
            for m in welcome["history"].as_array_mut().unwrap() {
                se.open_or_keep(m);
                seen.push(m.clone());
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let mut r = s.try_clone().unwrap();
            std::thread::spawn(move || {
                while let Ok((kind, body)) = wire::read(&mut r) {
                    if kind == wire::JSON && tx.send(serde_json::from_slice::<Value>(&body).unwrap()).is_err() {
                        break;
                    }
                }
            });
            Member { s, se, id, welcome, rx, seen }
        }

        fn send(&mut self, v: Value) {
            self.s.write_all_frame(&v).unwrap();
        }

        /// Handles what came, for `ms` milliseconds.
        fn pump(&mut self, ms: u64) {
            let until = Instant::now() + Duration::from_millis(ms);
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                let Ok(mut v) = self.rx.recv_timeout(left) else { break };
                let out = match v["t"].as_str().unwrap_or("") {
                    "e2e.pub" => self.se.crypt.add_peer(&v),
                    "e2e.pair" => self.se.crypt.on_pair(v["from"].as_u64().unwrap() as u16, v["ct"].as_str().unwrap()),
                    "e2e.key" => {
                        if self.se.crypt.on_key(v["from"].as_u64().unwrap() as u16, v["b"].as_str().unwrap()) {
                            for m in self.se.unlock() {
                                self.seen.retain(|o| o["id"] != m["id"] || o["t"] != m["t"]);
                                self.seen.push(m);
                            }
                        }
                        Vec::new()
                    }
                    "members" => {
                        let out = self.se.crypt.members(&v["members"]);
                        self.se.open_members(&mut v);
                        self.seen.push(v);
                        out
                    }
                    "chat" | "chat.edit" => {
                        self.se.open_or_keep(&mut v);
                        self.seen.push(v);
                        Vec::new()
                    }
                    _ => {
                        self.seen.push(v);
                        Vec::new()
                    }
                };
                for m in out {
                    self.send(m);
                }
            }
        }

        fn chat(&mut self, to: Tgt, text: &str) {
            let enc = self.se.seal_chat(to, &json!({ "text": text })).expect("sealed");
            let mut m = json!({ "t": "chat", "enc": enc });
            to.put(&mut m);
            self.send(m);
        }

        fn said(&self, text: &str) -> Option<&Value> {
            self.seen.iter().find(|m| m["t"] == "chat" && m["text"] == text)
        }
    }

    fn pump_all(ms: &mut [&mut Member]) {
        for _ in 0..4 {
            for m in ms.iter_mut() {
                m.pump(60);
            }
        }
    }

    /// Remote control and Swap Folder messages: sealed with the pair key,
    /// passed by the room to the one member only, and bound to who sent them
    /// to whom (the room can't hand one to anyone else, or back to its sender).
    #[test]
    fn direct_messages_reach_one_member_sealed() {
        use crate::voip::direct_aad;
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let mut ann = Member::join(addr, "Ann", Some(&room.host_token));
        let mut bo = Member::join(addr, "Bo", None);
        let mut cy = Member::join(addr, "Cy", None);
        assert_eq!(bo.welcome["direct"], true, "the room says it passes them");
        pump_all(&mut [&mut ann, &mut bo, &mut cy]);
        let plain = br#"{"k":"rc.ask","sid":"x"}"#;
        let enc = bo.se.crypt.seal_dm(cy.id, &direct_aad(bo.id, cy.id), plain).expect("paired");
        bo.send(json!({ "t": "direct", "to": cy.id, "enc": enc }));
        // Not to yourself, and nothing that isn't sealed text.
        bo.send(json!({ "t": "direct", "to": bo.id, "enc": enc }));
        bo.send(json!({ "t": "direct", "to": cy.id, "enc": "not base64!" }));
        pump_all(&mut [&mut ann, &mut bo, &mut cy]);
        let got: Vec<&Value> = cy.seen.iter().filter(|m| m["t"] == "direct").collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["from"].as_u64(), Some(bo.id as u64));
        let opened = cy.se.crypt.open_dm(bo.id, &direct_aad(bo.id, cy.id), got[0]["enc"].as_str().unwrap());
        assert_eq!(opened.as_deref(), Some(&plain[..]));
        assert!(ann.seen.iter().chain(bo.seen.iter()).all(|m| m["t"] != "direct"), "nobody else gets it, the host included");
        // Passed on as if from someone else, or back the other way, it doesn't open.
        assert!(cy.se.crypt.open_dm(bo.id, &direct_aad(cy.id, bo.id), got[0]["enc"].as_str().unwrap()).is_none());
        assert!(ann.se.crypt.open_dm(bo.id, &direct_aad(bo.id, ann.id), got[0]["enc"].as_str().unwrap()).is_none());
    }

    /// Three members over a real room: keys are made and handed out through
    /// the room only sealed; chat, DMs and voice are sealed so the room
    /// relays what it can't read; a newcomer reads the chat from before;
    /// whoever leaves can't read what comes after; DMs reach only the two.
    #[test]
    fn rooms_are_end_to_end_encrypted() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));

        // Without public keys, nobody gets in.
        let mut plain = hello("Eve", None);
        plain.as_object_mut().unwrap().remove("e2e");
        assert!(matches!(try_join_attempt(addr, &plain), JoinAttempt::Closed(_)));

        let mut ann = Member::join(addr, "Ann", Some(&room.host_token));
        let mut bo = Member::join(addr, "Bo", None);
        assert_eq!(bo.welcome["e2e"], true);
        pump_all(&mut [&mut ann, &mut bo]);
        assert!(ann.se.crypt.paired(bo.id) && bo.se.crypt.paired(ann.id));
        assert_eq!(ann.se.crypt.safety(bo.id), bo.se.crypt.safety(ann.id));

        ann.chat(Tgt::Channel(1), "secret plans");
        pump_all(&mut [&mut ann, &mut bo]);
        assert!(bo.said("secret plans").is_some(), "Bo reads it");
        assert!(ann.said("secret plans").is_some(), "and so does Ann, from the echo");

        // Cy comes later: reads what was said before (Ann hands over her keys).
        let mut cy = Member::join(addr, "Cy", None);
        pump_all(&mut [&mut ann, &mut bo, &mut cy]);
        assert!(cy.said("secret plans").is_some(), "the chat from before opens for a newcomer");

        // A DM from Bo to Cy reaches only them, and opens for both.
        bo.chat(Tgt::Dm(cy.id), "just us");
        pump_all(&mut [&mut ann, &mut bo, &mut cy]);
        let dm = cy.said("just us").expect("Cy gets the DM");
        assert_eq!(dm["dm"].as_u64(), Some(bo.id as u64), "from Cy's side it's the DMs with Bo");
        assert_eq!(bo.said("just us").unwrap()["dm"].as_u64(), Some(cy.id as u64));
        assert!(ann.seen.iter().all(|m| m["dm"].is_null() || m["t"] != "chat"), "the host isn't sent it at all");

        // Voice, sealed by Bo for his voice channel, opens for Cy, in voice
        // with him, and for nobody else.
        for m in [&mut bo, &mut cy] {
            m.send(json!({ "t": "voice", "on": true }));
        }
        pump_all(&mut [&mut ann, &mut bo, &mut cy]);
        let (ub, uc) = (udp_member(room.udp_port, &bo.welcome), udp_member(room.udp_port, &cy.welcome));
        let sender = media::Sender::new(ub.try_clone().unwrap(), Some(bo.se.crypt.clone()));
        let opus = vec![0x48u8; 100];
        sender.urgent(media::voice(3, &opus));
        let got = next_udp(&uc, media::VOICE).expect("voice relayed");
        assert_ne!(&got[7..], &opus[..], "the room relays it sealed");
        assert_eq!(
            cy.se.crypt.open(bo.id, super::super::crypt::VOICE, &[media::VOICE, 0, bo.id as u8, 0, 0, 0, 3], &got[7..]).as_deref(),
            Some(&opus[..])
        );
        assert!(ann.se.crypt.open(bo.id, super::super::crypt::VOICE, &[media::VOICE, 0, bo.id as u8, 0, 0, 0, 3], &got[7..]).is_none(), "not in voice: can't hear it");

        // Cy leaves: what Ann says next, Cy couldn't read even with the room's copy.
        let cy_crypt = cy.se.crypt.clone();
        let _ = cy.s.shutdown(std::net::Shutdown::Both);
        std::thread::sleep(Duration::from_millis(200));
        pump_all(&mut [&mut ann, &mut bo]);
        let sealed = ann.se.seal_chat(Tgt::Channel(1), &json!({ "text": "after Cy left" })).unwrap();
        ann.send(json!({ "t": "chat", "channel": 1, "enc": sealed.clone() }));
        pump_all(&mut [&mut ann, &mut bo]);
        assert!(bo.said("after Cy left").is_some(), "Bo reads it");
        assert!(cy_crypt.open_text(ann.id, &chat_aad(Tgt::Channel(1), ann.id, 0), &sealed).is_none(), "Cy can't, even with the room's copy");
        drop(room);
    }

    /// Saved room history over a real room: a saved room opens with its
    /// channels; members of its hub say hello sealed with their pair keys,
    /// prove their hub keys, and merge their copies (sealed: the room only
    /// passes on what it can't read); a live message is kept by everyone
    /// keeping it; someone not in the hub's address book gets nothing; and
    /// disappearing messages carry no record at all.
    #[test]
    fn saved_room_history_merges_between_hub_members() {
        use super::super::hist::{Hist, HubCtx, RoomRef};
        use crate::roomhist::{self, Identity, Rec, SavedRoom, Store};

        let base = std::env::temp_dir().join(format!("kc-hist-e2e-{}", roomhist::new_uid()));
        let hub = "fedcba9876543210fedcba9876543210".to_string();
        let general = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let dir = |who: &str| {
            let d = base.join(who).join("hub");
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        let (ann_dir, bo_dir, cy_dir, dee_dir) = (dir("ann"), dir("bo"), dir("cy"), dir("dee"));
        let key = |d: &std::path::Path| Identity::load_or_make(d).unwrap().public();
        let (ann_key, bo_key, cy_key, dee_key) = (key(&ann_dir), key(&bo_dir), key(&cy_dir), key(&dee_dir));
        // The hub's address book: Ann, Bo and Dee (who isn't here today). Not Cy.
        let book: HashMap<String, String> =
            [(ann_key.clone(), "Ann".to_string()), (bo_key.clone(), "Bo".to_string()), (dee_key.clone(), "Dee".to_string())].into_iter().collect();
        let room_id = roomhist::new_uid();
        let saved = SavedRoom {
            id: room_id.clone(),
            hub: hub.clone(),
            name: "Game night".into(),
            owner: ann_key.clone(),
            chans: vec![roomhist::Chan { uid: general.clone(), name: "general".into(), topic: String::new(), ttl: 0 }],
            voice: vec!["Lounge".into()],
            seen: Vec::new(),
        };
        // Bo kept what Dee said last night, in this room.
        let dee = Identity::load_or_make(&dee_dir).unwrap();
        let last_night = roomhist::now_ms() - 20 * 3600 * 1000;
        let dee_said = Rec { k: "m".into(), u: roomhist::new_uid(), c: general.clone(), t: last_night, n: "Dee".into(), x: "see you all tomorrow".into(), ..Default::default() }
            .signed(&room_id, &dee);
        // Each keeps their own copy, with their own password.
        let hist_for = |who: &str, hub_dir: &std::path::Path, keys: &HashMap<String, String>, kept: &[Rec]| {
            let mut h = Hist::with_store(Store::at(base.join(who).join("voip")));
            h.set_hubs(vec![HubCtx { hub: hub.clone(), name: "Friends".into(), expires: u64::MAX, keys: keys.clone(), dir: Some(hub_dir.to_path_buf()), ..Default::default() }]);
            let o = h.store.create(saved.clone(), &format!("{who}'s own password")).unwrap();
            o.append(kept).unwrap();
            h.on_opened(o);
            h
        };
        let mut ann_h = hist_for("ann", &ann_dir, &book, &[]);
        let mut bo_h = hist_for("bo", &bo_dir, &book, std::slice::from_ref(&dee_said));
        let mut cy_book = book.clone();
        cy_book.insert(cy_key.clone(), "Cy".into());
        let mut cy_h = hist_for("cy", &cy_dir, &cy_book, &[]);
        // And a forged one, "from Ann", signed by someone else: never accepted.
        let forged = Rec { k: "m".into(), u: roomhist::new_uid(), c: general.clone(), t: last_night, n: "Ann".into(), a: ann_key.clone(), x: "forged".into(), ..Default::default() };
        let forged = Rec { s: Identity::new_random().sign(b"x"), ..forged };

        let room = RoomServer::start_saved(&saved, None).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let mut ann = Member::join(addr, "Ann", Some(&room.host_token));
        let mut bo = Member::join(addr, "Bo", None);
        let mut cy = Member::join(addr, "Cy", None);
        assert_eq!(ann.welcome["saved"]["id"], room_id.as_str());
        assert_eq!(ann.welcome["textChannels"][0]["uid"], general.as_str());
        assert_eq!(ann.welcome["channels"][0]["name"], "Lounge");
        for (h, m) in [(&mut ann_h, &ann), (&mut bo_h, &bo), (&mut cy_h, &cy)] {
            let tcs = m.welcome["textChannels"].as_array().unwrap().clone();
            let vcs = m.welcome["channels"].as_array().unwrap().clone();
            h.on_room(RoomRef::from_json(&m.welcome["saved"]), "Game night", &tcs, &vcs);
        }
        assert!(ann_h.keeping() && bo_h.keeping());

        // Pumps the room, and saved history's hellos and merging.
        let ids = [ann.id, bo.id, cy.id];
        let mut relayed: Vec<String> = Vec::new();
        let mut round = |ms: &mut [(&mut Member, &mut Hist)], relayed: &mut Vec<String>| {
            for _ in 0..6 {
                for (m, h) in ms.iter_mut() {
                    m.pump(50);
                    let crypt = m.se.crypt.clone();
                    for o in h.tick(&crypt, &ids) {
                        m.send(o);
                    }
                    let incoming: Vec<Value> = m.seen.iter().filter(|v| v["t"] == "hist").cloned().collect();
                    m.seen.retain(|v| v["t"] != "hist");
                    for v in incoming {
                        relayed.push(v["b"].as_str().unwrap().to_string());
                        let (out, _) = h.on_hist(v["from"].as_u64().unwrap() as u16, v["b"].as_str().unwrap(), &crypt);
                        for o in out {
                            m.send(o);
                        }
                    }
                }
            }
        };
        round(&mut [(&mut ann, &mut ann_h), (&mut bo, &mut bo_h), (&mut cy, &mut cy_h)], &mut relayed);
        let view = |h: &Hist| h.view(Some(&general), &std::collections::HashSet::new());
        assert!(view(&ann_h).iter().any(|m| m["text"] == "see you all tomorrow" && m["name"] == "Dee"), "Ann got Dee's message from Bo's copy");
        assert!(view(&cy_h).is_empty(), "Cy isn't in the hub's address book: nobody shares with Cy");
        assert!(!relayed.is_empty() && relayed.iter().all(|b| !b.contains("tomorrow")), "the room only ever passes it on sealed");

        // A forged record sent straight to Ann is dropped.
        let crypt = bo.se.crypt.clone();
        let plain = serde_json::to_vec(&json!({ "t": "recs", "r": [forged] })).unwrap();
        let mut aad = b"portside-hist".to_vec();
        aad.extend_from_slice(&bo.id.to_be_bytes());
        aad.extend_from_slice(&ann.id.to_be_bytes());
        let b = crypt.seal_dm(ann.id, &aad, &plain).unwrap();
        let (_, changed) = ann_h.on_hist(bo.id, &b, &ann.se.crypt);
        assert!(!changed);
        assert!(!view(&ann_h).iter().any(|m| m["text"] == "forged"));

        // Live: Ann's message carries its signed record; Bo keeps it.
        let h = ann_h.sign_msg(&general, "Ann", "tonight at 8", "", None).unwrap();
        let enc = ann.se.seal_chat(Tgt::Channel(1), &json!({ "text": "tonight at 8", "h": h })).unwrap();
        ann.send(json!({ "t": "chat", "channel": 1, "enc": enc }));
        round(&mut [(&mut ann, &mut ann_h), (&mut bo, &mut bo_h), (&mut cy, &mut cy_h)], &mut relayed);
        let mut got = bo.said("tonight at 8").expect("Bo reads it").clone();
        bo_h.on_chat(&mut got, Some(general.clone()));
        assert!(got["uid"].is_string() && got.get("h").is_none());
        assert!(view(&bo_h).iter().any(|m| m["text"] == "tonight at 8"));
        let mut cys = cy.said("tonight at 8").expect("Cy reads it in the room").clone();
        cy_h.on_chat(&mut cys, Some(general.clone()));
        assert!(view(&cy_h).iter().any(|m| m["text"] == "tonight at 8"), "Cy can keep what Cy saw live (Ann is in Cy's book)");
        // A record that doesn't match the message it came with isn't kept.
        let h2 = ann_h.sign_msg(&general, "Ann", "the real text", "", None).unwrap();
        let mut fake = json!({ "t": "chat", "channel": 1, "text": "something else", "h": h2 });
        bo_h.on_chat(&mut fake, Some(general.clone()));
        assert!(fake["uid"].is_null());

        // Ann deletes her message: her signed delete reaches Bo.
        let uid = got["uid"].as_str().unwrap().to_string();
        let crypt = ann.se.crypt.clone();
        for o in ann_h.local("d", &uid, false, &crypt) {
            ann.send(o);
        }
        round(&mut [(&mut ann, &mut ann_h), (&mut bo, &mut bo_h), (&mut cy, &mut cy_h)], &mut relayed);
        assert!(!view(&bo_h).iter().any(|m| m["text"] == "tonight at 8"), "gone from Bo's copy too");

        // Ann forgot her password: a new one starts her copy from scratch,
        // and Bo's copy fills it in again.
        let o = ann_h.store.create(ann_h.details().unwrap(), "ann's new password").unwrap();
        ann_h.on_opened(o);
        assert!(view(&ann_h).is_empty());
        round(&mut [(&mut ann, &mut ann_h), (&mut bo, &mut bo_h), (&mut cy, &mut cy_h)], &mut relayed);
        assert!(view(&ann_h).iter().any(|m| m["text"] == "see you all tomorrow"), "refilled from Bo");
        assert!(ann_h.store.unlock(&room_id, "ann's own password").is_err(), "the old copy is gone");

        // It's all on disk for next time, sealed: Bo leaves (the key goes
        // from memory), unlocks again, and has it.
        bo_h.leave_room();
        let o = bo_h.store.unlock(&room_id, "bo's own password").unwrap();
        let h = o.load();
        assert!(h.has(&dee_said.u) && h.has(&uid));
        drop(room);
        let _ = std::fs::remove_dir_all(base);
    }

    /// The 0.21.0 bug: Ann's copy of the hub's address book has Dee, but
    /// not Dee's signing key (they were never in the hub together since),
    /// so what Dee wrote was never kept. Now Dee's message is held, comes
    /// along when Ann moves to another copy of the room, and is kept once
    /// Dee's key reaches Ann in the room itself (from Dee's own hello, and
    /// from Bo, who Ann trusts). Cy, who isn't in the hub, never gets in.
    #[test]
    fn a_saved_room_keeps_everyones_messages_through_a_move_without_the_hub_open() {
        use super::super::hist::{Hist, HubCtx, RoomRef};
        use crate::hubstore::{self, Entry};
        use crate::roomhist::{self, Identity, SavedRoom, Store};

        let base = std::env::temp_dir().join(format!("kc-hist-move-{}", roomhist::new_uid()));
        let hub = hubstore::new_id();
        let general = roomhist::new_uid();
        let dir = |who: &str| {
            let d = base.join(who).join("hub");
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        let (ann_dir, bo_dir, cy_dir, dee_dir) = (dir("ann"), dir("bo"), dir("cy"), dir("dee"));
        let key = |d: &std::path::Path| Identity::load_or_make(d).unwrap().public();
        let (ann_key, bo_key, cy_key, dee_key) = (key(&ann_dir), key(&bo_dir), key(&cy_dir), key(&dee_dir));
        let code = |n: u8| crate::code::hub(21000 + n as u16, &hubstore::test_addr(n, true));
        let entry = |name: &str, n: u8, sign: &str| Entry { name: name.into(), code: code(n), at: 100, v: 1, sign: sign.into(), ..Entry::default() };
        let full = vec![entry("Ann", 1, &ann_key), entry("Bo", 2, &bo_key), entry("Dee", 4, &dee_key)];
        // Ann's copy: Dee is in it, but without a key.
        let ann_book = vec![entry("Ann", 1, &ann_key), entry("Bo", 2, &bo_key), entry("Dee", 4, "")];
        let ctx = |d: &std::path::Path, book: Vec<Entry>, me: u8| HubCtx {
            hub: hub.clone(),
            name: "Friends".into(),
            expires: u64::MAX,
            keys: book.iter().filter(|e| !e.sign.is_empty()).map(|e| (e.sign.clone(), e.name.clone())).collect(),
            dir: Some(d.to_path_buf()),
            book,
            my_code: code(me),
            ..Default::default()
        };
        let mut cy_book = full.clone();
        cy_book.push(entry("Cy", 3, &cy_key));
        let mut ctxs = vec![ctx(&ann_dir, ann_book, 1), ctx(&bo_dir, full.clone(), 2), ctx(&dee_dir, full.clone(), 4), ctx(&cy_dir, cy_book, 3)];
        let saved = SavedRoom {
            id: roomhist::new_uid(),
            hub: hub.clone(),
            name: "Game night".into(),
            owner: ann_key.clone(),
            chans: vec![roomhist::Chan { uid: general.clone(), name: "general".into(), topic: String::new(), ttl: 0 }],
            ..Default::default()
        };
        let mut hists: Vec<Hist> = ["ann", "bo", "dee", "cy"]
            .iter()
            .zip(ctxs.iter())
            .map(|(who, c)| {
                let mut h = Hist::with_store(Store::at(base.join(who).join("voip")));
                h.set_hubs(vec![c.clone()]);
                let o = h.store.create(saved.clone(), &format!("{who}'s password")).unwrap();
                h.on_opened(o);
                h
            })
            .collect();
        let enter = |h: &mut Hist, m: &Member| {
            let tcs = m.welcome["textChannels"].as_array().unwrap().clone();
            let vcs = m.welcome["channels"].as_array().unwrap().clone();
            h.on_room(RoomRef::from_json(&m.welcome["saved"]), "Game night", &tcs, &vcs);
        };
        // What the app does every second: address book entries passed on in
        // the room go into the hub's saved copy, and back to history.
        fn learn(h: &mut Hist, c: &mut HubCtx) {
            for (_, b, g) in h.take_books() {
                hubstore::merge(&mut c.book, &mut c.gone, &b, &g);
            }
            c.keys = c.book.iter().filter(|e| !e.sign.is_empty()).map(|e| (e.sign.clone(), e.name.clone())).collect();
            h.set_hubs(vec![c.clone()]);
        }
        fn round(ms: &mut [Member], hs: &mut [Hist], cs: &mut [HubCtx]) {
            let ids: Vec<u16> = ms.iter().map(|m| m.id).collect();
            for _ in 0..8 {
                for i in 0..ms.len() {
                    ms[i].pump(50);
                    let crypt = ms[i].se.crypt.clone();
                    for o in hs[i].tick(&crypt, &ids) {
                        ms[i].send(o);
                    }
                    let incoming: Vec<Value> = ms[i].seen.iter().filter(|v| v["t"] == "hist").cloned().collect();
                    ms[i].seen.retain(|v| v["t"] != "hist");
                    for v in incoming {
                        let (out, _) = hs[i].on_hist(v["from"].as_u64().unwrap() as u16, v["b"].as_str().unwrap(), &crypt);
                        for o in out {
                            ms[i].send(o);
                        }
                    }
                    learn(&mut hs[i], &mut cs[i]);
                }
            }
        }

        // The first copy: Ann (host), Bo and Dee. Dee says something before
        // any hellos: Ann can't keep it yet, so it's held.
        let room = RoomServer::start_saved(&saved, None).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let mut ms = vec![Member::join(addr, "Ann", Some(&room.host_token)), Member::join(addr, "Bo", None), Member::join(addr, "Dee", None)];
        for i in 0..3 {
            enter(&mut hists[i], &ms[i]);
        }
        pump_all(&mut ms.iter_mut().collect::<Vec<_>>());
        let h = hists[2].sign_msg(&general, "Dee", "see you at 8", "", None).unwrap();
        let enc = ms[2].se.seal_chat(Tgt::Channel(1), &json!({ "text": "see you at 8", "h": h })).unwrap();
        ms[2].send(json!({ "t": "chat", "channel": 1, "enc": enc }));
        pump_all(&mut ms.iter_mut().collect::<Vec<_>>());
        let mut got = ms[0].said("see you at 8").expect("Ann reads it live").clone();
        hists[0].on_chat(&mut got, Some(general.clone()));
        let view = |h: &Hist| h.view(Some(&general), &std::collections::HashSet::new());
        assert!(view(&hists[0]).is_empty());
        assert_eq!(hists[0].waiting(), 1, "held, not thrown away");

        // Ann's copy moves to another one (the host left, say): the held
        // message comes along.
        let opened = hists[0].take_opened().unwrap();
        hists[0].leave_room();
        drop(ms);
        drop(room);
        let room2 = RoomServer::start_saved(&saved, None).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room2.port));
        let mut ms = vec![
            Member::join(addr, "Bo", Some(&room2.host_token)),
            Member::join(addr, "Ann", None),
            Member::join(addr, "Dee", None),
            Member::join(addr, "Cy", None),
        ];
        hists.swap(0, 1);
        ctxs.swap(0, 1);
        hists[1].on_opened(opened);
        for i in 0..4 {
            enter(&mut hists[i], &ms[i]);
        }
        assert_eq!(hists[1].waiting(), 1, "still held after the move");
        round(&mut ms, &mut hists, &mut ctxs);

        // Dee's key reached Ann in the room; Dee's message is kept now.
        assert!(ctxs[1].book.iter().any(|e| e.code == code(4) && e.sign == dee_key));
        assert!(view(&hists[1]).iter().any(|m| m["text"] == "see you at 8" && m["name"] == "Dee"));
        assert_eq!(hists[1].waiting(), 0);
        assert!(hists[1].untrusted().iter().all(|id| *id == ms[3].id), "only Cy is left unchecked");
        // Cy isn't in the hub: not added to Ann's book by anyone.
        assert!(!ctxs[1].book.iter().any(|e| e.code == code(3)));
        // Aiden isn't in the hub (and has no hub at all): what Aiden writes
        // is kept by Ann and Bo, as a guest's, under the same id, and never
        // on Aiden's own PC.
        let mut aiden = Member::join(addr, "Aiden", None);
        let mut aiden_h = Hist::with_store(Store::at(base.join("aiden").join("voip")));
        aiden_h.set_hubs(Vec::new());
        enter(&mut aiden_h, &aiden);
        let mut everyone: Vec<&mut Member> = ms.iter_mut().collect();
        everyone.push(&mut aiden);
        pump_all(&mut everyone);
        let enc = aiden.se.seal_chat(Tgt::Channel(1), &json!({ "text": "hi, I'm new" })).unwrap();
        aiden.send(json!({ "t": "chat", "channel": 1, "enc": enc }));
        let mut everyone: Vec<&mut Member> = ms.iter_mut().collect();
        everyone.push(&mut aiden);
        pump_all(&mut everyone);
        let mut uids = Vec::new();
        for i in [0, 1] {
            let mut m = ms[i].said("hi, I'm new").expect("read live").clone();
            hists[i].on_chat(&mut m, Some(general.clone()));
            uids.push(m["uid"].as_str().unwrap().to_string());
            assert!(view(&hists[i]).iter().any(|v| v["text"] == "hi, I'm new" && v["name"] == "Aiden" && v["guest"] == true));
        }
        assert_eq!(uids[0], uids[1], "the same id on every copy");
        let mut m = aiden.said("hi, I'm new").expect("Aiden sees their own").clone();
        aiden_h.on_chat(&mut m, Some(general.clone()));
        assert!(aiden_h.store.list().is_empty() && view(&aiden_h).is_empty(), "nothing kept on Aiden's PC");
        // Bo's and Ann's copies merge without doubling it.
        round(&mut ms, &mut hists, &mut ctxs);
        assert_eq!(view(&hists[1]).iter().filter(|v| v["text"] == "hi, I'm new").count(), 1);

        // It's on disk, sealed.
        hists[1].leave_room();
        let o = hists[1].store.unlock(&saved.id, "ann's password").unwrap();
        assert_eq!(o.load().len(), 2);
        drop(room2);
        let _ = std::fs::remove_dir_all(base);
    }

    /// Disappearing messages: a channel's timer, set by the host, removes
    /// messages for everyone when it's up; DMs have their own, either can set.
    #[test]
    fn disappearing_messages_go_for_everyone() {
        let room = RoomServer::start("Test").unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let mut ann = Member::join(addr, "Ann", Some(&room.host_token));
        let mut bo = Member::join(addr, "Bo", None);
        pump_all(&mut [&mut ann, &mut bo]);
        // Not the host: nothing happens.
        bo.send(json!({ "t": "tchannels", "action": "edit", "channel": 1, "ttl": 30 }));
        ann.send(json!({ "t": "tchannels", "action": "edit", "channel": 1, "ttl": 7 }));
        pump_all(&mut [&mut ann, &mut bo]);
        let last = bo.seen.iter().rev().find(|m| m["t"] == "members").unwrap();
        assert_eq!(last["textChannels"][0]["ttl"], 0, "only the timers on offer, only by the host");
        ann.send(json!({ "t": "tchannels", "action": "edit", "channel": 1, "ttl": 30 }));
        pump_all(&mut [&mut ann, &mut bo]);
        let last = bo.seen.iter().rev().find(|m| m["t"] == "members").unwrap();
        assert_eq!(last["textChannels"][0]["ttl"], 30);
        assert!(bo.seen.iter().any(|m| m["system"] == true && m["text"].as_str().unwrap().contains("30 seconds")));
        ann.chat(Tgt::Channel(1), "gone soon");
        pump_all(&mut [&mut ann, &mut bo]);
        let m = bo.said("gone soon").unwrap().clone();
        let exp = m["expires"].as_u64().unwrap();
        assert!(exp >= m["ts"].as_u64().unwrap() + 29 && exp <= m["ts"].as_u64().unwrap() + 31);

        // A DM timer, set by Bo; a DM posted then carries it.
        bo.send(json!({ "t": "dm.timer", "dm": ann.id, "ttl": 300 }));
        pump_all(&mut [&mut ann, &mut bo]);
        assert!(ann.seen.iter().any(|m| m["t"] == "dm.timer" && m["ttl"] == 300 && m["dm"] == bo.id));
        ann.chat(Tgt::Dm(bo.id), "quiet");
        pump_all(&mut [&mut ann, &mut bo]);
        let q = bo.said("quiet").unwrap();
        assert_eq!(q["expires"].as_u64().unwrap() - q["ts"].as_u64().unwrap(), 300);

        // When it's up, the room deletes it for everyone (checked here by
        // running the room's sweep at a later time).
        let mid = m["id"].clone();
        {
            let mut r = room.room.lock().unwrap();
            expire_now(&mut r, exp);
        }
        pump_all(&mut [&mut ann, &mut bo]);
        assert!(bo.seen.iter().any(|d| d["t"] == "chat.delete" && d["id"] == mid));
        assert!(ann.seen.iter().any(|d| d["t"] == "chat.delete" && d["id"] == mid));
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
                None,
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
        let sender = media::Sender::new(ann_sock.try_clone().unwrap(), None);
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

    #[test]
    fn saved_room_hand_over_prefers_eligible_member_with_address_and_marks_kick() {
        let saved = crate::roomhist::SavedRoom {
            id: crate::roomhist::new_uid(),
            hub: crate::hubstore::new_id(),
            name: "Hangout".into(),
            owner: String::new(),
            chans: Vec::new(),
            voice: Vec::new(),
            seen: Vec::new(),
        };
        let room = RoomServer::start_saved(&saved, None).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, room.port));
        let (mut host, _wh) = try_join(addr, &hello("Host", Some(&room.host_token))).unwrap();
        let (mut guest, wg) = try_join(addr, &hello("Guest", None)).unwrap();
        let (mut peer_no_addr, wp1) = try_join(addr, &hello("PeerNoAddr", None)).unwrap();
        let (mut peer_ready, wp2) = try_join(addr, &hello("PeerReady", None)).unwrap();
        let guest_id = wg["you"].as_u64().unwrap() as u16;
        let peer1_id = wp1["you"].as_u64().unwrap() as u16;
        let peer2_id = wp2["you"].as_u64().unwrap() as u16;

        // With nobody reporting saved.ready yet, hand_over falls back to lowest non-host (guest).
        assert_eq!(room.hand_over().map(|(id, _, _)| id), Some(guest_id));
        assert_eq!(next_json(&mut guest, "handover")["to"], guest_id);
        assert_eq!(next_json(&mut peer_ready, "handover")["to"], guest_id);

        // PeerNoAddr reports saved.ready without a room address yet; PeerReady reports a fixed room address.
        let fixed_addr = crate::tailcat::to_hybrid(&crate::hubstore::test_addr(7, true)).unwrap();
        let fixed_code = crate::code::voip(24001, &fixed_addr);
        peer_no_addr.write_all_frame(&json!({ "t": "saved.ready", "code": "" })).unwrap();
        peer_ready.write_all_frame(&json!({ "t": "saved.ready", "code": fixed_code })).unwrap();

        // Wait until members reflect both updates.
        loop {
            let m = next_json(&mut host, "members");
            let list = m["members"].as_array().unwrap();
            let p1 = list.iter().find(|x| x["id"] == peer1_id).is_some_and(|x| x["canHost"] == true);
            let p2 = list.iter().find(|x| x["id"] == peer2_id).is_some_and(|x| x["canHost"] == true && x["roomCode"] == fixed_code);
            if p1 && p2 {
                break;
            }
        }

        // hand_over now skips Guest (lowest id) and PeerNoAddr (no roomCode) and picks PeerReady!
        assert_eq!(room.hand_over(), Some((peer2_id, "PeerReady".into(), fixed_code.clone())));
        let ho = next_json(&mut peer_ready, "handover");
        assert_eq!((ho["to"].as_u64(), ho["code"].as_str(), ho["host"].as_str()), (Some(peer2_id as u64), Some(fixed_code.as_str()), Some("PeerReady")));

        // Kicking marks closed frame with kicked=true so peer doesn't trigger handover/follow.
        host.write_all_frame(&json!({ "t": "mod", "action": "kick", "id": guest_id })).unwrap();
        assert_eq!(next_json(&mut guest, "closed")["kicked"], true);
    }
}
