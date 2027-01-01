//! Hub-scoped torrent-like swarm file sharing (`data/downloads/.swarm/`).
//!
//! When multiple members of a Hub download the same file (via File Share or a
//! VOIP room attachment), each member verifies chunks against the original
//! sharer's piece hash manifest and immediately begins serving verified chunks
//! to other hub members from a single local `SwarmServer` (exposed over one
//! TailCat tunnel while in a live hub).
//!
//! Key guarantees:
//! - **Piece-hash integrity:** Every chunk from any peer is verified in memory
//!   against the original sharer's SHA-256 piece manifest *before* being written
//!   to the `.part` file or marked available in the `BitSet`.
//! - **Rarest-first + randomized piece selection + endgame racing:** Peers
//!   immediately diverge onto different chunks and cross-upload instead of
//!   pulling sequentially from the original sharer.
//! - **Hub-scoped & persistent seeding:** Completed downloads under
//!   `<data_dir>/downloads` are tracked in `<data_dir>/downloads/.swarm/index.json`
//!   per `hub_id`. Rejoining the hub validates files still exist unchanged on
//!   disk and resumes seeding automatically.
//! - **Safe concurrent I/O:** Verified chunks are read via independent file
//!   handles + explicit offsets, never racing with active chunk writes.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const SWARM_PROTO: u8 = 1;
pub const MAX_CHUNK_LEN: u64 = 8 * 1024 * 1024;
pub const MAX_SWARM_CONNS: usize = 64;
pub const MAX_SWARM_PEERS: usize = 5;
const STREAM_SLICE: usize = 64 * 1024;
const MAX_REQ_LINE: usize = 16 * 1024;
const MAX_MANIFEST_LINE: usize = 4 * 1024 * 1024;
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PROGRESS_EVERY: Duration = Duration::from_millis(120);
const BITFIELD_REFRESH: Duration = Duration::from_secs(3);

// --------------------------------------------------------- swarm preferences

static SWARM_ENABLED: AtomicBool = AtomicBool::new(true);
static SEED_AFTER: AtomicBool = AtomicBool::new(true);
static UPLOAD_LIMIT_MBS: AtomicU64 = AtomicU64::new(0);

pub fn swarm_enabled() -> bool {
    SWARM_ENABLED.load(Ordering::Relaxed)
}

pub fn set_swarm_enabled(on: bool) {
    SWARM_ENABLED.store(on, Ordering::Relaxed);
}

pub fn seed_after() -> bool {
    SEED_AFTER.load(Ordering::Relaxed)
}

pub fn set_seed_after(on: bool) {
    SEED_AFTER.store(on, Ordering::Relaxed);
}

pub fn upload_limit_mbs() -> u64 {
    UPLOAD_LIMIT_MBS.load(Ordering::Relaxed)
}

pub fn set_upload_limit_mbs(mbs: u64) {
    UPLOAD_LIMIT_MBS.store(mbs.min(1000), Ordering::Relaxed);
}

// ------------------------------------------------------------------ helpers

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn is_swarm_id(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn choose_chunk_size(total: u64) -> u64 {
    if total <= 1024 * 1024 {
        total.max(1)
    } else if total <= 16 * 1024 * 1024 * 1024 {
        // 1 MiB pieces (Steam-style) so large game/pack updates only transfer changed pieces.
        1024 * 1024
    } else {
        // 4 MiB above 16 GiB so the JSON piece manifest stays compact under MAX_MANIFEST_LINE.
        4 * 1024 * 1024
    }
}

pub fn chunk_bounds(idx: usize, chunk_size: u64, total: u64) -> (u64, u64) {
    if total == 0 {
        return (0, 0);
    }
    let off = idx as u64 * chunk_size;
    let len = chunk_size.min(total.saturating_sub(off));
    (off, len)
}

pub fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    u64::from_le_bytes(b)
}

fn read_line_bounded<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<String> {
    let mut line = String::new();
    reader.take(max as u64).read_line(&mut line)?;
    Ok(line)
}

fn write_json(stream: &mut TcpStream, v: &Value) -> std::io::Result<()> {
    stream.write_all(format!("{v}\n").as_bytes())
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

// ------------------------------------------------------------------ BitSet

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitSet {
    bytes: Vec<u8>,
    n: usize,
}

impl BitSet {
    pub fn new(n: usize) -> BitSet {
        BitSet { bytes: vec![0u8; n.div_ceil(8)], n }
    }

    pub fn full(n: usize) -> BitSet {
        let mut bs = BitSet::new(n);
        for i in 0..n {
            bs.set(i);
        }
        bs
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn get(&self, i: usize) -> bool {
        if i >= self.n {
            return false;
        }
        (self.bytes[i / 8] & (1 << (i % 8))) != 0
    }

    pub fn set(&mut self, i: usize) {
        if i < self.n {
            self.bytes[i / 8] |= 1 << (i % 8);
        }
    }

    pub fn count_ones(&self) -> usize {
        let mut c = 0usize;
        for i in 0..self.n {
            if self.get(i) {
                c += 1;
            }
        }
        c
    }

    pub fn is_complete(&self) -> bool {
        self.count_ones() == self.n
    }

    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.bytes)
    }

    pub fn from_base64(s: &str, n: usize) -> Option<BitSet> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(s).ok()?;
        if bytes.len() != n.div_ceil(8) {
            return None;
        }
        Some(BitSet { bytes, n })
    }
}

// ---------------------------------------------------------------- Manifest

/// Verified per-piece SHA-256 manifest for a file in a swarm.
///
/// `swarm_id` is the SHA-256 of `(size, chunk_size, pieces)` so any peer can
/// verify a manifest's authenticity against a known `swarm_id` and every chunk
/// against `pieces[idx]`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub v: u8,
    pub swarm_id: String,
    pub name: String,
    pub size: u64,
    pub chunk_size: u64,
    pub pieces: Vec<String>,
}

impl Manifest {
    pub fn compute_id(size: u64, chunk_size: u64, pieces: &[String]) -> String {
        let mut h = Sha256::new();
        h.update(format!("kc-swarm-v1\n{size}\n{chunk_size}\n").as_bytes());
        for p in pieces {
            h.update(p.as_bytes());
            h.update(b"\n");
        }
        hex(&h.finalize())
    }

    pub fn num_pieces(&self) -> usize {
        if self.size == 0 {
            1
        } else {
            self.size.div_ceil(self.chunk_size.max(1)) as usize
        }
    }

    pub fn verify(&self) -> bool {
        if self.v != SWARM_PROTO || self.chunk_size == 0 || self.chunk_size > MAX_CHUNK_LEN {
            return false;
        }
        let expected_n = self.num_pieces();
        if self.pieces.len() != expected_n {
            return false;
        }
        if !self.pieces.iter().all(|p| is_swarm_id(p)) {
            return false;
        }
        Self::compute_id(self.size, self.chunk_size, &self.pieces) == self.swarm_id
    }

    pub fn from_file(path: &Path, name: &str, stop: &AtomicBool) -> std::io::Result<Manifest> {
        Self::from_file_with_chunk_size(path, name, None, stop)
    }

    pub fn from_file_with_chunk_size(
        path: &Path,
        name: &str,
        chunk_override: Option<u64>,
        stop: &AtomicBool,
    ) -> std::io::Result<Manifest> {
        let mut f = File::open(path)?;
        let meta = f.metadata()?;
        let size = meta.len();
        let chunk_size = chunk_override
            .filter(|&c| c > 0 && c <= MAX_CHUNK_LEN)
            .unwrap_or_else(|| choose_chunk_size(size));
        let n_pieces = if size == 0 { 1 } else { size.div_ceil(chunk_size) as usize };
        let mut pieces = Vec::with_capacity(n_pieces);
        let mut buf = vec![0u8; STREAM_SLICE];
        if size == 0 {
            pieces.push(hex(&Sha256::digest([])));
        } else {
            let mut remaining_total = size;
            for _ in 0..n_pieces {
                let want_chunk = chunk_size.min(remaining_total);
                let mut left = want_chunk;
                let mut hasher = Sha256::new();
                while left > 0 {
                    if stop.load(Ordering::Relaxed) {
                        return Err(std::io::Error::other("stopped"));
                    }
                    let step = buf.len().min(left as usize);
                    let n = f.read(&mut buf[..step])?;
                    if n == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "file shrunk while hashing",
                        ));
                    }
                    hasher.update(&buf[..n]);
                    left -= n as u64;
                }
                remaining_total -= want_chunk;
                pieces.push(hex(&hasher.finalize()));
            }
        }
        let swarm_id = Self::compute_id(size, chunk_size, &pieces);
        Ok(Manifest { v: SWARM_PROTO, swarm_id, name: name.to_string(), size, chunk_size, pieces })
    }
}

/// Lazy in-memory + disk cache for computed file manifests.
static MANIFEST_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u64, u128), Manifest>>> = OnceLock::new();

fn manifest_cache() -> &'static Mutex<HashMap<(PathBuf, u64, u128), Manifest>> {
    MANIFEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn get_or_build_manifest(path: &Path, name: &str, stop: &AtomicBool) -> std::io::Result<Manifest> {
    let meta = std::fs::metadata(path)?;
    let key = (path.to_path_buf(), meta.len(), mtime_nanos(&meta));
    if let Some(m) = manifest_cache().lock().unwrap().get(&key).cloned() {
        let mut m = m;
        m.name = name.to_string();
        return Ok(m);
    }
    let m = Manifest::from_file(path, name, stop)?;
    let mut cache = manifest_cache().lock().unwrap();
    if cache.len() > 256 {
        cache.clear();
    }
    cache.insert(key, m.clone());
    Ok(m)
}

fn atomic_write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let fname = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "tmp".into());
    let tmp = path.with_file_name(format!(".{fname}.{}.tmp", rand_u64()));
    if std::fs::write(&tmp, bytes).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn manifest_path(swarm_dir: &Path, swarm_id: &str) -> Option<PathBuf> {
    is_swarm_id(swarm_id).then(|| swarm_dir.join("manifests").join(format!("{swarm_id}.json")))
}

pub fn save_manifest_disk(swarm_dir: &Path, m: &Manifest) {
    let Some(p) = manifest_path(swarm_dir, &m.swarm_id) else { return };
    if p.exists() {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(m) {
        atomic_write(&p, &bytes);
    }
}

pub fn load_manifest_disk(swarm_dir: &Path, swarm_id: &str) -> Option<Manifest> {
    let p = manifest_path(swarm_dir, swarm_id)?;
    let bytes = std::fs::read(&p).ok()?;
    let m: Manifest = serde_json::from_slice(&bytes).ok()?;
    m.verify().then_some(m)
}

pub fn part_paths_swarm(swarm_dir: &Path, swarm_id: &str) -> (PathBuf, PathBuf) {
    let dir = swarm_dir.join("parts");
    let _ = std::fs::create_dir_all(&dir);
    (dir.join(format!("{swarm_id}.part")), dir.join(format!("{swarm_id}.part.json")))
}

// ------------------------------------------------------ Upload rate limiter

struct LimiterState {
    last: Instant,
    tokens: f64,
}

static UPLOAD_LIMITER: OnceLock<Mutex<LimiterState>> = OnceLock::new();

fn limiter_state() -> &'static Mutex<LimiterState> {
    UPLOAD_LIMITER.get_or_init(|| Mutex::new(LimiterState { last: Instant::now(), tokens: 0.0 }))
}

/// Smooth token-bucket rate limiter shared across all upload connections.
/// Consumes tokens incrementally so multi-threaded uploaders never discard
/// accumulated tokens or deadlock when `bytes > burst`.
pub fn throttle_upload(bytes: usize, stop: &AtomicBool) {
    if bytes == 0 {
        return;
    }
    let mut remaining = bytes as f64;
    while remaining > 0.0 {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let limit_mbs = upload_limit_mbs();
        if limit_mbs == 0 {
            return;
        }
        let rate = (limit_mbs as f64) * 1024.0 * 1024.0;
        let burst = (rate * 0.25).clamp(64.0 * 1024.0, 2.0 * 1024.0 * 1024.0);
        let wait = {
            let mut st = limiter_state().lock().unwrap();
            let now = Instant::now();
            let dt = now.duration_since(st.last).as_secs_f64();
            st.last = now;
            st.tokens = (st.tokens + dt * rate).min(burst);
            let take = st.tokens.min(remaining);
            st.tokens -= take;
            remaining -= take;
            if remaining <= 0.0 {
                None
            } else {
                Some(Duration::from_secs_f64((remaining / rate).clamp(0.002, 0.25)))
            }
        };
        if let Some(d) = wait {
            std::thread::sleep(d);
        }
    }
}

// -------------------------------------------------------- Persistent Index

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeedRecord {
    pub swarm_id: String,
    pub hub_id: String,
    pub name: String,
    pub size: u64,
    pub chunk_size: u64,
    pub path: PathBuf,
    pub mtime_nanos: u128,
    /// `"share"`, `"room"`, or `"pack"`
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room_id: String,
    /// Canonical key of the tracked `version.kittyconnect` pack owning this file (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_key: Option<String>,
    /// Slash-separated relative path inside the pack root (used to rebind seamlessly when moved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_rel: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub added_at: u64,
}

