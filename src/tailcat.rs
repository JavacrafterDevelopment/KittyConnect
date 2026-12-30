//! Runs TailCat inside Portside through the unified `portside_net` Go shared
//! library (`voip-helper/`, built on `github.com/tailscale/tailcat`).
//!
//! Running TailCat in-process instead of unpacking and spawning external
//! `tailcat.exe` and `kc-voip.exe` processes eliminates runtime `.exe` writes
//! into `data/bin/` and hidden child process launches while keeping every
//! security invariant intact:
//!
//! - Every local listener and loopback dial stays on `127.0.0.1` / `::1`.
//! - Every server and client enforces a non-zero WireGuard pre-shared key.
//! - Every server and client enforces TailCat's hybrid post-quantum
//!   (`ML-KEM-768`) handshake.
//! - On Windows, `portside_net.dll` is shipped beside `KittyConnect.exe` and
//!   checked against its build-time SHA-256 (`PORTSIDE_NET_SHA256`) before it
//!   is loaded; on macOS, `libportside_net.dylib` is bundled in
//!   `Contents/Frameworks/` and checked the same way before it is loaded.
//! - Release builds only load the library from beside the app (or its
//!   `Frameworks/`), never from the folder Portside was built in.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, CStr, CString};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::json;
use tao::event_loop::EventLoopProxy;

use crate::code::Proto;
use crate::portable::data_dir;
use crate::UserEvent;

/// The TailCat library version (`voip-helper/go.mod`, checked by the build scripts).
pub const VERSION: &str = "0.8.0";

const PSK_MISSING: &str =
    "That code doesn't have a pre-shared key (an extra password inside it), so Portside won't join it.";
const HYBRID_MISSING: &str =
    "That code is from an older Portside without post-quantum encryption, so it won't be joined. Ask your friend to update Portside and send a new code.";

type LogCallback = extern "C" fn(u64, *const c_char, c_int);
type FnInit = unsafe extern "C" fn(*const c_char, LogCallback);
type FnVersion = unsafe extern "C" fn() -> *mut c_char;
type FnStart = unsafe extern "C" fn(u64, *const c_char, *mut *mut c_char) -> c_int;
type FnStop = unsafe extern "C" fn(u64);
type FnGenkey = unsafe extern "C" fn(*const c_char, *mut *mut c_char, *mut *mut c_char) -> c_int;
type FnFree = unsafe extern "C" fn(*mut c_char);

struct NetLib {
    init: FnInit,
    version: FnVersion,
    start: FnStart,
    stop: FnStop,
    genkey: FnGenkey,
    free: FnFree,
}

// Function pointers into a permanently loaded shared library are thread-safe.
unsafe impl Send for NetLib {}
unsafe impl Sync for NetLib {}

static NET_LIB: OnceLock<Result<NetLib, String>> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE: OnceLock<Mutex<HashMap<u64, (Role, EventLoopProxy<UserEvent>)>>> = OnceLock::new();
static EXITS: OnceLock<Mutex<HashMap<u64, i32>>> = OnceLock::new();

fn active_map() -> &'static Mutex<HashMap<u64, (Role, EventLoopProxy<UserEvent>)>> {
    ACTIVE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn exits_map() -> &'static Mutex<HashMap<u64, i32>> {
    EXITS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Shared library file name for the current OS.
pub fn library_file_name() -> &'static str {
    if cfg!(windows) {
        "portside_net.dll"
    } else if cfg!(target_os = "macos") {
        "libportside_net.dylib"
    } else {
        "libportside_net.so"
    }
}

/// Shown when Windows Security blocks, quarantines, or tampers with `portside_net.dll`.
pub fn blocked() -> String {
    "Windows Security blocked or removed Portside's networking library (portside_net.dll), or it failed Portside's integrity check. Portside only loads the exact library it was built with. Open Windows Security → Virus & threat protection → Protection history to allow or restore portside_net.dll (or re-extract Portside), then try again.".into()
}

/// Shown when the macOS app's networking library is missing, changed or
/// replaced (it failed Portside's integrity check).
#[cfg(target_os = "macos")]
fn mac_blocked() -> String {
    "Portside's networking library (libportside_net.dylib in KittyConnect.app/Contents/Frameworks) is missing or isn't the one Portside was built with, so Portside won't load it. Download Portside again and replace KittyConnect.app, then try again.".into()
}

/// Which part of the app a TailCat tunnel belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    ShareHost,
    RecvForward,
    PortHost,
    PortJoin,
    /// VOIP room TCP (text chat, channels, control, file attachments).
    VoipHost,
    VoipJoin,
    /// VOIP room UDP media (voice, screen share video and sound).
    VoipMediaHost,
    VoipMediaJoin,
    /// The Hub, hosted or joined.
    HubHost,
    HubJoin,
    /// A moment's look at a saved hub's copy, to see if it's open (Scan).
    HubScan,
    /// A game session through the game API (carries both TCP and UDP).
    GameHost,
    GameJoin,
    /// Hub torrent/swarm file seeding server (one per live hub).
    SwarmHost,
    /// Forward tunnel to another hub member's swarm server.
    SwarmPeer,
}

impl Role {
    /// Whether this role uses UDP transport (VOIP media is UDP-only; game
    /// sessions carry both TCP and UDP).
    pub fn uses_udp(self) -> bool {
        matches!(self, Role::VoipMediaHost | Role::VoipMediaJoin | Role::GameHost | Role::GameJoin)
    }

    /// All in-process TailCat tunnels require TailCat's hybrid post-quantum
    /// (`ML-KEM-768`) handshake at both ends.
    pub fn hybrid(self) -> bool {
        let _ = self;
        true
    }
}

pub enum TcEvent {
    Line(String),
    Exited,
}

/// Handle to one running in-process TailCat tunnel (`serve` or `forward`).
/// Dropping `Proc` stops the tunnel and closes its loopback listeners at once.
pub struct Proc {
    pub id: u64,
    active: bool,
}

impl Proc {
    /// A harmless inert handle, for tests of what tracks TailCat tunnels.
    #[cfg(test)]
    pub fn stand_in() -> Proc {
        Proc { id: 0, active: false }
    }

    pub fn kill(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        active_map().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        if let Ok(lib) = net_lib() {
            unsafe { (lib.stop)(self.id) };
        }
    }

    pub fn exit_code(&mut self) -> Option<i32> {
        exits_map().lock().unwrap_or_else(|e| e.into_inner()).get(&self.id).copied()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
        if self.id != 0 {
            exits_map().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        }
    }
}

