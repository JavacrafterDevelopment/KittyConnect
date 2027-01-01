//! File sharing over a TailCat tunnel.
//!
//! The sharer runs a tiny file server on 127.0.0.1 and has TailCat serve that
//! one port. The receiver has TailCat forward a local port to it and talks to
//! the server through the tunnel.
//!
//! Protocol v2 (0.21.6+): keep-alive TCP connections pulling fixed-size chunks
//! in parallel across multiple streams (aria2 / hf_transfer style), with
//! inline per-chunk SHA-256 verification, two-way cancellation, infinite retry
//! until cancelled, and a post-save `ack` so the sharer knows it arrived:
//!
//!   → {"op":"list"}\n
//!     ← {"v":2,"rev":3,"files":[{"id":1,"name":"a/b.txt","size":3}]}\n
//!   → {"op":"chunk","id":1,"xfer":42,"peer":99,"name":"Alex","ver":"…","from":0,"len":4194304,"have":0}\n
//!     ← {"ok":true,"size":524288000,"ver":"…","from":0,"len":4194304}\n
//!     ← <len raw bytes>
//!     ← {"ok":true,"sha256":"<64-char chunk hash>"}\n   (stays open for next chunk)
//!   → {"op":"cancel","id":1,"xfer":42,"peer":99}\n
//!     ← {"ok":true}\n
//!   → {"op":"ack","id":1,"xfer":42,"peer":99}\n
//!     ← {"ok":true}\n
//!   → {"op":"ping",…}\n
//!     ← {"pong":true,"name":…,"rev":3}\n   (or "stopped":true when closing)
//!
//! Legacy v1 ("get" + "hash") remains supported for older peers.
//! Only files the sharer added are reachable, by id, never by path.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

const CHUNK: usize = 256 * 1024;
const STREAM_SLICE: usize = 64 * 1024;
const MAX_CHUNK_LEN: u64 = 8 * 1024 * 1024;
const MAX_CONNS: usize = 64;
const MAX_HEADER_LINE: usize = 64 * 1024;
const MAX_REQ_LINE: usize = 16 * 1024;
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const RECONNECT_AFTER: Duration = Duration::from_secs(25);
const RECONNECT_COOLDOWN: Duration = Duration::from_secs(45);
const LEGACY_XFER_BIT: u64 = 0x0010_0000_0000_0000;
const XFER_MASK: u64 = 0x000F_FFFF_FFFF_FFFF;

// ------------------------------------------------------------------ sharing

