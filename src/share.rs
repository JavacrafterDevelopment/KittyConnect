//! File sharing over a TailCat tunnel.
//!
//! The sharer runs a tiny file server on 127.0.0.1 and has TailCat serve that
//! one port. The receiver has TailCat forward a local port to it and talks to
//! the server through the tunnel. The protocol is one request per connection:
//!
//!   → {"op":"list"}\n              ← {"files":[{"id":1,"name":"a/b.txt","size":3}]}\n
//!   → {"op":"get","id":1}\n        ← {"ok":true,"size":3,"ver":"3-…","from":0}\n  then 3 raw bytes
//!   → {"op":"hash","id":1}\n       ← {"ok":true,"sha256":"…"}\n
//!   → {"op":"ping",…}\n           ← {"pong":true,"name":…}\n  (see [`crate::peers`])
//!
//! Resuming (0.21.4+): a get can carry "from" (bytes the receiver already
//! has) and "ver" (the file's size and modified time from the first try).
//! If the file hasn't changed, the sharer starts there and says so in
//! "from"; if it has, or the sharer is older and leaves "from" out, the
//! download starts over. Once it's all there, the receiver asks for the
//! file's SHA-256 and compares it with what it saved. All of it goes
//! through the same encrypted TailCat tunnel as before.
//!
//! Only files the sharer added are reachable, by id, never by path.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

const CHUNK: usize = 256 * 1024;
const TICK: Duration = Duration::from_millis(200);

// ------------------------------------------------------------------ sharing

#[derive(Clone, Serialize)]
pub struct Shared {
    pub id: u64,
    /// Shown to the peer; folders keep their inner layout ("Photos/2026/a.jpg").
    pub name: String,
    #[serde(skip)]
    pub path: PathBuf,
    pub size: u64,
}

pub type Library = Arc<Mutex<Vec<Shared>>>;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Adds files, and every file inside any folder, to the shared list.
pub fn add_paths(lib: &Library, paths: &[PathBuf]) -> usize {
    let mut found = Vec::new();
    for p in paths {
        if p.is_dir() {
            let base = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Folder".into());
            walk(p, &base, &mut found);
        } else if let Ok(m) = std::fs::metadata(p) {
            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            found.push((name, p.clone(), m.len()));
        }
    }
    let mut lib = lib.lock().unwrap();
    let mut added = 0;
    for (name, path, size) in found {
        if lib.iter().any(|s| s.path == path) {
            continue;
        }
        lib.push(Shared { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), name, path, size });
        added += 1;
    }
    added
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = format!("{prefix}/{}", e.file_name().to_string_lossy());
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&e.path(), &name, out);
        } else if ft.is_file() {
            if let Ok(m) = e.metadata() {
                out.push((name, e.path(), m.len()));
            }
        }
    }
}

pub enum ShareEvent {
    /// A peer is downloading `name`.
    Sending { conn: u64, name: String, done: u64, total: u64 },
    Sent { conn: u64, name: String, ok: bool },
}

pub struct Server {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

/// Where the file server's news goes (the app's event loop, or a test).
type Emit = Arc<dyn Fn(UserEvent) + Send + Sync>;

impl Server {
    pub fn start(lib: Library, proxy: EventLoopProxy<UserEvent>) -> Result<Server, String> {
        let proxy = Mutex::new(proxy);
        Server::start_with(lib, Arc::new(move |e| {
            let _ = proxy.lock().unwrap().send_event(e);
        }))
    }

    fn start_with(lib: Library, proxy: Emit) -> Result<Server, String> {
        let (v4, v6) = crate::loopback::listen().map_err(|e| format!("Couldn't open the file server: {e}"))?;
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        for listener in std::iter::once(v4).chain(v6) {
            let (lib, proxy, flag) = (lib.clone(), proxy.clone(), stop.clone());
            std::thread::spawn(move || {
                static CONN: AtomicU64 = AtomicU64::new(1);
                for stream in listener.incoming() {
                    if flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let (lib, proxy, flag) = (lib.clone(), proxy.clone(), flag.clone());
                    let conn = CONN.fetch_add(1, Ordering::Relaxed);
                    std::thread::spawn(move || {
                        let _ = serve_one(stream, conn, &lib, &proxy, &flag);
                    });
                }
            });
        }
        Ok(Server { port, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wakes both accept loops so they see the flag.
        let wake = Duration::from_millis(300);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), wake);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv6Addr::LOCALHOST, self.port)), wake);
    }
}