fn library_candidates() -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    #[cfg(test)]
    if let Some(p) = std::env::var_os("KC_TEST_NET_LIB").filter(|v| !v.is_empty()) {
        out.push((PathBuf::from(p), true));
    }
    let name = library_file_name();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(target_os = "macos")]
            {
                if let Some(contents) = dir.parent() {
                    out.push((contents.join("Frameworks").join(name), false));
                }
            }
            out.push((dir.join(name), false));
        }
    }
    // The folder Portside was built in (its vendor/ copy) is for tests and
    // `cargo run` only: a release build never looks outside its own folder.
    #[cfg(any(test, debug_assertions))]
    {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        #[cfg(windows)]
        out.push((manifest.join("vendor").join(name), false));
        #[cfg(target_os = "macos")]
        out.push((manifest.join("vendor").join("macos").join(name), false));
        #[cfg(not(any(windows, target_os = "macos")))]
        out.push((manifest.join("vendor").join("linux").join(name), false));
    }
    out
}

/// Checks the library against the SHA-256 build.rs recorded for it
/// (`PORTSIDE_NET_SHA256`), on Windows and macOS, so only the exact library
/// Portside was built with is ever loaded.
#[cfg(any(windows, target_os = "macos"))]
fn verify_sha256(path: &Path, is_test_override: bool) -> Result<(), String> {
    if is_test_override {
        return Ok(());
    }
    #[cfg(windows)]
    let refused = blocked;
    #[cfg(target_os = "macos")]
    let refused = mac_blocked;
    let Some(pin) = option_env!("PORTSIDE_NET_SHA256").filter(|s| !s.is_empty()) else {
        return Err(refused());
    };
    let bytes = std::fs::read(path).map_err(|e| match e.raw_os_error() {
        #[cfg(windows)]
        Some(2 | 3 | 225 | 226) => refused(),
        #[cfg(target_os = "macos")]
        Some(2) => refused(),
        _ => format!("Couldn't read {}: {e}", library_file_name()),
    })?;
    let got = crate::api::sha256::hex(&bytes);
    if got != pin {
        return Err(refused());
    }
    Ok(())
}

/// The library's Go code (Tailscale's wingoes, from its proxy lookup) panics,
/// ending the whole app, unless Windows reports version 10.0 to the app. It
/// does once assets/KittyConnect.exe.manifest is embedded (build.rs), unless
/// KittyConnect.exe is set to run in compatibility mode for an older Windows.
/// Refuse to load the library then, saying how to fix it, rather than crash
/// as the first hub, room or port opens.
#[cfg(windows)]
fn check_windows_version() -> Result<(), String> {
    use windows_sys::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // wingoes also carries on quietly when Windows won't say.
    if unsafe { GetVersionExW(&mut info) } == 0 || (info.dwMajorVersion, info.dwMinorVersion) == (10, 0) {
        return Ok(());
    }
    Err(format!(
        "Windows told Portside it's running on Windows {}.{}, which usually means KittyConnect.exe is set to run in compatibility mode, and Portside's networking can't run that way. Right-click KittyConnect.exe, choose Properties, open the Compatibility tab, untick \"Run this program in compatibility mode for\", then restart Portside.",
        info.dwMajorVersion, info.dwMinorVersion
    ))
}

#[cfg(windows)]
unsafe fn open_net_lib(path: &Path, is_test_override: bool) -> Result<NetLib, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
    };

    verify_sha256(path, is_test_override)?;

    let wide: Vec<u16> = path.as_os_str().encode_wide_win();
    let module = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH);
    if module.is_null() {
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(2 | 3 | 126 | 225 | 226) => blocked(),
            _ => format!("Couldn't load {}: {e}", path.display()),
        });
    }

    let sym = |name: &[u8]| -> Result<*const (), String> {
        let addr = GetProcAddress(module, name.as_ptr());
        addr.map(|f| f as *const ())
            .ok_or_else(|| format!("{} is missing symbol {}", library_file_name(), String::from_utf8_lossy(name).trim_end_matches('\0')))
    };

    Ok(NetLib {
        init: std::mem::transmute::<*const (), FnInit>(sym(b"portside_net_init\0")?),
        version: std::mem::transmute::<*const (), FnVersion>(sym(b"portside_net_version\0")?),
        start: std::mem::transmute::<*const (), FnStart>(sym(b"portside_net_start\0")?),
        stop: std::mem::transmute::<*const (), FnStop>(sym(b"portside_net_stop\0")?),
        genkey: std::mem::transmute::<*const (), FnGenkey>(sym(b"portside_net_genkey\0")?),
        free: std::mem::transmute::<*const (), FnFree>(sym(b"portside_net_free\0")?),
    })
}

#[cfg(windows)]
trait EncodeWideExt {
    fn encode_wide_win(&self) -> Vec<u16>;
}

#[cfg(windows)]
impl EncodeWideExt for std::ffi::OsStr {
    fn encode_wide_win(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(unix)]
unsafe fn open_net_lib(path: &Path, is_test_override: bool) -> Result<NetLib, String> {
    use std::ffi::c_void;
    use std::os::unix::ffi::OsStrExt;

    #[cfg(target_os = "macos")]
    verify_sha256(path, is_test_override)?;
    #[cfg(not(target_os = "macos"))]
    let _ = is_test_override;

    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    const RTLD_FLAGS: c_int = if cfg!(target_os = "macos") { 0x2 | 0x4 } else { 0x2 };

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("Invalid library path: {}", path.display()))?;
    let _ = dlerror();
    let handle = dlopen(c_path.as_ptr(), RTLD_FLAGS);
    if handle.is_null() {
        let msg = dlerror();
        let detail = if msg.is_null() {
            "dlopen failed".into()
        } else {
            CStr::from_ptr(msg).to_string_lossy().into_owned()
        };
        return Err(format!("Couldn't load {}: {detail}", path.display()));
    }

    let sym = |name: &[u8]| -> Result<*mut c_void, String> {
        let _ = dlerror();
        let ptr = dlsym(handle, name.as_ptr().cast());
        if ptr.is_null() {
            let msg = dlerror();
            let detail = if msg.is_null() {
                "symbol not found".into()
            } else {
                CStr::from_ptr(msg).to_string_lossy().into_owned()
            };
            return Err(format!(
                "{} is missing {}: {detail}",
                library_file_name(),
                String::from_utf8_lossy(name).trim_end_matches('\0')
            ));
        }
        Ok(ptr)
    };

    Ok(NetLib {
        init: std::mem::transmute::<*mut c_void, FnInit>(sym(b"portside_net_init\0")?),
        version: std::mem::transmute::<*mut c_void, FnVersion>(sym(b"portside_net_version\0")?),
        start: std::mem::transmute::<*mut c_void, FnStart>(sym(b"portside_net_start\0")?),
        stop: std::mem::transmute::<*mut c_void, FnStop>(sym(b"portside_net_stop\0")?),
        genkey: std::mem::transmute::<*mut c_void, FnGenkey>(sym(b"portside_net_genkey\0")?),
        free: std::mem::transmute::<*mut c_void, FnFree>(sym(b"portside_net_free\0")?),
    })
}

