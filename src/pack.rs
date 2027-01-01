//! Versioned folder & `.zip` pack syncing via `version.kittyconnect`.
//!
//! Dropping a plain-text `version.kittyconnect` file inside a shared folder (or
//! inside a `.zip` archive) marks it as a versioned pack. When a receiver already
//! has an older copy (e.g. `0.8` vs `1.0`), Portside compares per-file SHA-256
//! hashes and downloads *only* the files that changed or were added, updating
//! `version.kittyconnect` last so interrupted updates resume cleanly.
//!
//! `.zip` archives with `version.kittyconnect` are exposed as virtual folders on
//! the sharer and saved/updated directly into an uncompressed folder on the
//! receiver — zero slow re-compression, and 100% compatible with the Hub Swarm.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::swarm::{self, Manifest};

pub const VERSION_FILE: &str = "version.kittyconnect";
const MAX_VERSION_FILE_BYTES: u64 = 64 * 1024;
const STREAM_BUF: usize = 64 * 1024;

// ------------------------------------------------------ version.kittyconnect

/// Parsed contents of a `version.kittyconnect` file.
///
/// Accepts either a bare version line (`1.0`) or `key=value` lines:
/// ```text
/// version=1.0
/// id=game12
/// name=Game 12
/// ignore=saves/**, options.txt
/// ```
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionSpec {
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
}

impl VersionSpec {
    pub fn parse(raw: &str) -> Option<VersionSpec> {
        let text = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
        let mut version: Option<String> = None;
        let mut id: Option<String> = None;
        let mut name: Option<String> = None;
        let mut ignore: Vec<String> = Vec::new();

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            if let Some((k, v)) = split_kv(trimmed) {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "version" | "ver" | "v" => {
                        if let Some(clean) = clean_version(val) {
                            version = Some(clean);
                        }
                    }
                    "id" | "pack" | "pack_id" => {
                        if let Some(clean) = clean_id(val) {
                            id = Some(clean);
                        }
                    }
                    "name" | "title" | "game" => {
                        if let Some(clean) = clean_name(val) {
                            name = Some(clean);
                        }
                    }
                    "ignore" | "keep" | "preserve" => {
                        for item in val.split([',', ';']) {
                            let pat = normalize_rel(item.trim());
                            if !pat.is_empty() && !ignore.contains(&pat) {
                                ignore.push(pat);
                            }
                        }
                    }
                    _ => {}
                }
            } else if version.is_none() {
                if let Some(clean) = clean_version(trimmed) {
                    version = Some(clean);
                }
            }
        }

        let version = version?;
        Some(VersionSpec { version, id, name, ignore })
    }

    /// Formats a clean plain-text `version.kittyconnect` body.
    pub fn format(&self) -> String {
        if self.id.is_none() && self.name.is_none() && self.ignore.is_empty() {
            return format!("{}\n", self.version);
        }
        let mut out = format!("version={}\n", self.version);
        if let Some(id) = &self.id {
            if !id.is_empty() {
                out.push_str(&format!("id={id}\n"));
            }
        }
        if let Some(name) = &self.name {
            if !name.is_empty() {
                out.push_str(&format!("name={name}\n"));
            }
        }
        if !self.ignore.is_empty() {
            out.push_str(&format!("ignore={}\n", self.ignore.join(", ")));
        }
        out
    }

    /// True if `rel` (slash-separated path relative to the pack root) matches any
    /// `ignore` pattern. `version.kittyconnect` itself is never ignored.
    pub fn is_ignored(&self, rel: &str) -> bool {
        if is_version_rel(rel) {
            return false;
        }
        let norm = normalize_rel(rel);
        self.ignore.iter().any(|pat| glob_match_rel(pat, &norm))
    }
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let idx = line.find(['=', ':'])?;
    let key = &line[..idx];
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ' ') {
        return None;
    }
    Some((key, &line[idx + 1..]))
}

fn clean_version(s: &str) -> Option<String> {
    let s = s.trim().trim_matches('"').trim_matches('\'').trim();
    if s.is_empty() || s.len() > 64 || s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

pub fn clean_id(s: &str) -> Option<String> {
    let s = s.trim().trim_matches('"').trim_matches('\'').trim();
    if s.is_empty() || s.len() > 80 || s.chars().any(|c| c.is_control() || matches!(c, '/' | '\\')) {
        return None;
    }
    Some(s.to_string())
}

pub fn clean_name(s: &str) -> Option<String> {
    let s = s.trim().trim_matches('"').trim_matches('\'').trim();
    if s.is_empty() || s.len() > 96 || s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(s.to_string())
}

/// Builds a clean stable pack ID slug from a human name or folder name
/// (e.g. `"Game 12"` -> `"game-12"`).
pub fn slugify_id(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(ch, '_' | '-') {
            if !out.is_empty() && !prev_dash {
                out.push(ch);
                prev_dash = true;
            }
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches(['-', '_']).to_string();
    clean_id(&trimmed)
}

pub fn normalize_rel(s: &str) -> String {
    s.replace('\\', "/").trim_matches('/').to_string()
}

pub fn is_version_rel(rel: &str) -> bool {
    normalize_rel(rel).eq_ignore_ascii_case(VERSION_FILE)
}

/// Glob matching for `ignore=` patterns against a normalized relative path.
/// Supports `*` (single segment), `**` (any depth), `?` (single char), and
/// folder prefixes (`saves` or `saves/` matches everything inside `saves/`).
pub fn glob_match_rel(pattern: &str, rel: &str) -> bool {
    let p = normalize_rel(pattern).to_ascii_lowercase();
    let r = normalize_rel(rel).to_ascii_lowercase();
    if p.is_empty() || r.is_empty() {
        return false;
    }
    if p == r {
        return true;
    }
    // Folder prefix shorthand: "saves" or "saves/**" matches "saves/world/level.dat".
    if !p.contains(['*', '?']) && r.starts_with(&format!("{p}/")) {
        return true;
    }
    if let Some(dir) = p.strip_suffix("/**") {
        if r == dir || r.starts_with(&format!("{dir}/")) {
            return true;
        }
    }
    // Basename-only pattern without '/' matches any path segment or the full path.
    if !p.contains('/') {
        let leaf = r.rsplit('/').next().unwrap_or(&r);
        if wildcard_match(p.as_bytes(), leaf.as_bytes(), true) {
            return true;
        }
    }
    wildcard_match_path(p.as_bytes(), r.as_bytes())
}

fn wildcard_match(pat: &[u8], text: &[u8], star_matches_slash: bool) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None::<usize>, 0usize);
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == b'?' && (star_matches_slash || text[ti] != b'/') || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            if !star_matches_slash && text[star_t] == b'/' {
                return false;
            }
            star_t += 1;
            ti = star_t;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn wildcard_match_path(pat: &[u8], text: &[u8]) -> bool {
    // Handle `**` (cross-directory) vs `*` (within segment).
    fn rec(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        if p.starts_with(b"**") {
            let mut rest = &p[2..];
            if rest.starts_with(b"/") {
                rest = &rest[1..];
                // `**/` can match zero directories too.
                if rec(rest, t) {
                    return true;
                }
            } else if rec(rest, t) {
                return true;
            }
            for i in 0..=t.len() {
                if rec(rest, &t[i..]) {
                    return true;
                }
            }
            return false;
        }
        if p[0] == b'*' {
            let rest = &p[1..];
            let mut i = 0;
            loop {
                if rec(rest, &t[i..]) {
                    return true;
                }
                if i >= t.len() || t[i] == b'/' {
                    break;
                }
                i += 1;
            }
            return false;
        }
        if t.is_empty() {
            return false;
        }
        if (p[0] == b'?' && t[0] != b'/') || p[0] == t[0] {
            rec(&p[1..], &t[1..])
        } else {
            false
        }
    }
    rec(pat, text)
}

/// Natural / semver-friendly version comparison (`0.8 < 1.0 < 1.2 < 1.10`,
/// `v1.0-beta < 1.0`, `1.0 == v1.0`).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let na = strip_v_prefix(a.trim());
    let nb = strip_v_prefix(b.trim());
    let (a_main, a_pre) = split_prerelease(na);
    let (b_main, b_pre) = split_prerelease(nb);

    let ta = tokenize_ver(a_main);
    let tb = tokenize_ver(b_main);
    let max_len = ta.len().max(tb.len());
    for i in 0..max_len {
        let ord = match (ta.get(i), tb.get(i)) {
            (Some(VerTok::Num(x)), Some(VerTok::Num(y))) => x.cmp(y),
            (Some(VerTok::Num(x)), None) => x.cmp(&0),
            (None, Some(VerTok::Num(y))) => 0u64.cmp(y),
            (Some(VerTok::Str(x)), Some(VerTok::Str(y))) => x.cmp(y),
            (Some(VerTok::Num(_)), Some(VerTok::Str(_))) => Ordering::Greater,
            (Some(VerTok::Str(_)), Some(VerTok::Num(_))) => Ordering::Less,
            (Some(VerTok::Str(_)), None) => Ordering::Greater,
            (None, Some(VerTok::Str(_))) => Ordering::Less,
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(pa), Some(pb)) => {
            let pa_t = tokenize_ver(pa);
            let pb_t = tokenize_ver(pb);
            for (x, y) in pa_t.iter().zip(pb_t.iter()) {
                let ord = match (x, y) {
                    (VerTok::Num(x), VerTok::Num(y)) => x.cmp(y),
                    (VerTok::Str(x), VerTok::Str(y)) => x.cmp(y),
                    (VerTok::Num(_), VerTok::Str(_)) => Ordering::Less,
                    (VerTok::Str(_), VerTok::Num(_)) => Ordering::Greater,
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            pa_t.len().cmp(&pb_t.len())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum VerTok {
    Num(u64),
    Str(String),
}

fn strip_v_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix('v').or_else(|| s.strip_prefix('V')) {
        if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            return rest;
        }
    }
    s
}

fn split_prerelease(s: &str) -> (&str, Option<&str>) {
    let s = s.split('+').next().unwrap_or(s);
    match s.split_once('-') {
        Some((m, p)) if !m.is_empty() && !p.is_empty() => (m, Some(p)),
        _ => (s, None),
    }
}

fn tokenize_ver(s: &str) -> Vec<VerTok> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let n = s[start..i].parse::<u64>().unwrap_or(0);
            out.push(VerTok::Num(n));
        } else if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            out.push(VerTok::Str(s[start..i].to_ascii_lowercase()));
        } else {
            i += 1;
        }
    }
    out
}