#[derive(Clone, Serialize)]
pub struct Shared {
    pub id: u64,
    /// Shown to the peer; folders keep their inner layout ("Photos/2026/a.jpg").
    pub name: String,
    #[serde(skip)]
    pub path: PathBuf,
    /// When `Some`, this shared item is an entry inside the `.zip` archive at `path`.
    #[serde(skip)]
    pub zip_entry: Option<String>,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct SharedPackInfo {
    pub summary: crate::pack::PackSummary,
    /// Real folder on disk when shared from a directory (`None` for virtual `.zip` packs).
    pub folder_dir: Option<PathBuf>,
}

pub type Library = Arc<Mutex<Vec<Shared>>>;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn disambiguate_leaf(name: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(&name.to_lowercase()) {
        return name.to_string();
    }
    let (prefix, file) = match name.rsplit_once('/') {
        Some((p, f)) => (Some(p), f),
        None => (None, name),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (&file[..i], &file[i..]),
        _ => (file, ""),
    };
    for n in 2.. {
        let candidate = match prefix {
            Some(p) => format!("{p}/{stem} ({n}){ext}"),
            None => format!("{stem} ({n}){ext}"),
        };
        if !taken.contains(&candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

fn disambiguate_folder(base: &str, taken_roots: &HashSet<String>) -> String {
    if !taken_roots.contains(&base.to_lowercase()) {
        return base.to_string();
    }
    for n in 2.. {
        let cand = format!("{base} ({n})");
        if !taken_roots.contains(&cand.to_lowercase()) {
            return cand;
        }
    }
    unreachable!()
}

fn root_of(name: &str) -> String {
    name.split_once('/').map_or(name, |(r, _)| r).to_lowercase()
}

/// Adds files, and every file inside any folder (or versioned `.zip` containing
/// `version.kittyconnect`), to the shared list.
/// Deduplicates by `(disk path, zip_entry)` in O(1) and disambiguates colliding display names.
pub fn add_paths(lib: &Library, paths: &[PathBuf]) -> usize {
    let stop = AtomicBool::new(false);
    add_paths_cancellable(lib, paths, &stop)
}

/// Same as [`add_paths`], stopping early without modifying `lib` if `stop` is set.
/// Safe to run on a background thread for huge folders (e.g. 80 GB Unreal projects).
pub fn add_paths_cancellable(lib: &Library, paths: &[PathBuf], stop: &AtomicBool) -> usize {
    let (mut existing_keys, mut taken_names, mut taken_roots): (
        HashSet<(PathBuf, Option<String>)>,
        HashSet<String>,
        HashSet<String>,
    ) = {
        let lib = lib.lock().unwrap();
        let mut k = HashSet::with_capacity(lib.len());
        let mut n = HashSet::with_capacity(lib.len());
        let mut r = HashSet::new();
        for s in lib.iter() {
            k.insert((s.path.clone(), s.zip_entry.clone()));
            n.insert(s.name.to_lowercase());
            r.insert(root_of(&s.name));
        }
        (k, n, r)
    };
    let mut to_add: Vec<(String, PathBuf, Option<String>, u64)> = Vec::new();
    for p in paths {
        if stop.load(Ordering::Relaxed) {
            return 0;
        }
        if p.is_dir() {
            let raw_base = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Folder".into());
            let mut walked = Vec::new();
            walk_iter(p, &mut walked, stop);
            if stop.load(Ordering::Relaxed) {
                return 0;
            }
            let new_files: Vec<_> = walked
                .into_iter()
                .filter(|(_, fp, _)| !existing_keys.contains(&(fp.clone(), None)))
                .collect();
            if new_files.is_empty() {
                continue;
            }
            let base = disambiguate_folder(&raw_base, &taken_roots);
            taken_roots.insert(base.to_lowercase());
            for (rel, fp, size) in new_files {
                if !existing_keys.insert((fp.clone(), None)) {
                    continue;
                }
                let raw_name = format!("{base}/{rel}");
                let name = disambiguate_leaf(&raw_name, &taken_names);
                taken_names.insert(name.to_lowercase());
                to_add.push((name, fp, None, size));
            }
        } else if let Some(zinfo) = crate::pack::inspect_zip_pack(p) {
            // Versioned `.zip` containing `version.kittyconnect`: expose its entries
            // as a virtual folder so receivers sync directly into an uncompressed folder
            // with full Hub Swarm compatibility and zero re-compression.
            let new_entries: Vec<_> = zinfo
                .entries
                .into_iter()
                .filter(|e| !existing_keys.contains(&(p.clone(), Some(e.zip_entry.clone()))))
                .collect();
            if new_entries.is_empty() {
                continue;
            }
            let base = disambiguate_folder(&zinfo.root_name, &taken_roots);
            taken_roots.insert(base.to_lowercase());
            for entry in new_entries {
                if !existing_keys.insert((p.clone(), Some(entry.zip_entry.clone()))) {
                    continue;
                }
                let raw_name = format!("{base}/{}", entry.rel);
                let name = disambiguate_leaf(&raw_name, &taken_names);
                taken_names.insert(name.to_lowercase());
                to_add.push((name, p.clone(), Some(entry.zip_entry), entry.size));
            }
        } else if !existing_keys.contains(&(p.clone(), None)) {
            if let Ok(m) = std::fs::metadata(p) {
                let raw_name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
                let name = disambiguate_leaf(&raw_name, &taken_names);
                existing_keys.insert((p.clone(), None));
                taken_roots.insert(root_of(&name));
                taken_names.insert(name.to_lowercase());
                to_add.push((name, p.clone(), None, m.len()));
            }
        }
    }
    if to_add.is_empty() || stop.load(Ordering::Relaxed) {
        return 0;
    }
    let mut lib = lib.lock().unwrap();
    let mut cur_keys: HashSet<(PathBuf, Option<String>)> = lib.iter().map(|s| (s.path.clone(), s.zip_entry.clone())).collect();
    let mut cur_names: HashSet<String> = lib.iter().map(|s| s.name.to_lowercase()).collect();
    lib.reserve(to_add.len());
    let mut added = 0;
    for (name, path, zip_entry, size) in to_add {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !cur_keys.insert((path.clone(), zip_entry.clone())) {
            continue;
        }
        let name = disambiguate_leaf(&name, &cur_names);
        cur_names.insert(name.to_lowercase());
        lib.push(Shared { id: NEXT_ID.fetch_add(1, Ordering::Relaxed), name, path, zip_entry, size });
        added += 1;
    }
    added
}

/// Reads the `version.kittyconnect` text for one `Shared` item (disk file or zip entry).
fn read_shared_version_spec(entry: &Shared) -> Option<crate::pack::VersionSpec> {
    if let Some(ref zname) = entry.zip_entry {
        let f = File::open(&entry.path).ok()?;
        let mut archive = zip::ZipArchive::new(f).ok()?;
        let zf = archive.by_name(zname).ok()?;
        if zf.size() > 64 * 1024 {
            return None;
        }
        let mut text = String::new();
        zf.take(64 * 1024).read_to_string(&mut text).ok()?;
        crate::pack::VersionSpec::parse(&text)
    } else {
        let meta = std::fs::metadata(&entry.path).ok()?;
        if !meta.is_file() || meta.len() > 64 * 1024 {
            return None;
        }
        let text = std::fs::read_to_string(&entry.path).ok()?;
        crate::pack::VersionSpec::parse(&text)
    }
}

/// Fast pack summary scan over `files`: uses cached `f.size` instead of issuing
/// a `stat()` syscall per file, and only reads `version.kittyconnect` itself.
pub fn detect_packs_from_slice(files: &[Shared]) -> Vec<SharedPackInfo> {
    struct Accum<'a> {
        file_count: usize,
        total_size: u64,
        ver_entry: Option<&'a Shared>,
    }
    let mut by_root: std::collections::BTreeMap<&str, Accum<'_>> = std::collections::BTreeMap::new();
    for f in files {
        if let Some((root, rest)) = f.name.split_once('/') {
            if !root.is_empty() {
                let acc = by_root.entry(root).or_insert(Accum { file_count: 0, total_size: 0, ver_entry: None });
                acc.file_count += 1;
                acc.total_size = acc.total_size.saturating_add(f.size);
                if acc.ver_entry.is_none() && !rest.contains('/') && crate::pack::is_version_rel(rest) {
                    acc.ver_entry = Some(f);
                }
            }
        }
    }
    let mut out = Vec::new();
    for (root, acc) in by_root {
        let Some(ve) = acc.ver_entry else { continue };
        let Some(spec) = read_shared_version_spec(ve) else { continue };
        let from_zip = ve.zip_entry.is_some();
        let folder_dir = if !from_zip { ve.path.parent().map(|p| p.to_path_buf()) } else { None };
        out.push(SharedPackInfo {
            summary: crate::pack::PackSummary {
                root: root.to_string(),
                version: spec.version,
                id: spec.id,
                name: spec.name,
                ignore: spec.ignore,
                version_file_id: ve.id,
                file_count: acc.file_count,
                total_size: acc.total_size,
                from_zip,
            },
            folder_dir,
        });
    }
    out
}

/// Iterative, stack-safe, cancellable directory walk.
fn walk_iter(root: &Path, out: &mut Vec<(String, PathBuf, u64)>, stop: &AtomicBool) {
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
        for e in entries {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let part = e.file_name().to_string_lossy().to_string();
            let name = if prefix.is_empty() { part } else { format!("{prefix}/{part}") };
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                subdirs.push((e.path(), name));
            } else if ft.is_file() {
                if let Ok(m) = e.metadata() {
                    out.push((name, e.path(), m.len()));
                }
            }
        }
        // Push in reverse so popped order stays sorted depth-first.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
}

pub enum ShareEvent {
    /// Aggregated live transfer progress across all parallel connections of `xfer`.
    Progress {
        xfer: u64,
        file_id: u64,
        name: String,
        peer_name: String,
        done: u64,
        total: u64,
        conns: usize,
        retrying: bool,
    },
    /// Receiver verified & saved the file (or legacy v1 transfer finished).
    Completed {
        xfer: u64,
        file_id: u64,
        name: String,
        size: u64,
        peer_name: String,
    },
    /// Transfer explicitly cancelled by either side (or peer sent bye).
    Cancelled {
        xfer: u64,
        name: String,
        by_peer: bool,
    },
    /// Legacy v1 single-stream transfer interrupted.
    Interrupted {
        xfer: u64,
        name: String,
    },
}

struct HostXfer {
    xfer: u64,
    file_id: u64,
    name: String,
    peer_id: u64,
    peer_name: String,
    total: u64,
    have_base: u64,
    conn_bytes: HashMap<u64, u64>,
    sockets: HashMap<u64, TcpStream>,
    last_emit: Instant,
    was_retrying: bool,
}

impl HostXfer {
    fn done_bytes(&self) -> u64 {
        let inflight: u64 = self.conn_bytes.values().copied().sum();
        self.have_base.saturating_add(inflight).min(self.total)
    }

    fn conns(&self) -> usize {
        self.sockets.len()
    }

    fn shutdown_all(&mut self) {
        for (_, s) in self.sockets.drain() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

struct ServerState {
    lib: Library,
    rev: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    active_conns: AtomicUsize,
    cancelled_xfers: Mutex<HashSet<u64>>,
    completed_xfers: Mutex<HashSet<u64>>,
    xfers: Mutex<HashMap<u64, HostXfer>>,
    proxy: Emit,
}

impl ServerState {
    fn is_cancelled(&self, xfer: u64) -> bool {
        xfer != 0 && self.cancelled_xfers.lock().unwrap().contains(&xfer)
    }

    fn is_completed(&self, xfer: u64) -> bool {
        xfer != 0 && self.completed_xfers.lock().unwrap().contains(&xfer)
    }

    fn emit(&self, ev: ShareEvent) {
        (self.proxy)(UserEvent::Share(ev));
    }

    fn mark_cancelled(&self, xfer: u64, by_peer: bool, peer_id: u64) {
        if xfer == 0 {
            return;
        }
        let removed = {
            let mut xfers = self.xfers.lock().unwrap();
            if let Some(x) = xfers.get(&xfer) {
                if by_peer && peer_id != 0 && x.peer_id != 0 && x.peer_id != peer_id {
                    return;
                }
            }
            self.cancelled_xfers.lock().unwrap().insert(xfer);
            xfers.remove(&xfer)
        };
        if let Some(mut x) = removed {
            x.shutdown_all();
            self.emit(ShareEvent::Cancelled { xfer, name: x.name, by_peer });
        } else if !by_peer {
            self.emit(ShareEvent::Cancelled { xfer, name: String::new(), by_peer: false });
        }
    }

    fn cancel_file(&self, file_id: u64) {
        let targets: Vec<u64> = self
            .xfers
            .lock()
            .unwrap()
            .values()
            .filter(|x| x.file_id == file_id)
            .map(|x| x.xfer)
            .collect();
        for xfer in targets {
            self.mark_cancelled(xfer, false, 0);
        }
    }

    fn cancel_all(&self) {
        let targets: Vec<u64> = self.xfers.lock().unwrap().keys().copied().collect();
        for xfer in targets {
            self.mark_cancelled(xfer, false, 0);
        }
    }

    fn cancel_peer(&self, peer_id: u64) {
        if peer_id == 0 {
            return;
        }
        let targets: Vec<u64> = self
            .xfers
            .lock()
            .unwrap()
            .values()
            .filter(|x| x.peer_id == peer_id)
            .map(|x| x.xfer)
            .collect();
        for xfer in targets {
            self.mark_cancelled(xfer, true, peer_id);
        }
    }

    fn register_conn(
        &self,
        xfer: u64,
        conn: u64,
        file_id: u64,
        name: &str,
        peer_id: u64,
        peer_name: &str,
        total: u64,
        have: u64,
        sock: Option<TcpStream>,
    ) -> Result<Option<ShareEvent>, &'static str> {
        let mut xfers = self.xfers.lock().unwrap();
        if let Some(existing) = xfers.get(&xfer) {
            if peer_id != 0 && existing.peer_id != 0 && existing.peer_id != peer_id {
                return Err("transfer belongs to another peer");
            }
        }
        let entry = xfers.entry(xfer).or_insert_with(|| HostXfer {
            xfer,
            file_id,
            name: name.to_string(),
            peer_id,
            peer_name: peer_name.to_string(),
            total,
            have_base: have,
            conn_bytes: HashMap::new(),
            sockets: HashMap::new(),
            last_emit: Instant::now() - PROGRESS_EVERY,
            was_retrying: true,
        });
        entry.total = total;
        entry.have_base = entry.have_base.max(have);
        if !peer_name.is_empty() {
            entry.peer_name = peer_name.to_string();
        }
        entry.conn_bytes.insert(conn, 0);
        if let Some(s) = sock {
            entry.sockets.insert(conn, s);
        }
        let should_emit = entry.was_retrying || entry.last_emit.elapsed() >= PROGRESS_EVERY;
        entry.was_retrying = false;
        if should_emit {
            entry.last_emit = Instant::now();
            Ok(Some(ShareEvent::Progress {
                xfer: entry.xfer,
                file_id: entry.file_id,
                name: entry.name.clone(),
                peer_name: entry.peer_name.clone(),
                done: entry.done_bytes(),
                total: entry.total,
                conns: entry.conns(),
                retrying: false,
            }))
        } else {
            Ok(None)
        }
    }

    fn update_conn_bytes(&self, xfer: u64, conn: u64, bytes: u64, force: bool) -> Option<ShareEvent> {
        let mut xfers = self.xfers.lock().unwrap();
        let entry = xfers.get_mut(&xfer)?;
        entry.conn_bytes.insert(conn, bytes);
        if !force && entry.last_emit.elapsed() < PROGRESS_EVERY {
            return None;
        }
        entry.last_emit = Instant::now();
        Some(ShareEvent::Progress {
            xfer: entry.xfer,
            file_id: entry.file_id,
            name: entry.name.clone(),
            peer_name: entry.peer_name.clone(),
            done: entry.done_bytes(),
            total: entry.total,
            conns: entry.conns(),
            retrying: false,
        })
    }

    fn detach_conn(&self, xfer: u64, conn: u64, legacy: bool) {
        let ev = {
            let mut xfers = self.xfers.lock().unwrap();
            let Some(entry) = xfers.get_mut(&xfer) else { return };
            let reached_end = entry.done_bytes() >= entry.total;
            entry.conn_bytes.remove(&conn);
            entry.sockets.remove(&conn);
            if legacy {
                return;
            }
            if entry.sockets.is_empty()
                && !reached_end
                && !self.is_cancelled(xfer)
                && !self.is_completed(xfer)
                && !self.stopping.load(Ordering::Relaxed)
            {
                entry.was_retrying = true;
                entry.last_emit = Instant::now();
                Some(ShareEvent::Progress {
                    xfer: entry.xfer,
                    file_id: entry.file_id,
                    name: entry.name.clone(),
                    peer_name: entry.peer_name.clone(),
                    done: entry.have_base.min(entry.total),
                    total: entry.total,
                    conns: 0,
                    retrying: true,
                })
            } else {
                None
            }
        };
        if let Some(ev) = ev {
            self.emit(ev);
        }
    }

    fn complete_ack(&self, xfer: u64, file_id: u64, peer_id: u64, peer_name: &str) {
        if xfer != 0 && self.is_completed(xfer) {
            return;
        }
        let host_xfer = {
            let mut xfers = self.xfers.lock().unwrap();
            if let Some(x) = xfers.get(&xfer) {
                if peer_id != 0 && x.peer_id != 0 && x.peer_id != peer_id {
                    return;
                }
            }
            if xfer != 0 {
                self.completed_xfers.lock().unwrap().insert(xfer);
            }
            xfers.remove(&xfer)
        };
        if let Some(mut x) = host_xfer {
            x.shutdown_all();
            let pname = if !peer_name.is_empty() { peer_name.to_string() } else { x.peer_name };
            self.emit(ShareEvent::Completed { xfer, file_id, name: x.name, size: x.total, peer_name: pname });
            return;
        }
        let entry = self.lib.lock().unwrap().iter().find(|s| s.id == file_id).cloned();
        if let Some(e) = entry {
            self.emit(ShareEvent::Completed {
                xfer,
                file_id,
                name: e.name,
                size: e.size,
                peer_name: peer_name.to_string(),
            });
        }
    }
}

struct ConnGuard {
    state: Arc<ServerState>,
    conn: u64,
    attached: HashSet<u64>,
    legacy: bool,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        for xfer in self.attached.drain() {
            self.state.detach_conn(xfer, self.conn, self.legacy);
        }
        self.state.active_conns.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Server {
    pub port: u16,
    state: Arc<ServerState>,
}

/// Where the file server's news goes (the app's event loop, or a test).
type Emit = Arc<dyn Fn(UserEvent) + Send + Sync>;

impl Server {
    pub fn start(
        lib: Library,
        rev: Arc<AtomicU64>,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<Server, String> {
        let proxy = Mutex::new(proxy);
        Server::start_with(
            lib,
            rev,
            Arc::new(move |e| {
                let _ = proxy.lock().unwrap().send_event(e);
            }),
        )
    }

    fn start_with(
        lib: Library,
        rev: Arc<AtomicU64>,
        proxy: Emit,
    ) -> Result<Server, String> {
        let (v4, v6) = crate::loopback::listen().map_err(|e| format!("Couldn't open the file server: {e}"))?;
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        let state = Arc::new(ServerState {
            lib,
            rev,
            stop: Arc::new(AtomicBool::new(false)),
            stopping: Arc::new(AtomicBool::new(false)),
            active_conns: AtomicUsize::new(0),
            cancelled_xfers: Mutex::new(HashSet::new()),
            completed_xfers: Mutex::new(HashSet::new()),
            xfers: Mutex::new(HashMap::new()),
            proxy,
        });
        for listener in std::iter::once(v4).chain(v6) {
            let state = state.clone();
            std::thread::spawn(move || {
                static CONN: AtomicU64 = AtomicU64::new(1);
                for stream in listener.incoming() {
                    if state.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    if state.active_conns.load(Ordering::Relaxed) >= MAX_CONNS {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    state.active_conns.fetch_add(1, Ordering::Relaxed);
                    let state = state.clone();
                    let conn = CONN.fetch_add(1, Ordering::Relaxed);
                    std::thread::spawn(move || {
                        let _ = serve_one(stream, conn, state);
                    });
                }
            });
        }
        Ok(Server { port, state })
    }

    pub fn cancel_xfer(&self, xfer: u64) {
        self.state.mark_cancelled(xfer, false, 0);
    }

    pub fn cancel_file(&self, file_id: u64) {
        self.state.cancel_file(file_id);
    }

    pub fn cancel_all_xfers(&self) {
        self.state.cancel_all();
    }

    /// Tells active and reconnecting peers that sharing is stopping before the
    /// tunnel closes.
    pub fn begin_stop(&self) {
        self.state.stopping.store(true, Ordering::Relaxed);
        let mut xfers = self.state.xfers.lock().unwrap();
        for (_, x) in xfers.iter_mut() {
            x.shutdown_all();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.state.stopping.store(true, Ordering::Relaxed);
        self.state.stop.store(true, Ordering::Relaxed);
        {
            let mut xfers = self.state.xfers.lock().unwrap();
            for (_, x) in xfers.iter_mut() {
                x.shutdown_all();
            }
        }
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
    /// pack_manifest: pack folder root name.
    #[serde(default)]
    root: String,
    /// get / chunk: byte offset to start reading from.
    #[serde(default)]
    from: u64,
    /// chunk: number of bytes requested.
    #[serde(default)]
    len: Option<u64>,
    /// get / chunk: the file's version when the receiver started ([`version`]).
    #[serde(default)]
    ver: String,
    /// Transfer ID assigned by the receiver (shared across parallel chunk streams).
    #[serde(default)]
    xfer: u64,
    /// Peer ID for attribution and ownership checks on cancel/ack.
    #[serde(default)]
    peer: u64,
    /// Display name of the peer (cleaned before display).
    #[serde(default)]
    name: String,
    /// chunk: verified bytes already saved on the receiver.
    #[serde(default)]
    have: u64,
}

/// A file's version: its size and when it was last changed. A download only
/// resumes on the same version.
fn version(m: &std::fs::Metadata) -> String {
    let t = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{t}", m.len())
}

fn shared_ver_from_meta(entry: &Shared, m: &std::fs::Metadata) -> String {
    if entry.zip_entry.is_some() {
        format!("zip-{}-{}", version(m), entry.size)
    } else {
        version(m)
    }
}

fn open_shared_file(entry: &Shared) -> std::io::Result<(File, u64, String)> {
    let src_meta = std::fs::metadata(&entry.path)?;
    let ver = shared_ver_from_meta(entry, &src_meta);
    if let Some(ref zentry) = entry.zip_entry {
        let materialized = crate::pack::materialize_zip_entry(&entry.path, zentry)?;
        let f = File::open(&materialized)?;
        let total = f.metadata()?.len();
        Ok((f, total, ver))
    } else {
        let f = File::open(&entry.path)?;
        let m = f.metadata()?;
        Ok((f, m.len(), version(&m)))
    }
}

fn hash_shared_entry(entry: &Shared, stop: &AtomicBool) -> std::io::Result<(String, String)> {
    let src_meta = std::fs::metadata(&entry.path)?;
    let ver = shared_ver_from_meta(entry, &src_meta);
    if let Some(ref zentry) = entry.zip_entry {
        let h = crate::pack::hash_zip_entry(&entry.path, zentry, stop)?;
        Ok((h, ver))
    } else {
        let h = match known_hash(&entry.path, &ver) {
            Some(h) => h,
            None => {
                let h = hash_file(&entry.path, stop)?;
                keep_hash(&entry.path, &ver, h.clone());
                h
            }
        };
        Ok((h, ver))
    }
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
    if map.len() > 2000 {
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

fn read_line_bounded<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<String> {
    let mut line = String::new();
    reader.take(max as u64).read_line(&mut line)?;
    Ok(line)
}

fn write_json(stream: &mut TcpStream, v: &serde_json::Value) -> std::io::Result<()> {
    stream.write_all(format!("{v}\n").as_bytes())
}

fn serve_one(stream: TcpStream, conn: u64, state: Arc<ServerState>) -> std::io::Result<()> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(SERVER_READ_TIMEOUT)).ok();
    stream.set_write_timeout(Some(SERVER_WRITE_TIMEOUT)).ok();

    let mut guard = ConnGuard { state: state.clone(), conn, attached: HashSet::new(), legacy: false };
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::with_capacity(8192, stream);
    let mut cached_file: Option<(u64, File, Shared)> = None;
    let mut buf = vec![0u8; STREAM_SLICE];

    loop {
        if state.stop.load(Ordering::Relaxed) {
            break;
        }
        let line = match read_line_bounded(&mut reader, MAX_REQ_LINE) {
            Ok(l) if !l.is_empty() => l,
            _ => break,
        };
        let Ok(req) = serde_json::from_str::<Request>(&line) else {
            break;
        };

        // Who's checking in (or leaving), for the list of who's connected.
        let heard = crate::peers::Heard::parse(&line).filter(crate::peers::Heard::is_named);
        let heard_peer = heard.as_ref().map_or(0, |h| h.peer);
        if let Some(heard) = heard {
            if heard.op == "bye" {
                state.cancel_peer(heard.peer);
            }
            (state.proxy)(UserEvent::Heard { share: true, heard });
        }

        let stopping = state.stopping.load(Ordering::Relaxed);
        match req.op.as_str() {
            "ping" => {
                if stopping {
                    let _ = writer.write_all(b"{\"pong\":true,\"stopped\":true}\n");
                } else {
                    let rev = state.rev.load(Ordering::Relaxed);
                    writer.write_all(crate::peers::pong_share(heard_peer, rev).as_bytes())?;
                }
                let _ = writer.flush();
                break;
            }
            "bye" => break,
            "list" => {
                if stopping {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "stopped": true, "error": "The sharer stopped sharing." }));
                    break;
                }
                let mut files = state.lib.lock().unwrap().clone();
                if files.len() <= 1000 {
                    for f in &mut files {
                        if f.zip_entry.is_none() {
                            if let Ok(m) = std::fs::metadata(&f.path) {
                                f.size = m.len();
                            }
                        }
                    }
                }
                let packs: Vec<crate::pack::PackSummary> = detect_packs_from_slice(&files)
                    .into_iter()
                    .map(|p| p.summary)
                    .collect();
                let body = json!({
                    "v": 2,
                    "rev": state.rev.load(Ordering::Relaxed),
                    "files": files,
                    "packs": packs,
                });
                write_json(&mut writer, &body)?;
                let _ = writer.flush();
                break;
            }
            "pack_manifest" => {
                if stopping {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "stopped": true, "error": "The sharer stopped sharing." }));
                    break;
                }
                let files = state.lib.lock().unwrap().clone();
                let packs = detect_packs_from_slice(&files);
                let Some(pack) = packs.into_iter().find(|p| p.summary.root == req.root) else {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "error": "That pack isn't shared any more." }));
                    let _ = writer.flush();
                    break;
                };
                let prefix = format!("{}/", pack.summary.root);
                let mut entries = Vec::new();
                let mut err_msg: Option<&'static str> = None;
                for f in files.iter().filter(|f| f.name.starts_with(&prefix)) {
                    let Some(rel) = f.name.strip_prefix(&prefix) else { continue };
                    let size = if f.zip_entry.is_none() {
                        std::fs::metadata(&f.path).map(|m| m.len()).unwrap_or(f.size)
                    } else {
                        f.size
                    };
                    match hash_shared_entry(f, &state.stop) {
                        Ok((sha256, _)) => {
                            entries.push(crate::pack::PackManifestEntry {
                                id: f.id,
                                rel: rel.to_string(),
                                name: f.name.clone(),
                                size,
                                sha256,
                            });
                        }
                        Err(_) => {
                            err_msg = Some("Couldn't read a file in that pack.");
                            break;
                        }
                    }
                }
                let reply = match err_msg {
                    Some(msg) => json!({ "ok": false, "error": msg }),
                    None => json!({
                        "ok": true,
                        "manifest": crate::pack::PackManifest {
                            root: pack.summary.root,
                            version: pack.summary.version,
                            id: pack.summary.id,
                            name: pack.summary.name,
                            ignore: pack.summary.ignore,
                            entries,
                        },
                    }),
                };
                write_json(&mut writer, &reply)?;
                let _ = writer.flush();
                break;
            }
            "cancel" => {
                state.mark_cancelled(req.xfer, true, req.peer);
                let _ = write_json(&mut writer, &json!({ "ok": true }));
                let _ = writer.flush();
                break;
            }
            "ack" => {
                let peer_name = crate::peers::clean_name(&req.name);
                state.complete_ack(req.xfer, req.id, req.peer, &peer_name);
                let _ = write_json(&mut writer, &json!({ "ok": true }));
                let _ = writer.flush();
                break;
            }
            "manifest" => {
                if stopping {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "stopped": true, "error": "The sharer stopped sharing." }));
                    break;
                }
                let entry = state.lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
                let reply = match entry.and_then(|e| std::fs::metadata(&e.path).ok().map(|m| {
                    let ver = shared_ver_from_meta(&e, &m);
                    (e, ver)
                })) {
                    Some((e, ver)) => {
                        let built = if let Some(ref zentry) = e.zip_entry {
                            crate::pack::manifest_from_zip_entry(&e.path, zentry, &e.name, &state.stop)
                        } else {
                            crate::swarm::get_or_build_manifest(&e.path, &e.name, &state.stop)
                        };
                        match built {
                            Ok(manifest) => json!({ "ok": true, "ver": ver, "manifest": manifest }),
                            Err(_) => json!({ "ok": false, "error": "Couldn't read that file." }),
                        }
                    }
                    None => json!({ "ok": false, "error": "That file isn't shared any more." }),
                };
                write_json(&mut writer, &reply)?;
                let _ = writer.flush();
                break;
            }
            "chunk" => {
                if stopping {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "stopped": true, "error": "The sharer stopped sharing." }));
                    break;
                }
                if state.is_cancelled(req.xfer) {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "cancelled": true, "error": "Cancelled by the sharer." }));
                    break;
                }
                if req.xfer == 0 {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Missing transfer id." }));
                    break;
                }
                // Check file is still in library (might have been removed).
                let in_lib = state.lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
                let Some(entry) = in_lib else {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "cancelled": true, "error": "That file isn't shared any more." }));
                    break;
                };
                // Reuse open file handle on this keep-alive stream if it's the same file.
                let need_open = cached_file.as_ref().is_none_or(|(id, _, s)| {
                    *id != entry.id || s.path != entry.path || s.zip_entry != entry.zip_entry
                });
                if need_open {
                    match open_shared_file(&entry) {
                        Ok((f, _, _)) => cached_file = Some((entry.id, f, entry.clone())),
                        Err(_) => {
                            let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Couldn't read that file." }));
                            break;
                        }
                    }
                }
                let (_, ref mut file, ref cached_entry) = cached_file.as_mut().unwrap();
                let Ok(meta_file) = file.metadata() else {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Couldn't read that file." }));
                    break;
                };
                let total = meta_file.len();
                let ver_before = if cached_entry.zip_entry.is_some() {
                    let Ok(zm) = std::fs::metadata(&cached_entry.path) else {
                        let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Couldn't read that file." }));
                        break;
                    };
                    shared_ver_from_meta(cached_entry, &zm)
                } else {
                    version(&meta_file)
                };
                if !req.ver.is_empty() && req.ver != ver_before {
                    let _ = write_json(
                        &mut writer,
                        &json!({ "ok": false, "changed": true, "size": total, "ver": ver_before, "error": "The file changed on the sharer's PC." }),
                    );
                    break;
                }
                let from = req.from.min(total);
                let avail = total.saturating_sub(from);
                let actual_len = req.len.unwrap_or(avail).min(avail).min(MAX_CHUNK_LEN);
                if file.seek(SeekFrom::Start(from)).is_err() {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Couldn't read that file." }));
                    break;
                }

                let peer_name = crate::peers::clean_name(&req.name);
                let sock_opt = if guard.attached.contains(&req.xfer) { None } else { writer.try_clone().ok() };
                match state.register_conn(req.xfer, conn, entry.id, &entry.name, req.peer, &peer_name, total, req.have, sock_opt) {
                    Ok(ev) => {
                        guard.attached.insert(req.xfer);
                        if let Some(ev) = ev {
                            state.emit(ev);
                        }
                    }
                    Err(msg) => {
                        let _ = write_json(&mut writer, &json!({ "ok": false, "error": msg }));
                        break;
                    }
                }

                if write_json(
                    &mut writer,
                    &json!({ "ok": true, "size": total, "ver": ver_before, "from": from, "len": actual_len }),
                )
                .is_err()
                {
                    break;
                }

                let mut hasher = Sha256::new();
                let mut sent = 0u64;
                let mut aborted = false;
                while sent < actual_len {
                    if state.stop.load(Ordering::Relaxed)
                        || state.stopping.load(Ordering::Relaxed)
                        || state.is_cancelled(req.xfer)
                    {
                        aborted = true;
                        break;
                    }
                    let want = buf.len().min((actual_len - sent) as usize);
                    let n = match file.read(&mut buf[..want]) {
                        Ok(0) => {
                            aborted = true;
                            break;
                        }
                        Ok(n) => n,
                        Err(_) => {
                            aborted = true;
                            break;
                        }
                    };
                    crate::swarm::throttle_upload(n, &state.stop);
                    if writer.write_all(&buf[..n]).is_err() {
                        aborted = true;
                        break;
                    }
                    hasher.update(&buf[..n]);
                    sent += n as u64;
                    if let Some(ev) = state.update_conn_bytes(req.xfer, conn, sent, false) {
                        state.emit(ev);
                    }
                }
                if aborted {
                    break;
                }
                let ver_after = if cached_entry.zip_entry.is_some() {
                    std::fs::metadata(&cached_entry.path).ok().map(|zm| shared_ver_from_meta(cached_entry, &zm))
                } else {
                    file.metadata().ok().map(|m| version(&m))
                };
                if let Some(va) = ver_after.filter(|v| v != &ver_before) {
                    let new_size = file.metadata().ok().map(|m| m.len()).unwrap_or(total);
                    let _ = write_json(&mut writer, &json!({ "ok": false, "changed": true, "size": new_size, "ver": va }));
                    let _ = writer.flush();
                    break;
                }
                let digest = hex(&hasher.finalize());
                if write_json(&mut writer, &json!({ "ok": true, "sha256": digest })).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
                // Keep looping on this TCP connection for the next chunk request.
            }
            "get" => {
                guard.legacy = true;
                if stopping {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "stopped": true, "error": "The sharer stopped sharing." }));
                    break;
                }
                let entry = state.lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
                let opened = entry.as_ref().map(open_shared_file);
                let (entry, mut file, total, ver) = match (entry, opened) {
                    (Some(e), Some(Ok((f, t, v)))) => (e, f, t, v),
                    _ => {
                        let _ = write_json(&mut writer, &json!({ "ok": false, "error": "That file isn't shared any more." }));
                        break;
                    }
                };
                let from = if req.from > 0 && req.from <= total && !ver.is_empty() && req.ver == ver { req.from } else { 0 };
                if from > 0 && file.seek(SeekFrom::Start(from)).is_err() {
                    let _ = write_json(&mut writer, &json!({ "ok": false, "error": "Couldn't read that file." }));
                    break;
                }
                let xfer = if req.xfer != 0 && req.xfer < LEGACY_XFER_BIT { req.xfer } else { LEGACY_XFER_BIT | conn };
                let peer_name = crate::peers::clean_name(&req.name);
                if let Ok(ev) = state.register_conn(xfer, conn, entry.id, &entry.name, req.peer, &peer_name, total, from, writer.try_clone().ok()) {
                    guard.attached.insert(xfer);
                    if let Some(ev) = ev {
                        state.emit(ev);
                    }
                }
                write_json(&mut writer, &json!({ "ok": true, "size": total, "ver": ver, "from": from }))?;

                let mut hasher = (from == 0).then(Sha256::new);
                let mut sent = 0u64;
                let max_bytes = total.saturating_sub(from);
                let result = loop {
                    if sent >= max_bytes {
                        break Ok(());
                    }
                    if state.stop.load(Ordering::Relaxed)
                        || state.stopping.load(Ordering::Relaxed)
                        || state.is_cancelled(xfer)
                    {
                        break Err(std::io::Error::other("stopped"));
                    }
                    let want = buf.len().min((max_bytes - sent) as usize);
                    let n = match file.read(&mut buf[..want]) {
                        Ok(0) => break Ok(()),
                        Ok(n) => n,
                        Err(e) => break Err(e),
                    };
                    if let Err(e) = writer.write_all(&buf[..n]) {
                        break Err(e);
                    }
                    if let Some(h) = hasher.as_mut() {
                        h.update(&buf[..n]);
                    }
                    sent += n as u64;
                    if let Some(ev) = state.update_conn_bytes(xfer, conn, sent, false) {
                        state.emit(ev);
                    }
                };
                let ok = result.is_ok() && (from + sent) == total;
                if let (true, Some(h)) = (ok, hasher) {
                    if entry.zip_entry.is_none() {
                        keep_hash(&entry.path, &ver, hex(&h.finalize()));
                    }
                }
                let _ = writer.flush();
                guard.attached.remove(&xfer);
                {
                    let mut xfers = state.xfers.lock().unwrap();
                    xfers.remove(&xfer);
                }
                if ok {
                    state.emit(ShareEvent::Completed {
                        xfer,
                        file_id: entry.id,
                        name: entry.name,
                        size: total,
                        peer_name,
                    });
                } else if !state.is_cancelled(xfer) {
                    state.emit(ShareEvent::Interrupted { xfer, name: entry.name });
                }
                break;
            }
            "hash" => {
                let entry = state.lib.lock().unwrap().iter().find(|s| s.id == req.id).cloned();
                let reply = match entry {
                    Some(e) => match hash_shared_entry(&e, &state.stop) {
                        Ok((h, ver)) => json!({ "ok": true, "sha256": h, "ver": ver }),
                        Err(_) => json!({ "ok": false, "error": "Couldn't read that file." }),
                    },
                    None => json!({ "ok": false, "error": "That file isn't shared any more." }),
                };
                write_json(&mut writer, &reply)?;
                let _ = writer.flush();
                break;
            }
            _ => break,
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- receiving

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Remote {
    pub id: u64,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ListData {
    pub v: u8,
    pub rev: u64,
    pub files: Vec<Remote>,
    pub packs: Vec<crate::pack::PackSummary>,
}

#[derive(Deserialize)]
struct ListReply {
    #[serde(default = "default_proto_v")]
    v: u8,
    #[serde(default)]
    rev: u64,
    files: Vec<Remote>,
    #[serde(default)]
    packs: Vec<crate::pack::PackSummary>,
}

fn default_proto_v() -> u8 {
    1
}

#[derive(Deserialize)]
struct ChunkReply {
    ok: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    ver: String,
    #[serde(default)]
    len: u64,
    #[serde(default)]
    error: String,
    #[serde(default)]
    changed: bool,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    stopped: bool,
}

#[derive(Deserialize)]
struct TrailerReply {
    ok: bool,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    changed: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    ver: String,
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
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    stopped: bool,
}

pub enum RecvEvent {
    List {
        result: Result<ListData, String>,
        background: bool,
    },
    /// Swarm download identified its manifest `swarm_id`: App can now feed hub peers into `peers`.
    SwarmStarted {
        id: u64,
        swarm_id: String,
    },
    Progress {
        id: u64,
        done: u64,
        total: u64,
        reused_bytes: u64,
        conns: usize,
        peers: usize,
        direct_peers: usize,
        peer_names: Vec<String>,
    },
    /// The connection dropped: trying again in `wait` seconds, from `done`.
    Retrying {
        id: u64,
        done: u64,
        total: u64,
        wait: u64,
        reason: String,
    },
    /// All there: comparing it with the sharer's SHA-256 (legacy v1).
    Checking {
        id: u64,
    },
    /// All workers failed to dial for a while: ask App to restart RecvForward.
    NeedReconnect,
    Done {
        id: u64,
        result: Result<PathBuf, String>,
        cancelled: bool,
        host_stopped: bool,
        swarm_id: Option<String>,
    },
}

/// Settings → Downloads: resume after a drop, retry duration (0 = until cancelled),
/// parallel connections per download (1..=8), swarm seeding and upload cap.
static RESUME: AtomicBool = AtomicBool::new(true);
static RETRY_FOR: AtomicU64 = AtomicU64::new(0);
static CONNS: AtomicUsize = AtomicUsize::new(6);

/// Settings → Downloads: carry on after a drop (room downloads too).
pub fn resume_on() -> bool {
    RESUME.load(Ordering::Relaxed)
}

/// Retry window in seconds (0 = retry until cancelled).
pub fn retry_for_secs() -> u64 {
    RETRY_FOR.load(Ordering::Relaxed)
}

pub fn set_resume(on: bool, retry_for_secs: u64) {
    RESUME.store(on, Ordering::Relaxed);
    let secs = if retry_for_secs == 0 { 0 } else { retry_for_secs.clamp(30, 24 * 3600) };
    RETRY_FOR.store(secs, Ordering::Relaxed);
}

pub fn conns_setting() -> usize {
    CONNS.load(Ordering::Relaxed).clamp(1, 8)
}

pub fn set_conns(n: usize) {
    CONNS.store(n.clamp(1, 8), Ordering::Relaxed);
}

static CUSTOM_INBOX: std::sync::OnceLock<Mutex<Option<PathBuf>>> = std::sync::OnceLock::new();

fn custom_inbox_cell() -> &'static Mutex<Option<PathBuf>> {
    CUSTOM_INBOX.get_or_init(|| Mutex::new(None))
}