fn load_and_init() -> Result<NetLib, String> {
    let candidates = library_candidates();
    let Some((path, is_override)) = candidates.into_iter().find(|(p, _)| p.is_file()) else {
        #[cfg(windows)]
        return Err(blocked());
        #[cfg(target_os = "macos")]
        return Err(mac_blocked());
        #[cfg(not(any(windows, target_os = "macos")))]
        return Err(format!("{} is missing. Rebuild Portside with its TailCat library.", library_file_name()));
    };
    #[cfg(windows)]
    check_windows_version()?;
    let lib = unsafe { open_net_lib(&path, is_override)? };
    let cache_dir = data_dir().join("tailcat-cache");
    let _ = std::fs::create_dir_all(&cache_dir);
    let c_cache = path_to_cstring(&cache_dir).unwrap_or_else(|_| CString::new("").unwrap());
    unsafe { (lib.init)(c_cache.as_ptr(), log_trampoline) };
    Ok(lib)
}

fn net_lib() -> Result<&'static NetLib, String> {
    match NET_LIB.get_or_init(load_and_init) {
        Ok(lib) => Ok(lib),
        Err(e) => Err(e.clone()),
    }
}

/// Loads and initializes the in-process TailCat shared library once so the
/// first share/room/hub start is immediate.
pub fn prepare() -> Result<(), String> {
    net_lib().map(|_| ())
}

#[cfg(unix)]
fn path_to_cstring(p: &Path) -> Result<CString, String> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes()).map_err(|_| format!("Invalid path: {}", p.display()))
}

#[cfg(not(unix))]
fn path_to_cstring(p: &Path) -> Result<CString, String> {
    CString::new(p.to_string_lossy().as_bytes())
        .map_err(|_| format!("Invalid path: {}", p.display()))
}

unsafe fn take_c_string(lib: &NetLib, ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    (lib.free)(ptr);
    Some(s)
}