impl SeedRecord {
    pub fn file_valid(&self) -> bool {
        let Ok(meta) = std::fs::metadata(&self.path) else { return false };
        meta.is_file() && meta.len() == self.size && mtime_nanos(&meta) == self.mtime_nanos
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct IndexFile {
    v: u8,
    records: Vec<SeedRecord>,
}

/// Persistent tracker of downloaded/shared files under `<data_dir>/downloads/.swarm/index.json`.
///
/// Rejoining a hub loads matching records, validates they still exist unchanged on disk,
/// and announces them to the hub tracker so seeding resumes automatically.
pub struct SwarmIndex {
    swarm_dir: PathBuf,
    records: Mutex<Vec<SeedRecord>>,
    save_lock: Mutex<()>,
}

impl SwarmIndex {
    pub fn load(swarm_dir: PathBuf) -> Arc<SwarmIndex> {
        let _ = std::fs::create_dir_all(&swarm_dir);
        let path = swarm_dir.join("index.json");
        let mut records: Vec<SeedRecord> = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<IndexFile>(&b).ok())
            .map(|f| f.records)
            .unwrap_or_default();
        let before = records.len();
        // Keep pack-owned records even if temporarily moved so relocating the pack restores seeding
        // immediately without re-hashing; prune standalone deleted files as before.
        records.retain(|r| {
            is_swarm_id(&r.swarm_id)
                && !r.hub_id.is_empty()
                && (r.file_valid() || r.pack_key.is_some())
        });
        let idx = Arc::new(SwarmIndex { swarm_dir, records: Mutex::new(records), save_lock: Mutex::new(()) });
        if idx.records.lock().unwrap().len() != before {
            idx.save();
        }
        idx
    }

    fn save(&self) {
        let _g = self.save_lock.lock().unwrap();
        let recs = self.records.lock().unwrap().clone();
        let path = self.swarm_dir.join("index.json");
        let data = IndexFile { v: 1, records: recs };
        if let Ok(bytes) = serde_json::to_vec_pretty(&data) {
            atomic_write(&path, &bytes);
        }
    }

    pub fn upsert(&self, rec: SeedRecord) {
        if !is_swarm_id(&rec.swarm_id) || rec.hub_id.is_empty() {
            return;
        }
        {
            let mut list = self.records.lock().unwrap();
            list.retain(|r| !(r.hub_id == rec.hub_id && r.swarm_id == rec.swarm_id));
            list.insert(0, rec);
            list.truncate(1000);
        }
        self.save();
    }

    pub fn set_paused(&self, hub_id: &str, swarm_id: &str, paused: bool) -> bool {
        let changed = {
            let mut list = self.records.lock().unwrap();
            let mut c = false;
            for r in list.iter_mut() {
                if r.hub_id == hub_id && r.swarm_id == swarm_id && r.paused != paused {
                    r.paused = paused;
                    c = true;
                }
            }
            c
        };
        if changed {
            self.save();
        }
        changed
    }

    pub fn remove(&self, hub_id: &str, swarm_id: &str) -> bool {
        let changed = {
            let mut list = self.records.lock().unwrap();
            let before = list.len();
            list.retain(|r| !(r.hub_id == hub_id && r.swarm_id == swarm_id));
            list.len() != before
        };
        if changed {
            self.save();
        }
        changed
    }

    pub fn remove_by_path(&self, path: &Path) -> bool {
        let changed = {
            let mut list = self.records.lock().unwrap();
            let before = list.len();
            list.retain(|r| r.path != path);
            list.len() != before
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Rewrites paths for all `SeedRecord`s belonging to a moved pack (`old_dir` -> `new_dir`)
    /// so seeding resumes immediately at the new location without re-hashing.
    pub fn relocate_pack(&self, pack_key: &str, old_dir: &Path, new_dir: &Path) -> usize {
        let mut moved = 0usize;
        {
            let mut list = self.records.lock().unwrap();
            for r in list.iter_mut() {
                let rel_path: Option<PathBuf> = if r.pack_key.as_deref() == Some(pack_key) {
                    r.pack_rel
                        .as_deref()
                        .and_then(crate::share::safe_relative)
                        .or_else(|| r.path.strip_prefix(old_dir).ok().map(Path::to_path_buf))
                } else {
                    r.path.strip_prefix(old_dir).ok().map(Path::to_path_buf)
                };
                if let Some(rel) = rel_path {
                    let candidate = new_dir.join(&rel);
                    if let Ok(meta) = std::fs::metadata(&candidate) {
                        if meta.is_file() && meta.len() == r.size {
                            r.path = candidate;
                            r.mtime_nanos = mtime_nanos(&meta);
                            if r.pack_key.is_none() {
                                r.pack_key = Some(pack_key.to_string());
                            }
                            if r.pack_rel.is_none() {
                                r.pack_rel = Some(crate::pack::normalize_rel(&rel.to_string_lossy()));
                            }
                            moved += 1;
                        }
                    }
                }
            }
        }
        if moved > 0 {
            self.save();
        }
        moved
    }

    /// Pauses or resumes all seed records owned by `pack_key`.
    pub fn set_pack_paused(&self, pack_key: &str, paused: bool) -> bool {
        let changed = {
            let mut list = self.records.lock().unwrap();
            let mut c = false;
            for r in list.iter_mut() {
                if r.pack_key.as_deref() == Some(pack_key) && r.paused != paused {
                    r.paused = paused;
                    c = true;
                }
            }
            c
        };
        if changed {
            self.save();
        }
        changed
    }

    /// Removes all seed records owned by `pack_key` (or living inside `pack_dir`).
    pub fn remove_pack(&self, pack_key: &str, pack_dir: Option<&Path>) -> usize {
        let removed = {
            let mut list = self.records.lock().unwrap();
            let before = list.len();
            list.retain(|r| {
                if r.pack_key.as_deref() == Some(pack_key) {
                    return false;
                }
                if let Some(d) = pack_dir {
                    if r.path.starts_with(d) {
                        return false;
                    }
                }
                true
            });
            before - list.len()
        };
        if removed > 0 {
            self.save();
        }
        removed
    }

    pub fn has_valid_for_hub(&self, hub_id: &str, swarm_id: &str) -> bool {
        self.records
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.hub_id == hub_id && r.swarm_id == swarm_id && r.file_valid())
    }

    pub fn count_valid_for_pack(&self, hub_id: &str, pack_key: &str, pack_dir: &Path) -> usize {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.hub_id == hub_id
                    && !r.paused
                    && (r.pack_key.as_deref() == Some(pack_key) || r.path.starts_with(pack_dir))
                    && r.path.is_file()
            })
            .count()
    }

    pub fn prune_invalid(&self) -> bool {
        let changed = {
            let mut list = self.records.lock().unwrap();
            let before = list.len();
            list.retain(|r| r.file_valid() || r.pack_key.is_some());
            list.len() != before
        };
        if changed {
            self.save();
        }
        changed
    }

    pub fn for_hub(&self, hub_id: &str) -> Vec<SeedRecord> {
        let mut list = self.records.lock().unwrap();
        let before = list.len();
        list.retain(|r| r.file_valid() || r.pack_key.is_some());
        let pruned = list.len() != before;
        let out: Vec<SeedRecord> = list
            .iter()
            .filter(|r| r.hub_id == hub_id && r.file_valid())
            .cloned()
            .collect();
        drop(list);
        if pruned {
            self.save();
        }
        out
    }

    /// Fast in-memory snapshot of records for `hub_id` (no disk `stat()` calls;
    /// used when rendering UI snapshots while periodic ticks run `for_hub`).
    pub fn for_hub_cached(&self, hub_id: &str) -> Vec<SeedRecord> {
        self.records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.hub_id == hub_id && (r.pack_key.is_none() || r.path.is_file()))
            .cloned()
            .collect()
    }

    pub fn find_valid_file(&self, swarm_id: &str) -> Option<SeedRecord> {
        self.records.lock().unwrap().iter().find(|r| r.swarm_id == swarm_id && r.file_valid()).cloned()
    }

    pub fn tracked_files_usage(&self) -> (u64, usize) {
        let recs = self.records.lock().unwrap().clone();
        let mut seen: HashSet<String> = HashSet::new();
        let mut bytes = 0u64;
        let mut count = 0usize;
        for r in recs {
            let key = r.path.to_string_lossy().to_ascii_lowercase();
            if seen.insert(key) && r.file_valid() {
                bytes = bytes.saturating_add(r.size);
                count += 1;
            }
        }
        (bytes, count)
    }

    pub fn swarm_dir(&self) -> &Path {
        &self.swarm_dir
    }
}

// ------------------------------------------------------------ Storage stats

#[derive(Clone, Debug, Default, Serialize)]
pub struct StorageStats {
    pub downloads_bytes: u64,
    pub downloads_files: usize,
    pub partial_bytes: u64,
    pub partial_files: usize,
}

fn dir_usage(dir: &Path, skip_name: Option<&str>) -> (u64, usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return (0, 0) };
    let mut bytes = 0u64;
    let mut count = 0usize;
    for e in rd.flatten() {
        let name = e.file_name();
        if skip_name.is_some_and(|s| name == s) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let (b, c) = dir_usage(&e.path(), None);
            bytes = bytes.saturating_add(b);
            count += c;
        } else if ft.is_file() {
            if let Ok(m) = e.metadata() {
                bytes = bytes.saturating_add(m.len());
                count += 1;
            }
        }
    }
    (bytes, count)
}

fn partial_usage(swarm_dir: &Path) -> (u64, usize) {
    let parts_dir = swarm_dir.join("parts");
    let mut partial_bytes = 0u64;
    let mut partial_files = 0usize;
    if let Ok(rd) = std::fs::read_dir(&parts_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".part") {
                if let Ok(m) = e.metadata() {
                    partial_bytes = partial_bytes.saturating_add(m.len());
                    partial_files += 1;
                }
            }
        }
    }
    (partial_bytes, partial_files)
}

pub fn storage_stats(downloads_dir: &Path, swarm_dir: &Path) -> StorageStats {
    let (downloads_bytes, downloads_files) = dir_usage(downloads_dir, Some(".swarm"));
    let (partial_bytes, partial_files) = partial_usage(swarm_dir);
    StorageStats { downloads_bytes, downloads_files, partial_bytes, partial_files }
}

/// Safe storage scan: walks `<data_dir>/downloads` when using the default folder,
/// or sums KittyConnect's tracked seed files when the user pointed Downloads at a
/// custom directory (so choosing e.g. `D:\Games` doesn't recursively walk the drive).
pub fn storage_stats_for_inbox(
    downloads_dir: &Path,
    swarm_dir: &Path,
    is_custom_inbox: bool,
    index: &SwarmIndex,
) -> StorageStats {
    let (downloads_bytes, downloads_files) = if is_custom_inbox {
        index.tracked_files_usage()
    } else {
        dir_usage(downloads_dir, Some(".swarm"))
    };
    let (partial_bytes, partial_files) = partial_usage(swarm_dir);
    StorageStats { downloads_bytes, downloads_files, partial_bytes, partial_files }
}

/// Deletes leftover `.part` and `.part.json` files not belonging to `active_swarms`.
pub fn clear_unfinished_parts(swarm_dir: &Path, active_swarms: &HashSet<String>) -> usize {
    let parts_dir = swarm_dir.join("parts");
    let Ok(rd) = std::fs::read_dir(&parts_dir) else { return 0 };
    let mut removed = 0usize;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let stem = name
            .strip_suffix(".part.json")
            .or_else(|| name.strip_suffix(".part.json.tmp"))
            .or_else(|| name.strip_suffix(".part"));
        if let Some(id) = stem {
            if !active_swarms.contains(id) {
                if std::fs::remove_file(e.path()).is_ok() && name.ends_with(".part") {
                    removed += 1;
                }
            }
        }
    }
    removed
}

// ------------------------------------------------------ Swarm announcements

/// Compact summary advertised to the Hub tracker for one file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub name: String,
    pub size: u64,
    #[serde(rename = "chunkSize")]
    pub chunk_size: u64,
    pub have: usize,
    pub total: usize,
    pub complete: bool,
    pub origin: bool,
}

/// One remote hub peer advertising chunks for a swarm.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HubSwarmPeer {
    pub from: u64,
    pub name: String,
    pub code: String,
    pub path: String,
    pub have: usize,
    pub total: usize,
    pub complete: bool,
    pub origin: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HubSwarmInfo {
    pub id: String,
    pub name: String,
    pub size: u64,
    #[serde(rename = "chunkSize")]
    pub chunk_size: u64,
    pub peers: Vec<HubSwarmPeer>,
}

// --------------------------------------------------------- Upload tracking

const UPLOAD_PEER_TTL: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, Default)]
pub struct SwarmUploadStat {
    pub uploaded_bytes: u64,
    pub active_peers: usize,
    pub bps: f64,
    pub peer_names: Vec<String>,
}

struct UploadMeter {
    at: Instant,
    bytes_in_window: u64,
    bps: f64,
    total_uploaded: u64,
    active_conns: usize,
    active_peers: HashMap<String, usize>,
    recent_peers: HashMap<String, Instant>,
}

impl UploadMeter {
    fn new() -> UploadMeter {
        UploadMeter {
            at: Instant::now(),
            bytes_in_window: 0,
            bps: 0.0,
            total_uploaded: 0,
            active_conns: 0,
            active_peers: HashMap::new(),
            recent_peers: HashMap::new(),
        }
    }

    fn note_start(&mut self, peer_name: &str) {
        self.active_conns += 1;
        if !peer_name.is_empty() {
            *self.active_peers.entry(peer_name.to_string()).or_insert(0) += 1;
            self.recent_peers.insert(peer_name.to_string(), Instant::now());
        }
    }

    fn record(&mut self, n: u64, peer_name: &str) {
        self.total_uploaded = self.total_uploaded.saturating_add(n);
        self.bytes_in_window = self.bytes_in_window.saturating_add(n);
        if !peer_name.is_empty() {
            self.recent_peers.insert(peer_name.to_string(), Instant::now());
        }
        let dt = self.at.elapsed().as_secs_f64();
        if dt >= 0.4 {
            let rate = self.bytes_in_window as f64 / dt;
            self.bps = if self.bps == 0.0 { rate } else { self.bps * 0.5 + rate * 0.5 };
            self.bytes_in_window = 0;
            self.at = Instant::now();
        }
    }

    fn note_end(&mut self, peer_name: &str) {
        self.active_conns = self.active_conns.saturating_sub(1);
        if !peer_name.is_empty() {
            if let Some(c) = self.active_peers.get_mut(peer_name) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    self.active_peers.remove(peer_name);
                }
            }
            self.recent_peers.insert(peer_name.to_string(), Instant::now());
        }
    }

    fn current_bps(&mut self) -> f64 {
        let dt = self.at.elapsed().as_secs_f64();
        if dt > 2.5 && self.bytes_in_window == 0 {
            self.bps = 0.0;
        } else if dt >= 0.4 && self.bytes_in_window > 0 {
            let rate = self.bytes_in_window as f64 / dt;
            self.bps = if self.bps == 0.0 { rate } else { self.bps * 0.5 + rate * 0.5 };
            self.bytes_in_window = 0;
            self.at = Instant::now();
        }
        self.bps
    }

    fn current_peer_names(&mut self) -> Vec<String> {
        let now = Instant::now();
        self.recent_peers
            .retain(|k, t| self.active_peers.contains_key(k) || now.duration_since(*t) <= UPLOAD_PEER_TTL);
        let mut names: Vec<String> = self
            .active_peers
            .keys()
            .chain(self.recent_peers.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        names.sort_by_key(|n| n.to_ascii_lowercase());
        names
    }
}

// ------------------------------------------------------ Local Swarm Sources

/// Counts active `SwarmServer` file readers on an in-progress `.part` file so
/// `download_swarm` can wait for open handles to close before renaming on Windows.
pub type PartReaders = Arc<(Mutex<usize>, Condvar)>;

struct PartReadGuard(PartReaders);

impl PartReadGuard {
    fn acquire(r: &PartReaders) -> PartReadGuard {
        let mut n = r.0.lock().unwrap();
        *n += 1;
        PartReadGuard(r.clone())
    }
}

impl Drop for PartReadGuard {
    fn drop(&mut self) {
        let mut n = self.0 .0.lock().unwrap();
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.0 .1.notify_all();
        }
    }
}

pub struct ActivePartSource {
    pub swarm_id: String,
    pub hub_id: String,
    pub name: String,
    pub size: u64,
    pub chunk_size: u64,
    pub part_path: PathBuf,
    pub bits: Arc<Mutex<BitSet>>,
    pub manifest: Manifest,
    pub readers: PartReaders,
}

#[derive(Clone)]
pub struct OriginSource {
    pub swarm_id: String,
    pub hub_id: String,
    pub name: String,
    pub size: u64,
    pub chunk_size: u64,
    pub path: PathBuf,
    /// When `Some`, this origin is an entry inside the `.zip` archive at `path`.
    pub zip_entry: Option<String>,
    pub mtime_nanos: u128,
    pub manifest: Manifest,
    /// True if registered by `ShareHost` (Send Files), false for VOIP chat attachments.
    pub from_share: bool,
}

/// Shared registry of everything this client can currently upload to peers in
/// the active Hub: in-progress `.part` downloads, completed files tracked in
/// [`SwarmIndex`], and original files we are sharing (`ShareHost` / VOIP room).
pub struct SwarmRegistry {
    index: Arc<SwarmIndex>,
    active_hub: Mutex<Option<String>>,
    active_parts: Mutex<HashMap<String, ActivePartSource>>,
    origins: Mutex<HashMap<String, OriginSource>>,
    uploads: Mutex<HashMap<String, UploadMeter>>,
    global_upload: Mutex<UploadMeter>,
}

enum ResolvedSource {
    Partial {
        path: PathBuf,
        size: u64,
        chunk_size: u64,
        bits: Arc<Mutex<BitSet>>,
        manifest: Manifest,
        _guard: PartReadGuard,
    },
    Complete {
        path: PathBuf,
        zip_entry: Option<String>,
        size: u64,
        chunk_size: u64,
        mtime_nanos: u128,
        manifest: Option<Manifest>,
        indexed_hub: Option<String>,
    },
}

impl SwarmRegistry {
    pub fn new(index: Arc<SwarmIndex>) -> Arc<SwarmRegistry> {
        Arc::new(SwarmRegistry {
            index,
            active_hub: Mutex::new(None),
            active_parts: Mutex::new(HashMap::new()),
            origins: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            global_upload: Mutex::new(UploadMeter::new()),
        })
    }