/// Active downloads folder: returns the user's chosen custom folder if set and
/// accessible, otherwise KittyConnect's portable `<data_dir>/downloads`.
/// Internal `.swarm` metadata always stays in `portable::swarm_dir()`.
pub fn saved_inbox() -> PathBuf {
    if let Some(dir) = custom_inbox_cell().lock().unwrap().clone() {
        if dir.is_dir() || std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    crate::portable::default_inbox()
}

pub fn is_custom_inbox() -> bool {
    let default = crate::portable::default_inbox();
    custom_inbox_cell()
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|p| p != &default)
}

/// Sets (or resets when `None`) the user's default Downloads folder and saves it
/// to `settings.json` under `"downloads"`.
pub fn set_inbox(dir: Option<PathBuf>) -> PathBuf {
    let default = crate::portable::default_inbox();
    let cleaned = dir.filter(|d| !d.as_os_str().is_empty() && d != &default);
    *custom_inbox_cell().lock().unwrap() = cleaned.clone();
    if !cfg!(test) {
        let mut cur = crate::prefs::load("downloads");
        if !cur.is_object() {
            cur = json!({});
        }
        match &cleaned {
            Some(p) => cur["inbox"] = json!(p.to_string_lossy().to_string()),
            None => {
                if let Some(obj) = cur.as_object_mut() {
                    obj.remove("inbox");
                }
            }
        }
        crate::prefs::save("downloads", cur);
    }
    saved_inbox()
}

/// Settings → Downloads, as saved (settings.json "downloads").
pub fn load_download_prefs() {
    if cfg!(test) {
        return;
    }
    let v = crate::prefs::load("downloads");
    let resume = v["resume"].as_bool().unwrap_or(true);
    let retry_mins = v["retryMins"].as_u64().filter(|m| [0, 1, 5, 15, 60].contains(m)).unwrap_or(0);
    let conns = v["conns"].as_u64().unwrap_or(6) as usize;
    let swarm = v["swarm"].as_bool().unwrap_or(true);
    let seed_after = v["seedAfter"].as_bool().unwrap_or(true);
    let upload_limit = v["uploadLimitMBs"].as_u64().filter(|m| [0, 2, 5, 10, 25, 50].contains(m)).unwrap_or(0);
    let custom_inbox = v["inbox"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p != &crate::portable::default_inbox());
    *custom_inbox_cell().lock().unwrap() = custom_inbox;
    set_resume(resume, retry_mins * 60);
    set_conns(conns);
    crate::swarm::set_swarm_enabled(swarm);
    crate::swarm::set_seed_after(seed_after);
    crate::swarm::set_upload_limit_mbs(upload_limit);
}