#[derive(Deserialize)]
struct Request {
    op: String,
    #[serde(default)]
    id: u64,
    /// get: bytes the receiver already has.
    #[serde(default)]
    from: u64,
    /// get: the file's version when the receiver started ([`version`]).
    #[serde(default)]
    ver: String,
}

/// A file's version: its size and when it was last changed. A download only
/// resumes on the same version.
fn version(m: &std::fs::Metadata) -> String {
    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{t}", m.len())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// SHA-256s already worked out, by path and version (sending a whole file
/// works one out on the way; otherwise it's read once when first asked for).
static HASHES: Mutex<Option<HashMap<(PathBuf, String), String>>> = Mutex::new(None);

fn known_hash(path: &Path, ver: &str) -> Option<String> {
    HASHES.lock().unwrap().as_ref()?.get(&(path.to_path_buf(), ver.to_string())).cloned()
}

fn keep_hash(path: &Path, ver: &str, hash: String) {
    let mut h = HASHES.lock().unwrap();
    let map = h.get_or_insert_with(HashMap::new);
    if map.len() > 500 {
        map.clear();
    }
    map.insert((path.to_path_buf(), ver.to_string()), hash);
}

fn hash_file(path: &Path, stop: &AtomicBool) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn read_line(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut reader = BufReader::new(stream.take(16 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line)
}

fn serve_one(
    mut stream: TcpStream,
    conn: u64,
    lib: &Library,
    proxy: &Emit,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    let line = read_line(&mut stream)?;
    let Ok(req) = serde_json::from_str::<Request>(&line) else {
        return Ok(());
    };
    // Who's checking in (or leaving), for the list of who's connected.
    let heard = crate::peers::Heard::parse(&line).filter(crate::peers::Heard::is_named);
    let peer = heard.as_ref().map_or(0, |h| h.peer);
    if let Some(heard) = heard {
        proxy(UserEvent::Heard { share: true, heard });
    }
    match req.op.as_str() {
        // The receiver checks every 30 seconds that sharing is still on.
        "ping" => stream.write_all(crate::peers::pong(peer, None).as_bytes())?,
        "list" => {
            let files = lib.lock().unwrap().clone();
            let body = json!({ "v": 1, "files": files });
            stream.write_all(format!("{body}\n").as_bytes())?;
        }
        "get" => {
            let entry = lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
            let opened = entry.as_ref().map(|e| File::open(&e.path));
            let (entry, mut file) = match (entry, opened) {
                (Some(e), Some(Ok(f))) => (e, f),
                _ => {
                    stream.write_all(b"{\"ok\":false,\"error\":\"That file isn't shared any more.\"}\n")?;
                    return Ok(());
                }
            };
            let meta = file.metadata().ok();
            let total = meta.as_ref().map(|m| m.len()).unwrap_or(entry.size);
            let ver = meta.as_ref().map(version).unwrap_or_default();
            // Carry on where the receiver stopped, if it's still the same file.
            let from = if req.from > 0 && req.from <= total && !ver.is_empty() && req.ver == ver { req.from } else { 0 };
            if from > 0 && file.seek(SeekFrom::Start(from)).is_err() {
                stream.write_all(b"{\"ok\":false,\"error\":\"Couldn't read that file.\"}\n")?;
                return Ok(());
            }
            stream.write_all(format!("{}\n", json!({ "ok": true, "size": total, "ver": ver, "from": from })).as_bytes())?;

            let send = |done, total| {
                proxy(UserEvent::Share(ShareEvent::Sending { conn, name: entry.name.clone(), done, total }));
            };
            send(from, total);
            let mut buf = vec![0u8; CHUNK];
            // Sending it all from the start works out its SHA-256 on the way.
            let mut hasher = (from == 0).then(Sha256::new);
            let (mut done, mut last) = (from, Instant::now());
            let result = loop {
                if stop.load(Ordering::Relaxed) {
                    break Err(std::io::Error::other("stopped"));
                }
                let n = match file.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => n,
                    Err(e) => break Err(e),
                };
                if let Err(e) = stream.write_all(&buf[..n]) {
                    break Err(e);
                }
                if let Some(h) = hasher.as_mut() {
                    h.update(&buf[..n]);
                }
                done += n as u64;
                if last.elapsed() >= TICK {
                    last = Instant::now();
                    send(done, total);
                }
            };
            let ok = result.is_ok() && done == total;
            if let (true, Some(h)) = (ok, hasher) {
                keep_hash(&entry.path, &ver, hex(&h.finalize()));
            }
            let _ = stream.flush();
            proxy(UserEvent::Share(ShareEvent::Sent { conn, name: entry.name, ok }));
        }
        // The file's SHA-256, for the receiver to check what it saved.
        "hash" => {
            let entry = lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
            let reply = match entry.as_ref().and_then(|e| std::fs::metadata(&e.path).ok().map(|m| (e, version(&m)))) {
                Some((e, ver)) => {
                    let hash = match known_hash(&e.path, &ver) {
                        Some(h) => Ok(h),
                        None => hash_file(&e.path, stop).inspect(|h| keep_hash(&e.path, &ver, h.clone())),
                    };
                    match hash {
                        Ok(h) => json!({ "ok": true, "sha256": h, "ver": ver }),
                        Err(_) => json!({ "ok": false, "error": "Couldn't read that file." }),
                    }
                }
                None => json!({ "ok": false, "error": "That file isn't shared any more." }),
            };
            stream.write_all(format!("{reply}\n").as_bytes())?;
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------- receiving

#[derive(Clone, Serialize, Deserialize)]
pub struct Remote {
    pub id: u64,
    pub name: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct ListReply {
    files: Vec<Remote>,
}

#[derive(Deserialize)]
struct GetReply {
    ok: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    error: String,
    /// 0.21.4+: the file's version, and where the sharer started (None:
    /// an older sharer, which always starts at the beginning).
    #[serde(default)]
    ver: String,
    #[serde(default)]
    from: Option<u64>,
}

pub enum RecvEvent {
    List(Result<Vec<Remote>, String>),
    Progress { id: u64, done: u64, total: u64 },
    /// The connection dropped: trying again in `wait` seconds, from `done`.
    Retrying { id: u64, done: u64, total: u64, wait: u64 },
    /// All there: comparing it with the sharer's SHA-256.
    Checking { id: u64 },
    Done { id: u64, result: Result<PathBuf, String> },
}

/// Settings → Downloads: resume after a drop, and for how long to keep trying.
static RESUME: AtomicBool = AtomicBool::new(true);
static RETRY_FOR: AtomicU64 = AtomicU64::new(15 * 60);

/// Settings → Downloads: carry on after a drop (room downloads too).
pub fn resume_on() -> bool {
    RESUME.load(Ordering::Relaxed)
}

pub fn set_resume(on: bool, retry_for_secs: u64) {
    RESUME.store(on, Ordering::Relaxed);
    RETRY_FOR.store(retry_for_secs.clamp(30, 24 * 3600), Ordering::Relaxed);
}

/// Settings → Downloads, as saved (settings.json "downloads").
pub fn load_download_prefs() {
    if cfg!(test) {
        return;
    }
    let v = crate::prefs::load("downloads");
    set_resume(v["resume"].as_bool().unwrap_or(true), v["retryMins"].as_u64().unwrap_or(15) * 60);
}

/// From the page: {resume, retryMins}; applies at once and is saved.
pub fn set_download_prefs(v: &serde_json::Value) {
    let resume = v["resume"].as_bool().unwrap_or_else(|| RESUME.load(Ordering::Relaxed));
    let mins = v["retryMins"].as_u64().filter(|m| [1, 5, 15, 60].contains(m)).unwrap_or_else(|| RETRY_FOR.load(Ordering::Relaxed) / 60);
    set_resume(resume, mins * 60);
    crate::prefs::save("downloads", json!({ "resume": resume, "retryMins": mins }));
}

pub fn download_prefs_json() -> serde_json::Value {
    json!({ "type": "downloads", "resume": RESUME.load(Ordering::Relaxed), "retryMins": RETRY_FOR.load(Ordering::Relaxed) / 60 })
}

/// Waits between tries: 1, 2, 5, 10, 30 seconds, then 30.
const BACKOFF: [u64; 5] = [1, 2, 5, 10, 30];

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// Asks the sharer for its list, retrying while the tunnel comes up. The first
/// connection can take a while: TailCat bootstraps through a relay first.
pub fn fetch_list(port: u16, cancel: Arc<AtomicBool>, proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(75);
        let mut last_err = String::from("Couldn't reach the sharer.");
        while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
            match list_once(port) {
                Ok(files) => {
                    let _ = proxy.send_event(UserEvent::Recv(RecvEvent::List(Ok(files))));
                    return;
                }
                Err(e) => last_err = e,
            }
            std::thread::sleep(Duration::from_millis(800));
        }
        if !cancel.load(Ordering::Relaxed) {
            let msg = format!("{last_err} Check the code, and that the sharer still has sharing turned on.");
            let _ = proxy.send_event(UserEvent::Recv(RecvEvent::List(Err(msg))));
        }
    });
}

fn list_once(port: u16) -> Result<Vec<Remote>, String> {
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(3)).map_err(|_| "Tunnel not up yet.".to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    s.write_all(b"{\"op\":\"list\"}\n").map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s.take(64 * 1024 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| "The sharer didn't answer.".to_string())?;
    if line.trim().is_empty() {
        return Err("The sharer didn't answer.".into());
    }
    serde_json::from_str::<ListReply>(&line)
        .map(|r| r.files)
        .map_err(|_| "Got a reply that isn't from Portside file sharing. Is this a port code?".to_string())
}

pub struct Job {
    pub file: Remote,
    pub dest: PathBuf,
}

/// One download at a time, in the order asked. Dropping the sender ends it.
pub fn downloader(port: u16, cancel: Arc<AtomicBool>, proxy: EventLoopProxy<UserEvent>) -> Sender<Job> {
    let (tx, rx) = channel::<Job>();
    std::thread::spawn(move || {
        for job in rx {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let id = job.file.id;
            let emit = |e: RecvEvent| {
                let _ = proxy.send_event(UserEvent::Recv(e));
            };
            let result = download(port, &job, &cancel, &emit);
            let _ = proxy.send_event(UserEvent::Recv(RecvEvent::Done { id, result }));
        }
    });
    tx
}

/// What's kept beside a partial download (`name.part.json`), so it can
/// carry on later, even after Portside restarts.
#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
struct PartInfo {
    name: String,
    size: u64,
    ver: String,
}

fn part_paths(dest: &Path, rel: &Path) -> (PathBuf, PathBuf) {
    let base = dest.join(rel);
    let name = base.file_name().unwrap_or_default().to_string_lossy().to_string();
    (base.with_file_name(format!("{name}.part")), base.with_file_name(format!("{name}.part.json")))
}

/// How one try ended badly.
enum Fail {
    /// The connection dropped (worth trying again).
    Dropped(String),
    /// Something trying again won't fix.
    Fatal(String),
}

/// A download in progress: the partial file, how much of it is there, and
/// its SHA-256 so far.
struct Part {
    path: PathBuf,
    info_path: PathBuf,
    info: PartInfo,
    file: File,
    done: u64,
    hasher: Sha256,
}

impl Part {
    /// Opens the partial file from a try that stopped (if it's this file),
    /// or starts a new one.
    fn open(dest: &Path, rel: &Path, job: &Job) -> Result<Part, String> {
        let (path, info_path) = part_paths(dest, rel);
        let saved: Option<PartInfo> = std::fs::read(&info_path).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let mut info = PartInfo { name: job.file.name.clone(), size: job.file.size, ver: String::new() };
        let mut keep = false;
        if let Some(s) = saved.filter(|s| s.name == info.name && s.size == info.size && !s.ver.is_empty()) {
            info.ver = s.ver;
            keep = true;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(!keep)
            .open(&path)
            .map_err(|e| format!("Couldn't save to {}: {e}", path.display()))?;
        let mut part = Part { path, info_path, info, file, done: 0, hasher: Sha256::new() };
        if keep {
            // What's already there goes into the SHA-256 first.
            let len = part.file.metadata().map(|m| m.len()).unwrap_or(0).min(part.info.size);
            let mut buf = vec![0u8; CHUNK];
            let _ = part.file.seek(SeekFrom::Start(0));
            let mut left = len;
            while left > 0 {
                let want = buf.len().min(left as usize);
                match part.file.read(&mut buf[..want]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        part.hasher.update(&buf[..n]);
                        left -= n as u64;
                    }
                }
            }
            part.done = len - left;
            let _ = part.file.set_len(part.done);
            let _ = part.file.seek(SeekFrom::Start(part.done));
        }
        Ok(part)
    }

    /// Back to nothing: the sharer is starting from the beginning.
    fn restart(&mut self) -> Result<(), String> {
        self.file.set_len(0).map_err(|e| format!("Couldn't write the file: {e}"))?;
        self.file.seek(SeekFrom::Start(0)).map_err(|e| format!("Couldn't write the file: {e}"))?;
        self.done = 0;
        self.hasher = Sha256::new();
        Ok(())
    }

    fn save_info(&self) {
        let _ = std::fs::write(&self.info_path, serde_json::to_vec(&self.info).unwrap_or_default());
    }

    fn remove(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.info_path);
    }
}

fn download(port: u16, job: &Job, cancel: &AtomicBool, emit: &dyn Fn(RecvEvent)) -> Result<PathBuf, String> {
    let rel = safe_relative(&job.file.name).ok_or("The file name isn't safe to save.")?;
    let base = job.dest.join(&rel);
    if let Some(parent) = base.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Couldn't create {}: {e}", parent.display()))?;
    }
    let mut part = Part::open(&job.dest, &rel, job)?;
    let id = job.file.id;
    let mut tries = 0usize;
    let mut since: Option<Instant> = None;
    let mut checked_once = false;
    loop {
        let before = part.done;
        let r = fetch_once(port, job, &mut part, cancel, emit);
        if part.done > before {
            // Getting somewhere: the clock for giving up starts again.
            tries = 0;
            since = None;
        }
        match r {
            Ok(()) => {}
            Err(Fail::Fatal(e)) => {
                if cancel.load(Ordering::Relaxed) && part.done > 0 {
                    // Stopped: the part stays, to carry on next time.
                    return Err(e);
                }
                part.remove();
                return Err(e);
            }
            Err(Fail::Dropped(e)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled.".into());
                }
                if !RESUME.load(Ordering::Relaxed) {
                    part.remove();
                    return Err(e);
                }
                let started = *since.get_or_insert_with(Instant::now);
                if started.elapsed().as_secs() >= RETRY_FOR.load(Ordering::Relaxed) {
                    let pct = (part.done * 100).checked_div(part.info.size).unwrap_or(0);
                    return Err(format!("{e} Download it again to carry on from {pct}%."));
                }
                let wait = BACKOFF[tries.min(BACKOFF.len() - 1)];
                tries += 1;
                emit(RecvEvent::Retrying { id, done: part.done, total: part.info.size, wait });
                let until = Instant::now() + Duration::from_secs(wait);
                while Instant::now() < until {
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Cancelled.".into());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
        }
        // All of it came: check it against the sharer's SHA-256.
        emit(RecvEvent::Checking { id });
        let ours = hex(&part.hasher.clone().finalize());
        match ask_hash(port, id) {
            // Damaged on the way, or changed while it came: start over once.
            Some(theirs) if theirs != ours => {
                if checked_once {
                    part.remove();
                    return Err("The file didn't match the sharer's copy, twice. Ask them to check it isn't changing.".into());
                }
                checked_once = true;
                part.info.ver.clear();
                part.restart()?;
                continue;
            }
            // Matches, or an older sharer that can't say.
            _ => {}
        }
        let target = unique(&base);
        let Part { path, info_path, file, .. } = part;
        drop(file);
        std::fs::rename(&path, &target).map_err(|e| format!("Couldn't finish saving: {e}"))?;
        let _ = std::fs::remove_file(&info_path);
        return Ok(target);
    }
}

/// One try: asks for what's still missing and writes it to the part.
fn fetch_once(port: u16, job: &Job, part: &mut Part, cancel: &AtomicBool, emit: &dyn Fn(RecvEvent)) -> Result<(), Fail> {
    let id = job.file.id;
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(10)).map_err(|e| Fail::Dropped(format!("Lost the tunnel: {e}")))?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let ask = json!({ "op": "get", "id": id, "from": part.done, "ver": part.info.ver });
    s.write_all(format!("{ask}\n").as_bytes()).map_err(|e| Fail::Dropped(e.to_string()))?;

    let mut reader = BufReader::with_capacity(CHUNK, s);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| Fail::Dropped("The sharer didn't answer.".into()))?;
    if line.trim().is_empty() {
        return Err(Fail::Dropped("The sharer didn't answer.".into()));
    }
    let reply: GetReply = serde_json::from_str(&line).map_err(|_| Fail::Fatal("The sharer sent a bad reply.".into()))?;
    if !reply.ok {
        return Err(Fail::Fatal(if reply.error.is_empty() { "The sharer refused.".into() } else { reply.error }));
    }
    let total = reply.size;
    let from = reply.from.unwrap_or(0);
    if from != part.done || total != part.info.size {
        // Starting over: an older sharer, a changed file, or nothing kept yet.
        part.restart().map_err(Fail::Fatal)?;
        part.info.size = total;
    }
    if part.info.ver != reply.ver || part.done == 0 {
        part.info.ver = reply.ver.clone();
        part.save_info();
    }
    let mut buf = vec![0u8; CHUNK];
    let mut last = Instant::now();
    emit(RecvEvent::Progress { id, done: part.done, total });
    loop {
        if part.done >= total {
            return Ok(());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Fail::Fatal("Cancelled.".into()));
        }
        let want = buf.len().min((total - part.done) as usize);
        match reader.read(&mut buf[..want]) {
            Ok(0) => return Err(Fail::Dropped("The connection dropped before the file finished.".into())),
            Ok(n) => {
                part.file.write_all(&buf[..n]).map_err(|e| Fail::Fatal(format!("Couldn't write the file: {e}")))?;
                part.hasher.update(&buf[..n]);
                part.done += n as u64;
            }
            Err(e) => return Err(Fail::Dropped(format!("The connection dropped: {e}"))),
        }
        if last.elapsed() >= TICK {
            last = Instant::now();
            emit(RecvEvent::Progress { id, done: part.done, total });
        }
    }
}

