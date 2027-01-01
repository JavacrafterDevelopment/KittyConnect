//! Fast, zero-table auto-discovery for `version.kittyconnect` files.
//!
//! - **Windows (NTFS)**: Streams `FSCTL_ENUM_USN_DATA` straight from each NTFS
//!   volume's Master File Table (the same kernel mechanism Lighthouse uses) using
//!   a reusable 1 MB buffer, immediately discarding every non-matching record
//!   without ever saving an NTFS table in RAM or on disk. Only the handful of
//!   matching `version.kittyconnect` FRNs are resolved to paths via
//!   `OpenFileById` + `GetFinalPathNameByHandleW`.
//!   When KittyConnect runs non-elevated (the default, so Explorer drag-and-drop
//!   keeps working), full-PC NTFS scans launch a short-lived hidden self-call
//!   (`KittyConnect.exe --scan-version-files <out.json>`) via `runas`, write
//!   only the discovered `version.kittyconnect` paths, and exit immediately.
//!   Declining UAC (or scanning exFAT/FAT32 drives) degrades cleanly to a
//!   pruned, non-elevated folder walk.
//! - **macOS**: Uses Spotlight (`mdfind`) for instant zero-admin lookup, with a
//!   pruned folder-walk fallback.
//! - **Linux / Quick check**: Targeted zero-admin quick check (downloads folder,
//!   siblings of moved packs, common user/Games folders) + pruned folder walk.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::pack::VERSION_FILE;

/// Hidden CLI flag used by the short-lived elevated helper on Windows.
pub const SCAN_CLI_FLAG: &str = "--scan-version-files";

/// Result of running a pack discovery scan.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScanOutput {
    pub paths: Vec<PathBuf>,
    /// Human-readable description of the scan method used (`"ntfs"`, `"spotlight"`, `"walk"`, `"quick"`).
    pub method: String,
    /// True if UAC was declined and we fell back to a folder walk.
    #[serde(default)]
    pub fell_back_from_uac: bool,
}

/// Pure, platform-independent `USN_RECORD_V2` buffer parser.
///
/// Reads the leading `u64` next-FRN cursor from `buf` and iterates every
/// `USN_RECORD_V2` entry:
/// - If `out_dirs` is `Some`, records directories `(frn -> (parent_frn, name))`
///   for fallback path reconstruction.
/// - For non-directory entries whose UTF-16 filename matches `version.kittyconnect`
///   (case-insensitive), pushes `(frn, parent_frn)` into `out_matches`.
///
/// Returns `Some(next_start_frn)` if the buffer had at least the 8-byte header.
pub fn parse_usn_v2_buffer(
    buf: &[u8],
    out_matches: &mut Vec<(u64, u64)>,
    mut out_dirs: Option<&mut HashMap<u64, (u64, String)>>,
) -> Option<u64> {
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
    const TARGET_UTF16_LEN_BYTES: usize = VERSION_FILE.len() * 2; // 20 * 2 = 40 bytes

    if buf.len() <= 8 {
        return None;
    }
    let next_frn = u64::from_le_bytes(buf[0..8].try_into().ok()?);
    let mut offset = 8usize;

    while offset + 60 <= buf.len() {
        let rec = &buf[offset..];
        let rec_len = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
        if rec_len < 60 || offset + rec_len > buf.len() {
            break;
        }
        let major = u16::from_le_bytes([rec[4], rec[5]]);
        if major == 2 {
            let frn = u64::from_le_bytes(rec[8..16].try_into().unwrap());
            let parent_frn = u64::from_le_bytes(rec[16..24].try_into().unwrap());
            let attrs = u32::from_le_bytes(rec[52..56].try_into().unwrap());
            let name_len = u16::from_le_bytes([rec[56], rec[57]]) as usize;
            let name_off = u16::from_le_bytes([rec[58], rec[59]]) as usize;

            if name_off + name_len <= rec_len {
                let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                if is_dir {
                    if let Some(ref mut dirs) = out_dirs {
                        let name = decode_utf16_le(&rec[name_off..name_off + name_len]);
                        if !name.is_empty() {
                            dirs.insert(frn, (parent_frn, name));
                        }
                    }
                } else if name_len == TARGET_UTF16_LEN_BYTES
                    && utf16_le_eq_ascii_icase(&rec[name_off..name_off + name_len], VERSION_FILE.as_bytes())
                {
                    out_matches.push((frn, parent_frn));
                }
            }
        }
        offset += rec_len;
    }

    Some(next_frn)
}