/// From the page: {resume, retryMins, conns, swarm, seedAfter, uploadLimitMBs}.
pub fn set_download_prefs(v: &serde_json::Value) {
    let resume = v["resume"].as_bool().unwrap_or_else(|| RESUME.load(Ordering::Relaxed));
    let mins = v["retryMins"]
        .as_u64()
        .filter(|m| [0, 1, 5, 15, 60].contains(m))
        .unwrap_or_else(|| RETRY_FOR.load(Ordering::Relaxed) / 60);
    let conns = v["conns"]
        .as_u64()
        .map(|n| n as usize)
        .filter(|n| (1..=8).contains(n))
        .unwrap_or_else(conns_setting);
    let swarm = v["swarm"].as_bool().unwrap_or_else(crate::swarm::swarm_enabled);
    let seed_after = v["seedAfter"].as_bool().unwrap_or_else(crate::swarm::seed_after);
    let upload_limit = v["uploadLimitMBs"]
        .as_u64()
        .filter(|m| [0, 2, 5, 10, 25, 50].contains(m))
        .unwrap_or_else(crate::swarm::upload_limit_mbs);
    set_resume(resume, mins * 60);
    set_conns(conns);
    crate::swarm::set_swarm_enabled(swarm);
    crate::swarm::set_seed_after(seed_after);
    crate::swarm::set_upload_limit_mbs(upload_limit);
    let mut cur = crate::prefs::load("downloads");
    if !cur.is_object() {
        cur = json!({});
    }
    cur["resume"] = json!(resume);
    cur["retryMins"] = json!(mins);
    cur["conns"] = json!(conns);
    cur["swarm"] = json!(swarm);
    cur["seedAfter"] = json!(seed_after);
    cur["uploadLimitMBs"] = json!(upload_limit);
    crate::prefs::save("downloads", cur);
}

pub fn download_prefs_json_with_stats(stats: &crate::swarm::StorageStats) -> serde_json::Value {
    json!({
        "type": "downloads",
        "resume": RESUME.load(Ordering::Relaxed),
        "retryMins": RETRY_FOR.load(Ordering::Relaxed) / 60,
        "conns": conns_setting(),
        "swarm": crate::swarm::swarm_enabled(),
        "seedAfter": crate::swarm::seed_after(),
        "uploadLimitMBs": crate::swarm::upload_limit_mbs(),
        "inbox": saved_inbox().display().to_string(),
        "inboxCustom": is_custom_inbox(),
        "storage": {
            "downloadsBytes": stats.downloads_bytes,
            "downloadsFiles": stats.downloads_files,
            "partialBytes": stats.partial_bytes,
            "partialFiles": stats.partial_files,
        },
    })
}

pub fn download_prefs_json() -> serde_json::Value {
    let stats = crate::swarm::storage_stats(&saved_inbox(), &crate::portable::swarm_dir());
    download_prefs_json_with_stats(&stats)
}

/// Waits between tries: 1, 2, 5, 10, 15 seconds, then 15.
const BACKOFF: [u64; 5] = [1, 2, 5, 10, 15];

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn new_xfer_id() -> u64 {
    (crate::peers::new_id() & XFER_MASK).max(1)
}

/// Asks the sharer for its list, retrying while the tunnel comes up. The first
/// connection can take a while: TailCat bootstraps through a relay first.
pub fn fetch_list(port: u16, cancel: Arc<AtomicBool>, proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(75);
        let mut last_err = String::from("Couldn't reach the sharer.");
        while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
            match list_once(port) {
                Ok(data) => {
                    let _ = proxy.send_event(UserEvent::Recv(RecvEvent::List { result: Ok(data), background: false }));
                    return;
                }
                Err(e) => last_err = e,
            }
            std::thread::sleep(Duration::from_millis(800));
        }
        if !cancel.load(Ordering::Relaxed) {
            let msg = format!("{last_err} Check the code, and that the sharer still has sharing turned on.");
            let _ = proxy.send_event(UserEvent::Recv(RecvEvent::List { result: Err(msg), background: false }));
        }
    });
}

/// Background refresh of the file list (never kills active downloads on error).
pub fn fetch_list_bg(port: u16, cancel: Arc<AtomicBool>, proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let result = list_once_timeout(port, Duration::from_secs(10));
        if !cancel.load(Ordering::Relaxed) {
            let _ = proxy.send_event(UserEvent::Recv(RecvEvent::List { result, background: true }));
        }
    });
}

fn list_once(port: u16) -> Result<ListData, String> {
    list_once_timeout(port, Duration::from_secs(30))
}

fn list_once_timeout(port: u16, read_timeout: Duration) -> Result<ListData, String> {
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(3)).map_err(|_| "Tunnel not up yet.".to_string())?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(read_timeout)).ok();
    s.write_all(b"{\"op\":\"list\"}\n").map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s.take(64 * 1024 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| "The sharer didn't answer.".to_string())?;
    if line.trim().is_empty() {
        return Err("The sharer didn't answer.".into());
    }
    let val: serde_json::Value = serde_json::from_str(&line)
        .map_err(|_| "Got a reply that isn't from Portside file sharing. Is this a port code?".to_string())?;
    if val["stopped"] == true {
        return Err("The sharer stopped sharing.".into());
    }
    let r: ListReply = serde_json::from_value(val)
        .map_err(|_| "Got a reply that isn't from Portside file sharing. Is this a port code?".to_string())?;
    Ok(ListData { v: r.v.max(1), rev: r.rev, files: r.files, packs: r.packs })
}

/// Fetches per-file SHA-256 hashes for a versioned pack (`version.kittyconnect`)
/// from the connected sharer so the receiver can skip unchanged files.
pub fn fetch_pack_manifest(port: u16, root: &str, cancel: &Arc<AtomicBool>) -> Result<crate::pack::PackManifest, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled.".into());
    }
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(6))
        .map_err(|_| "Couldn't reach the sharer to inspect pack.".to_string())?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(180))).ok();
    s.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let req = json!({ "op": "pack_manifest", "root": root });
    s.write_all(format!("{req}\n").as_bytes()).map_err(|e| e.to_string())?;
    s.flush().ok();
    let mut reader = BufReader::new(s.take(64 * 1024 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|_| "The sharer didn't answer pack manifest request.".to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled.".into());
    }
    let val: serde_json::Value = serde_json::from_str(&line).map_err(|_| "Bad pack manifest reply.".to_string())?;
    if val["ok"] != true {
        return Err(val["error"].as_str().unwrap_or("Couldn't inspect pack.").to_string());
    }
    serde_json::from_value(val["manifest"].clone()).map_err(|_| "Invalid pack manifest.".to_string())
}

/// Optional hub swarm context attached to a download job when in a live hub.
pub struct SwarmJobCtx {
    pub hub_id: String,
    pub registry: Arc<crate::swarm::SwarmRegistry>,
    pub peers: crate::swarm::PeerList,
    /// True if this File Share came from the active hub (offer/invite).
    pub from_hub: bool,
    /// Swarms currently announced by other members in the active hub (so manually
    /// pasted codes from hub friends still join the hub swarm, while private
    /// shares from outsiders stay completely private).
    pub known_hub_swarms: HashSet<String>,
    /// Display name of the original File Share host, if already known.
    pub origin_name: Option<String>,
}

pub struct Job {
    pub file: Remote,
    pub dest: PathBuf,
    pub proto_v: u8,
    pub swarm_ctx: Option<SwarmJobCtx>,
    /// When `true` (versioned pack update), replace `<dest>/<rel>` atomically in place
    /// instead of disambiguating to `file (1).ext`.
    pub overwrite: bool,
    /// Optional relative path override under `dest` (e.g. `mods/a.jar` when saving
    /// directly into a chosen pack folder instead of `<inbox>/MyPack/mods/a.jar`).
    pub dest_rel_override: Option<PathBuf>,
}

struct CurrentJob {
    file_id: u64,
    xfer: u64,
    cancel: Arc<AtomicBool>,
    sockets: Arc<Mutex<Vec<TcpStream>>>,
    wake: Arc<(Mutex<()>, Condvar)>,
}

struct QueueState {
    pending: VecDeque<Job>,
    current: Option<CurrentJob>,
    stopped: bool,
}

/// Cancellable FIFO queue for receiving files one at a time (each file uses
/// multiple parallel TCP connections on protocol v2, or multi-peer swarm when
/// inside a hub).
#[derive(Clone)]
pub struct DownloadQueue {
    inner: Arc<(Mutex<QueueState>, Condvar)>,
    emit: Emit,
}

impl DownloadQueue {
    pub fn start(port: u16, peer_id: u64, session_cancel: Arc<AtomicBool>, proxy: EventLoopProxy<UserEvent>) -> DownloadQueue {
        let proxy = Mutex::new(proxy);
        DownloadQueue::start_with(
            port,
            peer_id,
            session_cancel,
            Arc::new(move |e| {
                let _ = proxy.lock().unwrap().send_event(e);
            }),
        )
    }

    fn start_with(port: u16, peer_id: u64, session_cancel: Arc<AtomicBool>, emit: Emit) -> DownloadQueue {
        let inner = Arc::new((
            Mutex::new(QueueState { pending: VecDeque::new(), current: None, stopped: false }),
            Condvar::new(),
        ));
        let q = DownloadQueue { inner: inner.clone(), emit: emit.clone() };
        std::thread::spawn(move || loop {
            let (job, job_cancel, sockets, wake, xfer) = {
                let (mu, cv) = &*inner;
                let mut st = mu.lock().unwrap();
                loop {
                    if st.stopped || session_cancel.load(Ordering::Relaxed) {
                        st.current = None;
                        return;
                    }
                    if let Some(job) = st.pending.pop_front() {
                        let job_cancel = Arc::new(AtomicBool::new(false));
                        let sockets = Arc::new(Mutex::new(Vec::new()));
                        let wake = Arc::new((Mutex::new(()), Condvar::new()));
                        let xfer = new_xfer_id();
                        st.current = Some(CurrentJob {
                            file_id: job.file.id,
                            xfer,
                            cancel: job_cancel.clone(),
                            sockets: sockets.clone(),
                            wake: wake.clone(),
                        });
                        break (job, job_cancel, sockets, wake, xfer);
                    }
                    st = cv.wait(st).unwrap();
                }
            };
            let id = job.file.id;
            let emit_fn = |e: RecvEvent| {
                emit(UserEvent::Recv(e));
            };
            let mut swarm_id_out: Option<String> = None;
            let outcome = if job.proto_v >= 2 {
                if let Some(sw_out) = try_download_swarm(port, peer_id, xfer, &job, &job_cancel, &session_cancel, &sockets, &wake, &emit_fn) {
                    swarm_id_out = Some(sw_out.swarm_id);
                    DlOutcome {
                        result: sw_out.result,
                        cancelled: sw_out.cancelled,
                        host_stopped: sw_out.host_stopped,
                    }
                } else {
                    download_v2(port, peer_id, xfer, &job, &job_cancel, &session_cancel, &sockets, &wake, &emit_fn)
                }
            } else {
                download_v1(port, peer_id, xfer, &job, &job_cancel, &session_cancel, &sockets, &emit_fn)
            };
            {
                let (mu, _) = &*inner;
                mu.lock().unwrap().current = None;
            }
            emit(UserEvent::Recv(RecvEvent::Done {
                id,
                result: outcome.result,
                cancelled: outcome.cancelled,
                host_stopped: outcome.host_stopped,
                swarm_id: swarm_id_out,
            }));
        });
        q
    }

    pub fn enqueue(&self, job: Job) -> bool {
        let (mu, cv) = &*self.inner;
        let mut st = mu.lock().unwrap();
        if st.stopped {
            return false;
        }
        st.pending.push_back(job);
        cv.notify_one();
        true
    }

    /// Cancels a pending or active file download immediately.
    pub fn cancel_file(&self, file_id: u64) -> Option<u64> {
        let (mu, cv) = &*self.inner;
        let removed_pending;
        let active_xfer;
        {
            let mut st = mu.lock().unwrap();
            let before = st.pending.len();
            st.pending.retain(|j| j.file.id != file_id);
            removed_pending = st.pending.len() != before;
            active_xfer = if let Some(cur) = st.current.as_ref().filter(|c| c.file_id == file_id) {
                cur.cancel.store(true, Ordering::Relaxed);
                let mut socks = cur.sockets.lock().unwrap();
                for s in socks.drain(..) {
                    let _ = s.shutdown(Shutdown::Both);
                }
                cur.wake.1.notify_all();
                Some(cur.xfer)
            } else {
                None
            };
            cv.notify_all();
        }
        if removed_pending {
            (self.emit)(UserEvent::Recv(RecvEvent::Done {
                id: file_id,
                result: Err("Cancelled.".into()),
                cancelled: true,
                host_stopped: false,
                swarm_id: None,
            }));
        }
        active_xfer
    }

    pub fn stop(&self) {
        let (mu, cv) = &*self.inner;
        let mut st = mu.lock().unwrap();
        st.stopped = true;
        st.pending.clear();
        if let Some(cur) = st.current.as_ref() {
            cur.cancel.store(true, Ordering::Relaxed);
            let mut socks = cur.sockets.lock().unwrap();
            for s in socks.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
            cur.wake.1.notify_all();
        }
        cv.notify_all();
    }
}

#[allow(clippy::too_many_arguments)]
fn try_download_swarm(
    port: u16,
    peer_id: u64,
    xfer: u64,
    job: &Job,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    emit: &dyn Fn(RecvEvent),
) -> Option<crate::swarm::SwarmDownloadOutcome> {
    let rel = job.dest_rel_override.clone().or_else(|| safe_relative(&job.file.name))?;
    let base_target = job.dest.join(&rel);
    let can_delta_update = job.overwrite && job.file.size > 1024 * 1024 && base_target.is_file();
    let hub_ctx = job.swarm_ctx.as_ref().filter(|_| crate::swarm::swarm_enabled());
    if hub_ctx.is_none() && !can_delta_update {
        return None;
    }

    let (manifest, ver) = match crate::swarm::fetch_manifest_from_share_cancellable(port, job.file.id, job_cancel, sockets) {
        Ok(pair) => pair,
        Err(_) => {
            if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                return Some(crate::swarm::SwarmDownloadOutcome {
                    result: Err("Cancelled.".into()),
                    cancelled: true,
                    host_stopped: false,
                    swarm_id: String::new(),
                });
            }
            return None;
        }
    };

    // Privacy guard: if the user manually pasted a File Share code from someone
    // outside their Hub, do not leak or announce it to the Hub swarm. If we're
    // updating an existing file on disk, still run in private origin-only delta mode!
    let active_hub_ctx = hub_ctx.filter(|ctx| ctx.from_hub || ctx.known_hub_swarms.contains(&manifest.swarm_id));
    if active_hub_ctx.is_none() && !can_delta_update {
        return None;
    }

    let (hub_id_opt, registry_opt, peers_list, origin_name) = if let Some(ctx) = active_hub_ctx {
        // Tell App our manifest swarm_id so it immediately feeds other hub peers into `ctx.peers`.
        emit(RecvEvent::SwarmStarted { id: job.file.id, swarm_id: manifest.swarm_id.clone() });
        (
            Some(ctx.hub_id.as_str()),
            Some(ctx.registry.clone()),
            ctx.peers.clone(),
            ctx.origin_name.clone().unwrap_or_default(),
        )
    } else {
        (
            None,
            None,
            Arc::new(Mutex::new(Vec::new())),
            job.swarm_ctx
                .as_ref()
                .and_then(|c| c.origin_name.clone())
                .unwrap_or_default(),
        )
    };

    // Seed the peer list with the original sharer as a complete peer.
    {
        let mut list = peers_list.lock().unwrap();
        list.retain(|p| p.key != "origin");
        list.insert(
            0,
            crate::swarm::PeerEndpoint {
                key: "origin".into(),
                name: origin_name,
                port,
                direct: true,
                complete: true,
                kind: crate::swarm::PeerKind::ShareOrigin {
                    file_id: job.file.id,
                    ver,
                    xfer,
                    peer_id,
                },
            },
        );
    }

    let id = job.file.id;
    let out = crate::swarm::download_swarm_with_overwrite(
        manifest,
        &job.dest,
        &rel,
        hub_id_opt,
        "share",
        "",
        registry_opt,
        peers_list,
        conns_setting(),
        job.overwrite,
        job_cancel,
        session_cancel,
        sockets,
        wake,
        &|p| {
            if p.retrying {
                emit(RecvEvent::Retrying { id, done: p.done, total: p.total, wait: p.wait, reason: p.reason });
            } else {
                emit(RecvEvent::Progress {
                    id,
                    done: p.done,
                    total: p.total,
                    reused_bytes: p.reused_bytes,
                    conns: p.conns,
                    peers: p.peers,
                    direct_peers: p.direct_peers,
                    peer_names: p.peer_names,
                });
            }
            if p.need_reconnect {
                emit(RecvEvent::NeedReconnect);
            }
        },
    );

    if out.result.is_ok() {
        std::thread::spawn(move || send_ack(port, id, xfer, peer_id));
    } else if out.cancelled && !session_cancel.load(Ordering::Relaxed) {
        std::thread::spawn(move || send_cancel(port, id, xfer, peer_id));
    }
    Some(out)
}