/// Suggests the next version number (`0.8` → `0.9`, `1.0` → `1.1`, `1.2.3` → `1.2.4`).
pub fn bump_version_string(cur: &str) -> String {
    let trimmed = cur.trim();
    if trimmed.is_empty() {
        return "1.0".into();
    }
    let prefix_v = trimmed.starts_with('v') || trimmed.starts_with('V');
    let body = strip_v_prefix(trimmed);
    let (main, _) = split_prerelease(body);
    let parts: Vec<&str> = main.split('.').collect();
    if parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        let mut nums: Vec<u64> = parts.iter().filter_map(|p| p.parse().ok()).collect();
        if let Some(last) = nums.last_mut() {
            *last = last.saturating_add(1);
            let joined = nums.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".");
            return if prefix_v { format!("v{joined}") } else { joined };
        }
    }
    format!("{trimmed}.1")
}

/// Reads and parses a specific `version.kittyconnect` file path.
pub fn read_version_file_path(path: &Path) -> Option<VersionSpec> {
    let fname = path.file_name()?.to_string_lossy();
    if !fname.eq_ignore_ascii_case(VERSION_FILE) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_VERSION_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    VersionSpec::parse(&text)
}

/// Reads and parses `<dir>/version.kittyconnect` if present.
pub fn read_version_file(dir: &Path) -> Option<VersionSpec> {
    let path = find_version_file_in_dir(dir)?;
    read_version_file_path(&path)
}

pub fn find_version_file_in_dir(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join(VERSION_FILE);
    if direct.is_file() {
        return Some(direct);
    }
    // Case-insensitive lookup for Linux/macOS if someone typed Version.kittyconnect.
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        if e.file_name().to_string_lossy().eq_ignore_ascii_case(VERSION_FILE) {
            let p = e.path();
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Writes `<dir>/version.kittyconnect` atomically.
pub fn write_version_file(dir: &Path, spec: &VersionSpec) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let target = dir.join(VERSION_FILE);
    let tmp = dir.join(format!(".{VERSION_FILE}.tmp"));
    std::fs::write(&tmp, spec.format().as_bytes())?;
    replace_file_safely(&tmp, &target).map_err(std::io::Error::other)?;
    Ok(target)
}

// ------------------------------------------------------------ virtual .zip

#[derive(Clone, Debug)]
pub struct ZipPackEntry {
    /// Clean slash-separated path relative to the pack root (e.g. `mods/a.jar`).
    pub rel: String,
    /// Exact entry name inside the `.zip` archive.
    pub zip_entry: String,
    /// Uncompressed byte length.
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct ZipPackInfo {
    /// Display folder name for the pack (either the zip's single top folder or file stem).
    pub root_name: String,
    pub spec: VersionSpec,
    pub entries: Vec<ZipPackEntry>,
}

pub fn is_zip_path(path: &Path) -> bool {
    path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}

/// Peeks inside a `.zip` archive to check if it contains `version.kittyconnect`
/// at its root or inside a single top-level directory. Returns `None` for normal
/// (non-versioned) zip files so they continue to be shared as single files.
pub fn inspect_zip_pack(zip_path: &Path) -> Option<ZipPackInfo> {
    if !is_zip_path(zip_path) {
        return None;
    }
    let file = File::open(zip_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;

    // Collect candidate file entries, filtering macOS/Windows junk and unsafe paths.
    let mut raw_files: Vec<(String, String, u64)> = Vec::new(); // (norm_name, exact_zip_name, size)
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i).ok()?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().to_string();
        let norm = raw_name.replace('\\', "/");
        let norm = norm.trim_start_matches("./").trim_matches('/');
        if norm.is_empty() || norm.starts_with("__MACOSX/") || norm == "__MACOSX" {
            continue;
        }
        let leaf = norm.rsplit('/').next().unwrap_or(norm);
        if leaf == ".DS_Store" || leaf.eq_ignore_ascii_case("Thumbs.db") {
            continue;
        }
        // Reject path traversal or absolute paths.
        if crate::share::safe_relative(norm).is_none() {
            continue;
        }
        raw_files.push((norm.to_string(), raw_name, entry.size()));
    }
    if raw_files.is_empty() {
        return None;
    }

    // Check if version.kittyconnect is at the root, or inside a single common top folder.
    let root_ver = raw_files.iter().find(|(n, _, _)| !n.contains('/') && n.eq_ignore_ascii_case(VERSION_FILE));
    let (strip_prefix, ver_zip_name, root_name) = if let Some((_, zname, _)) = root_ver {
        let stem = zip_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Pack".into());
        (None, zname.clone(), stem)
    } else {
        // Check whether every file shares one top-level folder and that folder has version.kittyconnect.
        let mut first_segs: HashSet<&str> = HashSet::new();
        for (n, _, _) in &raw_files {
            if let Some((seg, _)) = n.split_once('/') {
                first_segs.insert(seg);
            } else {
                // File at root alongside folders and it wasn't version.kittyconnect -> no single root.
                return None;
            }
        }
        if first_segs.len() != 1 {
            return None;
        }
        let top = first_segs.into_iter().next()?.to_string();
        let prefix = format!("{top}/");
        let nested_ver = raw_files.iter().find(|(n, _, _)| {
            n.strip_prefix(&prefix)
                .is_some_and(|rest| !rest.contains('/') && rest.eq_ignore_ascii_case(VERSION_FILE))
        })?;
        (Some(prefix), nested_ver.1.clone(), top)
    };

    // Read & parse version.kittyconnect from the archive.
    let spec = {
        let zf = archive.by_name(&ver_zip_name).ok()?;
        if zf.size() > MAX_VERSION_FILE_BYTES {
            return None;
        }
        let mut text = String::new();
        zf.take(MAX_VERSION_FILE_BYTES).read_to_string(&mut text).ok()?;
        VersionSpec::parse(&text)?
    };

    let mut entries = Vec::with_capacity(raw_files.len());
    for (norm, zip_entry, size) in raw_files {
        let rel = match &strip_prefix {
            Some(pref) => norm.strip_prefix(pref).unwrap_or(&norm).to_string(),
            None => norm,
        };
        if rel.is_empty() || crate::share::safe_relative(&rel).is_none() {
            continue;
        }
        entries.push(ZipPackEntry { rel, zip_entry, size });
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    Some(ZipPackInfo { root_name, spec, entries })
}

// ----------------------------------------- streaming zip hash / manifest / cache

static ZIP_HASH_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u64, u128, String), String>>> = OnceLock::new();
static ZIP_MANIFEST_CACHE: OnceLock<Mutex<HashMap<(PathBuf, u64, u128, String), Manifest>>> = OnceLock::new();
static ZIP_EXTRACT_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

fn zip_hash_cache() -> &'static Mutex<HashMap<(PathBuf, u64, u128, String), String>> {
    ZIP_HASH_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn zip_manifest_cache() -> &'static Mutex<HashMap<(PathBuf, u64, u128, String), Manifest>> {
    ZIP_MANIFEST_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn zip_extract_lock(key: &str) -> Arc<Mutex<()>> {
    let mut map = ZIP_EXTRACT_LOCKS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    if map.len() > 256 {
        map.clear();
    }
    map.entry(key.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

/// Computes the SHA-256 of a `.zip` entry by streaming decompression (no disk writes).
pub fn hash_zip_entry(zip_path: &Path, entry_name: &str, stop: &AtomicBool) -> std::io::Result<String> {
    let meta = std::fs::metadata(zip_path)?;
    let key = (zip_path.to_path_buf(), meta.len(), swarm::mtime_nanos(&meta), entry_name.to_string());
    if let Some(h) = zip_hash_cache().lock().unwrap().get(&key).cloned() {
        return Ok(h);
    }
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut zf = archive.by_name(entry_name).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF];
    loop {
        if stop.load(AtomicOrdering::Relaxed) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = zf.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = swarm::hex(&hasher.finalize());
    let mut cache = zip_hash_cache().lock().unwrap();
    if cache.len() > 2000 {
        cache.clear();
    }
    cache.insert(key, digest.clone());
    Ok(digest)
}

/// Builds a verified Swarm piece [`Manifest`] for one uncompressed entry inside
/// a `.zip` by streaming it in memory (no disk extraction needed until served).
pub fn manifest_from_zip_entry(
    zip_path: &Path,
    entry_name: &str,
    display_name: &str,
    stop: &AtomicBool,
) -> std::io::Result<Manifest> {
    let meta = std::fs::metadata(zip_path)?;
    let key = (zip_path.to_path_buf(), meta.len(), swarm::mtime_nanos(&meta), entry_name.to_string());
    if let Some(mut m) = zip_manifest_cache().lock().unwrap().get(&key).cloned() {
        m.name = display_name.to_string();
        return Ok(m);
    }
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut zf = archive.by_name(entry_name).map_err(|e| std::io::Error::other(e.to_string()))?;
    let size = zf.size();
    let chunk_size = swarm::choose_chunk_size(size);
    let n_pieces = if size == 0 { 1 } else { size.div_ceil(chunk_size) as usize };
    let mut pieces = Vec::with_capacity(n_pieces);
    let mut buf = vec![0u8; STREAM_BUF];
    let mut full_hasher = Sha256::new();

    if size == 0 {
        pieces.push(swarm::hex(&Sha256::digest([])));
    } else {
        let mut remaining_total = size;
        for _ in 0..n_pieces {
            let want_chunk = chunk_size.min(remaining_total);
            let mut left = want_chunk;
            let mut hasher = Sha256::new();
            while left > 0 {
                if stop.load(AtomicOrdering::Relaxed) {
                    return Err(std::io::Error::other("stopped"));
                }
                let step = buf.len().min(left as usize);
                let n = zf.read(&mut buf[..step])?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "zip entry truncated while hashing",
                    ));
                }
                hasher.update(&buf[..n]);
                full_hasher.update(&buf[..n]);
                left -= n as u64;
            }
            remaining_total -= want_chunk;
            pieces.push(swarm::hex(&hasher.finalize()));
        }
    }
    let swarm_id = Manifest::compute_id(size, chunk_size, &pieces);
    let manifest = Manifest {
        v: swarm::SWARM_PROTO,
        swarm_id,
        name: display_name.to_string(),
        size,
        chunk_size,
        pieces,
    };
    let full_sha = swarm::hex(&full_hasher.finalize());
    {
        let mut hcache = zip_hash_cache().lock().unwrap();
        if hcache.len() > 2000 {
            hcache.clear();
        }
        hcache.insert(key.clone(), full_sha);
    }
    {
        let mut mcache = zip_manifest_cache().lock().unwrap();
        if mcache.len() > 512 {
            mcache.clear();
        }
        mcache.insert(key, manifest.clone());
    }
    Ok(manifest)
}