    pub fn index(&self) -> &Arc<SwarmIndex> {
        &self.index
    }

    pub fn set_active_hub(&self, hub_id: Option<String>) {
        let mut cur = self.active_hub.lock().unwrap();
        if *cur != hub_id {
            *cur = hub_id.clone();
            if hub_id.is_none() {
                self.origins.lock().unwrap().clear();
            }
        }
    }

    pub fn register_part(&self, src: ActivePartSource) {
        save_manifest_disk(self.index.swarm_dir(), &src.manifest);
        self.active_parts.lock().unwrap().insert(src.swarm_id.clone(), src);
    }

    /// Unregisters an active `.part` source and returns its reader counter so the
    /// caller can wait for any in-flight `SwarmServer` reads to close their handle.
    pub fn unregister_part(&self, swarm_id: &str) -> Option<PartReaders> {
        self.active_parts.lock().unwrap().remove(swarm_id).map(|p| p.readers)
    }

    pub fn active_part_ids(&self) -> HashSet<String> {
        self.active_parts.lock().unwrap().keys().cloned().collect()
    }

    pub fn register_origin(&self, src: OriginSource) {
        save_manifest_disk(self.index.swarm_dir(), &src.manifest);
        self.origins.lock().unwrap().insert(src.swarm_id.clone(), src);
    }

    /// Drops `ShareHost` origins that are no longer in `live_ids` (or all of them
    /// when `live_ids` is empty because sharing stopped), preserving VOIP origins.
    pub fn retain_share_origins(&self, live_ids: &HashSet<String>) {
        self.origins.lock().unwrap().retain(|sid, o| !o.from_share || live_ids.contains(sid));
    }

    pub fn clear_origins(&self) {
        self.origins.lock().unwrap().clear();
    }

    /// Lists all active announcements we should publish to `hub_id`.
    pub fn announcements_for_hub(&self, hub_id: &str) -> Vec<Announcement> {
        if !swarm_enabled() {
            return Vec::new();
        }
        let mut by_id: HashMap<String, Announcement> = HashMap::new();

        // 1. Original shares we are hosting in this hub.
        for o in self.origins.lock().unwrap().values() {
            if o.hub_id == hub_id {
                let total = o.manifest.num_pieces();
                by_id.insert(
                    o.swarm_id.clone(),
                    Announcement {
                        id: o.swarm_id.clone(),
                        name: o.name.clone(),
                        size: o.size,
                        chunk_size: o.chunk_size,
                        have: total,
                        total,
                        complete: true,
                        origin: true,
                    },
                );
            }
        }

        // 2. Completed downloads tracked in persistent index (if seed_after is on and not paused).
        if seed_after() {
            for rec in self.index.for_hub(hub_id) {
                if rec.paused || by_id.contains_key(&rec.swarm_id) {
                    continue;
                }
                let total = if rec.size == 0 { 1 } else { rec.size.div_ceil(rec.chunk_size.max(1)) as usize };
                by_id.insert(
                    rec.swarm_id.clone(),
                    Announcement {
                        id: rec.swarm_id,
                        name: rec.name,
                        size: rec.size,
                        chunk_size: rec.chunk_size,
                        have: total,
                        total,
                        complete: true,
                        origin: false,
                    },
                );
            }
        }

        // 3. In-progress downloads with at least 1 verified chunk!
        for p in self.active_parts.lock().unwrap().values() {
            if p.hub_id != hub_id || by_id.contains_key(&p.swarm_id) {
                continue;
            }
            let bs = p.bits.lock().unwrap();
            let have = bs.count_ones();
            let total = bs.len();
            if have == 0 {
                continue;
            }
            by_id.insert(
                p.swarm_id.clone(),
                Announcement {
                    id: p.swarm_id.clone(),
                    name: p.name.clone(),
                    size: p.size,
                    chunk_size: p.chunk_size,
                    have,
                    total,
                    complete: have == total,
                    origin: false,
                },
            );
        }

        let mut list: Vec<Announcement> = by_id.into_values().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list.truncate(64);
        list
    }

    pub fn upload_stat(&self, swarm_id: &str) -> SwarmUploadStat {
        let mut map = self.uploads.lock().unwrap();
        match map.get_mut(swarm_id) {
            Some(m) => SwarmUploadStat {
                uploaded_bytes: m.total_uploaded,
                active_peers: m.active_conns,
                bps: m.current_bps(),
                peer_names: m.current_peer_names(),
            },
            None => SwarmUploadStat::default(),
        }
    }

    pub fn global_upload_stat(&self) -> SwarmUploadStat {
        let mut m = self.global_upload.lock().unwrap();
        SwarmUploadStat {
            uploaded_bytes: m.total_uploaded,
            active_peers: m.active_conns,
            bps: m.current_bps(),
            peer_names: m.current_peer_names(),
        }
    }

    fn note_upload_start(&self, swarm_id: &str, peer_name: &str) {
        self.global_upload.lock().unwrap().note_start(peer_name);
        let mut map = self.uploads.lock().unwrap();
        map.entry(swarm_id.to_string()).or_insert_with(UploadMeter::new).note_start(peer_name);
    }

    fn note_upload_bytes(&self, swarm_id: &str, n: u64, peer_name: &str) {
        self.global_upload.lock().unwrap().record(n, peer_name);
        let mut map = self.uploads.lock().unwrap();
        map.entry(swarm_id.to_string()).or_insert_with(UploadMeter::new).record(n, peer_name);
    }

    fn note_upload_end(&self, swarm_id: &str, peer_name: &str) {
        self.global_upload.lock().unwrap().note_end(peer_name);
        let mut map = self.uploads.lock().unwrap();
        if let Some(m) = map.get_mut(swarm_id) {
            m.note_end(peer_name);
        }
    }

    fn resolve(&self, swarm_id: &str) -> Option<ResolvedSource> {
        if !swarm_enabled() || !is_swarm_id(swarm_id) {
            return None;
        }
        let hub_id = self.active_hub.lock().unwrap().clone()?;

        // Same priority order as `announcements_for_hub`:
        // 1. Origin share in this hub (complete file)
        if let Some(o) = self.origins.lock().unwrap().get(swarm_id) {
            if o.hub_id == hub_id {
                return Some(ResolvedSource::Complete {
                    path: o.path.clone(),
                    zip_entry: o.zip_entry.clone(),
                    size: o.size,
                    chunk_size: o.chunk_size,
                    mtime_nanos: o.mtime_nanos,
                    manifest: Some(o.manifest.clone()),
                    indexed_hub: None,
                });
            }
        }

        // 2. Completed indexed download in this hub
        if seed_after() {
            let recs = self.index.for_hub(&hub_id);
            if let Some(r) = recs.into_iter().find(|r| r.swarm_id == swarm_id && !r.paused) {
                let manifest = load_manifest_disk(self.index.swarm_dir(), swarm_id);
                return Some(ResolvedSource::Complete {
                    path: r.path,
                    zip_entry: None,
                    size: r.size,
                    chunk_size: r.chunk_size,
                    mtime_nanos: r.mtime_nanos,
                    manifest,
                    indexed_hub: Some(hub_id),
                });
            }
        }

        // 3. Active partial download (acquires reader guard before releasing lock)
        if let Some(p) = self.active_parts.lock().unwrap().get(swarm_id) {
            if p.hub_id == hub_id {
                let guard = PartReadGuard::acquire(&p.readers);
                return Some(ResolvedSource::Partial {
                    path: p.part_path.clone(),
                    size: p.size,
                    chunk_size: p.chunk_size,
                    bits: p.bits.clone(),
                    manifest: p.manifest.clone(),
                    _guard: guard,
                });
            }
        }

        None
    }
}

// ------------------------------------------------------------ SwarmServer

/// Single local TCP server per app serving all hub-scoped swarm chunks (both
/// in-progress `.part` files and completed downloads in `data/downloads`).
pub struct SwarmServer {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl SwarmServer {
    pub fn start(registry: Arc<SwarmRegistry>) -> Result<SwarmServer, String> {
        let (v4, v6) = crate::loopback::listen().map_err(|e| format!("Couldn't start swarm server: {e}"))?;
        let port = v4.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let active_conns = Arc::new(AtomicUsize::new(0));
        for listener in std::iter::once(v4).chain(v6) {
            let (reg, stop, active) = (registry.clone(), stop.clone(), active_conns.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    if active.load(Ordering::Relaxed) >= MAX_SWARM_CONNS {
                        let _ = stream.shutdown(Shutdown::Both);
                        continue;
                    }
                    active.fetch_add(1, Ordering::Relaxed);
                    let (reg, stop, active) = (reg.clone(), stop.clone(), active.clone());
                    std::thread::spawn(move || {
                        let _ = serve_swarm_conn(stream, reg, stop);
                        active.fetch_sub(1, Ordering::Relaxed);
                    });
                }
            });
        }
        Ok(SwarmServer { port, stop })
    }
}

impl Drop for SwarmServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let wake = Duration::from_millis(200);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), wake);
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv6Addr::LOCALHOST, self.port)), wake);
    }
}

#[derive(Deserialize)]
struct SwarmReq {
    op: String,
    #[serde(default)]
    swarm: String,
    #[serde(default)]
    idx: usize,
    #[serde(default)]
    name: String,
}

fn serve_swarm_conn(stream: TcpStream, registry: Arc<SwarmRegistry>, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(SERVER_READ_TIMEOUT)).ok();
    stream.set_write_timeout(Some(SERVER_WRITE_TIMEOUT)).ok();

    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::with_capacity(8192, stream);
    let mut buf = vec![0u8; STREAM_SLICE];

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let line = match read_line_bounded(&mut reader, MAX_REQ_LINE) {
            Ok(l) if !l.is_empty() => l,
            _ => break,
        };
        let Ok(req) = serde_json::from_str::<SwarmReq>(&line) else {
            break;
        };

        match req.op.as_str() {
            "swarm.ping" | "ping" => {
                write_json(&mut writer, &json!({ "pong": true, "v": SWARM_PROTO }))?;
                writer.flush()?;
            }
            "swarm.bits" => {
                let Some(src) = registry.resolve(&req.swarm) else {
                    write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                    writer.flush()?;
                    continue;
                };
                let reply = match src {
                    ResolvedSource::Complete { size, chunk_size, .. } => {
                        let total = if size == 0 { 1 } else { size.div_ceil(chunk_size.max(1)) as usize };
                        json!({ "ok": true, "complete": true, "total": total, "have": total })
                    }
                    ResolvedSource::Partial { bits, .. } => {
                        let bs = bits.lock().unwrap();
                        let have = bs.count_ones();
                        let total = bs.len();
                        if have == total {
                            json!({ "ok": true, "complete": true, "total": total, "have": total })
                        } else {
                            json!({ "ok": true, "complete": false, "total": total, "have": have, "bits": bs.to_base64() })
                        }
                    }
                };
                write_json(&mut writer, &reply)?;
                writer.flush()?;
            }
            "swarm.manifest" => {
                let Some(src) = registry.resolve(&req.swarm) else {
                    write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                    writer.flush()?;
                    continue;
                };
                let manifest = match src {
                    ResolvedSource::Partial { manifest, .. } => Some(manifest),
                    ResolvedSource::Complete { manifest: Some(m), .. } => Some(m),
                    ResolvedSource::Complete { path, .. } => {
                        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        let built = get_or_build_manifest(&path, &name, &stop).ok().filter(|m| m.swarm_id == req.swarm);
                        if let Some(ref m) = built {
                            save_manifest_disk(registry.index.swarm_dir(), m);
                        }
                        built
                    }
                };
                match manifest {
                    Some(m) => {
                        write_json(&mut writer, &json!({ "ok": true, "manifest": m }))?;
                    }
                    None => {
                        write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                    }
                }
                writer.flush()?;
            }
            "swarm.chunk" => {
                let Some(src) = registry.resolve(&req.swarm) else {
                    write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                    writer.flush()?;
                    continue;
                };
                let (path, zip_entry, size, chunk_size, expected_mtime, indexed_hub, part_guard) = match src {
                    ResolvedSource::Partial { path, size, chunk_size, bits, _guard, .. } => {
                        let has = bits.lock().unwrap().get(req.idx);
                        if !has {
                            write_json(&mut writer, &json!({ "ok": false, "noChunk": true }))?;
                            writer.flush()?;
                            continue;
                        }
                        (path, None, size, chunk_size, None, None, Some(_guard))
                    }
                    ResolvedSource::Complete { path, zip_entry, size, chunk_size, mtime_nanos, indexed_hub, .. } => {
                        let total_chunks = if size == 0 { 1 } else { size.div_ceil(chunk_size.max(1)) as usize };
                        if req.idx >= total_chunks {
                            write_json(&mut writer, &json!({ "ok": false, "noChunk": true }))?;
                            writer.flush()?;
                            continue;
                        }
                        (path, zip_entry, size, chunk_size, Some(mtime_nanos), indexed_hub, None)
                    }
                };

                let open_path = if let Some(ref zentry) = zip_entry {
                    if let Some(exp_m) = expected_mtime {
                        let ok_zip = std::fs::metadata(&path).ok().is_some_and(|m| mtime_nanos(&m) == exp_m);
                        if !ok_zip {
                            write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                            writer.flush()?;
                            continue;
                        }
                    }
                    match crate::pack::materialize_zip_entry(&path, zentry) {
                        Ok(p) => p,
                        Err(_) => {
                            write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                            writer.flush()?;
                            continue;
                        }
                    }
                } else {
                    path.clone()
                };

                let mut file = match File::open(&open_path) {
                    Ok(f) => f,
                    Err(_) => {
                        if let Some(hub) = indexed_hub {
                            registry.index.remove(&hub, &req.swarm);
                        }
                        write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                        writer.flush()?;
                        continue;
                    }
                };
                if zip_entry.is_some() {
                    if !file.metadata().ok().is_some_and(|m| m.len() == size) {
                        write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                        writer.flush()?;
                        continue;
                    }
                } else if let Some(exp_m) = expected_mtime {
                    let ok_meta = file.metadata().ok().is_some_and(|m| m.len() == size && mtime_nanos(&m) == exp_m);
                    if !ok_meta {
                        if let Some(hub) = indexed_hub {
                            registry.index.remove(&hub, &req.swarm);
                        }
                        write_json(&mut writer, &json!({ "ok": false, "missing": true }))?;
                        writer.flush()?;
                        continue;
                    }
                }
                let (offset, len) = chunk_bounds(req.idx, chunk_size, size);
                if file.seek(SeekFrom::Start(offset)).is_err() {
                    write_json(&mut writer, &json!({ "ok": false, "error": "seek failed" }))?;
                    writer.flush()?;
                    continue;
                }

                let peer_name = crate::peers::clean_name(&req.name);
                write_json(&mut writer, &json!({ "ok": true, "idx": req.idx, "len": len }))?;
                registry.note_upload_start(&req.swarm, &peer_name);
                let mut sent = 0u64;
                let mut aborted = false;
                while sent < len {
                    if stop.load(Ordering::Relaxed) || !swarm_enabled() {
                        aborted = true;
                        break;
                    }
                    let want = buf.len().min((len - sent) as usize);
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
                    throttle_upload(n, &stop);
                    if writer.write_all(&buf[..n]).is_err() {
                        aborted = true;
                        break;
                    }
                    sent += n as u64;
                    registry.note_upload_bytes(&req.swarm, n as u64, &peer_name);
                }
                // Close file handle before releasing part_guard so Windows rename can proceed.
                drop(file);
                drop(part_guard);
                registry.note_upload_end(&req.swarm, &peer_name);
                if aborted || writer.flush().is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    Ok(())
}

// --------------------------------------------------- Manifest client fetchers

/// Fetches and verifies a manifest from a `share::Server` (by `file_id`).
#[allow(dead_code)]
pub fn fetch_manifest_from_share(port: u16, file_id: u64) -> Result<(Manifest, String), String> {
    let cancel = AtomicBool::new(false);
    let sockets = Mutex::new(Vec::new());
    fetch_manifest_from_share_cancellable(port, file_id, &cancel, &sockets)
}

/// Fetches and verifies a manifest from a `share::Server`, registering the socket
/// in `sockets` so a user cancel interrupts a long initial hash immediately.
pub fn fetch_manifest_from_share_cancellable(
    port: u16,
    file_id: u64,
    cancel: &AtomicBool,
    sockets: &Mutex<Vec<TcpStream>>,
) -> Result<(Manifest, String), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled.".into());
    }
    let mut s = TcpStream::connect_timeout(&local(port), CLIENT_CONNECT_TIMEOUT)
        .map_err(|e| format!("Couldn't connect for manifest: {e}"))?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
    if let Ok(c) = s.try_clone() {
        sockets.lock().unwrap().push(c);
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = s.shutdown(Shutdown::Both);
        return Err("Cancelled.".into());
    }
    write_json(&mut s, &json!({ "op": "manifest", "id": file_id })).map_err(|e| e.to_string())?;
    s.flush().ok();
    let mut r = BufReader::new(s);
    let line = read_line_bounded(&mut r, MAX_MANIFEST_LINE).map_err(|e| e.to_string())?;
    sockets.lock().unwrap().clear();
    if line.trim().is_empty() {
        return Err("No manifest reply.".into());
    }
    let v: Value = serde_json::from_str(&line).map_err(|_| "Bad manifest reply.".to_string())?;
    if v["ok"] != true {
        return Err(v["error"].as_str().unwrap_or("Manifest unavailable.").to_string());
    }
    let ver = v["ver"].as_str().unwrap_or_default().to_string();
    let m: Manifest = serde_json::from_value(v["manifest"].clone()).map_err(|_| "Bad manifest.".to_string())?;
    if !m.verify() {
        return Err("Manifest failed integrity check.".into());
    }
    Ok((m, ver))
}