struct DlOutcome {
    result: Result<PathBuf, String>,
    cancelled: bool,
    host_stopped: bool,
}

/// Computes disambiguated `.part` and `.part.json` paths inside
/// `<data_dir>/downloads/.swarm/parts/` so user-chosen download folders stay clean
/// and unfinished downloads are always included in storage stats and "Clear unfinished".
pub fn part_paths_v2(dest: &Path, rel: &Path, display_name: &str) -> (PathBuf, PathBuf) {
    let parts_dir = crate::portable::swarm_dir().join("parts");
    let _ = std::fs::create_dir_all(&parts_dir);
    let name = rel.file_name().unwrap_or_default().to_string_lossy().to_string();
    let key = format!("{}|{display_name}", dest.display());
    let fp = hex(&Sha256::digest(key.as_bytes())[..4]);
    (parts_dir.join(format!("{name}.{fp}.part")), parts_dir.join(format!("{name}.{fp}.part.json")))
}

fn part_paths_v2_for_job(job: &Job, rel: &Path) -> (PathBuf, PathBuf) {
    part_paths_v2(&job.dest, rel, &job.file.name)
}

// --------------------------------------------------------- chunk bitset v2

#[derive(Clone)]
struct BitSet {
    bytes: Vec<u8>,
    n: usize,
}

impl BitSet {
    fn new(n: usize) -> BitSet {
        BitSet { bytes: vec![0u8; n.div_ceil(8)], n }
    }

    fn get(&self, i: usize) -> bool {
        if i >= self.n {
            return false;
        }
        (self.bytes[i / 8] & (1 << (i % 8))) != 0
    }

    fn set(&mut self, i: usize) {
        if i < self.n {
            self.bytes[i / 8] |= 1 << (i % 8);
        }
    }

    fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.bytes)
    }

    fn from_base64(s: &str, n: usize) -> Option<BitSet> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
        if bytes.len() != n.div_ceil(8) {
            return None;
        }
        Some(BitSet { bytes, n })
    }
}

#[derive(Serialize, Deserialize)]
struct PartInfoV2 {
    v: u8,
    name: String,
    size: u64,
    ver: String,
    chunk_size: u64,
    done_bits: String,
}