extern "C" fn log_trampoline(handle: u64, line: *const c_char, exited: c_int) {
    let _ = std::panic::catch_unwind(|| {
        let entry = {
            let mut active = active_map().lock().unwrap_or_else(|e| e.into_inner());
            if exited != 0 {
                active.remove(&handle)
            } else {
                active.get(&handle).map(|(r, p)| (*r, p.clone()))
            }
        };
        let Some((role, proxy)) = entry else { return };
        if exited != 0 {
            let code = if exited == 1 { 0 } else { 1 };
            exits_map().lock().unwrap_or_else(|e| e.into_inner()).insert(handle, code);
        }
        if !line.is_null() {
            let text = unsafe { CStr::from_ptr(line) }.to_string_lossy().into_owned();
            if !text.is_empty() {
                let _ = proxy.send_event(UserEvent::Tc(role, handle, TcEvent::Line(text)));
            }
        }
        if exited != 0 {
            let _ = proxy.send_event(UserEvent::Tc(role, handle, TcEvent::Exited));
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
struct StartRequest {
    op: &'static str,
    key: String,
    addr: String,
    tcp_ports: Vec<u16>,
    udp_ports: Vec<u16>,
    tcp: Vec<(u16, u16)>,
    udp: Vec<(u16, u16)>,
}

impl StartRequest {
    fn to_json_string(&self) -> String {
        let tcp_maps: Vec<_> = self.tcp.iter().map(|&(local, remote)| json!({ "local": local, "remote": remote })).collect();
        let udp_maps: Vec<_> = self.udp.iter().map(|&(local, remote)| json!({ "local": local, "remote": remote })).collect();
        json!({
            "op": self.op,
            "key": self.key,
            "addr": self.addr,
            "tcpPorts": self.tcp_ports,
            "udpPorts": self.udp_ports,
            "tcp": tcp_maps,
            "udp": udp_maps,
            "verbose": true,
        })
        .to_string()
    }
}

fn parse_port(spec: &str) -> Result<u16, String> {
    let raw = spec.strip_prefix("127.0.0.1:").unwrap_or(spec);
    let p: u16 = raw.parse().map_err(|_| format!("Invalid port: {spec}"))?;
    if p == 0 {
        return Err("Refusing invalid port 0.".into());
    }
    Ok(p)
}

fn parse_mapping(spec: &str) -> Result<(u16, u16), String> {
    let parts: Vec<&str> = spec.split(':').collect();
    let (l_str, r_str) = match parts.as_slice() {
        [l, r] => (*l, *r),
        ["127.0.0.1", l, r] => (*l, *r),
        _ => return Err(format!("Invalid port mapping: {spec}")),
    };
    let local = parse_port(l_str)?;
    let remote = parse_port(r_str)?;
    Ok((local, remote))
}

/// A port or mapping may end in "/udp" or "/both" (Port Forward); without
/// either, the role says what it carries. Returns the rest, TCP and UDP.
fn split_proto(role: Role, udp_flag: bool, spec: &str) -> Result<(&str, bool, bool), String> {
    if let Some((rest, name)) = spec.split_once('/') {
        let p = Proto::parse(name).ok_or_else(|| format!("Invalid port: {spec}"))?;
        return Ok((rest, p.tcp(), p.udp()));
    }
    Ok(match role {
        _ if udp_flag => (spec, false, true),
        Role::VoipMediaHost | Role::VoipMediaJoin => (spec, false, true),
        Role::GameHost | Role::GameJoin => (spec, true, true),
        _ => (spec, true, false),
    })
}

fn parse_request(role: Role, args: &[String]) -> Result<StartRequest, String> {
    let mut it = args.iter();
    let Some(op) = it.next().map(String::as_str) else {
        return Err("Missing TailCat operation.".into());
    };
    match op {
        "serve" => {
            let mut key = String::new();
            let mut udp_flag = false;
            let mut tcp_ports = Vec::new();
            let mut udp_ports = Vec::new();
            for arg in it {
                if let Some(k) = arg.strip_prefix("--key=") {
                    key = k.to_string();
                } else if arg == "--udp" {
                    udp_flag = true;
                } else if matches!(arg.as_str(), "--hybrid" | "--hybrid=true" | "--psk" | "--psk=true" | "-v" | "--verbose") {
                    // Always enabled in-process.
                } else if arg.starts_with('-') {
                    return Err(format!("Unsupported TailCat serve flag: {arg}"));
                } else {
                    // A list, as the TailCat command line took it: Port
                    // Forward and Mounts serve "25565,47474" (the ports
                    // and the beacon's).
                    for spec in arg.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        let (port, tcp, udp) = split_proto(role, udp_flag, spec)?;
                        let port = parse_port(port)?;
                        if tcp {
                            tcp_ports.push(port);
                        }
                        if udp {
                            udp_ports.push(port);
                        }
                    }
                }
            }
            if key.is_empty() {
                return Err("TailCat serve requires --key=...".into());
            }
            if tcp_ports.is_empty() && udp_ports.is_empty() {
                return Err("TailCat serve requires at least one port.".into());
            }
            Ok(StartRequest {
                op: "serve",
                key,
                addr: String::new(),
                tcp_ports,
                udp_ports,
                tcp: Vec::new(),
                udp: Vec::new(),
            })
        }
        "forward" => {
            let mut udp_flag = false;
            let mut positionals = Vec::new();
            for arg in it {
                if arg == "--udp" {
                    udp_flag = true;
                } else if matches!(arg.as_str(), "--hybrid" | "--hybrid=true" | "-v" | "--verbose") {
                    // Always enforced in-process.
                } else if arg.starts_with('-') {
                    return Err(format!("Unsupported TailCat forward flag: {arg}"));
                } else {
                    positionals.push(arg.as_str());
                }
            }
            let Some(&addr) = positionals.first() else {
                return Err(PSK_MISSING.into());
            };
            if !has_psk(addr) {
                return Err(PSK_MISSING.into());
            }
            if !is_hybrid(addr) {
                return Err(HYBRID_MISSING.into());
            }
            let mut tcp = Vec::new();
            let mut udp = Vec::new();
            for spec in &positionals[1..] {
                let (map, is_tcp, is_udp) = split_proto(role, udp_flag, spec)?;
                let map = parse_mapping(map)?;
                if is_tcp {
                    tcp.push(map);
                }
                if is_udp {
                    udp.push(map);
                }
            }
            if tcp.is_empty() && udp.is_empty() {
                return Err("TailCat forward requires at least one port mapping.".into());
            }
            Ok(StartRequest {
                op: "forward",
                key: String::new(),
                addr: addr.to_string(),
                tcp_ports: Vec::new(),
                udp_ports: Vec::new(),
                tcp,
                udp,
            })
        }
        other => Err(format!("Unknown TailCat operation: {other}")),
    }
}

/// Makes a new TailCat key file at `path` (fixed bootstrap relay, with a
/// pre-shared key) and returns the address callers connect to. Blocks while it
/// talks to the relay; call it off the UI thread.
pub fn genkey(path: &Path) -> Result<String, String> {
    let lib = net_lib()?;
    let c_path = path_to_cstring(path)?;
    let mut addr_ptr: *mut c_char = std::ptr::null_mut();
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { (lib.genkey)(c_path.as_ptr(), &mut addr_ptr, &mut err_ptr) };
    let addr = unsafe { take_c_string(lib, addr_ptr) };
    let err = unsafe { take_c_string(lib, err_ptr) };
    if rc != 0 {
        return Err(err.unwrap_or_else(|| "Couldn't generate the TailCat key.".into()));
    }
    let addr = addr.ok_or_else(|| "TailCat didn't give an address.".to_string())?;
    if !is_addr(addr.trim()) {
        return Err(format!("Unexpected TailCat address: {addr}"));
    }
    Ok(addr.trim().to_string())
}

/// Starts one TailCat tunnel in-process (`serve` or `forward`), enforcing a
/// non-zero WireGuard pre-shared key and TailCat's hybrid post-quantum
/// handshake for the requested [`Role`].
pub fn spawn(role: Role, args: &[String], proxy: &EventLoopProxy<UserEvent>) -> Result<Proc, String> {
    let req = parse_request(role, args)?;
    let lib = net_lib()?;
    let req_json = req.to_json_string();
    let c_req = CString::new(req_json).map_err(|_| "TailCat request contained an unexpected byte.".to_string())?;

    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    // Register BEFORE calling portside_net_start because forwardTunnels emits
    // `# forwarding ...` / `# forwarding udp ...` lines synchronously on startup.
    active_map().lock().unwrap_or_else(|e| e.into_inner()).insert(id, (role, proxy.clone()));

    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { (lib.start)(id, c_req.as_ptr(), &mut err_ptr) };
    if rc != 0 {
        active_map().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        let msg = unsafe { take_c_string(lib, err_ptr) }
            .unwrap_or_else(|| "Couldn't start TailCat.".into());
        return Err(msg);
    }
    Ok(Proc { id, active: true })
}

/// True if a tailcat address carries a WireGuard pre-shared key: 32 bytes,
/// or 16 in an address for TailCat's hybrid (post-quantum) handshake, and
/// not all zeros.
///
/// An address is `tc` + base64url of a small CBOR map (TailCat's `wire.go`):
/// `"q"` is the pre-shared key and `"y"` says hybrid. This reads just enough
/// CBOR to find them, and calls anything it can't read "no key".
pub fn has_psk(addr: &str) -> bool {
    psk_hybrid(addr).is_some()
}

/// True if a tailcat address is for TailCat's hybrid (post-quantum,
/// ML-KEM-768) handshake and carries a pre-shared key (see [`has_psk`]).
pub fn is_hybrid(addr: &str) -> bool {
    psk_hybrid(addr) == Some(true)
}

/// For an address with a valid pre-shared key, whether it says hybrid.
/// None for one without a key, or anything that can't be read.
fn psk_hybrid(addr: &str) -> Option<bool> {
    use base64::Engine as _;
    let rest = addr.strip_prefix("tc")?;
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(rest).ok()?;
    let mut c = Cbor { b: &b, i: 0 };
    let Some((5, n)) = c.head() else { return None };
    let (mut psk, mut hybrid) = (None, false);
    for _ in 0..n {
        let key = match c.head() {
            Some((3, len)) => c.take(len).map(|k| k.to_vec()),
            _ => None,
        };
        let ok = match key.as_deref() {
            Some(b"q") => match c.head() {
                Some((2, len)) => c.take(len).map(|k| psk = Some(k.to_vec())).is_some(),
                _ => false,
            },
            Some(b"y") => match c.head() {
                Some((7, v @ (20 | 21))) => {
                    hybrid = v == 21;
                    true
                }
                _ => false,
            },
            Some(_) => c.skip(0),
            None => false,
        };
        if !ok {
            return None;
        }
    }
    let want = if hybrid { 16 } else { 32 };
    let valid = c.i == b.len() && psk.is_some_and(|k| k.len() == want && k.iter().any(|&x| x != 0));
    valid.then_some(hybrid)
}

/// Just enough of a CBOR reader for [`psk_hybrid`]: definite lengths only, as
/// TailCat writes them.
struct Cbor<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cbor<'_> {
    /// The next item's major type and its argument (a length, a count, a
    /// number, or for type 7 the simple value).
    fn head(&mut self) -> Option<(u8, u64)> {
        let first = *self.b.get(self.i)?;
        self.i += 1;
        let (major, info) = (first >> 5, first & 0x1f);
        let arg = match info {
            0..=23 => info as u64,
            24..=27 => {
                let n = 1usize << (info - 24);
                let bytes = self.take(n as u64)?;
                bytes.iter().fold(0u64, |a, &x| (a << 8) | x as u64)
            }
            _ => return None,
        };
        Some((major, arg))
    }

    fn take(&mut self, n: u64) -> Option<&[u8]> {
        let end = self.i.checked_add(usize::try_from(n).ok()?)?;
        let s = self.b.get(self.i..end)?;
        self.i = end;
        Some(s)
    }

    /// Skips one whole item.
    fn skip(&mut self, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        match self.head() {
            Some((0 | 1 | 7, _)) => true,
            Some((2 | 3, len)) => self.take(len).is_some(),
            Some((4, n)) => (0..n).all(|_| self.skip(depth + 1)),
            Some((5, n)) => (0..n).all(|_| self.skip(depth + 1) && self.skip(depth + 1)),
            Some((6, _)) => self.skip(depth + 1),
            _ => false,
        }
    }
}

/// The address the same key has when served with `--hybrid`: TailCat keeps
/// the first 16 bytes of the pre-shared key and adds `"y": true` after it
/// (its `wire.go` writes the fields in order: p, k, q, y, r, i). An address
/// that's already hybrid comes back as it is (so `to_hybrid(a) == a` says
/// `a` is a hybrid address with a pre-shared key). None if it isn't an address
/// with a pre-shared key.
///
/// So a saved hub's code (its key, made once by `genkey`) turns into its
/// hybrid code without TailCat, on every PC that has it in an address book,
/// and comes out the same as what its owner's TailCat prints.
pub fn to_hybrid(addr: &str) -> Option<String> {
    use base64::Engine as _;
    if !has_psk(addr) {
        return None;
    }
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let b = e.decode(&addr[2..]).ok()?;
    let mut c = Cbor { b: &b, i: 0 };
    let (5, n) = c.head()? else { return None };
    let mut fields = Vec::new();
    for _ in 0..n {
        let k = c.i;
        let (3, len) = c.head()? else { return None };
        let key = c.take(len)?.to_vec();
        let v = c.i;
        if !c.skip(0) {
            return None;
        }
        fields.push((key, k, v, c.i));
    }
    if fields.iter().any(|(key, ..)| key == b"y") {
        // has_psk checked the key is the right length for what "y" says.
        return fields.iter().any(|(key, _, v, end)| key == b"y" && b[*v..*end] == [0xf5]).then(|| addr.to_string());
    }
    let n = n + 1;
    if n > 23 {
        return None;
    }
    let mut out = vec![0xa0 | n as u8];
    for (key, k, v, end) in &fields {
        if key == b"q" {
            let mut q = Cbor { b: &b[*v..*end], i: 0 };
            let (2, len) = q.head()? else { return None };
            let psk = q.take(len)?;
            out.extend_from_slice(&b[*k..*v]);
            out.push(0x50); // 16 bytes
            out.extend_from_slice(&psk[..16]);
            out.extend_from_slice(&[0x61, b'y', 0xf5]);
        } else {
            out.extend_from_slice(&b[*k..*end]);
        }
    }
    let hybrid = format!("tc{}", e.encode(&out));
    has_psk(&hybrid).then_some(hybrid)
}

/// Pulls a tailcat address (`tc` + base64url) out of a line of TailCat output.
pub fn find_addr(line: &str) -> Option<String> {
    line.split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '`')
        .map(|t| t.trim_end_matches(|c: char| c == '.' || c == ','))
        .find(|t| is_addr(t))
        .map(str::to_string)
}

pub fn is_addr(t: &str) -> bool {
    t.len() >= 40 && t.starts_with("tc") && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A Go `log.Printf` line ("2026/11/12 01:02:03 ..."), which TailCat writes
/// with verbose logging. Most are networking chatter and stay out of the
/// visible log; [`keep_verbose`] picks the ones worth showing.
pub fn is_verbose(line: &str) -> bool {
    let b = line.as_bytes();
    b.len() > 20 && b[4] == b'/' && b[7] == b'/' && b[10] == b' ' && b[13] == b':' && b[..4].iter().all(u8::is_ascii_digit)
}

pub fn keep_verbose(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("now using") || l.contains("got meow") || l.contains("error") || l.contains("fail")
}

/// How one tunnel is carried, and whether the far end still answers.
///
/// TailCat always starts over a DERP relay and logs
/// `magicsock: disco: node … now using <ip:port>` when hole punching finds a
/// direct path. KittyConnect also pings the far end through the tunnel every
/// 30 seconds for the round-trip time and to notice when it's gone.
#[derive(Clone, Default)]
pub struct Link {
    pub direct: Option<String>,
    /// True once the far end has been seen at all (a meow, a pong, a reply).
    pub peer_seen: bool,
    pub rtt_ms: Option<u32>,
    pub checked: Option<std::time::Instant>,
    pub ok_once: bool,
    pub fails: u8,
    pub pinging: bool,
    pub next_ping: Option<std::time::Instant>,
    /// The path we last told the far end about (see [`crate::peers`]); when
    /// it changes, the next check goes at once.
    pub reported: &'static str,
    /// Just reconnected to try for a direct path: checks that fail before this
    /// are the tunnel coming back up, not the far end leaving.
    pub grace_until: Option<std::time::Instant>,
}

pub const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// More often while on a relay, so a host's "Retry direct" reaches us quickly.
pub const PING_RELAY: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a reconnect gets to come back before failed checks count.
pub const RECONNECT_GRACE: std::time::Duration = std::time::Duration::from_secs(45);
pub const PING_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

impl Link {
    /// Reads one TailCat output line. Returns true if the link changed.
    pub fn observe(&mut self, line: &str) -> bool {
        if let Some(rest) = line.split("now using ").nth(1) {
            let addr = rest.split_whitespace().next().unwrap_or("").to_string();
            // A peer-relay path (Tailscale's, not DERP) carries a VNI; it's still a relay.
            if addr.is_empty() || addr.contains("vni") {
                return false;
            }
            self.direct = Some(addr);
            self.peer_seen = true;
            return true;
        }
        if line.contains("got meow from") && !self.peer_seen {
            self.peer_seen = true;
            return true;
        }
        false
    }

    /// The tunnel was just restarted (to try for a direct path again): the
    /// path is unknown until TailCat says, and the far end gets a moment to answer.
    pub fn restarted(&mut self) {
        let now = std::time::Instant::now();
        self.direct = None;
        self.peer_seen = false;
        self.rtt_ms = None;
        self.fails = 0;
        self.pinging = false;
        self.next_ping = Some(now + std::time::Duration::from_secs(3));
        self.grace_until = Some(now + RECONNECT_GRACE);
    }

    pub fn ping_due(&self, now: std::time::Instant) -> bool {
        !self.pinging && self.next_ping.is_none_or(|t| now >= t)
    }

    pub fn ping_started(&mut self) {
        self.pinging = true;
        self.reported = self.path();
    }

    /// Records a ping result. Returns true when the far end should be treated
    /// as gone: two failures in a row after it has answered before.
    pub fn ping_result(&mut self, result: Result<std::time::Duration, String>) -> bool {
        let now = std::time::Instant::now();
        self.pinging = false;
        self.checked = Some(now);
        match result {
            Ok(rtt) => {
                self.rtt_ms = Some(rtt.as_millis().min(u32::MAX as u128) as u32);
                self.ok_once = true;
                self.peer_seen = true;
                self.fails = 0;
                self.grace_until = None;
                self.next_ping = Some(now + if self.direct.is_some() { PING_EVERY } else { PING_RELAY });
                false
            }
            Err(_) if self.grace_until.is_some_and(|t| now < t) => {
                self.next_ping = Some(now + std::time::Duration::from_secs(3));
                false
            }
            Err(_) => {
                self.fails = self.fails.saturating_add(1);
                // Until the far end has answered once, keep asking every few
                // seconds: a friend who comes online shows up quickly.
                self.next_ping = Some(now + if self.fails == 1 || !self.ok_once { PING_RETRY } else { PING_EVERY });
                self.ok_once && self.fails >= 2
            }
        }
    }

    /// Keeps the session alive while downloads retry after a drop: clears RTT
    /// and schedules the next probe quickly without marking the peer as gone.
    pub fn mark_reconnecting(&mut self) {
        self.rtt_ms = None;
        self.fails = 0;
        self.next_ping = Some(std::time::Instant::now() + PING_RETRY);
    }

    /// "direct", "relay", or "unknown" until the far end has been seen.
    pub fn path(&self) -> &'static str {
        match (&self.direct, self.peer_seen) {
            (Some(_), _) => "direct",
            (None, true) => "relay",
            (None, false) => "unknown",
        }
    }

    /// The far end should hear about a change of path now, not in 30 seconds.
    pub fn report_due(&self) -> bool {
        self.ok_once && self.path() != self.reported
    }

    pub fn json(&self) -> serde_json::Value {
        let kind = self.path();
        serde_json::json!({
            "path": kind,
            "endpoint": self.direct,
            "rtt": self.rtt_ms,
            "checkedAgo": self.checked.map(|t| t.elapsed().as_secs()),
        })
    }
}

/// What came back from a check.
pub struct Pong {
    pub rtt: std::time::Duration,
    /// The host's name; older versions don't send one.
    pub name: Option<String>,
    /// The host pressed "Retry direct" for us.
    pub retry: bool,
    /// The port check's answer, if we asked (an older host never says).
    pub ports: Option<crate::peers::PortCheck>,
    /// File Share library revision, if answered by a v2 file sharer.
    pub rev: Option<u64>,
    /// The sharer explicitly stopped sharing.
    pub stopped: bool,
}

/// One request/reply check through a forwarded port: `request` (a
/// [`crate::peers::Report`] line) → a line containing `"pong"`. Answered by
/// the file server and the port beacon on the far side, so a reply means the
/// whole tunnel is up.
pub fn ping_port(port: u16, request: &str, timeout: std::time::Duration) -> Result<Pong, String> {
    use std::io::Write;
    let t0 = std::time::Instant::now();
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let mut s = std::net::TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(timeout)).ok();
    s.write_all(format!("{}\n", request.trim_end()).as_bytes()).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s.take(4096)).read_line(&mut line).map_err(|e| e.to_string())?;
    if !line.contains("pong") {
        return Err("no answer".into());
    }
    let v = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap_or_default();
    let name = v["name"].as_str().map(crate::peers::clean_name).filter(|n| !n.is_empty());
    let ports = v["ports"].as_str().and_then(|s| crate::peers::PortCheck::parse(s, v["proto"].as_str().and_then(Proto::parse)));
    let rev = v["rev"].as_u64();
    let stopped = v["stopped"] == true;
    Ok(Pong { rtt: t0.elapsed(), name, retry: v["retry"] == true, ports, rev, stopped })
}