fn utf16_le_eq_ascii_icase(utf16_le: &[u8], ascii: &[u8]) -> bool {
    if utf16_le.len() != ascii.len() * 2 {
        return false;
    }
    for (i, &want) in ascii.iter().enumerate() {
        let lo = utf16_le[i * 2];
        let hi = utf16_le[i * 2 + 1];
        if hi != 0 || !lo.eq_ignore_ascii_case(&want) {
            return false;
        }
    }
    true
}

fn decode_utf16_le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Reconstructs `X:\a\b\version.kittyconnect` from a temporary directory-only FRN map.
pub fn reconstruct_frn_path(letter: char, parent_frn: u64, dirs: &HashMap<u64, (u64, String)>) -> PathBuf {
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = parent_frn;
    let mut seen: HashSet<u64> = HashSet::new();
    while let Some((pfrn, name)) = dirs.get(&cur) {
        if !seen.insert(cur) || *pfrn == cur {
            break;
        }
        parts.push(name.as_str());
        cur = *pfrn;
        if parts.len() > 256 {
            break;
        }
    }
    parts.reverse();
    let mut full = format!("{letter}:\\");
    for seg in parts {
        full.push_str(seg);
        full.push('\\');
    }
    full.push_str(VERSION_FILE);
    PathBuf::from(full)
}

/// Strips Windows `\\?\` / `\\?\UNC\` verbatim prefixes into clean paths.
pub fn clean_verbatim_path(raw: &str) -> PathBuf {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(raw)
    }
}

/// True if `path` lives inside a trash, system, or KittyConnect internal folder we should ignore.
pub fn should_ignore_discovered_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let norm = lower.replace('\\', "/");
    norm.contains("/$recycle.bin/")
        || norm.contains("/system volume information/")
        || norm.contains("/.swarm/")
        || norm.contains("/.trash/")
        || norm.contains("/.trashes/")
        || norm.starts_with("/proc/")
        || norm.starts_with("/sys/")
        || norm.contains("/windows/winsxs/")
}

fn should_skip_dir_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    matches!(
        l.as_str(),
        "$recycle.bin"
            | "system volume information"
            | "windows"
            | "programdata"
            | "appdata"
            | "node_modules"
            | ".git"
            | ".swarm"
            | ".cache"
            | ".trash"
            | ".trashes"
            | "recovery"
            | "perflogs"
            | "proc"
            | "sys"
            | "dev"
            | "run"
            | "tmp"
            | "var"
            | "usr"
            | "etc"
            | "lib"
            | "lib64"
            | "boot"
            | "snap"
            | "caches"
            | "deriveddatacache"
            | "intermediate"
            | "__macosx"
    )
}

/// Walks `roots` up to `max_depth` (None = unlimited) skipping symlinks/reparse
/// points and noisy system/cache directories, returning discovered
/// `version.kittyconnect` file paths.
pub fn pruned_walk_roots(
    roots: &[PathBuf],
    max_depth: Option<usize>,
    time_budget: Option<Duration>,
    stop: &AtomicBool,
) -> Vec<PathBuf> {
    let started = Instant::now();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();

    for r in roots {
        if r.is_dir() {
            let key = r.to_string_lossy().to_ascii_lowercase();
            if seen_dirs.insert(key) {
                queue.push_back((r.clone(), 0));
            }
        }
    }

    while let Some((dir, depth)) = queue.pop_front() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(budget) = time_budget {
            if started.elapsed() >= budget {
                break;
            }
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            if ft.is_file() {
                if fname.eq_ignore_ascii_case(VERSION_FILE) {
                    let p = entry.path();
                    if !should_ignore_discovered_path(&p) {
                        found.push(p);
                    }
                }
            } else if ft.is_dir() {
                if should_skip_dir_name(&fname) {
                    continue;
                }
                if let Some(md) = max_depth {
                    if depth >= md {
                        continue;
                    }
                }
                let p = entry.path();
                let key = p.to_string_lossy().to_ascii_lowercase();
                if seen_dirs.insert(key) {
                    queue.push_back((p, depth + 1));
                }
            }
        }
    }

    found
}