fn save_part_info_v2(path: &Path, info: &PartInfoV2) {
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(info) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn choose_chunk_size(total: u64) -> u64 {
    if total <= 2 * 1024 * 1024 {
        total.max(1)
    } else if total <= 32 * 1024 * 1024 {
        1024 * 1024
    } else {
        4 * 1024 * 1024
    }
}

fn chunk_bounds(idx: usize, chunk_size: u64, total: u64) -> (u64, u64) {
    if total == 0 {
        return (0, 0);
    }
    let off = idx as u64 * chunk_size;
    let len = chunk_size.min(total.saturating_sub(off));
    (off, len)
}

#[derive(Clone)]
enum DlFatal {
    CancelledByUs,
    CancelledByHost(String),
    HostStopped(String),
    RestartChanged(String, u64),
    Fatal(String),
}

struct DlShared {
    pending: VecDeque<usize>,
    in_flight: HashSet<usize>,
    bits: BitSet,
    chunk_size: u64,
    ver: String,
    size: u64,
    verified_bytes: u64,
    inflight_bytes: u64,
    active_conns: usize,
    retrying_workers: usize,
    next_wait: u64,
    last_err: String,
    last_progress_at: Instant,
    last_save: Instant,
    dirty_info: bool,
    bad_chunks: HashMap<usize, u8>,
    fatal: Option<DlFatal>,
}

impl DlShared {
    fn snapshot_info(&self, name: &str) -> PartInfoV2 {
        PartInfoV2 {
            v: 2,
            name: name.to_string(),
            size: self.size,
            ver: self.ver.clone(),
            chunk_size: self.chunk_size,
            done_bits: self.bits.to_base64(),
        }
    }
}

fn send_cancel(port: u16, id: u64, xfer: u64, peer: u64) {
    if let Ok(mut s) = TcpStream::connect_timeout(&local(port), Duration::from_secs(2)) {
        s.set_write_timeout(Some(Duration::from_secs(2))).ok();
        let req = json!({ "op": "cancel", "id": id, "xfer": xfer, "peer": peer });
        let _ = s.write_all(format!("{req}\n").as_bytes());
        let _ = s.flush();
    }
}

fn send_ack(port: u16, id: u64, xfer: u64, peer: u64) {
    let name = crate::peers::my_name();
    let req = json!({ "op": "ack", "id": id, "xfer": xfer, "peer": peer, "name": name });
    let msg = format!("{req}\n");
    for wait_ms in [0u64, 500, 1200] {
        if wait_ms > 0 {
            std::thread::sleep(Duration::from_millis(wait_ms));
        }
        if let Ok(mut s) = TcpStream::connect_timeout(&local(port), Duration::from_secs(3)) {
            s.set_read_timeout(Some(Duration::from_secs(3))).ok();
            s.set_write_timeout(Some(Duration::from_secs(3))).ok();
            if s.write_all(msg.as_bytes()).is_ok() {
                let _ = s.flush();
                let mut line = String::new();
                if BufReader::new(s.take(4096)).read_line(&mut line).is_ok() && line.contains("\"ok\"") {
                    return;
                }
            }
        }
    }
}

fn register_client_socket(sockets: &Mutex<Vec<TcpStream>>, sock: &TcpStream) {
    if let Ok(c) = sock.try_clone() {
        sockets.lock().unwrap().push(c);
    }
}

fn download_v2(
    port: u16,
    peer_id: u64,
    initial_xfer: u64,
    job: &Job,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    emit: &dyn Fn(RecvEvent),
) -> DlOutcome {
    let rel = match job.dest_rel_override.clone().or_else(|| safe_relative(&job.file.name)) {
        Some(r) => r,
        None => {
            return DlOutcome {
                result: Err("The file name isn't safe to save.".into()),
                cancelled: false,
                host_stopped: false,
            }
        }
    };
    let base = job.dest.join(&rel);
    if let Some(parent) = base.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return DlOutcome {
                result: Err(format!("Couldn't create {}: {e}", parent.display())),
                cancelled: false,
                host_stopped: false,
            };
        }
    }
    let (part_path, info_path) = part_paths_v2_for_job(job, &rel);
    let mut total = job.file.size;
    let mut ver_seed = String::new();
    let mut xfer = initial_xfer;
    let mut restarts = 0u8;

    loop {
        let chunk_size = choose_chunk_size(total);
        let n_chunks = if total == 0 { 1 } else { total.div_ceil(chunk_size) as usize };
        let mut bits = BitSet::new(n_chunks);
        let mut keep = false;
        let mut ver = ver_seed.clone();

        if ver_seed.is_empty() && restarts == 0 {
            if let Some(saved) = std::fs::read(&info_path).ok().and_then(|b| serde_json::from_slice::<PartInfoV2>(&b).ok()) {
                if saved.v == 2
                    && saved.name == job.file.name
                    && saved.size == total
                    && saved.chunk_size == chunk_size
                    && !saved.ver.is_empty()
                    && part_path.exists()
                {
                    if let Some(b) = BitSet::from_base64(&saved.done_bits, n_chunks) {
                        bits = b;
                        ver = saved.ver;
                        keep = true;
                    }
                }
            }
        }

        if let Err(e) = OpenOptions::new().create(true).write(true).truncate(!keep).open(&part_path) {
            return DlOutcome {
                result: Err(format!("Couldn't save to {}: {e}", part_path.display())),
                cancelled: false,
                host_stopped: false,
            };
        }

        let mut pending = VecDeque::new();
        let mut verified_bytes = 0u64;
        for i in 0..n_chunks {
            if bits.get(i) {
                verified_bytes += chunk_bounds(i, chunk_size, total).1;
            } else {
                pending.push_back(i);
            }
        }

        if pending.is_empty() {
            // Already complete on disk from a crash right before rename.
            let target = if job.overwrite { base.clone() } else { unique(&base) };
            let save_res = crate::pack::replace_file_safely(&part_path, &target);
            if let Err(e) = save_res {
                return DlOutcome {
                    result: Err(e),
                    cancelled: false,
                    host_stopped: false,
                };
            }
            let _ = std::fs::remove_file(&info_path);
            send_ack(port, job.file.id, xfer, peer_id);
            return DlOutcome { result: Ok(target), cancelled: false, host_stopped: false };
        }

        let num_workers = if total == 0 {
            1
        } else {
            conns_setting().min(pending.len()).max(1)
        };

        let shared = Arc::new((
            Mutex::new(DlShared {
                pending,
                in_flight: HashSet::new(),
                bits,
                chunk_size,
                ver,
                size: total,
                verified_bytes,
                inflight_bytes: 0,
                active_conns: 0,
                retrying_workers: 0,
                next_wait: 1,
                last_err: String::new(),
                last_progress_at: Instant::now(),
                last_save: Instant::now(),
                dirty_info: false,
                bad_chunks: HashMap::new(),
                fatal: None,
            }),
            Condvar::new(),
        ));

        emit(RecvEvent::Progress { id: job.file.id, done: verified_bytes, total, reused_bytes: 0, conns: num_workers, peers: 1, direct_peers: 0, peer_names: Vec::new() });

        let mut handles = Vec::with_capacity(num_workers);
        for _ in 0..num_workers {
            let shared = shared.clone();
            let sockets = sockets.clone();
            let wake = wake.clone();
            let job_cancel = job_cancel.clone();
            let session_cancel = session_cancel.clone();
            let part_path = part_path.clone();
            let info_path = info_path.clone();
            let display_name = job.file.name.clone();
            let file_id = job.file.id;
            handles.push(std::thread::spawn(move || {
                run_worker(
                    port,
                    peer_id,
                    xfer,
                    file_id,
                    &display_name,
                    &part_path,
                    &info_path,
                    &shared,
                    &sockets,
                    &wake,
                    &job_cancel,
                    &session_cancel,
                );
            }));
        }

        // Coordinator loop: emit ~10Hz live progress and detect stale tunnels.
        let mut last_reconnect: Option<Instant> = None;
        let mut last_retry_emit: Option<(u64, u64, String)> = None;
        loop {
            std::thread::sleep(PROGRESS_EVERY);
            if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                let (mu, cv) = &*shared;
                let mut st = mu.lock().unwrap();
                if st.fatal.is_none() {
                    st.fatal = Some(DlFatal::CancelledByUs);
                }
                cv.notify_all();
                break;
            }
            let (done_all, active_conns, retrying_workers, done_bytes, sz, wait, reason, stale) = {
                let (mu, _) = &*shared;
                let st = mu.lock().unwrap();
                let finished = st.fatal.is_some() || (st.pending.is_empty() && st.in_flight.is_empty());
                let done_bytes = st.verified_bytes.saturating_add(st.inflight_bytes).min(st.size);
                let stale = st.active_conns == 0
                    && st.retrying_workers > 0
                    && st.last_progress_at.elapsed() >= RECONNECT_AFTER
                    && last_reconnect.is_none_or(|t| t.elapsed() >= RECONNECT_COOLDOWN);
                (finished, st.active_conns, st.retrying_workers, done_bytes, st.size, st.next_wait, st.last_err.clone(), stale)
            };
            if done_all {
                break;
            }
            if active_conns > 0 {
                last_retry_emit = None;
                emit(RecvEvent::Progress { id: job.file.id, done: done_bytes, total: sz, reused_bytes: 0, conns: active_conns, peers: 1, direct_peers: 0, peer_names: Vec::new() });
            } else if retrying_workers > 0 {
                let key = (done_bytes, wait, reason.clone());
                if last_retry_emit.as_ref() != Some(&key) {
                    last_retry_emit = Some(key);
                    emit(RecvEvent::Retrying { id: job.file.id, done: done_bytes, total: sz, wait, reason });
                }
                if stale {
                    last_reconnect = Some(Instant::now());
                    emit(RecvEvent::NeedReconnect);
                }
            }
        }

        for h in handles {
            let _ = h.join();
        }
        sockets.lock().unwrap().clear();

        let (fatal, all_done, info_opt) = {
            let (mu, _) = &*shared;
            let st = mu.lock().unwrap();
            let all_done = st.pending.is_empty() && st.in_flight.is_empty() && st.fatal.is_none();
            let info_opt = if st.dirty_info && !st.ver.is_empty() {
                Some(st.snapshot_info(&job.file.name))
            } else {
                None
            };
            (st.fatal.clone(), all_done, info_opt)
        };

        if let Some(DlFatal::RestartChanged(new_ver, new_size)) = fatal {
            if restarts >= 2 {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
                return DlOutcome {
                    result: Err("The file kept changing on the sharer's PC.".into()),
                    cancelled: false,
                    host_stopped: false,
                };
            }
            restarts += 1;
            ver_seed = new_ver;
            total = new_size;
            xfer = new_xfer_id();
            continue;
        }

        if all_done && fatal.is_none() {
            let target = if job.overwrite { base } else { unique(&base) };
            let save_res = crate::pack::replace_file_safely(&part_path, &target);
            if let Err(e) = save_res {
                return DlOutcome {
                    result: Err(e),
                    cancelled: false,
                    host_stopped: false,
                };
            }
            let _ = std::fs::remove_file(&info_path);
            send_ack(port, job.file.id, xfer, peer_id);
            return DlOutcome { result: Ok(target), cancelled: false, host_stopped: false };
        }

        match fatal {
            Some(DlFatal::CancelledByUs) => {
                if !session_cancel.load(Ordering::Relaxed) {
                    let id = job.file.id;
                    std::thread::spawn(move || send_cancel(port, id, xfer, peer_id));
                    let _ = std::fs::remove_file(&part_path);
                    let _ = std::fs::remove_file(&info_path);
                    return DlOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false };
                }
                // Session disconnected/shut down: keep .part for later resume if enabled.
                if resume_on() {
                    if let Some(info) = info_opt {
                        save_part_info_v2(&info_path, &info);
                    }
                } else {
                    let _ = std::fs::remove_file(&part_path);
                    let _ = std::fs::remove_file(&info_path);
                }
                return DlOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false };
            }
            Some(DlFatal::CancelledByHost(msg)) => {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
                return DlOutcome { result: Err(msg), cancelled: false, host_stopped: false };
            }
            Some(DlFatal::HostStopped(msg)) => {
                if resume_on() {
                    if let Some(info) = info_opt {
                        save_part_info_v2(&info_path, &info);
                    }
                } else {
                    let _ = std::fs::remove_file(&part_path);
                    let _ = std::fs::remove_file(&info_path);
                }
                return DlOutcome { result: Err(msg), cancelled: false, host_stopped: true };
            }
            Some(DlFatal::Fatal(msg)) => {
                if resume_on() && msg.contains("Download it again") {
                    if let Some(info) = info_opt {
                        save_part_info_v2(&info_path, &info);
                    }
                } else {
                    let _ = std::fs::remove_file(&part_path);
                    let _ = std::fs::remove_file(&info_path);
                }
                return DlOutcome { result: Err(msg), cancelled: false, host_stopped: false };
            }
            _ => {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
                return DlOutcome { result: Err("Download stopped.".into()), cancelled: false, host_stopped: false };
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    port: u16,
    peer_id: u64,
    xfer: u64,
    file_id: u64,
    display_name: &str,
    part_path: &Path,
    info_path: &Path,
    shared: &Arc<(Mutex<DlShared>, Condvar)>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
) {
    let mut reader: Option<BufReader<TcpStream>> = None;
    let mut file: Option<File> = None;
    let mut buf = vec![0u8; STREAM_SLICE];
    let mut tries = 0usize;
    let mut in_active = false;
    let mut in_retry = false;

    let set_active = |active: bool, retrying: bool, in_active: &mut bool, in_retry: &mut bool| {
        if *in_active == active && *in_retry == retrying {
            return;
        }
        let (mu, _) = &**shared;
        let mut st = mu.lock().unwrap();
        if *in_active {
            st.active_conns = st.active_conns.saturating_sub(1);
        }
        if *in_retry {
            st.retrying_workers = st.retrying_workers.saturating_sub(1);
        }
        if active {
            st.active_conns += 1;
        }
        if retrying {
            st.retrying_workers += 1;
        }
        *in_active = active;
        *in_retry = retrying;
    };

    loop {
        if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
            let (mu, cv) = &**shared;
            let mut st = mu.lock().unwrap();
            if st.fatal.is_none() {
                st.fatal = Some(DlFatal::CancelledByUs);
            }
            cv.notify_all();
            break;
        }

        // Claim the next chunk index from the front of the queue.
        let claim = {
            let (mu, cv) = &**shared;
            let mut st = mu.lock().unwrap();
            loop {
                if st.fatal.is_some() {
                    break None;
                }
                if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                    st.fatal = Some(DlFatal::CancelledByUs);
                    cv.notify_all();
                    break None;
                }
                if let Some(idx) = st.pending.pop_front() {
                    st.in_flight.insert(idx);
                    break Some((idx, st.chunk_size, st.size, st.ver.clone(), st.verified_bytes));
                }
                if st.in_flight.is_empty() {
                    cv.notify_all();
                    break None;
                }
                // Wait for another worker to finish or re-queue a dropped chunk.
                if in_active {
                    st.active_conns = st.active_conns.saturating_sub(1);
                    in_active = false;
                }
                if in_retry {
                    st.retrying_workers = st.retrying_workers.saturating_sub(1);
                    in_retry = false;
                }
                let (g, _) = cv.wait_timeout(st, Duration::from_millis(200)).unwrap();
                st = g;
            }
        };

        let Some((idx, chunk_size, total, ver_known, have_bytes)) = claim else {
            break;
        };
        let (offset, len) = chunk_bounds(idx, chunk_size, total);
        let mut chunk_inflight = 0u64;

        let attempt: Result<(), WorkerErr> = (|| {
            // Ensure keep-alive connection.
            if reader.is_none() {
                let s = TcpStream::connect_timeout(&local(port), CLIENT_CONNECT_TIMEOUT)
                    .map_err(|e| WorkerErr::Dropped(format!("Lost the tunnel: {e}")))?;
                s.set_nodelay(true).ok();
                s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
                s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
                register_client_socket(sockets, &s);
                reader = Some(BufReader::with_capacity(STREAM_SLICE, s));
            }
            let r = reader.as_mut().unwrap();
            let ask = json!({
                "op": "chunk",
                "id": file_id,
                "xfer": xfer,
                "peer": peer_id,
                "name": crate::peers::my_name(),
                "ver": ver_known,
                "from": offset,
                "len": len,
                "have": have_bytes,
            });
            r.get_mut()
                .write_all(format!("{ask}\n").as_bytes())
                .map_err(|e| WorkerErr::Dropped(format!("The connection dropped: {e}")))?;
            set_active(true, false, &mut in_active, &mut in_retry);

            let line = read_line_bounded(r, MAX_HEADER_LINE)
                .map_err(|e| WorkerErr::Dropped(format!("The sharer didn't answer: {e}")))?;
            if line.trim().is_empty() {
                return Err(WorkerErr::Dropped("The sharer didn't answer.".into()));
            }
            let reply: ChunkReply = serde_json::from_str(&line)
                .map_err(|_| WorkerErr::Fatal("The sharer sent a bad reply.".into()))?;
            if !reply.ok {
                if reply.stopped {
                    return Err(WorkerErr::HostStopped(if reply.error.is_empty() {
                        "The sharer stopped sharing.".into()
                    } else {
                        reply.error
                    }));
                }
                if reply.cancelled {
                    return Err(WorkerErr::CancelledByHost(if reply.error.is_empty() {
                        "Cancelled by the sharer.".into()
                    } else {
                        reply.error
                    }));
                }
                if reply.changed {
                    return Err(WorkerErr::Changed(reply.ver, reply.size));
                }
                return Err(WorkerErr::Fatal(if reply.error.is_empty() {
                    "The sharer refused.".into()
                } else {
                    reply.error
                }));
            }
            if reply.len != len || reply.size != total {
                if !reply.ver.is_empty() && reply.ver != ver_known {
                    return Err(WorkerErr::Changed(reply.ver, reply.size));
                }
                return Err(WorkerErr::Dropped("Unexpected chunk size.".into()));
            }

            // Record version on first chunk reply.
            let save_now = {
                let (mu, _) = &**shared;
                let mut st = mu.lock().unwrap();
                if st.ver.is_empty() {
                    st.ver = reply.ver.clone();
                    st.dirty_info = true;
                    Some(st.snapshot_info(display_name))
                } else if !reply.ver.is_empty() && st.ver != reply.ver {
                    return Err(WorkerErr::Changed(reply.ver, reply.size));
                } else {
                    None
                }
            };
            if let Some(info) = save_now {
                save_part_info_v2(info_path, &info);
            }

            if file.is_none() {
                let f = OpenOptions::new()
                    .write(true)
                    .open(part_path)
                    .map_err(|e| WorkerErr::Fatal(format!("Couldn't write the file: {e}")))?;
                file = Some(f);
            }
            let f = file.as_mut().unwrap();
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| WorkerErr::Fatal(format!("Couldn't write the file: {e}")))?;

            let mut hasher = Sha256::new();
            let mut got = 0u64;
            while got < len {
                if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                    return Err(WorkerErr::CancelledByUs);
                }
                if shared.0.lock().unwrap().fatal.is_some() {
                    return Err(WorkerErr::OtherFatal);
                }
                let want = buf.len().min((len - got) as usize);
                match r.read(&mut buf[..want]) {
                    Ok(0) => return Err(WorkerErr::Dropped("The connection dropped before the chunk finished.".into())),
                    Ok(n) => {
                        f.write_all(&buf[..n])
                            .map_err(|e| WorkerErr::Fatal(format!("Couldn't write the file: {e}")))?;
                        hasher.update(&buf[..n]);
                        got += n as u64;
                        chunk_inflight += n as u64;
                        let mut st = shared.0.lock().unwrap();
                        st.inflight_bytes = st.inflight_bytes.saturating_add(n as u64);
                        st.last_progress_at = Instant::now();
                    }
                    Err(e) => return Err(WorkerErr::Dropped(format!("The connection dropped: {e}"))),
                }
            }

            let tline = read_line_bounded(r, MAX_HEADER_LINE)
                .map_err(|e| WorkerErr::Dropped(format!("The connection dropped: {e}")))?;
            if tline.trim().is_empty() {
                return Err(WorkerErr::Dropped("The connection dropped before verification.".into()));
            }
            let trailer: TrailerReply = serde_json::from_str(&tline)
                .map_err(|_| WorkerErr::Dropped("Bad chunk trailer.".into()))?;
            if !trailer.ok {
                if trailer.changed {
                    return Err(WorkerErr::Changed(trailer.ver, trailer.size));
                }
                return Err(WorkerErr::Dropped("The sharer reported a chunk error.".into()));
            }
            let ours = hex(&hasher.finalize());
            if trailer.sha256 != ours {
                return Err(WorkerErr::BadHash);
            }
            Ok(())
        })();

        match attempt {
            Ok(()) => {
                tries = 0;
                let save_now = {
                    let (mu, cv) = &**shared;
                    let mut st = mu.lock().unwrap();
                    st.in_flight.remove(&idx);
                    st.bits.set(idx);
                    st.inflight_bytes = st.inflight_bytes.saturating_sub(chunk_inflight);
                    st.verified_bytes = st.verified_bytes.saturating_add(len);
                    st.last_progress_at = Instant::now();
                    st.dirty_info = true;
                    let done_all = st.pending.is_empty() && st.in_flight.is_empty();
                    let out = if done_all || st.last_save.elapsed() >= Duration::from_secs(2) {
                        st.last_save = Instant::now();
                        st.dirty_info = false;
                        Some(st.snapshot_info(display_name))
                    } else {
                        None
                    };
                    cv.notify_all();
                    out
                };
                if let Some(info) = save_now {
                    save_part_info_v2(info_path, &info);
                }
            }
            Err(err) => {
                // Close broken keep-alive socket.
                if let Some(r) = reader.take() {
                    let _ = r.get_ref().shutdown(Shutdown::Both);
                }
                let mut sleep_wait = None;
                let should_break = {
                    let (mu, cv) = &**shared;
                    let mut st = mu.lock().unwrap();
                    st.inflight_bytes = st.inflight_bytes.saturating_sub(chunk_inflight);
                    st.in_flight.remove(&idx);
                    match err {
                        WorkerErr::CancelledByUs => {
                            st.pending.push_front(idx);
                            if st.fatal.is_none() {
                                st.fatal = Some(DlFatal::CancelledByUs);
                            }
                            cv.notify_all();
                            true
                        }
                        WorkerErr::OtherFatal => {
                            st.pending.push_front(idx);
                            cv.notify_all();
                            true
                        }
                        WorkerErr::CancelledByHost(m) => {
                            st.pending.push_front(idx);
                            st.fatal = Some(DlFatal::CancelledByHost(m));
                            cv.notify_all();
                            true
                        }
                        WorkerErr::HostStopped(m) => {
                            st.pending.push_front(idx);
                            st.fatal = Some(DlFatal::HostStopped(m));
                            cv.notify_all();
                            true
                        }
                        WorkerErr::Changed(nv, ns) => {
                            st.pending.push_front(idx);
                            if st.fatal.is_none() {
                                st.fatal = Some(DlFatal::RestartChanged(nv, ns));
                            }
                            cv.notify_all();
                            true
                        }
                        WorkerErr::Fatal(m) => {
                            st.pending.push_front(idx);
                            if st.fatal.is_none() {
                                st.fatal = Some(DlFatal::Fatal(m));
                            }
                            cv.notify_all();
                            true
                        }
                        WorkerErr::BadHash => {
                            let count = {
                                let c = st.bad_chunks.entry(idx).or_insert(0);
                                *c += 1;
                                *c
                            };
                            st.pending.push_front(idx);
                            if count >= 3 {
                                if st.fatal.is_none() {
                                    st.fatal = Some(DlFatal::RestartChanged(String::new(), total));
                                }
                                cv.notify_all();
                                true
                            } else {
                                st.last_err = "A chunk didn't match its checksum; retrying it.".into();
                                st.next_wait = 1;
                                sleep_wait = Some(1);
                                cv.notify_all();
                                false
                            }
                        }
                        WorkerErr::Dropped(msg) => {
                            st.pending.push_front(idx);
                            if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                                if st.fatal.is_none() {
                                    st.fatal = Some(DlFatal::CancelledByUs);
                                }
                                cv.notify_all();
                                true
                            } else if !RESUME.load(Ordering::Relaxed) {
                                if st.fatal.is_none() {
                                    st.fatal = Some(DlFatal::Fatal(msg));
                                }
                                cv.notify_all();
                                true
                            } else {
                                let retry_for = RETRY_FOR.load(Ordering::Relaxed);
                                if retry_for > 0 && st.last_progress_at.elapsed().as_secs() >= retry_for {
                                    let pct = (st.verified_bytes * 100).checked_div(st.size).unwrap_or(0);
                                    if st.fatal.is_none() {
                                        st.fatal = Some(DlFatal::Fatal(format!(
                                            "{msg} Download it again to carry on from {pct}%."
                                        )));
                                    }
                                    cv.notify_all();
                                    true
                                } else {
                                    let wait = BACKOFF[tries.min(BACKOFF.len() - 1)];
                                    tries += 1;
                                    st.last_err = msg;
                                    st.next_wait = wait;
                                    sleep_wait = Some(wait);
                                    cv.notify_all();
                                    false
                                }
                            }
                        }
                    }
                };
                if should_break {
                    break;
                }
                if let Some(wait) = sleep_wait {
                    set_active(false, true, &mut in_active, &mut in_retry);
                    let until = Instant::now() + Duration::from_secs(wait);
                    let (wmu, wcv) = &**wake;
                    while Instant::now() < until {
                        if job_cancel.load(Ordering::Relaxed)
                            || session_cancel.load(Ordering::Relaxed)
                            || shared.0.lock().unwrap().fatal.is_some()
                        {
                            break;
                        }
                        let rem = until.saturating_duration_since(Instant::now()).min(Duration::from_millis(200));
                        let g = wmu.lock().unwrap();
                        let _ = wcv.wait_timeout(g, rem);
                    }
                }
            }
        }
    }
    set_active(false, false, &mut in_active, &mut in_retry);
}

enum WorkerErr {
    Dropped(String),
    BadHash,
    Changed(String, u64),
    CancelledByHost(String),
    CancelledByUs,
    HostStopped(String),
    OtherFatal,
    Fatal(String),
}

// ------------------------------------------------------ legacy v1 fallback

/// What's kept beside a legacy v1 partial download (`name.<fp>.part.json`), so
/// it can carry on later, even after Portside restarts.
#[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
struct PartInfo {
    name: String,
    size: u64,
    ver: String,
}

/// How one v1 try ended badly.
enum Fail {
    Dropped(String),
    Fatal(String),
    Cancelled,
    HostStopped(String),
}

struct Part {
    path: PathBuf,
    info_path: PathBuf,
    info: PartInfo,
    file: File,
    done: u64,
    hasher: Sha256,
}

impl Part {
    fn open(dest: &Path, rel: &Path, job: &Job) -> Result<Part, String> {
        let (path, info_path) = part_paths_v2(dest, rel, &job.file.name);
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

    fn restart(&mut self) -> Result<(), String> {
        self.file.set_len(0).map_err(|e| format!("Couldn't write the file: {e}"))?;
        self.file.seek(SeekFrom::Start(0)).map_err(|e| format!("Couldn't write the file: {e}"))?;
        self.done = 0;
        self.hasher = Sha256::new();
        Ok(())
    }

    fn save_info(&self) {
        let tmp = self.info_path.with_extension("json.tmp");
        if let Ok(bytes) = serde_json::to_vec(&self.info) {
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(&tmp, &self.info_path);
            }
        }
    }

    fn remove(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.info_path);
    }
}