/// Fetches and verifies a manifest from a swarm peer, checking `m.swarm_id == expected_id`.
pub fn fetch_manifest_from_peer(port: u16, expected_id: &str) -> Result<Manifest, String> {
    let mut s = TcpStream::connect_timeout(&local(port), CLIENT_CONNECT_TIMEOUT)
        .map_err(|e| format!("Couldn't connect to swarm peer: {e}"))?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(30))).ok();
    s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
    write_json(&mut s, &json!({ "op": "swarm.manifest", "swarm": expected_id })).map_err(|e| e.to_string())?;
    s.flush().ok();
    let mut r = BufReader::new(s);
    let line = read_line_bounded(&mut r, MAX_MANIFEST_LINE).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "Bad manifest reply.".to_string())?;
    if v["ok"] != true {
        return Err("Peer didn't have the manifest.".into());
    }
    let m: Manifest = serde_json::from_value(v["manifest"].clone()).map_err(|_| "Bad manifest.".to_string())?;
    if !m.verify() || m.swarm_id != expected_id {
        return Err("Peer manifest failed hash check.".into());
    }
    Ok(m)
}

// -------------------------------------------------- Multi-Peer Swarm Engine

/// A reachable peer endpoint for pulling swarm chunks (either the original
/// `share::Server` or another hub member's `SwarmServer`).
#[derive(Clone, Debug)]
pub struct PeerEndpoint {
    pub key: String,
    pub name: String,
    pub port: u16,
    pub direct: bool,
    pub complete: bool,
    pub kind: PeerKind,
}

#[derive(Clone, Debug)]
pub enum PeerKind {
    /// Original `share::Server` (uses v2 `op: "chunk"` with `file_id`, `xfer`, `ver`).
    ShareOrigin { file_id: u64, ver: String, xfer: u64, peer_id: u64 },
    /// Hub swarm peer running `SwarmServer` (uses `op: "swarm.chunk"` / `op: "swarm.bits"`).
    SwarmPeer,
}

/// Live peer provider shared between `App` (which manages hub peer tunnels) and
/// an active [`download_swarm`] call.
pub type PeerList = Arc<Mutex<Vec<PeerEndpoint>>>;

#[derive(Clone, Debug)]
pub struct SwarmProgress {
    pub done: u64,
    pub total: u64,
    pub reused_bytes: u64,
    pub conns: usize,
    pub peers: usize,
    pub direct_peers: usize,
    pub peer_names: Vec<String>,
    pub retrying: bool,
    pub wait: u64,
    pub reason: String,
    pub need_reconnect: bool,
}

pub struct SwarmDownloadOutcome {
    pub result: Result<PathBuf, String>,
    pub cancelled: bool,
    pub host_stopped: bool,
    pub swarm_id: String,
}

#[derive(Serialize, Deserialize)]
struct SwarmPartInfo {
    v: u8,
    swarm_id: String,
    name: String,
    size: u64,
    chunk_size: u64,
    done_bits: String,
}

fn save_swarm_part_info(path: &Path, info: &SwarmPartInfo) {
    if let Ok(bytes) = serde_json::to_vec(info) {
        atomic_write(path, &bytes);
    }
}

struct PeerState {
    endpoint: PeerEndpoint,
    bits: Option<BitSet>,
    bits_at: Instant,
    bits_fetching: bool,
    bps: f64,
    active_workers: usize,
    last_delivered: Option<Instant>,
    failures: u32,
    backoff_until: Option<Instant>,
    banned: bool,
    stopped: bool,
}

impl PeerState {
    fn new(ep: PeerEndpoint, n_chunks: usize) -> PeerState {
        let bits = ep.complete.then(|| BitSet::full(n_chunks));
        PeerState {
            endpoint: ep,
            bits,
            bits_at: Instant::now() - BITFIELD_REFRESH,
            bits_fetching: false,
            // Optimistic starting score so newly discovered peers get tried quickly.
            bps: 8.0 * 1024.0 * 1024.0,
            active_workers: 0,
            last_delivered: None,
            failures: 0,
            backoff_until: None,
            banned: false,
            stopped: false,
        }
    }

    fn available(&self, now: Instant) -> bool {
        !self.banned && !self.stopped && self.backoff_until.is_none_or(|t| now >= t)
    }

    fn has_chunk(&self, idx: usize) -> bool {
        self.endpoint.complete || self.bits.as_ref().is_some_and(|b| b.get(idx))
    }

    fn score(&self) -> f64 {
        let direct_bonus = if self.endpoint.direct { 1.4 } else { 1.0 };
        let load = 1.0 + (self.active_workers as f64) * 0.55;
        let fail_penalty = 1.0 / (1.0 + self.failures as f64);
        (self.bps.max(64.0 * 1024.0) * direct_bonus * fail_penalty) / load
    }
}

#[derive(Clone)]
enum SwarmFatal {
    CancelledByUs,
    CancelledByHost(String),
    HostStopped(String),
    Fatal(String),
}

struct SwarmDlState {
    bits: Arc<Mutex<BitSet>>,
    /// Chunk index -> set of peer keys currently pulling it (allows endgame racing).
    in_flight: HashMap<usize, HashSet<String>>,
    inflight_bytes: HashMap<(usize, String), u64>,
    peers: HashMap<String, PeerState>,
    verified_bytes: u64,
    active_conns: usize,
    retrying_workers: usize,
    next_wait: u64,
    last_err: String,
    retry_started: Option<Instant>,
    last_progress_at: Instant,
    last_save: Instant,
    dirty_info: bool,
    fatal: Option<SwarmFatal>,
    n_chunks: usize,
    chunk_size: u64,
    total: u64,
}

impl SwarmDlState {
    fn sync_peers(&mut self, eps: &[PeerEndpoint]) {
        let live_keys: HashSet<&str> = eps.iter().map(|e| e.key.as_str()).collect();
        self.peers.retain(|k, p| live_keys.contains(k.as_str()) || p.active_workers > 0);
        for ep in eps {
            if let Some(p) = self.peers.get_mut(&ep.key) {
                let port_changed = p.endpoint.port != ep.port;
                p.endpoint.port = ep.port;
                p.endpoint.direct = ep.direct;
                if !ep.name.is_empty() {
                    p.endpoint.name = ep.name.clone();
                }
                if port_changed {
                    p.endpoint.kind = ep.kind.clone();
                    p.stopped = false;
                    p.failures = 0;
                    p.backoff_until = None;
                    p.bits_fetching = false;
                    if !ep.complete {
                        p.bits_at = Instant::now() - BITFIELD_REFRESH;
                    }
                }
                if ep.complete && !p.endpoint.complete {
                    p.endpoint.complete = true;
                    p.bits = Some(BitSet::full(self.n_chunks));
                }
            } else {
                self.peers.insert(ep.key.clone(), PeerState::new(ep.clone(), self.n_chunks));
            }
        }
    }

    fn all_done(&self) -> bool {
        self.bits.lock().unwrap().is_complete()
    }

    fn done_bytes(&self) -> u64 {
        let mut by_chunk: HashMap<usize, u64> = HashMap::new();
        for ((idx, _), &b) in &self.inflight_bytes {
            let e = by_chunk.entry(*idx).or_insert(0);
            *e = (*e).max(b);
        }
        let inflight: u64 = by_chunk.values().sum();
        self.verified_bytes.saturating_add(inflight).min(self.total)
    }

    fn healthy_peer_counts(&self, now: Instant) -> (usize, usize) {
        let mut total = 0usize;
        let mut direct = 0usize;
        for p in self.peers.values() {
            if p.available(now) {
                total += 1;
                if p.endpoint.direct {
                    direct += 1;
                }
            }
        }
        (total, direct)
    }

    fn active_peer_names(&self, now: Instant) -> Vec<String> {
        let collect_names = |iter: Vec<&str>| -> Vec<String> {
            let mut seen: HashSet<String> = HashSet::new();
            let mut out: Vec<String> = Vec::new();
            for raw in iter {
                let cleaned = crate::peers::clean_name(raw);
                if cleaned.is_empty() {
                    continue;
                }
                if seen.insert(cleaned.to_ascii_lowercase()) {
                    out.push(cleaned);
                }
            }
            out.sort_by_key(|n| n.to_ascii_lowercase());
            out
        };

        let active: Vec<&str> = self
            .peers
            .values()
            .filter(|p| {
                !p.banned
                    && !p.stopped
                    && (p.active_workers > 0
                        || p.last_delivered.is_some_and(|t| now.duration_since(t) <= UPLOAD_PEER_TTL))
            })
            .map(|p| p.endpoint.name.as_str())
            .collect();
        let names = collect_names(active);
        if !names.is_empty() {
            return names;
        }
        let fallback: Vec<&str> = self
            .peers
            .values()
            .filter(|p| p.available(now))
            .map(|p| p.endpoint.name.as_str())
            .collect();
        collect_names(fallback)
    }

    fn snapshot_info(&self, swarm_id: &str, name: &str) -> SwarmPartInfo {
        SwarmPartInfo {
            v: SWARM_PROTO,
            swarm_id: swarm_id.to_string(),
            name: name.to_string(),
            size: self.total,
            chunk_size: self.chunk_size,
            done_bits: self.bits.lock().unwrap().to_base64(),
        }
    }

    /// Rarest-first + randomized tie-breaking piece selection, with endgame
    /// racing on the final 1–2 chunks when multiple peers are healthy.
    fn pick_work(&mut self, now: Instant) -> Option<(usize, PeerEndpoint)> {
        let bs = self.bits.lock().unwrap().clone();
        let avail_peers: Vec<&PeerState> = self.peers.values().filter(|p| p.available(now)).collect();
        if avail_peers.is_empty() {
            return None;
        }

        // First pass: find rarest uncompleted, non-in-flight chunks with >= 1 peer.
        let mut best_rarity = usize::MAX;
        let mut candidates: Vec<usize> = Vec::new();
        let mut remaining_unverified = 0usize;

        for idx in 0..self.n_chunks {
            if bs.get(idx) {
                continue;
            }
            remaining_unverified += 1;
            if self.in_flight.contains_key(&idx) {
                continue;
            }
            let rarity = avail_peers.iter().filter(|p| p.has_chunk(idx)).count();
            if rarity == 0 {
                continue;
            }
            if rarity < best_rarity {
                best_rarity = rarity;
                candidates.clear();
                candidates.push(idx);
            } else if rarity == best_rarity {
                candidates.push(idx);
            }
        }

        let chosen_idx = if !candidates.is_empty() {
            let pick = (rand_u64() as usize) % candidates.len();
            candidates[pick]
        } else if remaining_unverified <= 2 && avail_peers.len() > 1 {
            // Endgame mode: race one of the last <= 2 in-flight chunks on a different peer.
            let mut endgame_pair: Option<(usize, String)> = None;
            let mut best_score = -1.0f64;
            for (&idx, busy_peers) in &self.in_flight {
                if bs.get(idx) || busy_peers.len() >= 2 {
                    continue;
                }
                for p in &avail_peers {
                    if p.has_chunk(idx) && !busy_peers.contains(&p.endpoint.key) {
                        let sc = p.score();
                        if sc > best_score {
                            best_score = sc;
                            endgame_pair = Some((idx, p.endpoint.key.clone()));
                        }
                    }
                }
            }
            if let Some((idx, pkey)) = endgame_pair {
                let ep = self.peers.get(&pkey)?.endpoint.clone();
                if let Some(p) = self.peers.get_mut(&pkey) {
                    p.active_workers += 1;
                }
                self.in_flight.entry(idx).or_default().insert(pkey);
                return Some((idx, ep));
            }
            return None;
        } else {
            return None;
        };

        // Pick best-scoring peer that has `chosen_idx`.
        let best_key = avail_peers
            .iter()
            .filter(|p| p.has_chunk(chosen_idx))
            .max_by(|a, b| a.score().partial_cmp(&b.score()).unwrap_or(std::cmp::Ordering::Equal))
            .map(|p| p.endpoint.key.clone())?;

        let ep = self.peers.get(&best_key)?.endpoint.clone();
        if let Some(p) = self.peers.get_mut(&best_key) {
            p.active_workers += 1;
        }
        self.in_flight.entry(chosen_idx).or_default().insert(best_key);
        Some((chosen_idx, ep))
    }

    fn peer_needing_bitfield(&mut self, now: Instant) -> Option<(String, u16)> {
        for p in self.peers.values_mut() {
            if p.available(now)
                && !p.bits_fetching
                && matches!(p.endpoint.kind, PeerKind::SwarmPeer)
                && !p.endpoint.complete
                && (p.bits.is_none() || now.duration_since(p.bits_at) >= BITFIELD_REFRESH)
            {
                p.bits_fetching = true;
                return Some((p.endpoint.key.clone(), p.endpoint.port));
            }
        }
        None
    }
}

fn fetch_peer_bitfield(port: u16, swarm_id: &str, n_chunks: usize) -> Result<(bool, BitSet), String> {
    let mut s = TcpStream::connect_timeout(&local(port), Duration::from_secs(4))
        .map_err(|e| format!("Peer connect failed: {e}"))?;
    s.set_nodelay(true).ok();
    s.set_read_timeout(Some(Duration::from_secs(6))).ok();
    s.set_write_timeout(Some(Duration::from_secs(6))).ok();
    write_json(&mut s, &json!({ "op": "swarm.bits", "swarm": swarm_id })).map_err(|e| e.to_string())?;
    s.flush().ok();
    let mut r = BufReader::new(s);
    let line = read_line_bounded(&mut r, 256 * 1024).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "Bad bits reply".to_string())?;
    if v["ok"] != true {
        return Err("Peer missing swarm".into());
    }
    if v["complete"] == true {
        return Ok((true, BitSet::full(n_chunks)));
    }
    let b64 = v["bits"].as_str().ok_or_else(|| "Missing bits".to_string())?;
    let bs = BitSet::from_base64(b64, n_chunks).ok_or_else(|| "Invalid bitset".to_string())?;
    Ok((false, bs))
}