/// Directory holding lazily extracted zip entries needed for random-access chunk serving.
pub fn zip_cache_dir() -> PathBuf {
    let dir = crate::portable::swarm_dir().join("zipcache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Materializes a single `.zip` entry on demand into `<swarm_dir>/zipcache/` so
/// parallel random-access chunk reads (`share.rs` & `SwarmServer`) can seek freely.
/// Entries that receivers skip (unchanged files) are never extracted.
pub fn materialize_zip_entry(zip_path: &Path, entry_name: &str) -> std::io::Result<PathBuf> {
    let meta = std::fs::metadata(zip_path)?;
    let mt = swarm::mtime_nanos(&meta);
    let mut kh = Sha256::new();
    kh.update(zip_path.to_string_lossy().as_bytes());
    kh.update(b"\0");
    kh.update(meta.len().to_le_bytes());
    kh.update(mt.to_le_bytes());
    kh.update(b"\0");
    kh.update(entry_name.as_bytes());
    let key = swarm::hex(&kh.finalize())[..24].to_string();

    let dir = zip_cache_dir();
    let target = dir.join(format!("{key}.bin"));
    if target.is_file() {
        return Ok(target);
    }

    let lock = zip_extract_lock(&key);
    let _guard = lock.lock().unwrap();
    if target.is_file() {
        return Ok(target);
    }

    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut zf = archive.by_name(entry_name).map_err(|e| std::io::Error::other(e.to_string()))?;
    let tmp = dir.join(format!(".{key}.tmp"));
    {
        let mut out = File::create(&tmp)?;
        let mut buf = vec![0u8; STREAM_BUF];
        loop {
            let n = zf.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
        out.flush()?;
    }
    if let Err(e) = replace_file_safely(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::other(e));
    }
    Ok(target)
}

/// Removes cached extracted `.zip` entries (called when stopping/clearing share).
pub fn clear_zip_cache() {
    let dir = crate::portable::swarm_dir().join("zipcache");
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Extracts only the specified unchanged entries from a receiver's local `.zip`
/// directly into `target_dir` (no re-compression!).
pub fn extract_unchanged_from_local_zip(
    zip_path: &Path,
    target_dir: &Path,
    entries: &[(String, String)],
    stop: &AtomicBool,
) -> Result<usize, String> {
    if entries.is_empty() {
        return Ok(0);
    }
    let file = File::open(zip_path).map_err(|e| format!("Couldn't open {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Couldn't read zip: {e}"))?;
    let mut buf = vec![0u8; STREAM_BUF];
    let mut count = 0usize;
    for (rel, zip_entry) in entries {
        if stop.load(AtomicOrdering::Relaxed) {
            return Err("Cancelled.".into());
        }
        let Some(safe) = crate::share::safe_relative(rel) else { continue };
        let dest = target_dir.join(&safe);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Couldn't create {}: {e}", parent.display()))?;
        }
        let mut zf = archive.by_name(zip_entry).map_err(|e| format!("Missing {rel} in local zip: {e}"))?;
        let tmp = dest.with_file_name(format!(
            ".{}.kc.tmp",
            dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into())
        ));
        {
            let mut out = File::create(&tmp).map_err(|e| format!("Couldn't create {}: {e}", dest.display()))?;
            loop {
                if stop.load(AtomicOrdering::Relaxed) {
                    drop(out);
                    let _ = std::fs::remove_file(&tmp);
                    return Err("Cancelled.".into());
                }
                let n = zf.read(&mut buf).map_err(|e| format!("Couldn't extract {rel}: {e}"))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n]).map_err(|e| format!("Couldn't write {rel}: {e}"))?;
            }
            out.flush().map_err(|e| format!("Couldn't flush {rel}: {e}"))?;
        }
        replace_file_safely(&tmp, &dest)?;
        count += 1;
    }
    Ok(count)
}

// --------------------------------------------------- wire & diff structures

/// Compact pack header included in `"list"` replies (backward-compatible).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackSummary {
    pub root: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(rename = "versionFileId")]
    pub version_file_id: u64,
    #[serde(rename = "fileCount")]
    pub file_count: usize,
    #[serde(rename = "totalSize")]
    pub total_size: u64,
    #[serde(default, rename = "fromZip")]
    pub from_zip: bool,
}

/// One hashed entry inside a `"pack_manifest"` response.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackManifestEntry {
    pub id: u64,
    /// Relative path inside the pack root (e.g. `mods/a.jar`).
    pub rel: String,
    /// Full shared name (e.g. `MyPack/mods/a.jar`).
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// Full per-file hash manifest for a versioned pack.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackManifest {
    pub root: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    pub entries: Vec<PackManifestEntry>,
}

// ---------------------------------------------------- local pack state store

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstalledPack {
    pub key: String,
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub dir: PathBuf,
    pub version: String,
    #[serde(default)]
    pub files: Vec<String>,
    /// Auto-seed this pack's files to whichever hub you join (defaults on).
    #[serde(default = "default_true")]
    pub auto_seed: bool,
    #[serde(default)]
    pub updated_at: u64,
}

impl InstalledPack {
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.root)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PackStoreFile {
    v: u8,
    packs: Vec<InstalledPack>,
}