#[allow(clippy::too_many_arguments)]
fn download_v1(
    port: u16,
    peer_id: u64,
    xfer: u64,
    job: &Job,
    job_cancel: &AtomicBool,
    session_cancel: &AtomicBool,
    sockets: &Mutex<Vec<TcpStream>>,
    emit: &dyn Fn(RecvEvent),
) -> DlOutcome {
    let rel = match job.dest_rel_override.clone().or_else(|| safe_relative(&job.file.name)) {
        Some(r) => r,
        None => {
            return DlOutcome {
                result: Err("The file name isn't safe to save.".into()),
                cancelled: false,
                host_stopped: false,
            }
        }
    };
    let base = job.dest.join(&rel);
    if let Some(parent) = base.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return DlOutcome {
                result: Err(format!("Couldn't create {}: {e}", parent.display())),
                cancelled: false,
                host_stopped: false,
            };
        }
    }
    let mut part = match Part::open(&job.dest, &rel, job) {
        Ok(p) => p,
        Err(e) => return DlOutcome { result: Err(e), cancelled: false, host_stopped: false },
    };
    let id = job.file.id;
    let mut tries = 0usize;
    let mut since: Option<Instant> = None;
    let mut last_reconnect: Option<Instant> = None;
    let mut checked_once = false;
    loop {
        let before = part.done;
        let r = fetch_once_v1(port, peer_id, xfer, job, &mut part, job_cancel, session_cancel, sockets, emit);
        if part.done > before {
            tries = 0;
            since = None;
        }
        match r {
            Ok(()) => {}
            Err(Fail::Cancelled) => {
                if !session_cancel.load(Ordering::Relaxed) || !resume_on() {
                    part.remove();
                }
                return DlOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false };
            }
            Err(Fail::HostStopped(e)) => {
                if !resume_on() {
                    part.remove();
                }
                return DlOutcome { result: Err(e), cancelled: false, host_stopped: true };
            }
            Err(Fail::Fatal(e)) => {
                part.remove();
                return DlOutcome { result: Err(e), cancelled: false, host_stopped: false };
            }
            Err(Fail::Dropped(e)) => {
                if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                    if !session_cancel.load(Ordering::Relaxed) || !resume_on() {
                        part.remove();
                    }
                    return DlOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false };
                }
                if !RESUME.load(Ordering::Relaxed) {
                    part.remove();
                    return DlOutcome { result: Err(e), cancelled: false, host_stopped: false };
                }
                let started = *since.get_or_insert_with(Instant::now);
                let retry_for = RETRY_FOR.load(Ordering::Relaxed);
                if retry_for > 0 && started.elapsed().as_secs() >= retry_for {
                    let pct = (part.done * 100).checked_div(part.info.size).unwrap_or(0);
                    return DlOutcome {
                        result: Err(format!("{e} Download it again to carry on from {pct}%.")),
                        cancelled: false,
                        host_stopped: false,
                    };
                }
                if started.elapsed() >= RECONNECT_AFTER && last_reconnect.is_none_or(|t| t.elapsed() >= RECONNECT_COOLDOWN) {
                    last_reconnect = Some(Instant::now());
                    emit(RecvEvent::NeedReconnect);
                }
                let wait = BACKOFF[tries.min(BACKOFF.len() - 1)];
                tries += 1;
                emit(RecvEvent::Retrying { id, done: part.done, total: part.info.size, wait, reason: e });
                let until = Instant::now() + Duration::from_secs(wait);
                while Instant::now() < until {
                    if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                        if !session_cancel.load(Ordering::Relaxed) || !resume_on() {
                            part.remove();
                        }
                        return DlOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false };
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            }
        }
        emit(RecvEvent::Checking { id });
        let ours = hex(&part.hasher.clone().finalize());
        match ask_hash(port, id, job_cancel, session_cancel) {
            Some(theirs) if theirs != ours => {
                if checked_once {
                    part.remove();
                    return DlOutcome {
                        result: Err("The file didn't match the sharer's copy, twice. Ask them to check it isn't changing.".into()),
                        cancelled: false,
                        host_stopped: false,
                    };
                }
                checked_once = true;
                part.info.ver.clear();
                if let Err(e) = part.restart() {
                    return DlOutcome { result: Err(e), cancelled: false, host_stopped: false };
                }
                continue;
            }
            _ => {}
        }
        let target = if job.overwrite { base } else { unique(&base) };
        let Part { path, info_path, file, .. } = part;
        drop(file);
        let save_res = crate::pack::replace_file_safely(&path, &target);
        if let Err(e) = save_res {
            return DlOutcome {
                result: Err(e),
                cancelled: false,
                host_stopped: false,
            };
        }
        let _ = std::fs::remove_file(&info_path);
        return DlOutcome { result: Ok(target), cancelled: false, host_stopped: false };
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_once_v1(
    port: u16,
    peer_id: u64,
    xfer: u64,
    job: &Job,
    part: &mut Part,
    job_cancel: &AtomicBool,
    session_cancel: &AtomicBool,
    sockets: &Mutex<Vec<TcpStream>>,
    emit: &dyn Fn(RecvEvent),
) -> Result<(), Fail> {
    let id = job.file.id;
    let mut s = TcpStream::connect_timeout(&local(port), CLIENT_CONNECT_TIMEOUT)
        .map_err(|e| Fail::Dropped(format!("Lost the tunnel: {e}")))?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
    s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
    register_client_socket(sockets, &s);
    let ask = json!({
        "op": "get",
        "id": id,
        "from": part.done,
        "ver": part.info.ver,
        "xfer": xfer,
        "peer": peer_id,
        "name": crate::peers::my_name(),
    });
    s.write_all(format!("{ask}\n").as_bytes()).map_err(|e| Fail::Dropped(e.to_string()))?;

    let mut reader = BufReader::with_capacity(CHUNK, s);
    let line = read_line_bounded(&mut reader, MAX_HEADER_LINE)
        .map_err(|_| Fail::Dropped("The sharer didn't answer.".into()))?;
    if line.trim().is_empty() {
        return Err(Fail::Dropped("The sharer didn't answer.".into()));
    }
    let reply: GetReply = serde_json::from_str(&line).map_err(|_| Fail::Fatal("The sharer sent a bad reply.".into()))?;
    if !reply.ok {
        if reply.stopped {
            return Err(Fail::HostStopped(if reply.error.is_empty() {
                "The sharer stopped sharing.".into()
            } else {
                reply.error
            }));
        }
        if reply.cancelled {
            return Err(Fail::Fatal(if reply.error.is_empty() {
                "Cancelled by the sharer.".into()
            } else {
                reply.error
            }));
        }
        return Err(Fail::Fatal(if reply.error.is_empty() { "The sharer refused.".into() } else { reply.error }));
    }
    let total = reply.size;
    let from = reply.from.unwrap_or(0);
    if from != part.done || total != part.info.size {
        part.restart().map_err(Fail::Fatal)?;
        part.info.size = total;
    }
    if part.info.ver != reply.ver || part.done == 0 {
        part.info.ver = reply.ver.clone();
        part.save_info();
    }
    let mut buf = vec![0u8; STREAM_SLICE];
    let mut last = Instant::now();
    emit(RecvEvent::Progress { id, done: part.done, total, reused_bytes: 0, conns: 1, peers: 1, direct_peers: 0, peer_names: Vec::new() });
    loop {
        if part.done >= total {
            return Ok(());
        }
        if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
            return Err(Fail::Cancelled);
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
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            emit(RecvEvent::Progress { id, done: part.done, total, reused_bytes: 0, conns: 1, peers: 1, direct_peers: 0, peer_names: Vec::new() });
        }
    }
}

fn ask_hash(port: u16, id: u64, job_cancel: &AtomicBool, session_cancel: &AtomicBool) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&local(port), CLIENT_CONNECT_TIMEOUT).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    s.write_all(format!("{}\n", json!({ "op": "hash", "id": id })).as_bytes()).ok()?;
    let mut reader = BufReader::new(s);
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut line = String::new();
    while Instant::now() < deadline {
        if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
            return None;
        }
        match read_line_bounded(&mut reader, MAX_HEADER_LINE) {
            Ok(chunk) if !chunk.is_empty() => {
                line = chunk;
                break;
            }
            Ok(_) => return None,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return None,
        }
    }
    let v: serde_json::Value = serde_json::from_str(&line).ok()?;
    v["sha256"].as_str().filter(|h| h.len() == 64).map(str::to_string)
}