fn wait_part_readers(readers: &PartReaders) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut n = readers.0.lock().unwrap();
    while *n > 0 {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
        let (guard, _) = readers.1.wait_timeout(n, rem).unwrap();
        n = guard;
    }
}

fn finalize_file(part_path: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Couldn't create {}: {e}", parent.display()))?;
    }
    for attempt in 0..5 {
        match std::fs::rename(part_path, target) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(40 * (attempt + 1))),
            Err(_) => {
                std::fs::copy(part_path, target).map_err(|e| format!("Couldn't finish saving: {e}"))?;
                let _ = std::fs::remove_file(part_path);
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Runs a multi-peer, piece-verified swarm download into `<dest>/<rel>`,
/// storing `.part` files inside `<swarm_dir>/parts/` and simultaneously serving
/// verified chunks to other hub peers via `registry`!
#[allow(clippy::too_many_arguments)]
pub fn download_swarm(
    manifest: Manifest,
    dest_dir: &Path,
    rel_path: &Path,
    hub_id: Option<&str>,
    source_kind: &str,
    room_id: &str,
    registry: Option<Arc<SwarmRegistry>>,
    peers: PeerList,
    num_conns: usize,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    emit: &dyn Fn(SwarmProgress),
) -> SwarmDownloadOutcome {
    download_swarm_with_overwrite(
        manifest,
        dest_dir,
        rel_path,
        hub_id,
        source_kind,
        room_id,
        registry,
        peers,
        num_conns,
        false,
        job_cancel,
        session_cancel,
        sockets,
        wake,
        emit,
    )
}

/// Steam-style piece-level delta pre-seeding: scans an existing local file at
/// `existing_path` sequentially in `manifest.chunk_size` blocks, copies any
/// SHA-256-verified matching pieces (both in-place and relocated) directly into
/// `part_path`, and marks them verified in `bits` so only changed pieces are
/// downloaded over the network.
fn seed_part_from_existing_file(
    existing_path: &Path,
    part_path: &Path,
    manifest: &Manifest,
    bits: &mut BitSet,
    job_cancel: &AtomicBool,
    session_cancel: &AtomicBool,
) -> u64 {
    if existing_path == part_path {
        return 0;
    }
    let chunk_size = manifest.chunk_size;
    let total = manifest.size;
    let n_chunks = manifest.num_pieces();
    if chunk_size == 0 || chunk_size > MAX_CHUNK_LEN || n_chunks <= 1 || bits.is_complete() {
        return 0;
    }
    let Ok(mut src) = File::open(existing_path) else {
        return 0;
    };
    let Ok(mut dst) = OpenOptions::new().write(true).open(part_path) else {
        return 0;
    };

    // Map each still-missing piece SHA-256 hash to the target piece indices needing it.
    let mut needed: HashMap<&str, Vec<usize>> = HashMap::new();
    for i in 0..n_chunks {
        if !bits.get(i) {
            needed.entry(manifest.pieces[i].as_str()).or_default().push(i);
        }
    }
    if needed.is_empty() {
        return 0;
    }

    let last_idx = n_chunks - 1;
    let last_len = chunk_bounds(last_idx, chunk_size, total).1 as usize;
    let mut buf = vec![0u8; chunk_size as usize];
    let mut reused = 0u64;
    let mut old_idx = 0usize;

    let apply_slice = |slice: &[u8], dst: &mut File, bits: &mut BitSet, needed: &mut HashMap<&str, Vec<usize>>, reused: &mut u64| {
        let mut h = Sha256::new();
        h.update(slice);
        let digest = hex(&h.finalize());
        if let Some(targets) = needed.get_mut(digest.as_str()) {
            let mut remaining = Vec::new();
            for &ti in targets.iter() {
                if bits.get(ti) {
                    continue;
                }
                let (toff, tlen) = chunk_bounds(ti, chunk_size, total);
                if tlen != slice.len() as u64 {
                    remaining.push(ti);
                    continue;
                }
                if dst.seek(SeekFrom::Start(toff)).is_ok() && dst.write_all(slice).is_ok() {
                    bits.set(ti);
                    *reused = reused.saturating_add(tlen);
                } else {
                    remaining.push(ti);
                }
            }
            if remaining.is_empty() {
                needed.remove(digest.as_str());
            } else {
                *targets = remaining;
            }
        }
    };

    loop {
        if needed.is_empty() || job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut got = 0usize;
        while got < buf.len() {
            match src.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => return reused,
            }
        }
        if got == 0 {
            break;
        }
        apply_slice(&buf[..got], &mut dst, bits, &mut needed, &mut reused);
        // If the old file is larger than the new file, also check the truncated tail length at the final piece offset.
        if old_idx == last_idx && last_len > 0 && got > last_len && !bits.get(last_idx) {
            apply_slice(&buf[..last_len], &mut dst, bits, &mut needed, &mut reused);
        }
        old_idx += 1;
    }

    if reused > 0 {
        let _ = dst.flush();
    }
    reused
}

/// Same as [`download_swarm`], with `overwrite: true` replacing `<dest>/<rel>`
/// in place (for `version.kittyconnect` pack updates) instead of creating a
/// `(1)` duplicate.
#[allow(clippy::too_many_arguments)]
pub fn download_swarm_with_overwrite(
    manifest: Manifest,
    dest_dir: &Path,
    rel_path: &Path,
    hub_id: Option<&str>,
    source_kind: &str,
    room_id: &str,
    registry: Option<Arc<SwarmRegistry>>,
    peers: PeerList,
    num_conns: usize,
    overwrite: bool,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    emit: &dyn Fn(SwarmProgress),
) -> SwarmDownloadOutcome {
    let swarm_id = manifest.swarm_id.clone();
    if !manifest.verify() {
        return SwarmDownloadOutcome {
            result: Err("Invalid piece manifest.".into()),
            cancelled: false,
            host_stopped: false,
            swarm_id,
        };
    }

    let base_target = dest_dir.join(rel_path);
    let local_name = rel_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| manifest.name.clone());
    let swarm_dir = registry
        .as_ref()
        .map(|r| r.index().swarm_dir().to_path_buf())
        .unwrap_or_else(crate::portable::swarm_dir);

    // Fast path: if we already have this exact verified file in our index, copy/replace it immediately!
    if let Some(reg) = &registry {
        if let Some(existing) = reg.index().find_valid_file(&swarm_id) {
            let target = if existing.path == base_target {
                existing.path.clone()
            } else if overwrite {
                if let Some(p) = base_target.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                let tmp = base_target.with_file_name(format!(".{}.kc-copy.tmp", rand_u64()));
                if std::fs::copy(&existing.path, &tmp).is_ok() {
                    match crate::pack::replace_file_safely(&tmp, &base_target) {
                        Ok(()) => {
                            reg.index().remove_by_path(&base_target);
                            base_target.clone()
                        }
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp);
                            return SwarmDownloadOutcome { result: Err(e), cancelled: false, host_stopped: false, swarm_id };
                        }
                    }
                } else {
                    let _ = std::fs::remove_file(&tmp);
                    existing.path.clone()
                }
            } else {
                let target = crate::share::unique(&base_target);
                if let Some(p) = target.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                if std::fs::copy(&existing.path, &target).is_ok() {
                    target
                } else {
                    existing.path.clone()
                }
            };
            if let (Some(hid), Ok(meta)) = (hub_id, std::fs::metadata(&target)) {
                save_manifest_disk(&swarm_dir, &manifest);
                reg.index().upsert(SeedRecord {
                    swarm_id: swarm_id.clone(),
                    hub_id: hid.to_string(),
                    name: local_name.clone(),
                    size: manifest.size,
                    chunk_size: manifest.chunk_size,
                    path: target.clone(),
                    mtime_nanos: mtime_nanos(&meta),
                    source: source_kind.to_string(),
                    room_id: room_id.to_string(),
                    pack_key: None,
                    pack_rel: None,
                    paused: false,
                    added_at: now_secs(),
                });
            }
            emit(SwarmProgress {
                done: manifest.size,
                total: manifest.size,
                reused_bytes: manifest.size,
                conns: 1,
                peers: 1,
                direct_peers: 1,
                peer_names: Vec::new(),
                retrying: false,
                wait: 0,
                reason: String::new(),
                need_reconnect: false,
            });
            return SwarmDownloadOutcome { result: Ok(target), cancelled: false, host_stopped: false, swarm_id };
        }
    }

    let (part_path, info_path) = part_paths_swarm(&swarm_dir, &swarm_id);
    let n_chunks = manifest.num_pieces();
    let total = manifest.size;
    let chunk_size = manifest.chunk_size;

    let mut init_bits = BitSet::new(n_chunks);
    let mut keep = false;
    if crate::share::resume_on() {
        if let Some(saved) = std::fs::read(&info_path).ok().and_then(|b| serde_json::from_slice::<SwarmPartInfo>(&b).ok()) {
            if saved.v == SWARM_PROTO
                && saved.swarm_id == swarm_id
                && saved.size == total
                && saved.chunk_size == chunk_size
                && part_path.exists()
            {
                if let Some(b) = BitSet::from_base64(&saved.done_bits, n_chunks) {
                    init_bits = b;
                    keep = true;
                }
            }
        }
    }

    if let Err(e) = OpenOptions::new().create(true).write(true).truncate(!keep).open(&part_path) {
        return SwarmDownloadOutcome {
            result: Err(format!("Couldn't save to {}: {e}", part_path.display())),
            cancelled: false,
            host_stopped: false,
            swarm_id,
        };
    }

    // Steam-style delta update: when updating an existing file in place, reuse any
    // matching SHA-256-verified pieces from disk so only changed pieces are downloaded.
    let reused_bytes = if overwrite && base_target.is_file() && !init_bits.is_complete() {
        let r = seed_part_from_existing_file(
            &base_target,
            &part_path,
            &manifest,
            &mut init_bits,
            job_cancel,
            session_cancel,
        );
        if r > 0 && crate::share::resume_on() {
            save_swarm_part_info(
                &info_path,
                &SwarmPartInfo {
                    v: SWARM_PROTO,
                    swarm_id: swarm_id.clone(),
                    name: local_name.clone(),
                    size: total,
                    chunk_size,
                    done_bits: init_bits.to_base64(),
                },
            );
        }
        r
    } else {
        0
    };

    let mut verified_bytes = 0u64;
    for i in 0..n_chunks {
        if init_bits.get(i) {
            verified_bytes += chunk_bounds(i, chunk_size, total).1;
        }
    }

    let bits = Arc::new(Mutex::new(init_bits));

    // Already complete from a crash right before rename, or 100% reused locally?
    if bits.lock().unwrap().is_complete() {
        let target = if overwrite { base_target.clone() } else { crate::share::unique(&base_target) };
        let fin = if overwrite {
            crate::pack::replace_file_safely(&part_path, &target)
        } else {
            finalize_file(&part_path, &target)
        };
        if let Err(e) = fin {
            return SwarmDownloadOutcome { result: Err(e), cancelled: false, host_stopped: false, swarm_id };
        }
        let _ = std::fs::remove_file(&info_path);
        if let (Some(reg), Some(hid), Ok(meta)) = (&registry, hub_id, std::fs::metadata(&target)) {
            if overwrite {
                reg.index().remove_by_path(&target);
            }
            save_manifest_disk(&swarm_dir, &manifest);
            reg.index().upsert(SeedRecord {
                swarm_id: swarm_id.clone(),
                hub_id: hid.to_string(),
                name: local_name.clone(),
                size: total,
                chunk_size,
                path: target.clone(),
                mtime_nanos: mtime_nanos(&meta),
                source: source_kind.to_string(),
                room_id: room_id.to_string(),
                pack_key: None,
                pack_rel: None,
                paused: false,
                added_at: now_secs(),
            });
        }
        emit(SwarmProgress {
            done: total,
            total,
            reused_bytes,
            conns: 1,
            peers: 1,
            direct_peers: 1,
            peer_names: Vec::new(),
            retrying: false,
            wait: 0,
            reason: String::new(),
            need_reconnect: false,
        });
        return SwarmDownloadOutcome { result: Ok(target), cancelled: false, host_stopped: false, swarm_id };
    }

    // Register this in-progress `.part` file with our local SwarmServer so
    // chunks we verify can IMMEDIATELY be uploaded to other hub members!
    if let (Some(reg), Some(hid)) = (&registry, hub_id) {
        reg.register_part(ActivePartSource {
            swarm_id: swarm_id.clone(),
            hub_id: hid.to_string(),
            name: local_name.clone(),
            size: total,
            chunk_size,
            part_path: part_path.clone(),
            bits: bits.clone(),
            manifest: manifest.clone(),
            readers: Arc::new((Mutex::new(0), Condvar::new())),
        });
    }

    let init_eps = peers.lock().unwrap().clone();
    let mut dl_state = SwarmDlState {
        bits: bits.clone(),
        in_flight: HashMap::new(),
        inflight_bytes: HashMap::new(),
        peers: HashMap::new(),
        verified_bytes,
        active_conns: 0,
        retrying_workers: 0,
        next_wait: 1,
        last_err: String::new(),
        retry_started: None,
        last_progress_at: Instant::now(),
        last_save: Instant::now(),
        dirty_info: false,
        fatal: None,
        n_chunks,
        chunk_size,
        total,
    };
    dl_state.sync_peers(&init_eps);

    let shared = Arc::new((Mutex::new(dl_state), Condvar::new()));
    let manifest_arc = Arc::new(manifest);
    let num_workers = if total == 0 { 1 } else { num_conns.clamp(1, 8).min(n_chunks).max(1) };

    let mut handles = Vec::with_capacity(num_workers);
    for _ in 0..num_workers {
        let shared = shared.clone();
        let manifest = manifest_arc.clone();
        let peers = peers.clone();
        let sockets = sockets.clone();
        let wake = wake.clone();
        let job_cancel = job_cancel.clone();
        let session_cancel = session_cancel.clone();
        let part_path = part_path.clone();
        let info_path = info_path.clone();
        handles.push(std::thread::spawn(move || {
            run_swarm_worker(
                &manifest,
                &part_path,
                &info_path,
                &peers,
                &shared,
                &sockets,
                &wake,
                &job_cancel,
                &session_cancel,
            );
        }));
    }

    // Coordinator loop: syncs dynamic hub peer list, emits progress, detects stalls.
    let mut last_reconnect: Option<Instant> = None;
    loop {
        std::thread::sleep(PROGRESS_EVERY);
        if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
            let (mu, cv) = &*shared;
            let mut st = mu.lock().unwrap();
            if st.fatal.is_none() {
                st.fatal = Some(SwarmFatal::CancelledByUs);
            }
            cv.notify_all();
            break;
        }
        let cur_eps = peers.lock().unwrap().clone();
        let (done_all, prog) = {
            let (mu, cv) = &*shared;
            let mut st = mu.lock().unwrap();
            let prev_peer_count = st.peers.len();
            st.sync_peers(&cur_eps);
            if st.peers.len() != prev_peer_count {
                cv.notify_all();
            }
            let finished = st.fatal.is_some() || st.all_done();
            let now = Instant::now();
            let (p_total, p_direct) = st.healthy_peer_counts(now);
            let done_bytes = st.done_bytes();
            let stale = st.active_conns == 0
                && st.retrying_workers > 0
                && st.last_progress_at.elapsed() >= Duration::from_secs(25)
                && last_reconnect.is_none_or(|t| t.elapsed() >= Duration::from_secs(45));
            let retrying = st.active_conns == 0 && st.retrying_workers > 0;
            if stale {
                last_reconnect = Some(now);
            }
            (
                finished,
                SwarmProgress {
                    done: done_bytes,
                    total: st.total,
                    reused_bytes,
                    conns: st.active_conns,
                    peers: p_total,
                    direct_peers: p_direct,
                    peer_names: st.active_peer_names(now),
                    retrying,
                    wait: st.next_wait,
                    reason: st.last_err.clone(),
                    need_reconnect: stale,
                },
            )
        };
        if done_all {
            break;
        }
        emit(prog);
    }

    for h in handles {
        let _ = h.join();
    }
    sockets.lock().unwrap().clear();

    if let Some(reg) = &registry {
        if let Some(readers) = reg.unregister_part(&swarm_id) {
            wait_part_readers(&readers);
        }
    }

    let (fatal, all_done, info_opt) = {
        let st = shared.0.lock().unwrap();
        let all_done = st.all_done() && st.fatal.is_none();
        let info_opt = st.dirty_info.then(|| st.snapshot_info(&swarm_id, &local_name));
        (st.fatal.clone(), all_done, info_opt)
    };

    if all_done {
        let target = if overwrite { base_target } else { crate::share::unique(&base_target) };
        let fin = if overwrite {
            crate::pack::replace_file_safely(&part_path, &target)
        } else {
            finalize_file(&part_path, &target)
        };
        if let Err(e) = fin {
            if crate::share::resume_on() {
                if let Some(info) = info_opt {
                    save_swarm_part_info(&info_path, &info);
                }
            }
            return SwarmDownloadOutcome { result: Err(e), cancelled: false, host_stopped: false, swarm_id };
        }
        let _ = std::fs::remove_file(&info_path);
        if let (Some(reg), Some(hid), Ok(meta)) = (&registry, hub_id, std::fs::metadata(&target)) {
            if overwrite {
                reg.index().remove_by_path(&target);
            }
            save_manifest_disk(&swarm_dir, &manifest_arc);
            reg.index().upsert(SeedRecord {
                swarm_id: swarm_id.clone(),
                hub_id: hid.to_string(),
                name: local_name,
                size: total,
                chunk_size,
                path: target.clone(),
                mtime_nanos: mtime_nanos(&meta),
                source: source_kind.to_string(),
                room_id: room_id.to_string(),
                pack_key: None,
                pack_rel: None,
                paused: false,
                added_at: now_secs(),
            });
        }
        return SwarmDownloadOutcome { result: Ok(target), cancelled: false, host_stopped: false, swarm_id };
    }

    match fatal {
        Some(SwarmFatal::CancelledByUs) => {
            if !session_cancel.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
            } else if crate::share::resume_on() {
                if let Some(info) = info_opt {
                    save_swarm_part_info(&info_path, &info);
                }
            } else {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
            }
            SwarmDownloadOutcome { result: Err("Cancelled.".into()), cancelled: true, host_stopped: false, swarm_id }
        }
        Some(SwarmFatal::CancelledByHost(m)) => {
            let _ = std::fs::remove_file(&part_path);
            let _ = std::fs::remove_file(&info_path);
            SwarmDownloadOutcome { result: Err(m), cancelled: false, host_stopped: false, swarm_id }
        }
        Some(SwarmFatal::HostStopped(m)) => {
            if crate::share::resume_on() {
                if let Some(info) = info_opt {
                    save_swarm_part_info(&info_path, &info);
                }
            } else {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
            }
            SwarmDownloadOutcome { result: Err(m), cancelled: false, host_stopped: true, swarm_id }
        }
        Some(SwarmFatal::Fatal(m)) => {
            if crate::share::resume_on() {
                if let Some(info) = info_opt {
                    save_swarm_part_info(&info_path, &info);
                }
            } else {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
            }
            SwarmDownloadOutcome { result: Err(m), cancelled: false, host_stopped: false, swarm_id }
        }
        None => {
            if crate::share::resume_on() {
                if let Some(info) = info_opt {
                    save_swarm_part_info(&info_path, &info);
                }
            } else {
                let _ = std::fs::remove_file(&part_path);
                let _ = std::fs::remove_file(&info_path);
            }
            SwarmDownloadOutcome { result: Err("Download stopped.".into()), cancelled: false, host_stopped: false, swarm_id }
        }
    }
}