/// Tells the far end we're leaving, so we drop off its list at once. Best
/// effort: a short timeout, and no answer is expected.
pub fn say_bye(port: u16, request: &str) {
    use std::io::Write;
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    if let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(800)) {
        let _ = s.write_all(format!("{}\n", request.trim_end()).as_bytes());
        let _ = s.flush();
        s.set_read_timeout(Some(std::time::Duration::from_millis(800))).ok();
        let _ = s.read(&mut [0u8; 64]);
    }
}

/// Cleans up legacy unpacked `tailcat` / `kc-voip` binaries and old watchdog
/// pid files left in `data/bin` or `data/run` by pre-`0.20.2` versions.
pub fn sweep_leftovers() {
    sweep_in(&data_dir());
}

fn sweep_in(base: &Path) {
    let bin = base.join("bin");
    if let Ok(entries) = std::fs::read_dir(&bin) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with("tailcat-") || name.starts_with("kc-voip-") || name == "tailcat" || name == "kc-voip" {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let _ = std::fs::remove_dir(&bin);
    }
    let run = base.join("run");
    if let Ok(entries) = std::fs::read_dir(&run) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if name.ends_with(".pids") {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let _ = std::fs::remove_dir(&run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_names_fit_the_system() {
        let name = library_file_name();
        if cfg!(windows) {
            assert_eq!(name, "portside_net.dll");
        } else if cfg!(target_os = "macos") {
            assert_eq!(name, "libportside_net.dylib");
        } else {
            assert_eq!(name, "libportside_net.so");
        }
    }

    #[test]
    fn legacy_bin_and_run_leftovers_are_swept() {
        let dir = std::env::temp_dir().join(format!("kc-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let run = dir.join("run");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        for n in ["tailcat-0.8.0.exe", "kc-voip-0.20.1-tc0.8.0.exe", "KC-VOIP-0.6.0.EXE.part", "tailcat", "notes.txt"] {
            std::fs::write(bin.join(n), b"x").unwrap();
        }
        std::fs::write(run.join("1234.pids"), b"5678\n").unwrap();

        sweep_in(&dir);
        assert!(!bin.join("tailcat-0.8.0.exe").exists());
        assert!(!bin.join("kc-voip-0.20.1-tc0.8.0.exe").exists());
        assert!(!bin.join("KC-VOIP-0.6.0.EXE.part").exists());
        assert!(!bin.join("tailcat").exists());
        assert!(bin.join("notes.txt").exists());
        assert!(!run.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_message_mentions_portside_net_and_protection_history() {
        let msg = blocked();
        assert!(msg.contains("portside_net.dll") && msg.contains("Protection history"));
    }

    /// The test binary gets the app's manifest too (build.rs), so this fails
    /// if KittyConnect.exe would go without it and crash on its first tunnel.
    #[cfg(windows)]
    #[test]
    fn manifest_lets_windows_report_version_10() {
        assert_eq!(check_windows_version(), Ok(()));
    }

    #[test]
    fn in_process_library_loads_and_reports_version() {
        let Some((path, is_override)) = library_candidates().into_iter().find(|(p, _)| p.is_file()) else {
            // Optional when running `cargo test` in an environment where only Rust tests are built.
            return;
        };
        let lib = unsafe { open_net_lib(&path, is_override) }.expect("open portside_net library");
        let ver = unsafe { take_c_string(&lib, (lib.version)()) }.expect("version string");
        assert!(ver.contains("portside_net") && ver.contains(VERSION), "unexpected version: {ver}");
        assert!(prepare().is_ok());
    }

    // Real addresses, from TailCat 0.7.0's and 0.8.0's own ConnInfo.Addr.
    const PSK_07: &str = "tcpGFwWCAz0aZY64Vd_QUuvZIyGmZcwYFD8I1cMq7UVjhuDm_IaGFrWCDH6UbZdSUuEn2qZgERXfVil-k7154GZzF80fexXH34WWFxWCAwOEd2MkDBle8eXKUo6thhTvyZOOOg_ZEGes8jYHQb6mFpAg";
    const NO_PSK_07: &str = "tco2FwWCAz0aZY64Vd_QUuvZIyGmZcwYFD8I1cMq7UVjhuDm_IaGFrWCDH6UbZdSUuEn2qZgERXfVil-k7154GZzF80fexXH34WWFpAg";
    const EMBEDDED_07: &str = "tcpGFwWCAz0aZY64Vd_QUuvZIyGmZcwYFD8I1cMq7UVjhuDm_IaGFrWCDH6UbZdSUuEn2qZgERXfVil-k7154GZzF80fexXH34WWFxWCAwOEd2MkDBle8eXKUo6thhTvyZOOOg_ZEGes8jYHQb6mFygaFhToGlYWhpMTI3LjAuMC4xYTRpMTI3LjAuMC4xYXMgYWQZhwdhePU";
    const PSK_08: &str = "tcpGFwWCBXaTdeuuTF9h6ZTpTT1xuZ4VmuTt4LMvfxIphhvkhFfGFrWCAo5ZU_9vbSLzKya857qzUQp4w8w-YkGbhipp4ckKY4LGFxWCDXAz7zNkgs9mOAT-HvIPpM3cZvWmOe4HLYbtyfWIWnUmFpAg";
    const HYBRID_08: &str = "tcpWFwWCBXaTdeuuTF9h6ZTpTT1xuZ4VmuTt4LMvfxIphhvkhFfGFrWCAo5ZU_9vbSLzKya857qzUQp4w8w-YkGbhipp4ckKY4LGFxUNcDPvM2SCz2Y4BP4e8g-kxhefVhaQI";
    const HYBRID_NO_PSK_08: &str = "tcpGFwWCBXaTdeuuTF9h6ZTpTT1xuZ4VmuTt4LMvfxIphhvkhFfGFrWCAo5ZU_9vbSLzKya857qzUQp4w8w-YkGbhipp4ckKY4LGF59WFpAg";

    #[test]
    fn sees_the_pre_shared_key_in_an_address() {
        for a in [PSK_07, EMBEDDED_07, PSK_08, HYBRID_08] {
            assert!(is_addr(a) && has_psk(a), "{a}");
        }
        for a in [NO_PSK_07, HYBRID_NO_PSK_08] {
            assert!(is_addr(a) && !has_psk(a), "{a}");
        }
        assert!(!has_psk(&PSK_07[..PSK_07.len() - 4]));
        assert!(!has_psk(&format!("{PSK_07}AA")));
        assert!(!has_psk("tc"));
        assert!(!has_psk("hello"));
        use base64::Engine as _;
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut b = e.decode(&PSK_07[2..]).unwrap();
        b[0] += 1;
        b.extend([0x61, b'y', 0xf5]);
        assert!(!has_psk(&format!("tc{}", e.encode(&b))));
        let mut b = e.decode(&PSK_07[2..]).unwrap();
        let at = b.windows(3).position(|w| w == [0x61, b'q', 0x58]).unwrap() + 4;
        b[at..at + 32].fill(0);
        assert!(!has_psk(&format!("tc{}", e.encode(&b))));
    }

    const SAVED_TO_HYBRID: [(&str, &str); 3] = [
        ("tcpGFwWCAbuzdZdWKVynEMQpaJQMEtU1cZJfKxHCGCbpYD6lFFQmFrWCDPV9oN4L5fneyvqkP8b7TFSRww8StYuUtoWUO99RKkFmFxWCBC7c2UDFmcfRKYw350kyJcIOUszM8dLqok2bEU8UDuCmFpAQ",
         "tcpWFwWCAbuzdZdWKVynEMQpaJQMEtU1cZJfKxHCGCbpYD6lFFQmFrWCDPV9oN4L5fneyvqkP8b7TFSRww8StYuUtoWUO99RKkFmFxUELtzZQMWZx9EpjDfnSTIlxhefVhaQE"),
        ("tcpGFwWCCQxEYV0g6HaXwddruYgM1bOgEie_hJR4A27FpOSbEMcGFrWCCoX8wGSBFGkTlQYSU8-NVV7-We4hl-dATXz9fN41qrHWFxWCBBhKLvmjATjT19GCWZVqH_vxKo6jW5aYL_aFjYbEmpcmFpDA",
         "tcpWFwWCCQxEYV0g6HaXwddruYgM1bOgEie_hJR4A27FpOSbEMcGFrWCCoX8wGSBFGkTlQYSU8-NVV7-We4hl-dATXz9fN41qrHWFxUEGEou-aMBONPX0YJZlWof9hefVhaQw"),
        ("tcpGFwWCDaM1GEOse4FLBWCt2G1WpPpj-P3xYzAfcJq1HcpcTZBmFrWCDMYrPvYBlllFewGx8qL9s-xqaRmumjuoP7BXAAAUmqbmFxWCCpUmcWEM5AX3cPSy7aNPpY3mlCXR9HIibWPU5SJ_xNRGFpGQOE",
         "tcpWFwWCDaM1GEOse4FLBWCt2G1WpPpj-P3xYzAfcJq1HcpcTZBmFrWCDMYrPvYBlllFewGx8qL9s-xqaRmumjuoP7BXAAAUmqbmFxUKlSZxYQzkBfdw9LLto0-lhhefVhaRkDhA"),
    ];

    #[test]
    fn a_saved_key_turns_into_the_hybrid_address_tailcat_serves() {
        for (saved, hybrid) in SAVED_TO_HYBRID.into_iter().chain([(PSK_08, HYBRID_08)]) {
            assert_eq!(to_hybrid(saved).as_deref(), Some(hybrid));
            assert_ne!(to_hybrid(saved).as_deref(), Some(saved));
            assert_eq!(to_hybrid(hybrid).as_deref(), Some(hybrid));
        }
        let h = to_hybrid(EMBEDDED_07).unwrap();
        assert!(to_hybrid(&h).as_ref() == Some(&h) && h.len() < EMBEDDED_07.len());
        for a in [NO_PSK_07, HYBRID_NO_PSK_08, "tc", "hello"] {
            assert_eq!(to_hybrid(a), None, "{a}");
        }
    }

    #[test]
    fn requests_enforce_psk_hybrid_and_role_transports() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        // TCP-only role
        let tcp_srv = parse_request(Role::ShareHost, &v(&["serve", "--key=new", "8080"])).unwrap();
        assert_eq!(tcp_srv.tcp_ports, vec![8080]);
        assert!(tcp_srv.udp_ports.is_empty());

        // VOIP media is UDP-only
        let voip_udp = parse_request(Role::VoipMediaHost, &v(&["serve", "--udp", "--key=new", "9001"])).unwrap();
        assert!(voip_udp.tcp_ports.is_empty());
        assert_eq!(voip_udp.udp_ports, vec![9001]);

        let voip_fwd = parse_request(Role::VoipMediaJoin, &v(&["forward", "--udp", HYBRID_08, "5001:9001"])).unwrap();
        assert!(voip_fwd.tcp.is_empty());
        assert_eq!(voip_fwd.udp, vec![(5001, 9001)]);

        // Port Forward and Mounts serve their ports and the beacon's as one
        // list, as the TailCat command line took them.
        let ports = parse_request(Role::PortHost, &v(&["serve", "--key=new", "25565,47474"])).unwrap();
        assert_eq!(ports.tcp_ports, vec![25565, 47474]);
        assert!(ports.udp_ports.is_empty());
        let several = parse_request(Role::PortHost, &v(&["serve", "--key=new", "27015, 27016,,47474"])).unwrap();
        assert_eq!(several.tcp_ports, vec![27015, 27016, 47474]);
        for bad in ["25565,x", "25565,0", "25565,70000", ","] {
            assert!(parse_request(Role::PortHost, &v(&["serve", "--key=new", bad])).is_err(), "{bad}");
        }

        // Port Forward says per port what it carries; its beacon stays TCP.
        let udp = parse_request(Role::PortHost, &v(&["serve", "--key=new", "7777/udp,47474"])).unwrap();
        assert_eq!((udp.tcp_ports, udp.udp_ports), (vec![47474], vec![7777]));
        let both = parse_request(Role::PortHost, &v(&["serve", "--key=new", "7777/both,47474"])).unwrap();
        assert_eq!((both.tcp_ports, both.udp_ports), (vec![7777, 47474], vec![7777]));
        let fwd = parse_request(Role::PortJoin, &v(&["forward", HYBRID_08, "7000:7777/udp", "7001:7778/both", "5000:47474"])).unwrap();
        assert_eq!((fwd.tcp, fwd.udp), (vec![(7001, 7778), (5000, 47474)], vec![(7000, 7777), (7001, 7778)]));
        assert!(parse_request(Role::PortHost, &v(&["serve", "--key=new", "7777/x"])).is_err());

        // Game sessions expose both TCP and UDP on the same port
        let game_srv = parse_request(Role::GameHost, &v(&["serve", "--key=new", "7777"])).unwrap();
        assert_eq!(game_srv.tcp_ports, vec![7777]);
        assert_eq!(game_srv.udp_ports, vec![7777]);

        let game_fwd = parse_request(Role::GameJoin, &v(&["forward", HYBRID_08, "4000:7777"])).unwrap();
        assert_eq!(game_fwd.tcp, vec![(4000, 7777)]);
        assert_eq!(game_fwd.udp, vec![(4000, 7777)]);

        // Non-PSK and non-hybrid addresses are refused on every role
        for r in [Role::ShareHost, Role::RecvForward, Role::PortHost, Role::PortJoin, Role::VoipHost, Role::VoipJoin, Role::VoipMediaJoin, Role::HubJoin, Role::HubScan, Role::GameJoin] {
            assert!(r.hybrid());
            assert_eq!(parse_request(r, &v(&["forward", NO_PSK_07, "5000:80"])).unwrap_err(), PSK_MISSING);
            assert_eq!(parse_request(r, &v(&["forward", HYBRID_NO_PSK_08, "5000:80"])).unwrap_err(), PSK_MISSING);
            for old in [PSK_07, PSK_08, EMBEDDED_07] {
                assert_eq!(parse_request(r, &v(&["forward", old, "5000:80"])).unwrap_err(), HYBRID_MISSING);
            }
            assert!(parse_request(r, &v(&["forward"])).is_err());
        }
    }

    #[test]
    fn sees_the_hybrid_handshake_in_an_address() {
        assert!(is_hybrid(HYBRID_08));
        for a in [PSK_07, NO_PSK_07, EMBEDDED_07, PSK_08, HYBRID_NO_PSK_08, "tc", "hello"] {
            assert!(!is_hybrid(a), "{a}");
        }
    }

    #[test]
    fn finds_address_in_banner() {
        let a = "tcomFwWCCcjS5nKNqAod034nWoJZW0LZqDhhC8U_dKdnDRYQ8uNGFpGQEu";
        assert_eq!(find_addr(&format!("# 🐈 Server listening with new address: {a}")).as_deref(), Some(a));
        assert_eq!(find_addr(&format!("# 🐈 Server listening with saved key \"default\": {a}")).as_deref(), Some(a));
        assert_eq!(find_addr("# Selected bootstrap relay region 302, San Francisco"), None);
    }

    #[test]
    fn link_sees_direct_path() {
        let mut l = Link::default();
        assert_eq!(l.json()["path"], "unknown");
        let line = "2026/11/12 01:02:03 magicsock: disco: node [abc] d:123 now using 203.0.113.7:41641 mtu=1360 tx=a1b2c3";
        assert!(is_verbose(line) && keep_verbose(line));
        assert!(l.observe(line));
        assert_eq!(l.json()["path"], "direct");
        assert_eq!(l.direct.as_deref(), Some("203.0.113.7:41641"));
        assert!(!is_verbose("# forwarding 127.0.0.1:5000 -> remote 25565"));
    }

    #[test]
    fn link_gives_up_after_two_misses() {
        let mut l = Link::default();
        assert!(!l.ping_result(Err("x".into())));
        assert!(!l.ping_result(Err("x".into())));
        assert!(!l.ping_result(Ok(std::time::Duration::from_millis(20))));
        assert_eq!(l.json()["path"], "relay");
        assert!(l.report_due());
        l.ping_started();
        assert!(!l.report_due());
        assert!(!l.ping_result(Err("x".into())));
        assert!(l.ping_result(Err("x".into())));
    }

    #[test]
    fn asks_often_until_the_far_end_first_answers() {
        let mut l = Link::default();
        for _ in 0..4 {
            let t = std::time::Instant::now();
            l.ping_result(Err("no answer".into()));
            assert!(l.next_ping.unwrap() - t <= PING_RETRY + std::time::Duration::from_millis(50));
        }
        l.ping_result(Ok(std::time::Duration::from_millis(20)));
        l.ping_result(Err("x".into()));
        let t = std::time::Instant::now();
        l.ping_result(Err("x".into()));
        assert!(l.next_ping.unwrap() - t > PING_RETRY, "once it has answered, every 30 seconds");
    }

    #[test]
    fn a_reconnect_is_not_mistaken_for_the_far_end_leaving() {
        let mut l = Link::default();
        l.ping_result(Ok(std::time::Duration::from_millis(20)));
        assert!(l.observe("2026/11/12 01:02:03 magicsock: disco: node [a] d:1 now using 10.0.0.5:41641 mtu=1360"));
        l.restarted();
        assert_eq!(l.path(), "unknown");
        for _ in 0..5 {
            assert!(!l.ping_result(Err("tunnel coming back".into())));
        }
        assert!(!l.ping_result(Ok(std::time::Duration::from_millis(30))));
        assert_eq!(l.path(), "relay");
        assert!(!l.ping_result(Err("x".into())));
        assert!(l.ping_result(Err("x".into())));
    }
}