static PACK_STORE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn pack_store_lock() -> &'static Mutex<()> {
    PACK_STORE_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn pack_key(id: Option<&str>, name: Option<&str>, root: &str) -> String {
    if let Some(i) = id.filter(|s| !s.is_empty()) {
        format!("id:{}", i.to_ascii_lowercase())
    } else if let Some(n) = name.filter(|s| !s.is_empty()) {
        format!("name:{}", n.to_ascii_lowercase())
    } else {
        format!("root:{}", root.to_ascii_lowercase())
    }
}

fn pack_store_path(swarm_dir: &Path) -> PathBuf {
    swarm_dir.join("packs.json")
}

fn load_installed_packs_unlocked(swarm_dir: &Path) -> Vec<InstalledPack> {
    let path = pack_store_path(swarm_dir);
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<PackStoreFile>(&b).ok())
        .map(|f| f.packs)
        .unwrap_or_default()
}

fn write_installed_packs_unlocked(swarm_dir: &Path, packs: Vec<InstalledPack>) {
    let _ = std::fs::create_dir_all(swarm_dir);
    let path = pack_store_path(swarm_dir);
    let tmp = swarm_dir.join(".packs.json.tmp");
    let data = PackStoreFile { v: 2, packs };
    if let Ok(bytes) = serde_json::to_vec_pretty(&data) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = replace_file_safely(&tmp, &path);
        }
    }
}