/// Turns a peer-supplied name into a path that stays inside the inbox:
/// no `..`, no drive letters, no bidi overrides, no characters Windows can't store.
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
            .filter(|c| !matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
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

    /// A stand-in for the tunnel that drops the first `drop_conns` connections after
    /// `cut` bytes from the sharer; later connections pass everything.
    fn flaky_tunnel_n(to: u16, drop_conns: usize, cut: usize) -> u16 {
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
                    let limit = if n < drop_conns { cut } else { usize::MAX };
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
                    let _ = c.shutdown(Shutdown::Both);
                    let _ = up.shutdown(Shutdown::Both);
                });
            }
        });
        port
    }

    fn flaky_tunnel(to: u16, cut: usize) -> u16 {
        flaky_tunnel_n(to, 1, cut)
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

    fn start_test_server(lib: Library) -> (Server, Arc<AtomicU64>, Arc<Mutex<Vec<String>>>) {
        let rev = Arc::new(AtomicU64::new(1));
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev_copy = events.clone();
        let srv = Server::start_with(
            lib,
            rev.clone(),
            Arc::new(move |e| {
                if let UserEvent::Share(se) = e {
                    let s = match se {
                        ShareEvent::Progress { xfer, done, conns, retrying, .. } => {
                            format!("prog:{xfer}:{done}:{conns}:{retrying}")
                        }
                        ShareEvent::Completed { xfer, .. } => format!("done:{xfer}"),
                        ShareEvent::Cancelled { xfer, by_peer, .. } => format!("cancel:{xfer}:{by_peer}"),
                        ShareEvent::Interrupted { xfer, .. } => format!("int:{xfer}"),
                    };
                    ev_copy.lock().unwrap().push(s);
                }
            }),
        )
        .unwrap();
        (srv, rev, events)
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn downloads_resume_after_a_drop_and_are_checked() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("resume");
        let src = dir.join("src.bin");
        let data = sample(3 * 1024 * 1024 + 123);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let (server, _, _) = start_test_server(lib);
        set_resume(true, 60);

        let inbox = dir.join("inbox");
        let job = || Job {
            file: Remote { id: file.id, name: "src.bin".into(), size: file.size },
            dest: inbox.clone(),
            proto_v: 1,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        };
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
        let session_cancel = AtomicBool::new(false);
        let socks = Mutex::new(Vec::new());

        // 1. Cut after 1 MB: it tries again and carries on from there.
        let port = flaky_tunnel(server.port, 1024 * 1024);
        let saved = download_v1(port, 1, new_xfer_id(), &job(), &cancel, &session_cancel, &socks, &emit).result.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), data);
        let ev = events.lock().unwrap().clone();
        let retry = ev.iter().position(|e| e.starts_with("retry ")).expect("it tried again");
        let resumed_at: u64 = ev[retry..].iter().find_map(|e| e.strip_prefix("progress ")).unwrap().parse().unwrap();
        assert!(resumed_at > 0, "carried on from {resumed_at}, not from the start");
        assert!(ev.contains(&"checking".to_string()));
        let (part, info) = part_paths_v2(&inbox, Path::new("src.bin"), "src.bin");
        assert!(!part.exists() && !info.exists(), "nothing left over");

        // 2. A damaged part from before: resumed, caught by the check, done again.
        let ver = version(&std::fs::metadata(&src).unwrap());
        std::fs::write(&part, vec![0xAAu8; 512 * 1024]).unwrap();
        std::fs::write(&info, serde_json::to_vec(&PartInfo { name: "src.bin".into(), size: data.len() as u64, ver }).unwrap()).unwrap();
        events.lock().unwrap().clear();
        let port = flaky_tunnel(server.port, usize::MAX);
        let again = download_v1(port, 1, new_xfer_id(), &job(), &cancel, &session_cancel, &socks, &emit).result.unwrap();
        assert_ne!(again, saved, "a new name next to the first one");
        assert_eq!(std::fs::read(&again).unwrap(), data);
        let ev = events.lock().unwrap().clone();
        assert!(ev.iter().any(|e| e == &format!("progress {}", 512 * 1024)), "it started from the part: {ev:?}");
        assert!(ev.iter().filter(|e| *e == "checking").count() == 2, "checked, found wrong, fetched again and checked");

        // 3. A part from another version of the file: thrown away, starts over.
        std::fs::write(&part, &data[..1000]).unwrap();
        std::fs::write(&info, serde_json::to_vec(&PartInfo { name: "src.bin".into(), size: data.len() as u64, ver: "old".into() }).unwrap()).unwrap();
        let third = download_v1(port, 1, new_xfer_id(), &job(), &cancel, &session_cancel, &socks, &emit).result.unwrap();
        assert_eq!(std::fs::read(&third).unwrap(), data);

        // 4. Resuming switched off: a drop is the end, and nothing is kept.
        set_resume(false, 60);
        let port = flaky_tunnel(server.port, 300 * 1024);
        assert!(download_v1(port, 1, new_xfer_id(), &job(), &cancel, &session_cancel, &socks, &emit).result.is_err());
        assert!(!part.exists() && !info.exists());
        set_resume(true, 0);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_connection_download_assembles_and_verifies() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("multi");
        let src = dir.join("big.bin");
        let data = sample(6 * 1024 * 1024 + 777);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let (server, _, host_events) = start_test_server(lib);
        set_resume(true, 0);
        set_conns(4);

        let inbox = dir.join("inbox");
        let list = list_once(server.port).unwrap();
        assert_eq!(list.v, 2);
        assert_eq!(list.files.len(), 1);

        let saw_multi = Arc::new(AtomicBool::new(false));
        let sm = saw_multi.clone();
        let job = Job {
            file: Remote { id: file.id, name: "big.bin".into(), size: file.size },
            dest: inbox.clone(),
            proto_v: 2,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        };
        let outcome = download_v2(
            server.port,
            42,
            new_xfer_id(),
            &job,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Mutex::new(Vec::new())),
            &Arc::new((Mutex::new(()), Condvar::new())),
            &|ev| {
                if let RecvEvent::Progress { conns, .. } = ev {
                    if conns > 1 {
                        sm.store(true, Ordering::Relaxed);
                    }
                }
            },
        );
        let saved = outcome.result.unwrap();
        assert_eq!(std::fs::read(&saved).unwrap(), data);
        assert!(saw_multi.load(Ordering::Relaxed), "expected multiple connections");
        assert!(host_events.lock().unwrap().iter().any(|e| e.starts_with("done:")));
        let (part, info) = part_paths_v2(&inbox, Path::new("big.bin"), "big.bin");
        assert!(!part.exists() && !info.exists());
        set_conns(6);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resumes_indefinitely_across_drops_until_recovered() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("retry_inf");
        let src = dir.join("drop.bin");
        let data = sample(5 * 1024 * 1024 + 55);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let (server, _, _) = start_test_server(lib);
        set_resume(true, 0); // retry forever until cancelled
        set_conns(3);

        let port = flaky_tunnel_n(server.port, 4, 200 * 1024);
        let inbox = dir.join("inbox");
        let job = Job {
            file: Remote { id: file.id, name: "drop.bin".into(), size: file.size },
            dest: inbox,
            proto_v: 2,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        };
        let outcome = download_v2(
            port,
            7,
            new_xfer_id(),
            &job,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Mutex::new(Vec::new())),
            &Arc::new((Mutex::new(()), Condvar::new())),
            &|_| {},
        );
        assert_eq!(std::fs::read(outcome.result.unwrap()).unwrap(), data);
        set_conns(6);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_by_sharer_and_receiver_stops_retrying() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("cancel");
        let src = dir.join("c.bin");
        let data = sample(5 * 1024 * 1024);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let (server, _, _) = start_test_server(lib);
        set_resume(true, 0);
        set_conns(2);

        // 1. Sharer cancels active xfer before any chunk finishes.
        let xfer = new_xfer_id();
        server.cancel_xfer(xfer);
        let inbox = dir.join("inbox");
        let job = Job {
            file: Remote { id: file.id, name: "c.bin".into(), size: file.size },
            dest: inbox.clone(),
            proto_v: 2,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        };
        let outcome = download_v2(
            server.port,
            10,
            xfer,
            &job,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Mutex::new(Vec::new())),
            &Arc::new((Mutex::new(()), Condvar::new())),
            &|_| {},
        );
        assert!(outcome.result.is_err() && !outcome.host_stopped && !outcome.cancelled);
        let (part, info) = part_paths_v2(&inbox, Path::new("c.bin"), "c.bin");
        assert!(!part.exists() && !info.exists());

        // 2. Sharer calls begin_stop -> receiver stops retrying with host_stopped = true.
        server.begin_stop();
        let outcome = download_v2(
            server.port,
            10,
            new_xfer_id(),
            &job,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(Mutex::new(Vec::new())),
            &Arc::new((Mutex::new(()), Condvar::new())),
            &|_| {},
        );
        assert!(outcome.host_stopped);

        set_conns(6);
        drop(server);

        // 3. Receiver cancels via DownloadQueue while retrying through a dropping tunnel.
        let lib2: Library = Arc::default();
        add_paths(&lib2, std::slice::from_ref(&src));
        let file2 = { lib2.lock().unwrap()[0].clone() };
        let (server2, _, host_events2) = start_test_server(lib2);
        let port_bad = flaky_tunnel_n(server2.port, 100, 0);
        let done_ev = Arc::new((Mutex::new(None::<(bool, bool)>), Condvar::new()));
        let de = done_ev.clone();
        let q = DownloadQueue::start_with(
            port_bad,
            55,
            Arc::new(AtomicBool::new(false)),
            Arc::new(move |e| {
                if let UserEvent::Recv(RecvEvent::Done { cancelled, host_stopped, .. }) = e {
                    let mut g = de.0.lock().unwrap();
                    *g = Some((cancelled, host_stopped));
                    de.1.notify_all();
                }
            }),
        );
        q.enqueue(Job {
            file: Remote { id: file2.id, name: "c.bin".into(), size: file2.size },
            dest: inbox,
            proto_v: 2,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        });
        std::thread::sleep(Duration::from_millis(150));
        let _ = q.cancel_file(file2.id);
        let (mu, cv) = &*done_ev;
        let g = cv.wait_timeout_while(mu.lock().unwrap(), Duration::from_secs(5), |v| v.is_none()).unwrap().0;
        assert_eq!(*g, Some((true, false)));
        let _ = host_events2;
        q.stop();
        drop(server2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_stays_shared_and_downloads_again() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("again");
        let src = dir.join("twice.bin");
        let data = sample(128 * 1024);
        std::fs::write(&src, &data).unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&src)), 1);
        let file = { lib.lock().unwrap()[0].clone() };
        let (server, rev, host_events) = start_test_server(lib.clone());
        let rev_before = rev.load(Ordering::Relaxed);

        let inbox = dir.join("inbox");
        let job = Job {
            file: Remote { id: file.id, name: "twice.bin".into(), size: file.size },
            dest: inbox,
            proto_v: 2,
            swarm_ctx: None,
            overwrite: false,
            dest_rel_override: None,
        };
        let get = || {
            download_v2(
                server.port,
                88,
                new_xfer_id(),
                &job,
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(AtomicBool::new(false)),
                &Arc::new(Mutex::new(Vec::new())),
                &Arc::new((Mutex::new(()), Condvar::new())),
                &|_| {},
            )
            .result
            .unwrap()
        };
        let first = get();
        let listed = list_once_timeout(server.port, Duration::from_secs(5)).unwrap().files;
        assert!(listed.iter().any(|f| f.id == file.id), "still listed after a download");
        let second = get();
        assert_ne!(first, second, "the second copy doesn't replace the first");
        assert_eq!(std::fs::read(&first).unwrap(), data);
        assert_eq!(std::fs::read(&second).unwrap(), data);
        assert_eq!(lib.lock().unwrap().len(), 1);
        assert_eq!(rev.load(Ordering::Relaxed), rev_before, "the list didn't change");
        assert_eq!(host_events.lock().unwrap().iter().filter(|e| e.starts_with("done:")).count(), 2);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn versioned_zip_pack_updates_only_changed_files_in_place() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = scratch("zip_pack_sync");
        let zip_path = dir.join("MyPack.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("MyPack/version.kittyconnect", opts).unwrap();
            zw.write_all(b"1.0\n").unwrap();
            zw.start_file("MyPack/mods/same.bin", opts).unwrap();
            zw.write_all(b"same-bytes-unchanged").unwrap();
            zw.start_file("MyPack/mods/changed.bin", opts).unwrap();
            zw.write_all(b"new-bytes-v1").unwrap();
            zw.start_file("MyPack/mods/added.bin", opts).unwrap();
            zw.write_all(b"brand-new-file").unwrap();
            zw.finish().unwrap();
        }

        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, std::slice::from_ref(&zip_path)), 4);
        let (server, _, _) = start_test_server(lib);

        let list = list_once(server.port).unwrap();
        assert_eq!(list.packs.len(), 1);
        assert_eq!(list.packs[0].root, "MyPack");
        assert_eq!(list.packs[0].version, "1.0");
        assert!(list.packs[0].from_zip);

        // Receiver already has v0.8 unpacked in inbox/MyPack.
        let inbox = dir.join("inbox");
        let pack_dir = inbox.join("MyPack");
        let swarm_dir = inbox.join(".swarm");
        std::fs::create_dir_all(pack_dir.join("mods")).unwrap();
        std::fs::create_dir_all(&swarm_dir).unwrap();
        std::fs::write(pack_dir.join("version.kittyconnect"), b"0.8\n").unwrap();
        std::fs::write(pack_dir.join("mods/same.bin"), b"same-bytes-unchanged").unwrap();
        std::fs::write(pack_dir.join("mods/changed.bin"), b"old-bytes-v08").unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let manifest = fetch_pack_manifest(server.port, "MyPack", &cancel).unwrap();
        let diff = crate::pack::compute_pack_diff(&manifest, &inbox, None, &swarm_dir, &cancel);
        assert_eq!(diff.status, "update");
        assert_eq!(diff.local_version.as_deref(), Some("0.8"));
        assert_eq!(diff.unchanged_ids.len(), 1);
        assert_eq!(diff.changed_ids.len(), 2); // changed.bin + version.kittyconnect
        assert_eq!(diff.new_ids.len(), 1);     // added.bin

        // Download only changed + new files with overwrite=true (version file last).
        let mut to_dl: Vec<u64> = Vec::new();
        for id in diff.changed_ids.iter().chain(diff.new_ids.iter()) {
            if Some(*id) != diff.version_file_id {
                to_dl.push(*id);
            }
        }
        if let Some(vid) = diff.version_file_id {
            if diff.changed_ids.contains(&vid) || diff.new_ids.contains(&vid) {
                to_dl.push(vid);
            }
        }

        for id in to_dl {
            let entry = manifest.entries.iter().find(|e| e.id == id).unwrap();
            let job = Job {
                file: Remote { id: entry.id, name: entry.name.clone(), size: entry.size },
                dest: diff.target_dir.clone(),
                proto_v: 2,
                swarm_ctx: None,
                overwrite: true,
                dest_rel_override: safe_relative(&entry.rel),
            };
            let out = download_v2(
                server.port,
                99,
                new_xfer_id(),
                &job,
                &cancel,
                &cancel,
                &Arc::new(Mutex::new(Vec::new())),
                &Arc::new((Mutex::new(()), Condvar::new())),
                &|_| {},
            );
            out.result.unwrap();
        }

        assert_eq!(std::fs::read(pack_dir.join("version.kittyconnect")).unwrap(), b"1.0\n");
        assert_eq!(std::fs::read(pack_dir.join("mods/same.bin")).unwrap(), b"same-bytes-unchanged");
        assert_eq!(std::fs::read(pack_dir.join("mods/changed.bin")).unwrap(), b"new-bytes-v1");
        assert_eq!(std::fs::read(pack_dir.join("mods/added.bin")).unwrap(), b"brand-new-file");

        // Re-diffing now reports up_to_date with zero downloads needed!
        let diff2 = crate::pack::compute_pack_diff(&manifest, &inbox, None, &swarm_dir, &cancel);
        assert_eq!(diff2.status, "up_to_date");
        assert_eq!(diff2.download_bytes, 0);

        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_names_are_disambiguated_and_bidi_stripped() {
        let dir = scratch("dups");
        let d1 = dir.join("a");
        let d2 = dir.join("b");
        std::fs::create_dir_all(&d1).unwrap();
        std::fs::create_dir_all(&d2).unwrap();
        let f1 = d1.join("notes.txt");
        let f2 = d2.join("notes.txt");
        std::fs::write(&f1, b"one").unwrap();
        std::fs::write(&f2, b"two").unwrap();
        let lib: Library = Arc::default();
        assert_eq!(add_paths(&lib, &[f1, f2]), 2);
        let names: Vec<String> = lib.lock().unwrap().iter().map(|s| s.name.clone()).collect();
        assert_eq!(names, vec!["notes.txt", "notes (2).txt"]);
        assert_eq!(safe_relative("photo\u{202E}gpj.exe"), Some(PathBuf::from("photogpj.exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_pack_detect_uses_cached_sizes_and_respects_cancel() {
        let dir = scratch("large_pack");
        let ver_path = dir.join("version.kittyconnect");
        std::fs::write(&ver_path, b"2.5\n").unwrap();

        // 1. Cancelled add_paths leaves library untouched.
        let lib: Library = Arc::default();
        let stop = AtomicBool::new(true);
        assert_eq!(add_paths_cancellable(&lib, std::slice::from_ref(&dir), &stop), 0);
        assert!(lib.lock().unwrap().is_empty());

        // 2. 10,000 synthetic files whose paths don't exist on disk still sum accurately
        //    because detect_packs_from_slice uses cached `f.size` instead of per-file stat().
        let mut files = Vec::with_capacity(10_001);
        files.push(Shared {
            id: 1,
            name: "HugeUE/version.kittyconnect".into(),
            path: ver_path,
            zip_entry: None,
            size: 4,
        });
        for i in 0..10_000u64 {
            files.push(Shared {
                id: i + 2,
                name: format!("HugeUE/Content/Asset_{i}.uasset"),
                path: dir.join(format!("nonexistent_{i}.uasset")),
                zip_entry: None,
                size: 1024,
            });
        }
        let packs = detect_packs_from_slice(&files);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0].summary.root, "HugeUE");
        assert_eq!(packs[0].summary.version, "2.5");
        assert_eq!(packs[0].summary.file_count, 10_001);
        assert_eq!(packs[0].summary.total_size, 4 + 10_000 * 1024);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moved_pack_auto_discovered_and_updated_in_place() {
        let dir = scratch("moved_pack_e2e");
        let share_src = dir.join("sharer/Game12-v2");
        std::fs::create_dir_all(share_src.join("assets")).unwrap();
        std::fs::write(
            share_src.join("version.kittyconnect"),
            b"version=2.0\nid=game12\nname=Game 12\n",
        )
        .unwrap();
        std::fs::write(share_src.join("assets/unchanged.pak"), b"big-unchanged-asset").unwrap();
        std::fs::write(share_src.join("assets/patched.pak"), b"new-v2-bytes").unwrap();

        let lib: Library = Arc::default();
        let added = add_paths(&lib, std::slice::from_ref(&share_src));
        assert_eq!(added, 3);
        let (server, _, _) = start_test_server(lib);

        let cancel = Arc::new(AtomicBool::new(false));
        let list = list_once(server.port).unwrap();
        assert_eq!(list.packs.len(), 1);
        assert_eq!(list.packs[0].id.as_deref(), Some("game12"));
        assert_eq!(list.packs[0].name.as_deref(), Some("Game 12"));

        // Receiver originally had v1.0 in `initial/Game12`, then moved & renamed it to `custom_drive/MyFavGame`.
        let inbox = dir.join("custom_inbox");
        let swarm_dir = dir.join("swarm_meta");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&swarm_dir).unwrap();

        let old_dir = dir.join("initial/Game12");
        std::fs::create_dir_all(old_dir.join("assets")).unwrap();
        std::fs::write(
            old_dir.join("version.kittyconnect"),
            b"version=1.0\nid=game12\nname=Game 12\n",
        )
        .unwrap();
        std::fs::write(old_dir.join("assets/unchanged.pak"), b"big-unchanged-asset").unwrap();
        std::fs::write(old_dir.join("assets/patched.pak"), b"old-v1-bytes").unwrap();
        crate::pack::register_located_version_file(&swarm_dir, &old_dir.join("version.kittyconnect")).unwrap();

        let moved_dir = dir.join("custom_drive/MyFavGame");
        std::fs::create_dir_all(moved_dir.parent().unwrap()).unwrap();
        std::fs::rename(&old_dir, &moved_dir).unwrap();

        // Auto-scanner discovers the moved version.kittyconnect and relocates `id:game12`.
        let found = crate::pack_scan::pruned_walk_roots(
            &[dir.join("custom_drive")],
            Some(4),
            Some(Duration::from_secs(5)),
            &cancel,
        );
        let merged = crate::pack::register_scanned_version_files(&swarm_dir, &found);
        assert_eq!(merged.relocated.len(), 1);
        assert_eq!(merged.relocated[0].0.dir, moved_dir);

        // Diff resolves to `moved_dir` by `id=game12` despite totally different folder name!
        let manifest = fetch_pack_manifest(server.port, "Game12-v2", &cancel).unwrap();
        let diff = crate::pack::compute_pack_diff(&manifest, &inbox, None, &swarm_dir, &cancel);
        assert_eq!(diff.target_dir, moved_dir);
        assert_eq!(diff.local_version.as_deref(), Some("1.0"));
        assert_eq!(diff.unchanged_ids.len(), 1);
        assert_eq!(diff.changed_ids.len(), 2); // patched.pak + version.kittyconnect

        // Download only changed files into moved_dir; custom folder stays free of `.swarm`.
        for entry in manifest.entries.iter().filter(|e| diff.changed_ids.contains(&e.id)) {
            let job = Job {
                file: Remote { id: entry.id, name: entry.name.clone(), size: entry.size },
                dest: moved_dir.clone(),
                proto_v: 2,
                swarm_ctx: None,
                overwrite: true,
                dest_rel_override: safe_relative(&entry.rel),
            };
            let out = download_v2(
                server.port,
                99,
                new_xfer_id(),
                &job,
                &cancel,
                &cancel,
                &Arc::new(Mutex::new(Vec::new())),
                &Arc::new((Mutex::new(()), Condvar::new())),
                &|_| {},
            );
            assert!(out.result.is_ok(), "{:?}", out.result);
        }

        assert_eq!(std::fs::read(moved_dir.join("assets/unchanged.pak")).unwrap(), b"big-unchanged-asset");
        assert_eq!(std::fs::read(moved_dir.join("assets/patched.pak")).unwrap(), b"new-v2-bytes");
        assert_eq!(
            crate::pack::read_version_file(&moved_dir).unwrap().version,
            "2.0"
        );
        assert!(!moved_dir.join(".swarm").exists(), "custom folder should never contain .swarm");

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