enum SwarmWorkErr {
    Dropped(String),
    NoChunk,
    AlreadyVerified,
    BadHash,
    PeerStopped(String),
    CancelledByHost(String),
    CancelledByUs,
    OtherFatal,
}

#[allow(clippy::too_many_arguments)]
fn run_swarm_worker(
    manifest: &Manifest,
    part_path: &Path,
    info_path: &Path,
    peers_list: &PeerList,
    shared: &Arc<(Mutex<SwarmDlState>, Condvar)>,
    sockets: &Arc<Mutex<Vec<TcpStream>>>,
    wake: &Arc<(Mutex<()>, Condvar)>,
    job_cancel: &Arc<AtomicBool>,
    session_cancel: &Arc<AtomicBool>,
) {
    let mut conns: HashMap<String, (u16, BufReader<TcpStream>)> = HashMap::new();
    let mut file: Option<File> = None;
    let mut io_buf = vec![0u8; STREAM_SLICE];
    let mut chunk_buf: Vec<u8> = Vec::new();
    let mut in_active = false;
    let mut in_retry = false;
    let mut empty_waits = 0u32;

    let set_status = |active: bool, retrying: bool, in_active: &mut bool, in_retry: &mut bool| {
        if *in_active == active && *in_retry == retrying {
            return;
        }
        let mut st = shared.0.lock().unwrap();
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
            let mut st = shared.0.lock().unwrap();
            if st.fatal.is_none() {
                st.fatal = Some(SwarmFatal::CancelledByUs);
            }
            shared.1.notify_all();
            break;
        }

        // Refresh one peer's bitfield if stale (guarded by `bits_fetching` so only one worker fetches).
        let need_bits = {
            let mut st = shared.0.lock().unwrap();
            st.peer_needing_bitfield(Instant::now())
        };
        if let Some((pkey, port)) = need_bits {
            let res = fetch_peer_bitfield(port, &manifest.swarm_id, manifest.num_pieces());
            let mut st = shared.0.lock().unwrap();
            if let Some(p) = st.peers.get_mut(&pkey) {
                p.bits_fetching = false;
                p.bits_at = Instant::now();
                match res {
                    Ok((complete, bs)) => {
                        p.endpoint.complete = complete;
                        p.bits = Some(bs);
                        p.failures = 0;
                        p.backoff_until = None;
                    }
                    Err(_) => {
                        p.failures = p.failures.saturating_add(1);
                        let secs = (1u64 << p.failures.min(4)).min(15);
                        p.backoff_until = Some(Instant::now() + Duration::from_secs(secs));
                    }
                }
            }
            shared.1.notify_all();
        }

        // Claim a (chunk_idx, peer) via rarest-first / endgame.
        let work = {
            let (mu, cv) = &**shared;
            let mut st = mu.lock().unwrap();
            let cur_eps = peers_list.lock().unwrap().clone();
            st.sync_peers(&cur_eps);
            if st.fatal.is_some() || st.all_done() {
                None
            } else {
                let now = Instant::now();
                if let Some(pair) = st.pick_work(now) {
                    empty_waits = 0;
                    Some(pair)
                } else {
                    // Check if ALL peers are permanently stopped (e.g. origin stopped and no hub peer has remaining chunks).
                    let any_alive = st.peers.values().any(|p| !p.banned && !p.stopped);
                    if !any_alive && st.in_flight.is_empty() && !st.peers.is_empty() {
                        if st.fatal.is_none() {
                            st.fatal = Some(SwarmFatal::HostStopped("The sharer stopped sharing and no hub peers have the remaining chunks.".into()));
                        }
                        cv.notify_all();
                        None
                    } else {
                        drop(st);
                        empty_waits = empty_waits.saturating_add(1);
                        if empty_waits > 3 {
                            set_status(false, true, &mut in_active, &mut in_retry);
                        } else {
                            set_status(false, false, &mut in_active, &mut in_retry);
                        }
                        let (wmu, wcv) = &**wake;
                        let g = wmu.lock().unwrap();
                        let _ = wcv.wait_timeout(g, Duration::from_millis(250));
                        continue;
                    }
                }
            }
        };

        let Some((idx, ep)) = work else { break };
        let (offset, len) = chunk_bounds(idx, manifest.chunk_size, manifest.size);
        let pkey = ep.key.clone();
        let started = Instant::now();
        let mut pulled = 0u64;

        let attempt: Result<Vec<u8>, SwarmWorkErr> = (|| {
            // Reconnect if we don't have a cached socket or if the peer's local tunnel port changed.
            let need_connect = match conns.get(&pkey) {
                Some((cached_port, _)) => *cached_port != ep.port,
                None => true,
            };
            if need_connect {
                if let Some((_, old_r)) = conns.remove(&pkey) {
                    let _ = old_r.get_ref().shutdown(Shutdown::Both);
                }
                let s = TcpStream::connect_timeout(&local(ep.port), CLIENT_CONNECT_TIMEOUT)
                    .map_err(|e| SwarmWorkErr::Dropped(format!("Lost peer tunnel: {e}")))?;
                s.set_nodelay(true).ok();
                s.set_read_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
                s.set_write_timeout(Some(CLIENT_IO_TIMEOUT)).ok();
                if let Ok(c) = s.try_clone() {
                    let mut list = sockets.lock().unwrap();
                    if list.len() >= 128 {
                        list.retain(|sock| sock.peer_addr().is_ok());
                    }
                    list.push(c);
                }
                conns.insert(pkey.clone(), (ep.port, BufReader::with_capacity(STREAM_SLICE, s)));
            }
            let (_, r) = conns.get_mut(&pkey).unwrap();
            set_status(true, false, &mut in_active, &mut in_retry);

            match &ep.kind {
                PeerKind::ShareOrigin { file_id, ver, xfer, peer_id } => {
                    let have = shared.0.lock().unwrap().verified_bytes;
                    let ask = json!({
                        "op": "chunk",
                        "id": file_id,
                        "xfer": xfer,
                        "peer": peer_id,
                        "name": crate::peers::my_name(),
                        "ver": ver,
                        "from": offset,
                        "len": len,
                        "have": have,
                    });
                    r.get_mut()
                        .write_all(format!("{ask}\n").as_bytes())
                        .map_err(|e| SwarmWorkErr::Dropped(format!("Connection dropped: {e}")))?;
                    let line = read_line_bounded(r, 64 * 1024)
                        .map_err(|e| SwarmWorkErr::Dropped(format!("Sharer didn't answer: {e}")))?;
                    if line.trim().is_empty() {
                        return Err(SwarmWorkErr::Dropped("Sharer didn't answer.".into()));
                    }
                    let v: Value = serde_json::from_str(&line).map_err(|_| SwarmWorkErr::Dropped("Bad chunk reply.".into()))?;
                    if v["ok"] != true {
                        if v["stopped"] == true {
                            return Err(SwarmWorkErr::PeerStopped(v["error"].as_str().unwrap_or("The sharer stopped sharing.").into()));
                        }
                        if v["changed"] == true {
                            return Err(SwarmWorkErr::PeerStopped(v["error"].as_str().unwrap_or("The file changed on the sharer's PC.").into()));
                        }
                        if v["cancelled"] == true {
                            return Err(SwarmWorkErr::CancelledByHost(v["error"].as_str().unwrap_or("Cancelled by the sharer.").into()));
                        }
                        return Err(SwarmWorkErr::Dropped(v["error"].as_str().unwrap_or("Sharer refused chunk.").into()));
                    }
                    if v["len"].as_u64() != Some(len) {
                        return Err(SwarmWorkErr::Dropped("Unexpected chunk size.".into()));
                    }
                }
                PeerKind::SwarmPeer => {
                    let ask = json!({
                        "op": "swarm.chunk",
                        "swarm": manifest.swarm_id,
                        "idx": idx,
                        "name": crate::peers::my_name(),
                    });
                    r.get_mut()
                        .write_all(format!("{ask}\n").as_bytes())
                        .map_err(|e| SwarmWorkErr::Dropped(format!("Peer dropped: {e}")))?;
                    let line = read_line_bounded(r, 16 * 1024)
                        .map_err(|e| SwarmWorkErr::Dropped(format!("Peer didn't answer: {e}")))?;
                    if line.trim().is_empty() {
                        return Err(SwarmWorkErr::Dropped("Peer didn't answer.".into()));
                    }
                    let v: Value = serde_json::from_str(&line).map_err(|_| SwarmWorkErr::Dropped("Bad peer reply.".into()))?;
                    if v["ok"] != true {
                        if v["noChunk"] == true {
                            return Err(SwarmWorkErr::NoChunk);
                        }
                        if v["missing"] == true {
                            return Err(SwarmWorkErr::PeerStopped("Peer no longer has this file.".into()));
                        }
                        return Err(SwarmWorkErr::Dropped("Peer refused chunk.".into()));
                    }
                    if v["len"].as_u64() != Some(len) {
                        return Err(SwarmWorkErr::Dropped("Unexpected peer chunk size.".into()));
                    }
                }
            }

            // Read chunk into memory and hash before touching disk!
            chunk_buf.clear();
            chunk_buf.reserve(len as usize);
            let mut hasher = Sha256::new();
            let mut got = 0u64;
            while got < len {
                if job_cancel.load(Ordering::Relaxed) || session_cancel.load(Ordering::Relaxed) {
                    return Err(SwarmWorkErr::CancelledByUs);
                }
                {
                    let st = shared.0.lock().unwrap();
                    if st.fatal.is_some() {
                        return Err(SwarmWorkErr::OtherFatal);
                    }
                    // Another endgame racer already verified this chunk: abort and close this socket
                    // (via `AlreadyVerified`) so unread payload bytes cannot desync the keep-alive stream!
                    if st.bits.lock().unwrap().get(idx) {
                        return Err(SwarmWorkErr::AlreadyVerified);
                    }
                }
                let want = io_buf.len().min((len - got) as usize);
                match r.read(&mut io_buf[..want]) {
                    Ok(0) => return Err(SwarmWorkErr::Dropped("Connection dropped mid-chunk.".into())),
                    Ok(n) => {
                        chunk_buf.extend_from_slice(&io_buf[..n]);
                        hasher.update(&io_buf[..n]);
                        got += n as u64;
                        pulled += n as u64;
                        let mut st = shared.0.lock().unwrap();
                        st.inflight_bytes.insert((idx, pkey.clone()), pulled);
                        st.last_progress_at = Instant::now();
                    }
                    Err(e) => return Err(SwarmWorkErr::Dropped(format!("Connection dropped: {e}"))),
                }
            }

            // Drain v2 trailer line on ShareOrigin keep-alive stream.
            if matches!(ep.kind, PeerKind::ShareOrigin { .. }) {
                let tline = read_line_bounded(r, 64 * 1024)
                    .map_err(|e| SwarmWorkErr::Dropped(format!("Dropped before trailer: {e}")))?;
                let tv: Value = serde_json::from_str(&tline).map_err(|_| SwarmWorkErr::Dropped("Bad chunk trailer.".into()))?;
                if tv["ok"] != true {
                    if tv["changed"] == true {
                        return Err(SwarmWorkErr::PeerStopped("The file changed on the sharer's PC.".into()));
                    }
                    return Err(SwarmWorkErr::Dropped("Sharer reported chunk error.".into()));
                }
            }

            // Verify against the original sharer's expected piece hash!
            let ours = hex(&hasher.finalize());
            if ours != manifest.pieces[idx] {
                return Err(SwarmWorkErr::BadHash);
            }
            Ok(std::mem::take(&mut chunk_buf))
        })();

        let elapsed = started.elapsed().as_secs_f64().max(0.005);

        match attempt {
            Ok(data) => {
                // Write verified chunk to disk + flush BEFORE marking bit verified!
                let write_res: Result<(), String> = if !data.is_empty() || len == 0 {
                    (|| {
                        let already = shared.0.lock().unwrap().bits.lock().unwrap().get(idx);
                        if already {
                            return Ok(());
                        }
                        if file.is_none() {
                            let f = OpenOptions::new()
                                .write(true)
                                .open(part_path)
                                .map_err(|e| format!("Couldn't write the file: {e}"))?;
                            file = Some(f);
                        }
                        let f = file.as_mut().unwrap();
                        f.seek(SeekFrom::Start(offset)).map_err(|e| format!("Couldn't write the file: {e}"))?;
                        if !data.is_empty() {
                            f.write_all(&data).map_err(|e| format!("Couldn't write the file: {e}"))?;
                        }
                        f.flush().map_err(|e| format!("Couldn't flush the file: {e}"))?;
                        Ok(())
                    })()
                } else {
                    Ok(())
                };

                if let Err(e) = write_res {
                    let mut st = shared.0.lock().unwrap();
                    st.inflight_bytes.remove(&(idx, pkey.clone()));
                    if let Some(set) = st.in_flight.get_mut(&idx) {
                        set.remove(&pkey);
                        if set.is_empty() {
                            st.in_flight.remove(&idx);
                        }
                    }
                    if let Some(p) = st.peers.get_mut(&pkey) {
                        p.active_workers = p.active_workers.saturating_sub(1);
                    }
                    if st.fatal.is_none() {
                        st.fatal = Some(SwarmFatal::Fatal(e));
                    }
                    shared.1.notify_all();
                    break;
                }

                let save_now = {
                    let (mu, cv) = &**shared;
                    let mut st = mu.lock().unwrap();
                    st.inflight_bytes.remove(&(idx, pkey.clone()));
                    if let Some(set) = st.in_flight.get_mut(&idx) {
                        set.remove(&pkey);
                        if set.is_empty() {
                            st.in_flight.remove(&idx);
                        }
                    }
                    if let Some(p) = st.peers.get_mut(&pkey) {
                        p.active_workers = p.active_workers.saturating_sub(1);
                        p.last_delivered = Some(Instant::now());
                        p.failures = 0;
                        p.backoff_until = None;
                        if len > 0 && !data.is_empty() {
                            let sample = len as f64 / elapsed;
                            p.bps = p.bps * 0.6 + sample * 0.4;
                        }
                    }
                    let newly_set = {
                        let mut bs = st.bits.lock().unwrap();
                        if !bs.get(idx) {
                            bs.set(idx);
                            true
                        } else {
                            false
                        }
                    };
                    if newly_set {
                        st.verified_bytes = st.verified_bytes.saturating_add(len);
                        st.last_progress_at = Instant::now();
                        st.retry_started = None;
                        st.dirty_info = true;
                    }
                    let done_all = st.all_done();
                    let out = if done_all || (st.dirty_info && st.last_save.elapsed() >= Duration::from_secs(2)) {
                        st.last_save = Instant::now();
                        st.dirty_info = false;
                        Some(st.snapshot_info(&manifest.swarm_id, &manifest.name))
                    } else {
                        None
                    };
                    cv.notify_all();
                    out
                };
                if let Some(info) = save_now {
                    save_swarm_part_info(info_path, &info);
                }
            }
            Err(err) => {
                if !matches!(err, SwarmWorkErr::NoChunk) {
                    if let Some((_, r)) = conns.remove(&pkey) {
                        let _ = r.get_ref().shutdown(Shutdown::Both);
                    }
                }
                let mut should_break = false;
                let mut wait_secs = None;
                {
                    let (mu, cv) = &**shared;
                    let mut st = mu.lock().unwrap();
                    st.inflight_bytes.remove(&(idx, pkey.clone()));
                    if let Some(set) = st.in_flight.get_mut(&idx) {
                        set.remove(&pkey);
                        if set.is_empty() {
                            st.in_flight.remove(&idx);
                        }
                    }
                    if let Some(p) = st.peers.get_mut(&pkey) {
                        p.active_workers = p.active_workers.saturating_sub(1);
                    }
                    match err {
                        SwarmWorkErr::AlreadyVerified => {
                            // Clean abort after losing an endgame race: socket was closed above,
                            // and the peer is NOT penalized.
                        }
                        SwarmWorkErr::CancelledByUs => {
                            if st.fatal.is_none() {
                                st.fatal = Some(SwarmFatal::CancelledByUs);
                            }
                            should_break = true;
                        }
                        SwarmWorkErr::OtherFatal => {
                            should_break = true;
                        }
                        SwarmWorkErr::CancelledByHost(m) => {
                            st.fatal = Some(SwarmFatal::CancelledByHost(m));
                            should_break = true;
                        }
                        SwarmWorkErr::BadHash => {
                            // Ban a poisoning peer immediately so we pull from clean peers!
                            if let Some(p) = st.peers.get_mut(&pkey) {
                                p.banned = true;
                            }
                            st.last_err = "A peer sent corrupted data; switching peers.".into();
                            let any_unbanned = st.peers.values().any(|p| !p.banned && !p.stopped);
                            if !any_unbanned {
                                st.fatal = Some(SwarmFatal::Fatal("All peers failed chunk verification.".into()));
                                should_break = true;
                            }
                        }
                        SwarmWorkErr::PeerStopped(m) => {
                            // Crucial: if the original sharer stops, DO NOT abort if other hub peers remain!
                            if let Some(p) = st.peers.get_mut(&pkey) {
                                p.stopped = true;
                            }
                            let any_alive = st.peers.values().any(|p| !p.banned && !p.stopped);
                            if !any_alive {
                                if st.fatal.is_none() {
                                    st.fatal = Some(SwarmFatal::HostStopped(m));
                                }
                                should_break = true;
                            }
                        }
                        SwarmWorkErr::NoChunk => {
                            // Peer bitfield was slightly stale; refresh it soon.
                            if let Some(p) = st.peers.get_mut(&pkey) {
                                p.bits_at = Instant::now() - BITFIELD_REFRESH;
                            }
                        }
                        SwarmWorkErr::Dropped(msg) => {
                            let now = Instant::now();
                            let secs = if let Some(p) = st.peers.get_mut(&pkey) {
                                p.failures = p.failures.saturating_add(1);
                                let s = (1u64 << p.failures.min(4)).min(15);
                                p.backoff_until = Some(now + Duration::from_secs(s));
                                s
                            } else {
                                2
                            };
                            st.last_err = msg.clone();
                            st.next_wait = secs;
                            if st.healthy_peer_counts(now).0 == 0 {
                                let retry_for = crate::share::retry_for_secs();
                                let started_retry = *st.retry_started.get_or_insert(now);
                                if !crate::share::resume_on() {
                                    if st.fatal.is_none() {
                                        st.fatal = Some(SwarmFatal::Fatal(msg));
                                    }
                                    should_break = true;
                                } else if retry_for > 0 && started_retry.elapsed() >= Duration::from_secs(retry_for) {
                                    if st.fatal.is_none() {
                                        st.fatal = Some(SwarmFatal::Fatal(format!("Timed out retrying: {msg}")));
                                    }
                                    should_break = true;
                                } else {
                                    wait_secs = Some(secs.min(3));
                                }
                            }
                        }
                    }
                    cv.notify_all();
                }
                if should_break {
                    break;
                }
                if let Some(w) = wait_secs {
                    set_status(false, true, &mut in_active, &mut in_retry);
                    let until = Instant::now() + Duration::from_secs(w);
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

    for (_, (_, r)) in conns {
        let _ = r.get_ref().shutdown(Shutdown::Both);
    }
    set_status(false, false, &mut in_active, &mut in_retry);
}

// ------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("kc-swarm-{tag}-{}", rand_u64()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn manifest_builds_and_verifies_and_detects_tampering() {
        let dir = temp_dir("manifest");
        let file = dir.join("sample.bin");
        let data: Vec<u8> = (0..(3 * 1024 * 1024 + 123)).map(|i| ((i * 31) & 0xff) as u8).collect();
        std::fs::write(&file, &data).unwrap();

        let stop = AtomicBool::new(false);
        let m = Manifest::from_file(&file, "sample.bin", &stop).unwrap();
        assert!(m.verify());
        assert_eq!(m.chunk_size, 1024 * 1024);
        assert_eq!(m.pieces.len(), 4);

        let mut bad = m.clone();
        bad.pieces[1] = "0".repeat(64);
        assert!(!bad.verify(), "tampered piece hash must fail verification");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_persists_and_prunes_deleted_files() {
        let dir = temp_dir("index");
        let swarm_dir = dir.join(".swarm");
        let f1 = dir.join("a.bin");
        std::fs::write(&f1, b"hello swarm").unwrap();
        let stop = AtomicBool::new(false);
        let m = Manifest::from_file(&f1, "a.bin", &stop).unwrap();
        let meta = std::fs::metadata(&f1).unwrap();

        let idx = SwarmIndex::load(swarm_dir.clone());
        idx.upsert(SeedRecord {
            swarm_id: m.swarm_id.clone(),
            hub_id: "0123456789abcdef0123456789abcdef".into(),
            name: "a.bin".into(),
            size: m.size,
            chunk_size: m.chunk_size,
            path: f1.clone(),
            mtime_nanos: mtime_nanos(&meta),
            source: "share".into(),
            room_id: String::new(),
            pack_key: None,
            pack_rel: None,
            paused: false,
            added_at: now_secs(),
        });

        // Reloading from disk finds the file ready to seed when rejoining the hub.
        let idx2 = SwarmIndex::load(swarm_dir.clone());
        assert_eq!(idx2.for_hub("0123456789abcdef0123456789abcdef").len(), 1);

        // User deletes the file from downloads -> silently pruned on next read.
        std::fs::remove_file(&f1).unwrap();
        assert!(idx2.for_hub("0123456789abcdef0123456789abcdef").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_seed_records_survive_move_and_relocate() {
        let dir = temp_dir("relocate_seed");
        let swarm_dir = dir.join(".swarm");
        let old_pack = dir.join("old/Game12");
        let new_pack = dir.join("moved/TotallyDifferent");
        std::fs::create_dir_all(&old_pack).unwrap();
        let f_old = old_pack.join("content.pak");
        std::fs::write(&f_old, b"some-game-pack-data").unwrap();
        let stop = AtomicBool::new(false);
        let m = Manifest::from_file(&f_old, "Game12/content.pak", &stop).unwrap();
        let meta = std::fs::metadata(&f_old).unwrap();
        let hub_id = "0123456789abcdef0123456789abcdef";

        let idx = SwarmIndex::load(swarm_dir.clone());
        idx.upsert(SeedRecord {
            swarm_id: m.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "Game12/content.pak".into(),
            size: m.size,
            chunk_size: m.chunk_size,
            path: f_old.clone(),
            mtime_nanos: mtime_nanos(&meta),
            source: "pack".into(),
            room_id: String::new(),
            pack_key: Some("id:game12".into()),
            pack_rel: Some("content.pak".into()),
            paused: false,
            added_at: now_secs(),
        });

        // User moves the pack folder while app is closed.
        std::fs::create_dir_all(new_pack.parent().unwrap()).unwrap();
        std::fs::rename(&old_pack, &new_pack).unwrap();

        // Reloading omits the moved file from active announcements, but retains the pack record.
        let idx2 = SwarmIndex::load(swarm_dir.clone());
        assert!(idx2.for_hub(hub_id).is_empty());

        // Relocating the pack rebinds the seed record immediately without re-hashing!
        let moved = idx2.relocate_pack("id:game12", &old_pack, &new_pack);
        assert_eq!(moved, 1);
        let active = idx2.for_hub(hub_id);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path, new_pack.join("content.pak"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_peer_seeds_chunks_to_second_peer_and_survives_origin_leaving() {
        let dir = temp_dir("partial");
        let src_file = dir.join("movie.bin");
        // 5 MiB file -> 5 chunks of 1 MiB.
        let data: Vec<u8> = (0..(5 * 1024 * 1024)).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
        std::fs::write(&src_file, &data).unwrap();
        let stop = AtomicBool::new(false);
        let manifest = Manifest::from_file(&src_file, "movie.bin", &stop).unwrap();
        assert_eq!(manifest.num_pieces(), 5);

        let hub_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        // Peer B has chunks 0, 1, 2 in its active .part file.
        let peer_b_dir = dir.join("peer_b");
        let peer_b_swarm = peer_b_dir.join(".swarm");
        let (part_b, _) = part_paths_swarm(&peer_b_swarm, &manifest.swarm_id);
        let mut partial_b = vec![0u8; data.len()];
        partial_b[..3 * 1024 * 1024].copy_from_slice(&data[..3 * 1024 * 1024]);
        std::fs::write(&part_b, &partial_b).unwrap();
        let mut bits_b = BitSet::new(5);
        for i in 0..3 {
            bits_b.set(i);
        }
        let reg_b = SwarmRegistry::new(SwarmIndex::load(peer_b_swarm));
        reg_b.set_active_hub(Some(hub_id.into()));
        reg_b.register_part(ActivePartSource {
            swarm_id: manifest.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "movie.bin".into(),
            size: manifest.size,
            chunk_size: manifest.chunk_size,
            part_path: part_b,
            bits: Arc::new(Mutex::new(bits_b)),
            manifest: manifest.clone(),
            readers: Arc::new((Mutex::new(0), Condvar::new())),
        });
        let srv_b = SwarmServer::start(reg_b.clone()).unwrap();

        // Peer C has chunks 3, 4 in its active .part file.
        let peer_c_dir = dir.join("peer_c");
        let peer_c_swarm = peer_c_dir.join(".swarm");
        let (part_c, _) = part_paths_swarm(&peer_c_swarm, &manifest.swarm_id);
        let mut partial_c = vec![0u8; data.len()];
        partial_c[3 * 1024 * 1024..].copy_from_slice(&data[3 * 1024 * 1024..]);
        std::fs::write(&part_c, &partial_c).unwrap();
        let mut bits_c = BitSet::new(5);
        for i in 3..5 {
            bits_c.set(i);
        }
        let reg_c = SwarmRegistry::new(SwarmIndex::load(peer_c_swarm));
        reg_c.set_active_hub(Some(hub_id.into()));
        reg_c.register_part(ActivePartSource {
            swarm_id: manifest.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "movie.bin".into(),
            size: manifest.size,
            chunk_size: manifest.chunk_size,
            part_path: part_c,
            bits: Arc::new(Mutex::new(bits_c)),
            manifest: manifest.clone(),
            readers: Arc::new((Mutex::new(0), Condvar::new())),
        });
        let srv_c = SwarmServer::start(reg_c.clone()).unwrap();

        // Peer D downloads the entire 5 MiB file from Peer B + Peer C with NO original sharer!
        let peer_d_dir = dir.join("peer_d");
        let peer_d_swarm = peer_d_dir.join(".swarm");
        let reg_d = SwarmRegistry::new(SwarmIndex::load(peer_d_swarm));
        reg_d.set_active_hub(Some(hub_id.into()));

        let peers: PeerList = Arc::new(Mutex::new(vec![
            PeerEndpoint { key: "peer-b".into(), name: "Alice".into(), port: srv_b.port, direct: true, complete: false, kind: PeerKind::SwarmPeer },
            PeerEndpoint { key: "peer-c".into(), name: "Bob".into(), port: srv_c.port, direct: false, complete: false, kind: PeerKind::SwarmPeer },
        ]));

        let cancel = Arc::new(AtomicBool::new(false));
        let socks = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let out = download_swarm(
            manifest.clone(),
            &peer_d_dir,
            Path::new("movie.bin"),
            Some(hub_id),
            "share",
            "",
            Some(reg_d.clone()),
            peers,
            4,
            &cancel,
            &cancel,
            &socks,
            &wake,
            &|_| {},
        );
        let saved = out.result.expect("swarm download from two partial peers must succeed");
        assert_eq!(std::fs::read(&saved).unwrap(), data);
        // Peer D also indexed the completed file for automatic seeding on hub rejoin!
        assert_eq!(reg_d.index().for_hub(hub_id).len(), 1);
        let stat_b = reg_b.upload_stat(&manifest.swarm_id);
        let stat_c = reg_c.upload_stat(&manifest.swarm_id);
        assert!(stat_b.uploaded_bytes >= 3 * 1024 * 1024);
        assert!(stat_c.uploaded_bytes >= 2 * 1024 * 1024);
        let my_clean = crate::peers::clean_name(&crate::peers::my_name());
        if !my_clean.is_empty() {
            assert!(stat_b.peer_names.contains(&my_clean), "seeder B should record downloader name: {:?}", stat_b.peer_names);
            assert!(stat_c.peer_names.contains(&my_clean), "seeder C should record downloader name: {:?}", stat_c.peer_names);
            assert!(reg_b.global_upload_stat().peer_names.contains(&my_clean));
        }

        drop(srv_b);
        drop(srv_c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_peer_is_banned_and_clean_peer_finishes_download() {
        let dir = temp_dir("poison");
        let src_file = dir.join("clean.bin");
        let data: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| ((i * 7 + 11) & 0xff) as u8).collect();
        std::fs::write(&src_file, &data).unwrap();
        let stop = AtomicBool::new(false);
        let manifest = Manifest::from_file(&src_file, "clean.bin", &stop).unwrap();
        let hub_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // Clean peer
        let clean_dir = dir.join("clean_peer");
        let reg_clean = SwarmRegistry::new(SwarmIndex::load(clean_dir.join(".swarm")));
        reg_clean.set_active_hub(Some(hub_id.into()));
        let meta = std::fs::metadata(&src_file).unwrap();
        reg_clean.register_origin(OriginSource {
            swarm_id: manifest.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "clean.bin".into(),
            size: manifest.size,
            chunk_size: manifest.chunk_size,
            path: src_file.clone(),
            zip_entry: None,
            mtime_nanos: mtime_nanos(&meta),
            manifest: manifest.clone(),
            from_share: true,
        });
        let srv_clean = SwarmServer::start(reg_clean).unwrap();

        // Poisoning peer serving flipped bytes for every chunk.
        let bad_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        let manifest_bad = manifest.clone();
        std::thread::spawn(move || {
            for conn in bad_listener.incoming().flatten() {
                let m = manifest_bad.clone();
                std::thread::spawn(move || {
                    let mut w = conn.try_clone().unwrap();
                    let mut r = BufReader::new(conn);
                    loop {
                        let mut line = String::new();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(&line) else { break };
                        match v["op"].as_str().unwrap_or_default() {
                            "swarm.bits" => {
                                let _ = write_json(&mut w, &json!({ "ok": true, "complete": true, "total": m.num_pieces(), "have": m.num_pieces() }));
                                let _ = w.flush();
                            }
                            "swarm.chunk" => {
                                let idx = v["idx"].as_u64().unwrap_or(0) as usize;
                                let (_, len) = chunk_bounds(idx, m.chunk_size, m.size);
                                let _ = write_json(&mut w, &json!({ "ok": true, "idx": idx, "len": len }));
                                let junk = vec![0xAAu8; len as usize];
                                let _ = w.write_all(&junk);
                                let _ = w.flush();
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        let dl_dir = dir.join("dl");
        let reg_dl = SwarmRegistry::new(SwarmIndex::load(dl_dir.join(".swarm")));
        reg_dl.set_active_hub(Some(hub_id.into()));
        let peers: PeerList = Arc::new(Mutex::new(vec![
            PeerEndpoint { key: "bad-peer".into(), name: "Mallory".into(), port: bad_port, direct: true, complete: true, kind: PeerKind::SwarmPeer },
            PeerEndpoint { key: "clean-peer".into(), name: "Carol".into(), port: srv_clean.port, direct: false, complete: true, kind: PeerKind::SwarmPeer },
        ]));

        let cancel = Arc::new(AtomicBool::new(false));
        let socks = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let out = download_swarm(
            manifest,
            &dl_dir,
            Path::new("clean.bin"),
            Some(hub_id),
            "share",
            "",
            Some(reg_dl),
            peers,
            4,
            &cancel,
            &cancel,
            &socks,
            &wake,
            &|_| {},
        );
        let saved = out.result.expect("download must ban corrupt peer and finish from clean peer");
        assert_eq!(std::fs::read(&saved).unwrap(), data);

        drop(srv_clean);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_meter_and_download_state_track_peer_names() {
        let mut meter = UploadMeter::new();
        meter.note_start("Zoe");
        meter.note_start("Alice");
        meter.record(1024, "Alice");
        assert_eq!(meter.current_peer_names(), vec!["Alice".to_string(), "Zoe".to_string()]);
        meter.note_end("Alice");
        // Recently uploaded peer stays visible briefly between chunks.
        assert_eq!(meter.current_peer_names(), vec!["Alice".to_string(), "Zoe".to_string()]);
        // Expired non-active peer drops off while active peer stays.
        meter.recent_peers.insert("Alice".into(), Instant::now() - UPLOAD_PEER_TTL - Duration::from_secs(1));
        assert_eq!(meter.current_peer_names(), vec!["Zoe".to_string()]);
        meter.note_end("Zoe");
        meter.recent_peers.insert("Zoe".into(), Instant::now() - UPLOAD_PEER_TTL - Duration::from_secs(1));
        assert!(meter.current_peer_names().is_empty());

        let now = Instant::now();
        let mut dl = SwarmDlState {
            bits: Arc::new(Mutex::new(BitSet::new(4))),
            in_flight: HashMap::new(),
            inflight_bytes: HashMap::new(),
            peers: HashMap::new(),
            verified_bytes: 0,
            active_conns: 0,
            retrying_workers: 0,
            next_wait: 1,
            last_err: String::new(),
            retry_started: None,
            last_progress_at: now,
            last_save: now,
            dirty_info: false,
            fatal: None,
            n_chunks: 4,
            chunk_size: 1024 * 1024,
            total: 4 * 1024 * 1024,
        };
        dl.sync_peers(&[
            PeerEndpoint { key: "p1".into(), name: "Bob".into(), port: 1, direct: true, complete: true, kind: PeerKind::SwarmPeer },
            PeerEndpoint { key: "p2".into(), name: "Alice".into(), port: 2, direct: false, complete: true, kind: PeerKind::SwarmPeer },
            PeerEndpoint { key: "p3".into(), name: "Mallory".into(), port: 3, direct: false, complete: true, kind: PeerKind::SwarmPeer },
        ]);
        // Before any worker starts, falls back to available peers.
        assert_eq!(dl.active_peer_names(now), vec!["Alice", "Bob", "Mallory"]);
        // Once p1 is active and p2 recently delivered (and p3 is banned), only active/recent non-banned peers appear.
        dl.peers.get_mut("p1").unwrap().active_workers = 1;
        dl.peers.get_mut("p2").unwrap().last_delivered = Some(now);
        dl.peers.get_mut("p3").unwrap().banned = true;
        assert_eq!(dl.active_peer_names(now), vec!["Alice", "Bob"]);
        // Updating a previously unnamed peer fills its name without dropping state.
        dl.peers.get_mut("p1").unwrap().active_workers = 0;
        dl.sync_peers(&[
            PeerEndpoint { key: "origin".into(), name: "".into(), port: 4, direct: true, complete: true, kind: PeerKind::SwarmPeer },
        ]);
        dl.peers.get_mut("origin").unwrap().active_workers = 1;
        dl.sync_peers(&[
            PeerEndpoint { key: "origin".into(), name: "HostPC".into(), port: 4, direct: true, complete: true, kind: PeerKind::SwarmPeer },
        ]);
        assert_eq!(dl.active_peer_names(now), vec!["HostPC"]);
    }

    #[test]
    fn delta_update_reuses_unchanged_1mb_pieces_from_existing_file() {
        let dir = temp_dir("delta_update");
        let hub_id = "cccccccccccccccccccccccccccccccc";
        let one_mb = 1024 * 1024;
        // 5 MiB v1 file and v2 file where only piece #2 (1 MiB) changed and pieces #0,#1,#3,#4 are unchanged.
        let mut v1_data = vec![0u8; 5 * one_mb];
        for (i, b) in v1_data.iter_mut().enumerate() {
            *b = ((i * 13 + 7) & 0xff) as u8;
        }
        let mut v2_data = v1_data.clone();
        for b in &mut v2_data[2 * one_mb..3 * one_mb] {
            *b ^= 0x5A;
        }

        let server_file = dir.join("server_pak.bin");
        std::fs::write(&server_file, &v2_data).unwrap();
        let stop = AtomicBool::new(false);
        let manifest = Manifest::from_file(&server_file, "game.pak", &stop).unwrap();
        assert_eq!(manifest.chunk_size, one_mb as u64);
        assert_eq!(manifest.num_pieces(), 5);

        let srv_dir = dir.join("srv");
        let reg_srv = SwarmRegistry::new(SwarmIndex::load(srv_dir.join(".swarm")));
        reg_srv.set_active_hub(Some(hub_id.into()));
        let meta = std::fs::metadata(&server_file).unwrap();
        reg_srv.register_origin(OriginSource {
            swarm_id: manifest.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "game.pak".into(),
            size: manifest.size,
            chunk_size: manifest.chunk_size,
            path: server_file.clone(),
            zip_entry: None,
            mtime_nanos: mtime_nanos(&meta),
            manifest: manifest.clone(),
            from_share: true,
        });
        let srv = SwarmServer::start(reg_srv.clone()).unwrap();

        // Client already has v1 on disk at `<dl_dir>/game.pak`.
        let dl_dir = dir.join("client");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let target_path = dl_dir.join("game.pak");
        std::fs::write(&target_path, &v1_data).unwrap();

        let reg_dl = SwarmRegistry::new(SwarmIndex::load(dl_dir.join(".swarm")));
        reg_dl.set_active_hub(Some(hub_id.into()));
        let peers: PeerList = Arc::new(Mutex::new(vec![PeerEndpoint {
            key: "srv".into(),
            name: "Seeder".into(),
            port: srv.port,
            direct: true,
            complete: true,
            kind: PeerKind::SwarmPeer,
        }]));

        let cancel = Arc::new(AtomicBool::new(false));
        let socks = Arc::new(Mutex::new(Vec::new()));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let out = download_swarm_with_overwrite(
            manifest.clone(),
            &dl_dir,
            Path::new("game.pak"),
            Some(hub_id),
            "share",
            "",
            Some(reg_dl),
            peers,
            4,
            true,
            &cancel,
            &cancel,
            &socks,
            &wake,
            &|_| {},
        );
        let saved = out.result.expect("delta update should succeed");
        assert_eq!(saved, target_path);
        assert_eq!(std::fs::read(&saved).unwrap(), v2_data);
        // Only the 1 changed 1 MiB piece should have been uploaded over the network (4 MiB reused locally)!
        let uploaded = reg_srv.upload_stat(&manifest.swarm_id).uploaded_bytes;
        assert_eq!(uploaded, one_mb as u64, "expected only 1 MiB uploaded, got {uploaded}");

        drop(srv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn storage_stats_and_clear_unfinished_parts_preserves_active_downloads() {
        let dir = temp_dir("storage");
        let swarm_dir = dir.join(".swarm");
        std::fs::write(dir.join("finished.bin"), vec![1u8; 2048]).unwrap();

        let active_id = "1".repeat(64);
        let stale_id = "2".repeat(64);
        let (active_part, active_info) = part_paths_swarm(&swarm_dir, &active_id);
        let (stale_part, stale_info) = part_paths_swarm(&swarm_dir, &stale_id);
        std::fs::write(&active_part, vec![2u8; 1024]).unwrap();
        std::fs::write(&active_info, b"{}").unwrap();
        std::fs::write(&stale_part, vec![3u8; 4096]).unwrap();
        std::fs::write(&stale_info, b"{}").unwrap();

        let st = storage_stats(&dir, &swarm_dir);
        assert_eq!(st.downloads_files, 1);
        assert_eq!(st.downloads_bytes, 2048);
        assert_eq!(st.partial_files, 2);
        assert_eq!(st.partial_bytes, 5120);

        let mut active = HashSet::new();
        active.insert(active_id);
        let removed = clear_unfinished_parts(&swarm_dir, &active);
        assert_eq!(removed, 1);
        assert!(active_part.exists() && active_info.exists());
        assert!(!stale_part.exists() && !stale_info.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn throttle_upload_large_chunk_does_not_deadlock() {
        let prev = upload_limit_mbs();
        set_upload_limit_mbs(10);
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        // 512 KiB with 10 MiB/s limit should complete well within 250ms, never deadlock.
        throttle_upload(512 * 1024, &stop);
        assert!(t0.elapsed() < Duration::from_secs(2));
        set_upload_limit_mbs(prev);
    }

    #[test]
    fn retain_share_origins_and_resolve_priority() {
        let dir = temp_dir("origins");
        let swarm_dir = dir.join(".swarm");
        let hub_id = "cccccccccccccccccccccccccccccccc";
        let reg = SwarmRegistry::new(SwarmIndex::load(swarm_dir.clone()));
        reg.set_active_hub(Some(hub_id.into()));

        let f1 = dir.join("share1.bin");
        let f2 = dir.join("voip1.bin");
        std::fs::write(&f1, vec![0x11; 64 * 1024]).unwrap();
        std::fs::write(&f2, vec![0x22; 64 * 1024]).unwrap();
        let stop = AtomicBool::new(false);
        let m1 = Manifest::from_file(&f1, "share1.bin", &stop).unwrap();
        let m2 = Manifest::from_file(&f2, "voip1.bin", &stop).unwrap();
        let meta1 = std::fs::metadata(&f1).unwrap();
        let meta2 = std::fs::metadata(&f2).unwrap();

        reg.register_origin(OriginSource {
            swarm_id: m1.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "share1.bin".into(),
            size: m1.size,
            chunk_size: m1.chunk_size,
            path: f1.clone(),
            zip_entry: None,
            mtime_nanos: mtime_nanos(&meta1),
            manifest: m1.clone(),
            from_share: true,
        });
        reg.register_origin(OriginSource {
            swarm_id: m2.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "voip1.bin".into(),
            size: m2.size,
            chunk_size: m2.chunk_size,
            path: f2.clone(),
            zip_entry: None,
            mtime_nanos: mtime_nanos(&meta2),
            manifest: m2.clone(),
            from_share: false,
        });

        // Register an incomplete active_part with the same swarm_id as m1:
        // resolve() must prefer the complete origin (matching announcements_for_hub).
        let (part_path, _) = part_paths_swarm(&swarm_dir, &m1.swarm_id);
        std::fs::write(&part_path, vec![0u8; 64 * 1024]).unwrap();
        reg.register_part(ActivePartSource {
            swarm_id: m1.swarm_id.clone(),
            hub_id: hub_id.into(),
            name: "share1.bin".into(),
            size: m1.size,
            chunk_size: m1.chunk_size,
            part_path,
            bits: Arc::new(Mutex::new(BitSet::new(1))),
            manifest: m1.clone(),
            readers: Arc::new((Mutex::new(0), Condvar::new())),
        });
        assert!(matches!(reg.resolve(&m1.swarm_id), Some(ResolvedSource::Complete { .. })));

        // Clearing ShareHost origins drops m1 (from_share=true) but preserves m2 (from_share=false).
        reg.unregister_part(&m1.swarm_id);
        reg.retain_share_origins(&HashSet::new());
        assert!(reg.resolve(&m1.swarm_id).is_none());
        assert!(matches!(reg.resolve(&m2.swarm_id), Some(ResolvedSource::Complete { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