pub fn load_installed_packs(swarm_dir: &Path) -> Vec<InstalledPack> {
    let _g = pack_store_lock().lock().unwrap();
    load_installed_packs_unlocked(swarm_dir)
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn ids_conflict(a: Option<&str>, b: Option<&str>) -> bool {
    match (a.filter(|s| !s.is_empty()), b.filter(|s| !s.is_empty())) {
        (Some(x), Some(y)) => !x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

fn find_matching_index(
    packs: &[InstalledPack],
    id: Option<&str>,
    name: Option<&str>,
    root: &str,
) -> Option<usize> {
    if let Some(id_val) = id.filter(|s| !s.is_empty()) {
        if let Some(idx) = packs
            .iter()
            .position(|p| p.id.as_deref().is_some_and(|i| i.eq_ignore_ascii_case(id_val)))
        {
            return Some(idx);
        }
    }
    if let Some(name_val) = name.filter(|s| !s.is_empty()) {
        if let Some(idx) = packs.iter().position(|p| {
            !ids_conflict(id, p.id.as_deref())
                && p.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(name_val))
        }) {
            return Some(idx);
        }
    }
    packs.iter().position(|p| {
        !ids_conflict(id, p.id.as_deref()) && p.root.eq_ignore_ascii_case(root)
    })
}

pub fn find_installed_pack(
    swarm_dir: &Path,
    id: Option<&str>,
    name: Option<&str>,
    root: &str,
) -> Option<InstalledPack> {
    let packs = load_installed_packs(swarm_dir);
    find_matching_index(&packs, id, name, root).map(|i| packs[i].clone())
}

/// Saves or updates an installed pack in `packs.json`, returning the updated
/// record and the previous directory if the pack moved.
pub fn save_installed_pack(
    swarm_dir: &Path,
    root: &str,
    id: Option<String>,
    name: Option<String>,
    dir: PathBuf,
    version: String,
    files: Vec<String>,
) -> (InstalledPack, Option<PathBuf>) {
    let _g = pack_store_lock().lock().unwrap();
    let mut packs = load_installed_packs_unlocked(swarm_dir);
    let key = pack_key(id.as_deref(), name.as_deref(), root);

    let existing = find_matching_index(&packs, id.as_deref(), name.as_deref(), root)
        .or_else(|| packs.iter().position(|p| p.key == key || same_path(&p.dir, &dir)))
        .map(|i| packs[i].clone());

    let auto_seed = existing.as_ref().map(|p| p.auto_seed).unwrap_or(true);
    let prev_dir = existing
        .as_ref()
        .filter(|p| !same_path(&p.dir, &dir))
        .map(|p| p.dir.clone());
    let merged_files = if !files.is_empty() {
        files
    } else if prev_dir.is_none() {
        existing.as_ref().map(|p| p.files.clone()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let merged_name = name.or_else(|| existing.as_ref().and_then(|p| p.name.clone()));
    let merged_id = id.or_else(|| existing.as_ref().and_then(|p| p.id.clone()));
    let final_key = pack_key(merged_id.as_deref(), merged_name.as_deref(), root);

    packs.retain(|p| {
        if same_path(&p.dir, &dir) || p.key == final_key || p.key == key {
            return false;
        }
        if let Some(ref ex) = existing {
            if p.key == ex.key {
                return false;
            }
        }
        true
    });

    let rec = InstalledPack {
        key: final_key,
        root: root.to_string(),
        id: merged_id,
        name: merged_name,
        dir,
        version,
        files: merged_files,
        auto_seed,
        updated_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    };
    packs.insert(0, rec.clone());
    packs.truncate(200);
    write_installed_packs_unlocked(swarm_dir, packs);
    (rec, prev_dir)
}

/// Registers (or relocates) a pack from a user-selected `version.kittyconnect`
/// file path. Returns `(pack, old_dir_if_moved)`.
pub fn register_located_version_file(
    swarm_dir: &Path,
    version_file: &Path,
) -> Result<(InstalledPack, Option<PathBuf>), String> {
    let fname = version_file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if !fname.eq_ignore_ascii_case(VERSION_FILE) {
        return Err(format!("Please choose a file named {VERSION_FILE}."));
    }
    let spec = read_version_file_path(version_file)
        .ok_or_else(|| format!("Couldn't read a valid version from {}.", version_file.display()))?;
    let dir = version_file
        .parent()
        .ok_or_else(|| "Selected file has no parent folder.".to_string())?
        .to_path_buf();
    let root = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Pack".into());
    Ok(save_installed_pack(
        swarm_dir,
        &root,
        spec.id,
        spec.name,
        dir,
        spec.version,
        Vec::new(),
    ))
}

/// Result of merging auto-discovered `version.kittyconnect` files into `packs.json`.
#[derive(Clone, Debug, Default)]
pub struct ScanMergeResult {
    /// Brand-new packs discovered on disk.
    pub discovered: Vec<InstalledPack>,
    /// Existing packs whose saved folder went missing and were automatically relocated:
    /// `(updated_pack, old_dir)`.
    pub relocated: Vec<(InstalledPack, PathBuf)>,
    /// Existing packs confirmed intact at their current location.
    pub confirmed: usize,
    /// Alternate duplicate copies found on disk for a pack key (`pack_key -> dirs`).
    pub alternates: HashMap<String, Vec<PathBuf>>,
}

fn path_penalty(dir: &Path) -> u8 {
    let s = dir.to_string_lossy().to_ascii_lowercase();
    if s.contains("$recycle.bin") || s.contains("/.trash") || s.contains("\\trash\\") {
        3
    } else if s.contains("backup") || s.contains("\\temp\\") || s.contains("/tmp/") || s.contains("old") {
        2
    } else {
        0
    }
}

fn dir_mtime_secs(ver_path: &Path) -> u64 {
    std::fs::metadata(ver_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Merges a list of discovered `version.kittyconnect` file paths into `packs.json`.
///
/// - Never overwrites an already-valid user-chosen path in `packs.json`.
/// - Automatically relocates missing/moved packs when a matching `id`/`name`/`root` is found.
/// - Picks the highest version (then newest mtime, avoiding backup/temp paths) if multiple copies exist.
pub fn register_scanned_version_files(swarm_dir: &Path, found_files: &[PathBuf]) -> ScanMergeResult {
    struct Cand {
        ver_path: PathBuf,
        dir: PathBuf,
        root: String,
        spec: VersionSpec,
        mtime: u64,
        penalty: u8,
    }

    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut groups: HashMap<String, Vec<Cand>> = HashMap::new();

    for vf in found_files {
        let Some(spec) = read_version_file_path(vf) else { continue };
        let Some(dir) = vf.parent().map(|p| p.to_path_buf()) else { continue };
        let norm_dir = dir.to_string_lossy().to_ascii_lowercase();
        if !seen_dirs.insert(norm_dir) {
            continue;
        }
        let root = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Pack".into());
        let gkey = pack_key(spec.id.as_deref(), spec.name.as_deref(), &root);
        let mtime = dir_mtime_secs(vf);
        let penalty = path_penalty(&dir);
        groups.entry(gkey).or_default().push(Cand {
            ver_path: vf.clone(),
            dir,
            root,
            spec,
            mtime,
            penalty,
        });
    }

    let _g = pack_store_lock().lock().unwrap();
    let mut packs = load_installed_packs_unlocked(swarm_dir);
    let mut result = ScanMergeResult::default();
    let mut dirty = false;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);

    for (_gkey, mut cands) in groups {
        // Rank best candidate first: lowest penalty -> highest version -> newest mtime.
        cands.sort_by(|a, b| {
            a.penalty
                .cmp(&b.penalty)
                .then_with(|| compare_versions(&b.spec.version, &a.spec.version))
                .then_with(|| b.mtime.cmp(&a.mtime))
        });

        let sample = &cands[0];
        let existing_idx = find_matching_index(
            &packs,
            sample.spec.id.as_deref(),
            sample.spec.name.as_deref(),
            &sample.root,
        )
        .or_else(|| {
            cands
                .iter()
                .find_map(|c| packs.iter().position(|p| same_path(&p.dir, &c.dir)))
        });

        if let Some(idx) = existing_idx {
            let cur_dir = packs[idx].dir.clone();
            // If current saved dir is still valid on disk, keep it (don't clobber user choice).
            if let Some(cur_cand) = cands.iter().find(|c| same_path(&c.dir, &cur_dir)) {
                let p = &mut packs[idx];
                if p.version != cur_cand.spec.version
                    || p.id != cur_cand.spec.id
                    || p.name != cur_cand.spec.name
                {
                    p.version = cur_cand.spec.version.clone();
                    if cur_cand.spec.id.is_some() {
                        p.id = cur_cand.spec.id.clone();
                    }
                    if cur_cand.spec.name.is_some() {
                        p.name = cur_cand.spec.name.clone();
                    }
                    p.key = pack_key(p.id.as_deref(), p.name.as_deref(), &p.root);
                    p.updated_at = now;
                    dirty = true;
                }
                let pkey = p.key.clone();
                let alts: Vec<PathBuf> = cands
                    .iter()
                    .filter(|c| !same_path(&c.dir, &cur_dir))
                    .map(|c| c.dir.clone())
                    .collect();
                if !alts.is_empty() {
                    result.alternates.insert(pkey, alts);
                }
                result.confirmed += 1;
            } else if read_version_file(&cur_dir).is_some() {
                // Saved dir exists & valid even if scan didn't cover its volume.
                let pkey = packs[idx].key.clone();
                let alts: Vec<PathBuf> = cands.iter().map(|c| c.dir.clone()).collect();
                if !alts.is_empty() {
                    result.alternates.insert(pkey, alts);
                }
                result.confirmed += 1;
            } else {
                // Saved dir went missing -> relocate automatically to best discovered copy!
                let best = &cands[0];
                let old_dir = packs[idx].dir.clone();
                let p = &mut packs[idx];
                p.dir = best.dir.clone();
                p.root = best.root.clone();
                p.version = best.spec.version.clone();
                if best.spec.id.is_some() {
                    p.id = best.spec.id.clone();
                }
                if best.spec.name.is_some() {
                    p.name = best.spec.name.clone();
                }
                p.key = pack_key(p.id.as_deref(), p.name.as_deref(), &p.root);
                p.updated_at = now;
                let updated = p.clone();
                let alts: Vec<PathBuf> = cands[1..].iter().map(|c| c.dir.clone()).collect();
                if !alts.is_empty() {
                    result.alternates.insert(updated.key.clone(), alts);
                }
                result.relocated.push((updated, old_dir));
                dirty = true;
            }
        } else {
            let best = &cands[0];
            let _ = &best.ver_path;
            let key = pack_key(best.spec.id.as_deref(), best.spec.name.as_deref(), &best.root);
            let rec = InstalledPack {
                key: key.clone(),
                root: best.root.clone(),
                id: best.spec.id.clone(),
                name: best.spec.name.clone(),
                dir: best.dir.clone(),
                version: best.spec.version.clone(),
                files: Vec::new(),
                auto_seed: true,
                updated_at: now,
            };
            let alts: Vec<PathBuf> = cands[1..].iter().map(|c| c.dir.clone()).collect();
            if !alts.is_empty() {
                result.alternates.insert(key, alts);
            }
            packs.insert(0, rec.clone());
            result.discovered.push(rec);
            dirty = true;
        }
    }

    if dirty {
        packs.truncate(200);
        write_installed_packs_unlocked(swarm_dir, packs);
    }
    result
}

pub fn set_pack_auto_seed(swarm_dir: &Path, key: &str, auto_seed: bool) -> Option<InstalledPack> {
    let _g = pack_store_lock().lock().unwrap();
    let mut packs = load_installed_packs_unlocked(swarm_dir);
    let mut updated = None;
    for p in &mut packs {
        if p.key == key {
            p.auto_seed = auto_seed;
            updated = Some(p.clone());
            break;
        }
    }
    if updated.is_some() {
        write_installed_packs_unlocked(swarm_dir, packs);
    }
    updated
}

pub fn remove_installed_pack(swarm_dir: &Path, key: &str) -> Option<InstalledPack> {
    let _g = pack_store_lock().lock().unwrap();
    let mut packs = load_installed_packs_unlocked(swarm_dir);
    let idx = packs.iter().position(|p| p.key == key)?;
    let removed = packs.remove(idx);
    write_installed_packs_unlocked(swarm_dir, packs);
    Some(removed)
}

/// Checks if a tracked pack's directory still exists and contains a valid `version.kittyconnect`.
pub fn pack_dir_status(pack: &InstalledPack) -> (bool, Option<VersionSpec>) {
    if !pack.dir.is_dir() {
        return (false, None);
    }
    match read_version_file(&pack.dir) {
        Some(spec) => {
            if ids_conflict(pack.id.as_deref(), spec.id.as_deref()) {
                (false, None)
            } else {
                (true, Some(spec))
            }
        }
        None => (false, None),
    }
}

// -------------------------------------------------------- receiver diffing

#[derive(Clone, Debug)]
pub struct PackDiff {
    pub root: String,
    pub remote_version: String,
    pub local_version: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
    pub target_dir: PathBuf,
    /// When this pack was previously tracked at another folder that no longer exists
    /// (user moved or renamed it), so the UI can offer Auto-find / Locate before redownloading.
    pub missing_prev_dir: Option<PathBuf>,
    /// When the user has an older `<root>.zip` on disk that wasn't unzipped yet,
    /// unchanged files can be unpacked locally from it instead of re-downloaded.
    pub local_zip: Option<PathBuf>,
    /// `"fresh" | "update" | "up_to_date" | "repair" | "older"`
    pub status: String,
    pub changed_ids: Vec<u64>,
    pub new_ids: Vec<u64>,
    pub unchanged_ids: Vec<u64>,
    pub ignored_ids: Vec<u64>,
    pub version_file_id: Option<u64>,
    pub removed_rels: Vec<String>,
    /// `(rel, zip_entry)` pairs to extract locally from `local_zip` on update.
    pub local_zip_extract: Vec<(String, String)>,
    pub download_bytes: u64,
    pub saved_bytes: u64,
    pub total_bytes: u64,
    pub all_remote_rels: Vec<String>,
    pub file_statuses: HashMap<u64, &'static str>,
}

fn sha256_file_bounded(path: &Path, stop: &AtomicBool) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; STREAM_BUF];
    loop {
        if stop.load(AtomicOrdering::Relaxed) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(swarm::hex(&h.finalize()))
}

/// Walks `dir` recursively to collect normalized slash-separated relative paths of
/// regular non-hidden files (used to detect obsolete files removed in a new pack
/// version when `target_dir` already contains a verified `version.kittyconnect`).
fn walk_pack_disk_files(dir: &Path, stop: &AtomicBool) -> Vec<String> {
    const MAX_FILES: usize = 50_000;
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(dir.to_path_buf(), String::new())];
    while let Some((cur, prefix)) = stack.pop() {
        if stop.load(AtomicOrdering::Relaxed) || out.len() >= MAX_FILES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else { continue };
        for entry in rd.flatten() {
            if stop.load(AtomicOrdering::Relaxed) || out.len() >= MAX_FILES {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            if fname.is_empty()
                || fname.starts_with('.')
                || fname.eq_ignore_ascii_case("Thumbs.db")
                || fname.eq_ignore_ascii_case("desktop.ini")
                || fname == "__MACOSX"
            {
                continue;
            }
            let rel = if prefix.is_empty() {
                fname.clone()
            } else {
                format!("{prefix}/{fname}")
            };
            if ft.is_dir() {
                stack.push((entry.path(), rel));
            } else if ft.is_file() {
                out.push(normalize_rel(&rel));
            }
        }
    }
    out.sort();
    out
}

/// Computes a per-file diff between the remote pack manifest and the receiver's
/// local folder (or local `.zip` fallback).
pub fn compute_pack_diff(
    manifest: &PackManifest,
    inbox: &Path,
    custom_dir: Option<&Path>,
    swarm_dir: &Path,
    stop: &AtomicBool,
) -> PackDiff {
    compute_pack_diff_with_extra_scan_roots(manifest, inbox, custom_dir, swarm_dir, None, stop)
}

/// Same as [`compute_pack_diff`], with optional explicit scan roots (used by tests
/// to verify automatic discovery outside `inbox` without touching the real user home).
pub fn compute_pack_diff_with_extra_scan_roots(
    manifest: &PackManifest,
    inbox: &Path,
    custom_dir: Option<&Path>,
    swarm_dir: &Path,
    scan_roots_override: Option<&[PathBuf]>,
    stop: &AtomicBool,
) -> PackDiff {
    let spec = VersionSpec {
        version: manifest.version.clone(),
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        ignore: manifest.ignore.clone(),
    };
    let mut installed = find_installed_pack(
        swarm_dir,
        manifest.id.as_deref(),
        manifest.name.as_deref(),
        &manifest.root,
    );

    let safe_root = crate::share::safe_relative(&manifest.root).unwrap_or_else(|| PathBuf::from("Pack"));
    let default_dir = inbox.join(&safe_root);

    let is_valid_installed = |rec: &InstalledPack| -> bool {
        rec.dir.is_dir()
            && read_version_file(&rec.dir)
                .map(|s| !ids_conflict(manifest.id.as_deref(), s.id.as_deref()))
                .unwrap_or(false)
    };

    // If the user didn't pick a custom folder, we don't have a valid tracked folder yet,
    // and the default inbox subfolder doesn't already have this pack's version.kittyconnect,
    // run a fast zero-UAC local scan (Downloads, Desktop, Documents, Games, etc.) so an
    // existing copy on the user's PC is updated in place instead of duplicated into inbox!
    if custom_dir.is_none() {
        let already_valid = installed.as_ref().is_some_and(is_valid_installed);
        let default_has_pack = read_version_file(&default_dir)
            .is_some_and(|s| !ids_conflict(manifest.id.as_deref(), s.id.as_deref()));
        if !already_valid && !default_has_pack {
            let missing_dirs: Vec<PathBuf> = installed
                .as_ref()
                .filter(|r| !r.dir.is_dir())
                .map(|r| r.dir.clone())
                .into_iter()
                .collect();
            let found = match scan_roots_override {
                Some(roots) => crate::pack_scan::pruned_walk_roots(roots, Some(4), Some(std::time::Duration::from_secs(3)), stop),
                None => crate::pack_scan::quick_local_scan(inbox, &missing_dirs, stop),
            };
            if !found.is_empty() {
                register_scanned_version_files(swarm_dir, &found);
                installed = find_installed_pack(
                    swarm_dir,
                    manifest.id.as_deref(),
                    manifest.name.as_deref(),
                    &manifest.root,
                );
            }
        }
    }

    let mut missing_prev_dir: Option<PathBuf> = None;
    let target_dir = if let Some(d) = custom_dir {
        d.to_path_buf()
    } else if let Some(ref rec) = installed {
        let dir_valid = rec.dir.is_dir()
            && read_version_file(&rec.dir)
                .map(|s| !ids_conflict(manifest.id.as_deref(), s.id.as_deref()))
                .unwrap_or(true);
        if dir_valid {
            rec.dir.clone()
        } else {
            missing_prev_dir = Some(rec.dir.clone());
            default_dir.clone()
        }
    } else {
        default_dir.clone()
    };

    // Check local folder first; if no version.kittyconnect exists there, check for `<inbox>/<root>.zip`.
    let folder_spec = read_version_file(&target_dir);
    let mut local_zip: Option<PathBuf> = None;
    let mut local_zip_map: HashMap<String, (String, u64)> = HashMap::new(); // rel_lower -> (zip_entry, size)
    let mut local_version = folder_spec.as_ref().map(|s| s.version.clone());

    if folder_spec.is_none() && custom_dir.is_none() && !target_dir.is_dir() {
        let zip_cand = inbox.join(format!("{}.zip", safe_root.to_string_lossy()));
        if let Some(zinfo) = inspect_zip_pack(&zip_cand) {
            let id_matches = match (&manifest.id, &zinfo.spec.id) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => true,
            };
            if id_matches {
                local_version = Some(zinfo.spec.version.clone());
                for e in zinfo.entries {
                    local_zip_map.insert(normalize_rel(&e.rel).to_ascii_lowercase(), (e.zip_entry, e.size));
                }
                local_zip = Some(zip_cand);
            }
        }
    }

    let mut changed_ids = Vec::new();
    let mut new_ids = Vec::new();
    let mut unchanged_ids = Vec::new();
    let mut ignored_ids = Vec::new();
    let mut version_file_id = None;
    let mut local_zip_extract = Vec::new();
    let mut file_statuses: HashMap<u64, &'static str> = HashMap::new();
    let mut download_bytes = 0u64;
    let mut saved_bytes = 0u64;
    let mut total_bytes = 0u64;
    let mut remote_rels_lower: HashSet<String> = HashSet::new();
    let mut all_remote_rels: Vec<String> = Vec::with_capacity(manifest.entries.len());

    for entry in &manifest.entries {
        if stop.load(AtomicOrdering::Relaxed) {
            break;
        }
        total_bytes = total_bytes.saturating_add(entry.size);
        let rel_norm = normalize_rel(&entry.rel);
        remote_rels_lower.insert(rel_norm.to_ascii_lowercase());
        all_remote_rels.push(rel_norm.clone());

        let is_ver = is_version_rel(&rel_norm);
        if is_ver {
            version_file_id = Some(entry.id);
        }

        let Some(safe_rel) = crate::share::safe_relative(&rel_norm) else {
            continue;
        };
        let local_path = target_dir.join(&safe_rel);

        // Ignored files: preserve existing local copy untouched; only download if missing.
        if !is_ver && spec.is_ignored(&rel_norm) {
            if local_path.is_file() {
                ignored_ids.push(entry.id);
                saved_bytes = saved_bytes.saturating_add(entry.size);
                file_statuses.insert(entry.id, "ignored");
                continue;
            }
        }

        // Compare against local disk file first.
        if let Ok(meta) = std::fs::metadata(&local_path) {
            if meta.is_file() {
                let same = if meta.len() == entry.size {
                    sha256_file_bounded(&local_path, stop)
                        .map(|h| h.eq_ignore_ascii_case(&entry.sha256))
                        .unwrap_or(false)
                } else {
                    false
                };
                if same {
                    unchanged_ids.push(entry.id);
                    saved_bytes = saved_bytes.saturating_add(entry.size);
                    file_statuses.insert(entry.id, "unchanged");
                } else {
                    changed_ids.push(entry.id);
                    download_bytes = download_bytes.saturating_add(entry.size);
                    file_statuses.insert(entry.id, if is_ver { "version" } else { "changed" });
                }
                continue;
            }
        }

        // Fallback: compare against an un-extracted local `.zip` if present.
        if let Some(ref zpath) = local_zip {
            if let Some((zentry, zsize)) = local_zip_map.get(&rel_norm.to_ascii_lowercase()) {
                let same = if *zsize == entry.size {
                    hash_zip_entry(zpath, zentry, stop)
                        .map(|h| h.eq_ignore_ascii_case(&entry.sha256))
                        .unwrap_or(false)
                } else {
                    false
                };
                if same {
                    unchanged_ids.push(entry.id);
                    saved_bytes = saved_bytes.saturating_add(entry.size);
                    local_zip_extract.push((rel_norm, zentry.clone()));
                    file_statuses.insert(entry.id, "unchanged");
                } else {
                    changed_ids.push(entry.id);
                    download_bytes = download_bytes.saturating_add(entry.size);
                    file_statuses.insert(entry.id, if is_ver { "version" } else { "changed" });
                }
                continue;
            }
        }

        // Not present locally at all.
        new_ids.push(entry.id);
        download_bytes = download_bytes.saturating_add(entry.size);
        file_statuses.insert(entry.id, if is_ver { "version" } else { "new" });
    }

    // Identify files removed since the previously installed version.
    // Prefer the exact tracked file list from `packs.json`, and when `target_dir`
    // already holds a verified `version.kittyconnect` whose prior file list wasn't
    // recorded yet (e.g. first update after auto-discovery or manual locate), scan
    // `target_dir` while preserving every remote/local `ignore` rule!
    let mut removed_rels = Vec::new();
    let mut removed_seen: HashSet<String> = HashSet::new();
    let has_tracked_files = installed
        .as_ref()
        .is_some_and(|rec| same_path(&rec.dir, &target_dir) && !rec.files.is_empty());
    if has_tracked_files {
        if let Some(ref rec) = installed {
            for prev_rel in &rec.files {
                let norm = normalize_rel(prev_rel);
                if is_version_rel(&norm)
                    || spec.is_ignored(&norm)
                    || folder_spec.as_ref().is_some_and(|fs| fs.is_ignored(&norm))
                {
                    continue;
                }
                let low = norm.to_ascii_lowercase();
                if !remote_rels_lower.contains(&low) && removed_seen.insert(low) {
                    if let Some(safe) = crate::share::safe_relative(&norm) {
                        if target_dir.join(&safe).is_file() {
                            removed_rels.push(norm);
                        }
                    }
                }
            }
        }
    } else if let Some(ref fspec) = folder_spec {
        if !ids_conflict(manifest.id.as_deref(), fspec.id.as_deref()) {
            for disk_rel in walk_pack_disk_files(&target_dir, stop) {
                if is_version_rel(&disk_rel) || spec.is_ignored(&disk_rel) || fspec.is_ignored(&disk_rel) {
                    continue;
                }
                let low = disk_rel.to_ascii_lowercase();
                if !remote_rels_lower.contains(&low) && removed_seen.insert(low) {
                    removed_rels.push(disk_rel);
                }
            }
        }
    }

    let needs_download = !changed_ids.is_empty() || !new_ids.is_empty();
    let status = match &local_version {
        None => {
            if !unchanged_ids.is_empty() && !needs_download {
                "up_to_date".to_string()
            } else if !unchanged_ids.is_empty() {
                "update".to_string()
            } else {
                "fresh".to_string()
            }
        }
        Some(lv) => match compare_versions(lv, &manifest.version) {
            Ordering::Less => {
                if needs_download || !removed_rels.is_empty() || !local_zip_extract.is_empty() {
                    "update".to_string()
                } else {
                    "up_to_date".to_string()
                }
            }
            Ordering::Equal => {
                if needs_download || !removed_rels.is_empty() || !local_zip_extract.is_empty() {
                    "repair".to_string()
                } else {
                    "up_to_date".to_string()
                }
            }
            Ordering::Greater => "older".to_string(),
        },
    };

    PackDiff {
        root: manifest.root.clone(),
        remote_version: manifest.version.clone(),
        local_version,
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        target_dir,
        missing_prev_dir,
        local_zip,
        status,
        changed_ids,
        new_ids,
        unchanged_ids,
        ignored_ids,
        version_file_id,
        removed_rels,
        local_zip_extract,
        download_bytes,
        saved_bytes,
        total_bytes,
        all_remote_rels,
        file_statuses,
    }
}

/// Safely removes files listed in `removed_rels` under `target_dir` and cleans
/// up any now-empty subdirectories inside `target_dir`.
pub fn remove_pack_files(target_dir: &Path, removed_rels: &[String]) -> usize {
    let mut removed = 0usize;
    for rel in removed_rels {
        let Some(safe) = crate::share::safe_relative(rel) else { continue };
        let path = target_dir.join(&safe);
        if path.is_file() && std::fs::remove_file(&path).is_ok() {
            removed += 1;
            // Prune empty parent directories up to (but never including) target_dir.
            let mut cur = path.parent();
            while let Some(dir) = cur {
                if dir == target_dir {
                    break;
                }
                if std::fs::remove_dir(dir).is_err() {
                    break;
                }
                cur = dir.parent();
            }
        }
    }
    removed
}

// ------------------------------------------------ safe atomic file replace

/// Replaces `target` with `part_path` safely on Windows, macOS, and Linux,
/// returning a clear error if another program has `target` locked open.
pub fn replace_file_safely(part_path: &Path, target: &Path) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Couldn't create {}: {e}", parent.display()))?;
    }
    let fname = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = part_path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let dst_w: Vec<u16> = target.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        for attempt in 0..5 {
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok != 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(50 * (attempt + 1)));
                continue;
            }
            // ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_ACCESS_DENIED (5)
            if matches!(raw, 5 | 32 | 33) || err.kind() == std::io::ErrorKind::PermissionDenied {
                return Err(format!(
                    "Couldn't update {fname} because another program is using it. Close that program and try again."
                ));
            }
            return Err(format!("Couldn't update {fname}: {err}"));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        for attempt in 0..5 {
            match std::fs::rename(part_path, target) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(40 * (attempt + 1))),
                Err(rename_err) => {
                    // Cross-device rename fallback: copy to sibling temp file, then rename atomically.
                    let sibling = target.with_file_name(format!(".{fname}.kc-replace.tmp"));
                    if let Err(copy_err) = std::fs::copy(part_path, &sibling) {
                        let _ = std::fs::remove_file(&sibling);
                        if copy_err.kind() == std::io::ErrorKind::PermissionDenied {
                            return Err(format!("Couldn't update {fname}: permission denied (is it in use or read-only?)."));
                        }
                        return Err(format!("Couldn't update {fname}: {rename_err} ({copy_err})"));
                    }
                    if let Err(e) = std::fs::rename(&sibling, target) {
                        let _ = std::fs::remove_file(&sibling);
                        return Err(format!("Couldn't update {fname}: {e}"));
                    }
                    let _ = std::fs::remove_file(part_path);
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn tmp_dir(tag: &str) -> PathBuf {
        let mut b = [0u8; 4];
        let _ = getrandom::fill(&mut b);
        let d = std::env::temp_dir().join(format!("kc-pack-{tag}-{}", swarm::hex(&b)));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = File::create(path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn parses_bare_and_kv_version_files() {
        let s1 = VersionSpec::parse("1.0\n").unwrap();
        assert_eq!(s1.version, "1.0");
        assert_eq!(s1.id, None);
        assert_eq!(s1.name, None);
        assert!(s1.ignore.is_empty());

        let s2 = VersionSpec::parse(
            "\u{FEFF}# pack info\nversion = 1.2.3\nid = game12\nname = Game 12\nignore = saves/**, options.txt\n",
        )
        .unwrap();
        assert_eq!(s2.version, "1.2.3");
        assert_eq!(s2.id.as_deref(), Some("game12"));
        assert_eq!(s2.name.as_deref(), Some("Game 12"));
        assert_eq!(s2.ignore, vec!["saves/**", "options.txt"]);
        assert!(s2.is_ignored("saves/world1/level.dat"));
        assert!(s2.is_ignored("config/options.txt"));
        assert!(!s2.is_ignored("mods/a.jar"));
        assert!(!s2.is_ignored("version.kittyconnect"));

        let formatted = s2.format();
        let reparsed = VersionSpec::parse(&formatted).unwrap();
        assert_eq!(reparsed, s2);
        assert_eq!(slugify_id("Game 12!").as_deref(), Some("game-12"));
    }

    #[test]
    fn compares_versions_naturally() {
        assert_eq!(compare_versions("0.8", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("1.2", "1.10"), Ordering::Less);
        assert_eq!(compare_versions("v1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0-beta", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("2.0", "1.9.9"), Ordering::Greater);
        assert_eq!(bump_version_string("0.8"), "0.9");
        assert_eq!(bump_version_string("1.2.3"), "1.2.4");
    }

    #[test]
    fn inspects_versioned_zip_with_and_without_top_folder() {
        let dir = tmp_dir("zip");
        // 1. Plain zip without version.kittyconnect -> None
        let plain = dir.join("plain.zip");
        make_zip(&plain, &[("hello.txt", b"world")]);
        assert!(inspect_zip_pack(&plain).is_none());

        // 2. Zip with single top folder containing version.kittyconnect
        let nested = dir.join("pack_v1.zip");
        make_zip(
            &nested,
            &[
                ("MyModpack/version.kittyconnect", b"1.0\n"),
                ("MyModpack/mods/a.jar", b"mod-a-data"),
                ("__MACOSX/MyModpack/._a.jar", b"junk"),
            ],
        );
        let info = inspect_zip_pack(&nested).unwrap();
        assert_eq!(info.root_name, "MyModpack");
        assert_eq!(info.spec.version, "1.0");
        assert_eq!(info.entries.len(), 2);
        assert_eq!(info.entries[0].rel, "mods/a.jar");
        assert_eq!(info.entries[1].rel, "version.kittyconnect");

        // 3. Streaming manifest matches uncompressed file manifest byte-for-byte
        let stop = AtomicBool::new(false);
        let raw_file = dir.join("a.jar");
        std::fs::write(&raw_file, b"mod-a-data").unwrap();
        let m_disk = Manifest::from_file(&raw_file, "MyModpack/mods/a.jar", &stop).unwrap();
        let m_zip = manifest_from_zip_entry(&nested, "MyModpack/mods/a.jar", "MyModpack/mods/a.jar", &stop).unwrap();
        assert_eq!(m_disk.swarm_id, m_zip.swarm_id);
        assert_eq!(m_disk.pieces, m_zip.pieces);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_skips_unchanged_and_uses_local_zip_without_rezipping() {
        let dir = tmp_dir("diff");
        let inbox = dir.join("downloads");
        let swarm_dir = inbox.join(".swarm");
        std::fs::create_dir_all(&swarm_dir).unwrap();

        // Receiver has an old v0.8 zip on disk (never unzipped).
        let old_zip = inbox.join("Modpack.zip");
        make_zip(
            &old_zip,
            &[
                ("Modpack/version.kittyconnect", b"0.8\n"),
                ("Modpack/mods/same.jar", b"unchanged-content"),
                ("Modpack/mods/changed.jar", b"old-content"),
            ],
        );

        let manifest = PackManifest {
            root: "Modpack".into(),
            version: "1.0".into(),
            id: None,
            name: None,
            ignore: vec![],
            entries: vec![
                PackManifestEntry {
                    id: 1,
                    rel: "version.kittyconnect".into(),
                    name: "Modpack/version.kittyconnect".into(),
                    size: 4,
                    sha256: swarm::hex(&Sha256::digest(b"1.0\n")),
                },
                PackManifestEntry {
                    id: 2,
                    rel: "mods/same.jar".into(),
                    name: "Modpack/mods/same.jar".into(),
                    size: 17,
                    sha256: swarm::hex(&Sha256::digest(b"unchanged-content")),
                },
                PackManifestEntry {
                    id: 3,
                    rel: "mods/changed.jar".into(),
                    name: "Modpack/mods/changed.jar".into(),
                    size: 11,
                    sha256: swarm::hex(&Sha256::digest(b"new-content")),
                },
                PackManifestEntry {
                    id: 4,
                    rel: "mods/added.jar".into(),
                    name: "Modpack/mods/added.jar".into(),
                    size: 5,
                    sha256: swarm::hex(&Sha256::digest(b"added")),
                },
            ],
        };

        let stop = AtomicBool::new(false);
        let diff = compute_pack_diff(&manifest, &inbox, None, &swarm_dir, &stop);
        assert_eq!(diff.status, "update");
        assert_eq!(diff.local_version.as_deref(), Some("0.8"));
        assert_eq!(diff.unchanged_ids, vec![2]);
        assert_eq!(diff.changed_ids, vec![1, 3]);
        assert_eq!(diff.new_ids, vec![4]);
        assert_eq!(diff.local_zip_extract.len(), 1);
        assert_eq!(diff.saved_bytes, 17);
        assert_eq!(diff.download_bytes, 4 + 11 + 5);

        // Local extraction unpacks unchanged file to folder without touching/recompressing zip.
        let extracted = extract_unchanged_from_local_zip(&old_zip, &diff.target_dir, &diff.local_zip_extract, &stop).unwrap();
        assert_eq!(extracted, 1);
        assert_eq!(std::fs::read(diff.target_dir.join("mods/same.jar")).unwrap(), b"unchanged-content");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn locates_relocates_and_resolves_moved_renamed_pack_by_id() {
        let dir = tmp_dir("relocate");
        let inbox = dir.join("downloads");
        let swarm_dir = inbox.join(".swarm");
        std::fs::create_dir_all(&swarm_dir).unwrap();

        // 1. User initially has Game 12 at dir/old/Game12.
        let old_dir = dir.join("old/Game12");
        std::fs::create_dir_all(&old_dir).unwrap();
        let old_ver = old_dir.join("version.kittyconnect");
        std::fs::write(&old_ver, b"version=1.0\nid=game12\nname=Game 12\n").unwrap();
        std::fs::write(old_dir.join("data.bin"), b"unchanged-bytes").unwrap();

        let (rec, prev) = register_located_version_file(&swarm_dir, &old_ver).unwrap();
        assert_eq!(rec.id.as_deref(), Some("game12"));
        assert_eq!(rec.name.as_deref(), Some("Game 12"));
        assert!(rec.auto_seed);
        assert!(prev.is_none());

        // 2. User moves and renames the folder to dir/elsewhere/TotallyRenamed.
        let new_dir = dir.join("elsewhere/TotallyRenamed");
        std::fs::create_dir_all(new_dir.parent().unwrap()).unwrap();
        std::fs::rename(&old_dir, &new_dir).unwrap();

        // Before scanning, compute_pack_diff flags missing_prev_dir instead of silently losing it.
        let manifest_v2 = PackManifest {
            root: "Game12-Release".into(),
            version: "2.0".into(),
            id: Some("game12".into()),
            name: Some("Game 12".into()),
            ignore: vec![],
            entries: vec![
                PackManifestEntry {
                    id: 1,
                    rel: "version.kittyconnect".into(),
                    name: "Game12-Release/version.kittyconnect".into(),
                    size: 36,
                    sha256: swarm::hex(&Sha256::digest(b"version=2.0\nid=game12\nname=Game 12\n")),
                },
                PackManifestEntry {
                    id: 2,
                    rel: "data.bin".into(),
                    name: "Game12-Release/data.bin".into(),
                    size: 15,
                    sha256: swarm::hex(&Sha256::digest(b"unchanged-bytes")),
                },
            ],
        };
        let stop = AtomicBool::new(false);
        let diff_missing = compute_pack_diff_with_extra_scan_roots(&manifest_v2, &inbox, None, &swarm_dir, Some(&[]), &stop);
        assert_eq!(diff_missing.missing_prev_dir.as_deref(), Some(old_dir.as_path()));

        // 3. Auto-scan discovers the moved copy (plus an older backup copy) -> relocates to new_dir!
        let backup_dir = dir.join("backups/Game12-old");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("version.kittyconnect"), b"version=0.8\nid=game12\nname=Game 12\n").unwrap();

        let merged = register_scanned_version_files(
            &swarm_dir,
            &[backup_dir.join("version.kittyconnect"), new_dir.join("version.kittyconnect")],
        );
        assert_eq!(merged.relocated.len(), 1);
        assert_eq!(merged.relocated[0].0.dir, new_dir);
        assert_eq!(merged.relocated[0].1, old_dir);
        assert_eq!(merged.alternates.get("id:game12").map(|v| v.len()), Some(1));

        // 4. Now compute_pack_diff resolves straight to new_dir and skips unchanged data.bin!
        let diff_found = compute_pack_diff(&manifest_v2, &inbox, None, &swarm_dir, &stop);
        assert!(diff_found.missing_prev_dir.is_none());
        assert_eq!(diff_found.target_dir, new_dir);
        assert_eq!(diff_found.local_version.as_deref(), Some("1.0"));
        assert_eq!(diff_found.unchanged_ids, vec![2]);
        assert_eq!(diff_found.changed_ids, vec![1]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_discovers_pack_outside_inbox_and_detects_removed_files() {
        let dir = tmp_dir("auto_disc_removed");
        let swarm_dir = dir.join("portable/data/downloads/.swarm");
        let inbox = dir.join("portable/data/downloads");
        std::fs::create_dir_all(&inbox).unwrap();

        // Friend already has v1.0 of the game in their own user Downloads folder (NEVER tracked in packs.json yet!).
        let user_downloads = dir.join("user_downloads");
        let existing_game = user_downloads.join("MyGame");
        std::fs::create_dir_all(existing_game.join("saves")).unwrap();
        std::fs::write(
            existing_game.join("version.kittyconnect"),
            b"version=1.0\nid=mygame\nname=My Game\nignore=saves/**\n",
        )
        .unwrap();
        std::fs::write(existing_game.join("core.pak"), b"same-core").unwrap();
        std::fs::write(existing_game.join("old_removed_dlc.pak"), b"obsolete").unwrap();
        std::fs::write(existing_game.join("saves/slot1.sav"), b"my-save").unwrap();

        // Remote shares v2.0 where core.pak is unchanged, new_map.pak was added, and old_removed_dlc.pak was removed.
        let manifest_v2 = PackManifest {
            root: "MyGame".into(),
            version: "2.0".into(),
            id: Some("mygame".into()),
            name: Some("My Game".into()),
            ignore: vec!["saves/**".into()],
            entries: vec![
                PackManifestEntry {
                    id: 1,
                    rel: "version.kittyconnect".into(),
                    name: "MyGame/version.kittyconnect".into(),
                    size: 50,
                    sha256: swarm::hex(&Sha256::digest(b"version=2.0\nid=mygame\nname=My Game\nignore=saves/**\n")),
                },
                PackManifestEntry {
                    id: 2,
                    rel: "core.pak".into(),
                    name: "MyGame/core.pak".into(),
                    size: 9,
                    sha256: swarm::hex(&Sha256::digest(b"same-core")),
                },
                PackManifestEntry {
                    id: 3,
                    rel: "new_map.pak".into(),
                    name: "MyGame/new_map.pak".into(),
                    size: 7,
                    sha256: swarm::hex(&Sha256::digest(b"new-map")),
                },
            ],
        };

        let stop = AtomicBool::new(false);
        let diff = compute_pack_diff_with_extra_scan_roots(
            &manifest_v2,
            &inbox,
            None,
            &swarm_dir,
            Some(&[user_downloads]),
            &stop,
        );
        // Must bind to existing_game in user_downloads — NOT create a second copy inside portable inbox!
        assert_eq!(diff.target_dir, existing_game);
        assert_eq!(diff.status, "update");
        assert_eq!(diff.local_version.as_deref(), Some("1.0"));
        assert_eq!(diff.unchanged_ids, vec![2]);
        assert_eq!(diff.new_ids, vec![3]);
        // Must detect old_removed_dlc.pak for deletion while keeping ignored saves/slot1.sav untouched!
        assert_eq!(diff.removed_rels, vec!["old_removed_dlc.pak".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