/// The sharer's SHA-256 of a file (None: an older sharer, or no answer).
/// A big file can take the sharer a while to read.
fn ask_hash(port: u16, id: u64) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(10)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(600))).ok();
    s.write_all(format!("{}\n", json!({ "op": "hash", "id": id })).as_bytes()).ok()?;
    let mut line = String::new();
    BufReader::new(s.take(64 * 1024)).read_line(&mut line).ok()?;
    let v: serde_json::Value = serde_json::from_str(&line).ok()?;
    v["sha256"].as_str().filter(|h| h.len() == 64).map(str::to_string)
}

/// Turns a peer-supplied name into a path that stays inside the inbox:
/// no `..`, no drive letters, no characters Windows can't store.
pub fn safe_relative(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in name.split(['/', '\\']) {
        let part = part.trim();
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        let mut clean: String = part
            .chars()
            .map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c })
            .collect();
        clean = clean.trim_end_matches(['.', ' ']).to_string();
        if clean.is_empty() {
            clean = "_".into();
        }
        let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
        const RESERVED: [&str; 22] = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
            "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        if RESERVED.contains(&stem.as_str()) {
            clean.insert(0, '_');
        }
        out.push(clean);
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

/// `a.txt` → `a (1).txt` if `a.txt` is already there.
pub fn unique(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 1.. {
        let p = path.with_file_name(format!("{stem} ({n}){ext}"));
        if !p.exists() {
            return p;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for the tunnel that drops the first connection after
    /// `cut` bytes from the sharer; later connections pass everything.
    fn flaky_tunnel(to: u16, cut: usize) -> u16 {
        let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for (n, c) in l.incoming().enumerate() {
                let Ok(mut c) = c else { continue };
                let Ok(mut up) = TcpStream::connect(local(to)) else { continue };
                let (mut c2, mut up2) = (c.try_clone().unwrap(), up.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c2, &mut up2);
                });
                std::thread::spawn(move || {
                    let limit = if n == 0 { cut } else { usize::MAX };
                    let mut buf = vec![0u8; 16 * 1024];
                    let mut sent = 0usize;
                    while sent < limit {
                        let Ok(k) = up.read(&mut buf) else { break };
                        if k == 0 {
                            break;
                        }
                        let k = k.min(limit - sent);
                        if c.write_all(&buf[..k]).is_err() {
                            break;
                        }
                        sent += k;
                    }
                    let _ = c.shutdown(std::net::Shutdown::Both);
                    let _ = up.shutdown(std::net::Shutdown::Both);
                });
            }
        });
        port
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kc-share-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample(len: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    /// A download that loses its connection part way carries on from where
    /// it stopped, the result matches the sharer's file, and a part left from
    /// before (even a damaged one) is used or thrown away as it should be.
    #[test]
    fn downloads_resume_after_a_drop_and_are_checked() {
        let dir = scratch("resume");
        let src = dir.join("src.bin");
        let data = sample(3 * 1024 * 1024 + 123);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let server = Server::start_with(lib, Arc::new(|_| {})).unwrap();
        set_resume(true, 60);

        let inbox = dir.join("inbox");
        let job = || Job { file: Remote { id: file.id, name: "src.bin".into(), size: file.size }, dest: inbox.clone() };
        let events = Mutex::new(Vec::new());
        let emit = |e: RecvEvent| {
            let what = match e {
                RecvEvent::Retrying { done, .. } => format!("retry {done}"),
                RecvEvent::Progress { done, .. } => format!("progress {done}"),
                RecvEvent::Checking { .. } => "checking".to_string(),
                _ => String::new(),
            };
            events.lock().unwrap().push(what);
        };
        let cancel = AtomicBool::new(false);

        // 1. Cut after 1 MB: it tries again and carries on from there.
        let port = flaky_tunnel(server.port, 1024 * 1024);
        let saved = download(port, &job(), &cancel, &emit).unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), data);
        let ev = events.lock().unwrap().clone();
        let retry = ev.iter().position(|e| e.starts_with("retry ")).expect("it tried again");
        let resumed_at: u64 = ev[retry..].iter().find_map(|e| e.strip_prefix("progress ")).unwrap().parse().unwrap();
        assert!(resumed_at > 0, "carried on from {resumed_at}, not from the start");
        assert!(ev.contains(&"checking".to_string()));
        let (part, info) = part_paths(&inbox, Path::new("src.bin"));
        assert!(!part.exists() && !info.exists(), "nothing left over");

        // 2. A damaged part from before: resumed, caught by the check, done again.
        let ver = version(&std::fs::metadata(&src).unwrap());
        std::fs::write(&part, vec![0xAAu8; 512 * 1024]).unwrap();
        std::fs::write(&info, serde_json::to_vec(&PartInfo { name: "src.bin".into(), size: data.len() as u64, ver }).unwrap()).unwrap();
        events.lock().unwrap().clear();
        let port = flaky_tunnel(server.port, usize::MAX);
        let again = download(port, &job(), &cancel, &emit).unwrap();
        assert_ne!(again, saved, "a new name next to the first one");
        assert_eq!(std::fs::read(&again).unwrap(), data);
        let ev = events.lock().unwrap().clone();
        assert!(ev.iter().any(|e| e == &format!("progress {}", 512 * 1024)), "it started from the part: {ev:?}");
        assert!(ev.iter().filter(|e| *e == "checking").count() == 2, "checked, found wrong, fetched again and checked");

        // 3. A part from another version of the file: thrown away, starts over.
        std::fs::write(&part, &data[..1000]).unwrap();
        std::fs::write(&info, serde_json::to_vec(&PartInfo { name: "src.bin".into(), size: data.len() as u64, ver: "old".into() }).unwrap()).unwrap();
        let third = download(port, &job(), &cancel, &emit).unwrap();
        assert_eq!(std::fs::read(&third).unwrap(), data);

        // 4. Resuming switched off: a drop is the end, and nothing is kept.
        set_resume(false, 60);
        let port = flaky_tunnel(server.port, 300 * 1024);
        assert!(download(port, &job(), &cancel, &emit).is_err());
        assert!(!part.exists() && !info.exists());
        set_resume(true, 15 * 60);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paths_stay_inside() {
        assert_eq!(safe_relative("Photos/a.jpg"), Some(PathBuf::from("Photos").join("a.jpg")));
        assert_eq!(safe_relative("../x"), None);
        assert_eq!(safe_relative("a/../../x"), None);
        assert_eq!(safe_relative("C:\\Windows\\x"), Some(PathBuf::from("C_").join("Windows").join("x")));
        assert_eq!(safe_relative("/etc/passwd"), Some(PathBuf::from("etc").join("passwd")));
        assert_eq!(safe_relative("con.txt"), Some(PathBuf::from("_con.txt")));
        assert_eq!(safe_relative(""), None);
    }
}