/// Tier 1 (Zero-UAC, fast, silent): checks the active inbox, default downloads
/// folder, parent/sibling directories of any missing tracked packs, and shallow
/// user folders (`Downloads`, `Desktop`, `Documents`, top-level `Games`/`Mods`).
pub fn quick_local_scan(
    inbox: &Path,
    missing_dirs: &[PathBuf],
    stop: &AtomicBool,
) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    roots.push(inbox.to_path_buf());
    roots.push(crate::portable::downloads_dir());

    // Parent directories of missing packs catch local moves & renames in milliseconds!
    for md in missing_dirs {
        if let Some(parent) = md.parent() {
            if parent.is_dir() {
                roots.push(parent.to_path_buf());
            }
            if let Some(grand) = parent.parent() {
                if grand.is_dir() && grand.parent().is_some() {
                    roots.push(grand.to_path_buf());
                }
            }
        }
    }

    // Common user folders (shallow).
    if let Some(home) = user_home_dir() {
        for sub in ["Downloads", "Desktop", "Documents", "Games", "Mods"] {
            let p = home.join(sub);
            if p.is_dir() {
                roots.push(p);
            }
        }
        #[cfg(windows)]
        {
            for sub in ["OneDrive\\Desktop", "OneDrive\\Documents", "OneDrive\\Downloads"] {
                let p = home.join(sub);
                if p.is_dir() {
                    roots.push(p);
                }
            }
        }
    }

    #[cfg(windows)]
    {
        for (letter, _) in windows_impl::list_candidate_volumes() {
            for sub in ["Games", "Mods", "KittyConnect"] {
                let p = PathBuf::from(format!("{letter}:\\{sub}"));
                if p.is_dir() {
                    roots.push(p);
                }
            }
        }
    }

    pruned_walk_roots(&roots, Some(4), Some(Duration::from_secs(3)), stop)
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Full-PC scan for `version.kittyconnect` files (never stores an NTFS table).
///
/// - **Windows**:
///   1. If already elevated, runs the 1–2s NTFS MFT scan directly in-process
///      (plus pruned walk for any non-NTFS drives).
///   2. If non-elevated and `allow_uac` is `true`, launches a short-lived hidden
///      elevated self-call (`KittyConnect.exe --scan-version-files <out.json>`),
///      reads the tiny list of discovered `version.kittyconnect` paths, and
///      deletes the temp file.
///   3. If UAC is declined (or `allow_uac` is `false`), falls back to a pruned
///      non-elevated folder walk across local drives.
/// - **macOS**: Uses Spotlight (`mdfind`) with a pruned home-folder fallback.
/// - **Linux**: Uses a pruned walk of `$HOME` (and `/mnt`/`/media`).
pub fn full_pc_scan(allow_uac: bool, stop: &AtomicBool) -> ScanOutput {
    #[cfg(windows)]
    {
        windows_impl::full_pc_scan_windows(allow_uac, stop)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = allow_uac;
        macos_full_scan(stop)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = allow_uac;
        let mut roots = Vec::new();
        if let Some(h) = user_home_dir() {
            roots.push(h);
        }
        let paths = pruned_walk_roots(&roots, Some(7), Some(Duration::from_secs(15)), stop);
        ScanOutput { paths, method: "walk".into(), fell_back_from_uac: false }
    }
}

#[cfg(target_os = "macos")]
fn macos_full_scan(stop: &AtomicBool) -> ScanOutput {
    if !stop.load(Ordering::Relaxed) {
        if let Ok(out) = std::process::Command::new("mdfind")
            .args([r#"kMDItemFSName == "version.kittyconnect"c"#])
            .output()
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                let paths: Vec<PathBuf> = text
                    .lines()
                    .map(|l| PathBuf::from(l.trim()))
                    .filter(|p| p.is_file() && !should_ignore_discovered_path(p))
                    .collect();
                return ScanOutput {
                    paths,
                    method: "spotlight".into(),
                    fell_back_from_uac: false,
                };
            }
        }
    }
    let mut roots = Vec::new();
    if let Some(h) = user_home_dir() {
        roots.push(h);
    }
    let paths = pruned_walk_roots(&roots, Some(7), Some(Duration::from_secs(15)), stop);
    ScanOutput { paths, method: "walk".into(), fell_back_from_uac: false }
}

/// Entrypoint executed when KittyConnect is invoked with
/// `--scan-version-files <output_json_path>` (short-lived elevated helper on Windows).
///
/// Runs the zero-table NTFS MFT scan, writes ONLY the discovered
/// `version.kittyconnect` paths to `out_path`, and returns process exit code.
pub fn run_elevated_cli(out_path: &Path) -> i32 {
    #[cfg(windows)]
    {
        windows_impl::run_elevated_cli_windows(out_path)
    }
    #[cfg(not(windows))]
    {
        let stop = AtomicBool::new(false);
        let res = full_pc_scan(false, &stop);
        let ok = serde_json::to_vec(&res)
            .ok()
            .and_then(|b| std::fs::write(out_path, b).ok())
            .is_some();
        if ok { 0 } else { 1 }
    }
}

// ------------------------------------------------------ Windows NTFS MFT impl

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
    const ERROR_HANDLE_EOF: u32 = 38;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const MFT_BUF_BYTES: usize = 1 << 20; // 1 MB reusable buffer (freed right after scan)

    #[repr(C)]
    struct MftEnumDataV0 {
        start_file_reference_number: u64,
        low_usn: i64,
        high_usn: i64,
    }

    /// Matches Win32 `FILE_ID_DESCRIPTOR` (24 bytes total due to 16-byte GUID/FILE_ID_128 union).
    #[repr(C)]
    struct FileIdDescriptor {
        dw_size: u32,
        kind: u32, // 0 = FileIdType
        file_id: i64,
        _union_pad: u64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;

        fn DeviceIoControl(
            h_device: Handle,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;

        fn OpenFileById(
            h_volume_hint: Handle,
            lp_file_id: *const FileIdDescriptor,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_flags_and_attributes: u32,
        ) -> Handle;

        fn GetFinalPathNameByHandleW(
            h_file: Handle,
            lpsz_file_path: *mut u16,
            cch_file_path: u32,
            dw_flags: u32,
        ) -> u32;

        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;

        fn CloseHandle(h_object: Handle) -> i32;
        fn GetLastError() -> u32;
    }

    struct OwnedHandle(Handle);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Lists ready local fixed/removable drives as `(letter, is_ntfs)`.
    pub(super) fn list_candidate_volumes() -> Vec<(char, bool)> {
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for bit in 0..26u32 {
            if (mask & (1 << bit)) == 0 {
                continue;
            }
            let letter = (b'A' + bit as u8) as char;
            let root_w = wide_z(&format!("{letter}:\\"));
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype != DRIVE_FIXED && dtype != DRIVE_REMOVABLE {
                continue;
            }
            let mut fs_buf = [0u16; 32];
            let ok = unsafe {
                GetVolumeInformationW(
                    root_w.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    fs_buf.as_mut_ptr(),
                    fs_buf.len() as u32,
                )
            };
            if ok == 0 {
                continue;
            }
            let nul = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
            let fs_name = String::from_utf16_lossy(&fs_buf[..nul]);
            out.push((letter, fs_name.eq_ignore_ascii_case("NTFS")));
        }
        out
    }

    fn open_volume(letter: char) -> Result<OwnedHandle, u32> {
        let path_w = wide_z(&format!(r"\\.\{}:", letter.to_ascii_uppercase()));
        let h = unsafe {
            CreateFileW(
                path_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(unsafe { GetLastError() })
        } else {
            Ok(OwnedHandle(h))
        }
    }

    fn resolve_frn_via_open_by_id(volume: Handle, frn: u64) -> Option<PathBuf> {
        let desc = FileIdDescriptor {
            dw_size: std::mem::size_of::<FileIdDescriptor>() as u32,
            kind: 0,
            file_id: frn as i64,
            _union_pad: 0,
        };
        let fh = unsafe {
            OpenFileById(
                volume,
                &desc,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                0,
            )
        };
        if fh.is_null() || fh == INVALID_HANDLE_VALUE {
            return None;
        }
        let _guard = OwnedHandle(fh);
        let mut buf = vec![0u16; 512];
        let mut len = unsafe { GetFinalPathNameByHandleW(fh, buf.as_mut_ptr(), buf.len() as u32, 0) };
        if len == 0 {
            return None;
        }
        if (len as usize) >= buf.len() {
            buf.resize(len as usize + 1, 0);
            len = unsafe { GetFinalPathNameByHandleW(fh, buf.as_mut_ptr(), buf.len() as u32, 0) };
            if len == 0 || (len as usize) >= buf.len() {
                return None;
            }
        }
        let raw = String::from_utf16_lossy(&buf[..len as usize]);
        Some(clean_verbatim_path(&raw))
    }

    /// Streams one NTFS volume's MFT, keeping ZERO NTFS table in memory.
    /// Returns discovered `version.kittyconnect` paths or Err(win32_error).
    fn scan_ntfs_volume(letter: char, stop: &AtomicBool) -> Result<Vec<PathBuf>, u32> {
        let vol = open_volume(letter)?;
        let mut buf = vec![0u8; MFT_BUF_BYTES];
        let mut matches: Vec<(u64, u64)> = Vec::new();
        let mut input = MftEnumDataV0 {
            start_file_reference_number: 0,
            low_usn: 0,
            high_usn: i64::MAX,
        };

        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let mut returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    vol.0,
                    FSCTL_ENUM_USN_DATA,
                    &input as *const MftEnumDataV0 as *const c_void,
                    std::mem::size_of::<MftEnumDataV0>() as u32,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_HANDLE_EOF {
                    break;
                }
                return Err(err);
            }
            let n = returned as usize;
            if n <= 8 {
                break;
            }
            let Some(next) = parse_usn_v2_buffer(&buf[..n], &mut matches, None) else {
                break;
            };
            input.start_file_reference_number = next;
        }

        let mut paths = Vec::new();
        let mut unresolved: Vec<(u64, u64)> = Vec::new();
        for &(frn, parent_frn) in &matches {
            if let Some(p) = resolve_frn_via_open_by_id(vol.0, frn) {
                if !should_ignore_discovered_path(&p) && p.is_file() {
                    paths.push(p);
                }
            } else {
                unresolved.push((frn, parent_frn));
            }
        }

        // Rare safety fallback: if OpenFileById couldn't open a matched FRN on an
        // unusual volume driver, do a temporary dir-only pass for that volume and drop it.
        if !unresolved.is_empty() && !stop.load(Ordering::Relaxed) {
            let mut dirs: HashMap<u64, (u64, String)> = HashMap::new();
            let mut dummy = Vec::new();
            let mut input2 = MftEnumDataV0 {
                start_file_reference_number: 0,
                low_usn: 0,
                high_usn: i64::MAX,
            };
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut returned: u32 = 0;
                let ok = unsafe {
                    DeviceIoControl(
                        vol.0,
                        FSCTL_ENUM_USN_DATA,
                        &input2 as *const MftEnumDataV0 as *const c_void,
                        std::mem::size_of::<MftEnumDataV0>() as u32,
                        buf.as_mut_ptr() as *mut c_void,
                        buf.len() as u32,
                        &mut returned,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 || returned <= 8 {
                    break;
                }
                let Some(next) = parse_usn_v2_buffer(&buf[..returned as usize], &mut dummy, Some(&mut dirs)) else {
                    break;
                };
                input2.start_file_reference_number = next;
            }
            for (_, parent_frn) in unresolved {
                let p = reconstruct_frn_path(letter, parent_frn, &dirs);
                if !should_ignore_discovered_path(&p) && p.is_file() {
                    paths.push(p);
                }
            }
        }

        Ok(paths)
    }

    fn can_read_ntfs_directly(vols: &[(char, bool)]) -> bool {
        if let Some(&(letter, _)) = vols.iter().find(|&&(_, ntfs)| ntfs) {
            open_volume(letter).is_ok()
        } else {
            false
        }
    }

    fn scan_all_volumes_in_process(vols: &[(char, bool)], stop: &AtomicBool) -> ScanOutput {
        let mut paths = Vec::new();
        let mut walk_roots = Vec::new();
        let mut used_ntfs = false;

        for &(letter, is_ntfs) in vols {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if is_ntfs {
                match scan_ntfs_volume(letter, stop) {
                    Ok(vpaths) => {
                        used_ntfs = true;
                        paths.extend(vpaths);
                        continue;
                    }
                    Err(_) => {
                        walk_roots.push(PathBuf::from(format!("{letter}:\\")));
                    }
                }
            } else {
                walk_roots.push(PathBuf::from(format!("{letter}:\\")));
            }
        }

        if !walk_roots.is_empty() && !stop.load(Ordering::Relaxed) {
            paths.extend(pruned_walk_roots(
                &walk_roots,
                Some(8),
                Some(Duration::from_secs(20)),
                stop,
            ));
        }

        ScanOutput {
            paths,
            method: if used_ntfs { "ntfs".into() } else { "walk".into() },
            fell_back_from_uac: false,
        }
    }

    pub(super) fn run_elevated_cli_windows(out_path: &Path) -> i32 {
        let stop = AtomicBool::new(false);
        let vols = list_candidate_volumes();
        let mut paths = Vec::new();
        let mut used_ntfs = false;
        for &(letter, is_ntfs) in &vols {
            if is_ntfs {
                if let Ok(vpaths) = scan_ntfs_volume(letter, &stop) {
                    used_ntfs = true;
                    paths.extend(vpaths);
                }
            }
        }
        let payload = ScanOutput {
            paths,
            method: if used_ntfs { "ntfs".into() } else { "walk".into() },
            fell_back_from_uac: false,
        };
        let ok = serde_json::to_vec(&payload)
            .ok()
            .and_then(|b| std::fs::write(out_path, b).ok())
            .is_some();
        if ok { 0 } else { 1 }
    }

    pub(super) fn full_pc_scan_windows(allow_uac: bool, stop: &AtomicBool) -> ScanOutput {
        let vols = list_candidate_volumes();
        let has_ntfs = vols.iter().any(|&(_, ntfs)| ntfs);

        // 1. If already elevated, scan NTFS volumes directly in-process (zero prompt!).
        if has_ntfs && can_read_ntfs_directly(&vols) {
            return scan_all_volumes_in_process(&vols, stop);
        }

        // 2. If non-elevated and UAC is allowed, launch hidden short-lived self-helper
        //    so main KittyConnect stays non-elevated (preserving Explorer drag-and-drop).
        let mut fell_back_from_uac = false;
        if has_ntfs && allow_uac && !stop.load(Ordering::Relaxed) {
            if let Ok(exe) = std::env::current_exe() {
                let mut nonce = [0u8; 6];
                let _ = getrandom::fill(&mut nonce);
                let out_path = crate::portable::swarm_dir()
                    .join(format!("scan-{}.json", crate::swarm::hex(&nonce)));
                let params = format!("{} \"{}\"", SCAN_CLI_FLAG, out_path.display());
                let exe_str = exe.to_string_lossy().to_string();
                let res = crate::firewall::run_elevated(
                    &exe_str,
                    &params,
                    "scan NTFS drives quickly for version.kittyconnect files",
                );
                let helper_out = if res.is_ok() {
                    std::fs::read(&out_path)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<ScanOutput>(&b).ok())
                } else {
                    fell_back_from_uac = true;
                    None
                };
                let _ = std::fs::remove_file(&out_path);

                if let Some(mut scan_out) = helper_out {
                    // Also cover any non-NTFS drives (e.g. exFAT USB SSDs) without elevation.
                    let non_ntfs: Vec<PathBuf> = vols
                        .iter()
                        .filter(|&&(_, ntfs)| !ntfs)
                        .map(|&(letter, _)| PathBuf::from(format!("{letter}:\\")))
                        .collect();
                    if !non_ntfs.is_empty() && !stop.load(Ordering::Relaxed) {
                        scan_out.paths.extend(pruned_walk_roots(
                            &non_ntfs,
                            Some(7),
                            Some(Duration::from_secs(10)),
                            stop,
                        ));
                    }
                    return scan_out;
                }
            }
        }

        // 3. Fallback: non-elevated pruned folder walk across candidate drives.
        let roots: Vec<PathBuf> = vols
            .iter()
            .map(|&(letter, _)| PathBuf::from(format!("{letter}:\\")))
            .collect();
        let paths = pruned_walk_roots(&roots, Some(8), Some(Duration::from_secs(20)), stop);
        ScanOutput { paths, method: "walk".into(), fell_back_from_uac }
    }
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn make_usn_v2_record(frn: u64, parent_frn: u64, attrs: u32, name: &str) -> Vec<u8> {
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_u16.len() * 2;
        let rec_len = (60 + name_bytes_len + 7) & !7; // 8-byte aligned like NTFS USN_RECORD_V2
        let mut rec = vec![0u8; rec_len];
        rec[0..4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes()); // MajorVersion = 2
        rec[8..16].copy_from_slice(&frn.to_le_bytes());
        rec[16..24].copy_from_slice(&parent_frn.to_le_bytes());
        rec[52..56].copy_from_slice(&attrs.to_le_bytes());
        rec[56..58].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        rec[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, u) in name_u16.iter().enumerate() {
            rec[60 + i * 2..60 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        rec
    }

    #[test]
    fn parses_ntfs_usn_v2_buffer_and_filters_only_version_files() {
        const DIR_ATTR: u32 = 0x10;
        let mut buf = Vec::new();
        buf.extend_from_slice(&999u64.to_le_bytes()); // next FRN cursor
        buf.extend_from_slice(&make_usn_v2_record(10, 5, DIR_ATTR, "Games"));
        buf.extend_from_slice(&make_usn_v2_record(20, 10, DIR_ATTR, "Game12"));
        buf.extend_from_slice(&make_usn_v2_record(30, 20, 0x20, "readme.txt"));
        buf.extend_from_slice(&make_usn_v2_record(31, 20, 0x20, "Version.KittyConnect"));
        buf.extend_from_slice(&make_usn_v2_record(32, 20, DIR_ATTR, "version.kittyconnect")); // dir ignored

        let mut matches = Vec::new();
        let mut dirs = HashMap::new();
        let next = parse_usn_v2_buffer(&buf, &mut matches, Some(&mut dirs)).unwrap();
        assert_eq!(next, 999);
        assert_eq!(matches, vec![(31, 20)]);

        let path = reconstruct_frn_path('D', 20, &dirs);
        assert_eq!(path, PathBuf::from(r"D:\Games\Game12\version.kittyconnect"));
    }

    #[test]
    fn cleans_verbatim_paths_and_ignores_trash() {
        assert_eq!(
            clean_verbatim_path(r"\\?\D:\Games\Game12\version.kittyconnect"),
            PathBuf::from(r"D:\Games\Game12\version.kittyconnect")
        );
        assert_eq!(
            clean_verbatim_path(r"\\?\UNC\server\share\Game12\version.kittyconnect"),
            PathBuf::from(r"\\server\share\Game12\version.kittyconnect")
        );
        assert!(should_ignore_discovered_path(Path::new(r"C:\$Recycle.Bin\S-1-5\version.kittyconnect")));
        assert!(should_ignore_discovered_path(Path::new("/home/u/data/downloads/.swarm/version.kittyconnect")));
        assert!(!should_ignore_discovered_path(Path::new(r"D:\Games\Game12\version.kittyconnect")));
    }

    #[test]
    fn pruned_walk_finds_version_files_and_skips_noise_dirs() {
        let mut b = [0u8; 4];
        let _ = getrandom::fill(&mut b);
        let root = std::env::temp_dir().join(format!("kc-scan-{}", crate::swarm::hex(&b)));
        let good = root.join("Games/Game12");
        let ignored = root.join("node_modules/fake");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::write(good.join("version.kittyconnect"), b"version=1.0\nid=game12\n").unwrap();
        std::fs::write(ignored.join("version.kittyconnect"), b"version=1.0\nid=nope\n").unwrap();

        let stop = AtomicBool::new(false);
        let found = pruned_walk_roots(&[root.clone()], Some(5), Some(Duration::from_secs(5)), &stop);
        assert_eq!(found, vec![good.join("version.kittyconnect")]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
