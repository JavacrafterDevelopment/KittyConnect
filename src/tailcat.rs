//! Runs TailCat.
//!
//! Two TailCat programs are embedded in Portside and unpacked into
//! `data/bin/` on first use, both on the same TailCat version and both using
//! its hybrid (post-quantum) handshake:
//!
//! - The official `tailcat`, for everything that only needs TCP: the Hub,
//!   File Share, Port Forward and Mounts. On Windows it's the official
//!   `tailcat.exe` from TailCat's release, pinned by its SHA-256 (`build.rs`
//!   refuses to embed anything else). TailCat publishes no macOS build, so on
//!   a Mac it's built from TailCat's source at the same version with its
//!   official build tags (`tools/build-tailcat-macos.sh`), as Homebrew does.
//! - `kc-voip`, the secondary copy, built from `voip-helper/` on the TailCat
//!   library (the same version), for whatever needs UDP: voice rooms and game
//!   sessions. It takes the same commands but carries UDP as well as TCP on
//!   the port, both inside the same WireGuard tunnel, which the official
//!   command line can't (it forwards TCP only). When the official tailcat can
//!   serve UDP itself, those can go back to it.
//!
//! Before each run the unpacked file is checked to be exactly the embedded
//! one. Neither is Authenticode-signed (Tailscale doesn't sign TailCat), and
//! Microsoft Defender has flagged TailCat 0.8.0 as a threat before, which
//! Tailscale calls a false positive. If Windows takes one away, Portside says
//! so in words (see [`blocked`]) instead of a bare error.
//!
//! Each gets its own home folder (`data/tailcat-home/`, `data/voip-home/`), so
//! neither reads or writes keys in the user's profile or in the other's. Every
//! child dies with us: on Windows through a job object, on macOS through a
//! small watchdog (see `reaper`), even if Portside crashes.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tao::event_loop::EventLoopProxy;

use crate::portable::data_dir;
use crate::UserEvent;

/// The TailCat version of both programs. `tools/fetch-tailcat.ps1` and the
/// VOIP helper's `go.mod` must name the same one (the builds check).
pub const VERSION: &str = "0.8.0";
/// SHA-256 of `tailcat.exe` in TailCat's official Windows release of
/// [`VERSION`] (inside `tailcat_0.8.0_windows_amd64.zip`, whose own hash
/// `tools/fetch-tailcat.ps1` checks). `build.rs` checks the file it embeds
/// against this, so a Windows build can only ever carry the official program
/// as its TCP TailCat.
// Read by build.rs as text; the code only checks it in tests.
#[allow(dead_code)]
pub const OFFICIAL_SHA256: &str = "1b4b0753e354c95c026a5a16b79f7f694c9891e843b4b926dc2b03871e4c5fe2";
#[cfg(windows)]
static OFFICIAL: &[u8] = include_bytes!("../vendor/tailcat.exe");
#[cfg(windows)]
static VOIP: &[u8] = include_bytes!("../vendor/kc-voip.exe");
#[cfg(target_os = "macos")]
static OFFICIAL: &[u8] = include_bytes!("../vendor/macos/tailcat");
#[cfg(target_os = "macos")]
static VOIP: &[u8] = include_bytes!("../vendor/macos/kc-voip");
// Other systems aren't shipped; a build there (for the tests) embeds nothing.
#[cfg(not(any(windows, target_os = "macos")))]
static OFFICIAL: &[u8] = &[];
#[cfg(not(any(windows, target_os = "macos")))]
static VOIP: &[u8] = &[];

/// Program files end in `.exe` on Windows and have no extension elsewhere.
const EXE: &str = if cfg!(windows) { ".exe" } else { "" };

/// What the UDP helper is unpacked as, before its version.
const HELPER_PREFIX: &str = "kc-voip-";

/// Which of the two embedded programs to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binary {
    /// The official tailcat.exe: TCP only.
    Official,
    /// Portside's secondary TailCat, on the TailCat library: TCP and UDP.
    Voip,
}

impl Binary {
    fn bytes(self) -> &'static [u8] {
        match self {
            Binary::Official => OFFICIAL,
            Binary::Voip => VOIP,
        }
    }

    fn file_name(self) -> String {
        match self {
            Binary::Official => format!("tailcat-{VERSION}{EXE}"),
            // Rebuilt with each Portside version, so named by both.
            Binary::Voip => format!("{HELPER_PREFIX}{}-tc{VERSION}{EXE}", env!("CARGO_PKG_VERSION")),
        }
    }

    fn home_name(self) -> &'static str {
        match self {
            Binary::Official => "tailcat-home",
            Binary::Voip => "voip-home",
        }
    }

    /// What it's called when it's said to someone.
    fn name(self) -> &'static str {
        match self {
            Binary::Official => "TailCat",
            Binary::Voip => "Portside's UDP TailCat (kc-voip)",
        }
    }
}

/// Shown when Windows Security blocks or removes one of the programs.
pub fn blocked(bin: Binary) -> String {
    let (what, entry) = match bin {
        Binary::Official => ("TailCat, the official program Portside connects through", "TailCat"),
        Binary::Voip => ("kc-voip, the copy of TailCat that carries Portside's voice and game UDP", "kc-voip"),
    };
    format!(
        "Windows Security removed {what}. Microsoft Defender has flagged TailCat 0.8.0 as a threat before (Tailscale, who make it, say that's a false positive), and Portside only ever runs the exact file it was built with. To connect, open Windows Security, Virus & threat protection, Protection history, pick the {entry} entry and choose Restore or Allow on device, then try again."
    )
}

/// Which part of the app a TailCat process belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    ShareHost,
    RecvForward,
    PortHost,
    PortJoin,
    /// VOIP room TCP (text chat, channels, control, file attachments):
    /// always the official TailCat with the hybrid post-quantum handshake.
    VoipHost,
    VoipJoin,
    /// VOIP room UDP media (voice, screen share video and sound): kc-voip --udp.
    VoipMediaHost,
    VoipMediaJoin,
    /// The Hub, hosted or joined: always the official TailCat.
    HubHost,
    HubJoin,
    /// A moment's look at a saved hub's copy, to see if it's open (Scan).
    HubScan,
    /// A game session through the game API, hosted or joined: the helper
    /// (games send UDP).
    GameHost,
    GameJoin,
}

impl Role {
    /// Only UDP traffic (VOIP voice/screen share and game sessions) runs the
    /// helper; everything TCP — including VOIP chat and file attachments — runs
    /// the official tailcat.exe.
    pub fn binary(self) -> Binary {
        match self {
            Role::VoipMediaHost | Role::VoipMediaJoin | Role::GameHost | Role::GameJoin => Binary::Voip,
            Role::ShareHost
            | Role::RecvForward
            | Role::PortHost
            | Role::PortJoin
            | Role::VoipHost
            | Role::VoipJoin
            | Role::HubHost
            | Role::HubJoin
            | Role::HubScan => {
                Binary::Official
            }
        }
    }

    /// Whether this part of the app serves and joins only with TailCat's
    /// hybrid (post-quantum) handshake on the official TailCat; see
    /// [`hybrid_args`]. (`kc-voip` is always hybrid; see [`checked_args`].)
    pub fn hybrid(self) -> bool {
        matches!(self, Role::ShareHost | Role::RecvForward | Role::PortHost | Role::PortJoin | Role::VoipHost | Role::VoipJoin)
    }
}

pub enum TcEvent {
    Line(String),
    Exited,
}

pub struct Proc {
    pub id: u64,
    child: Child,
}

impl Proc {
    /// A harmless stand-in process, for tests of what runs TailCat.
    #[cfg(test)]
    pub fn stand_in() -> Proc {
        let child = if cfg!(windows) {
            Command::new("cmd").args(["/c", "ping -n 60 127.0.0.1 >nul"]).spawn()
        } else {
            Command::new("sleep").arg("60").spawn()
        };
        Proc { id: 0, child: child.expect("a stand-in process") }
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn exit_code(&mut self) -> Option<i32> {
        self.child.try_wait().ok().flatten().and_then(|s| s.code())
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The unpacked files' size and time, the last time each was checked to be
/// exactly its embedded program; a file is read again whenever either changes.
static CHECKED: Mutex<Vec<(PathBuf, u64, std::time::SystemTime)>> = Mutex::new(Vec::new());

/// True if `exe` is exactly `bytes`.
fn is_exactly(exe: &Path, bytes: &[u8]) -> bool {
    let Ok(meta) = std::fs::metadata(exe) else { return false };
    if meta.len() != bytes.len() as u64 {
        return false;
    }
    let Ok(modified) = meta.modified() else { return false };
    let stamp = (exe.to_path_buf(), meta.len(), modified);
    if CHECKED.lock().unwrap().contains(&stamp) {
        return true;
    }
    let same = std::fs::read(exe).is_ok_and(|b| b == bytes);
    if same {
        let mut checked = CHECKED.lock().unwrap();
        checked.retain(|(p, ..)| p != exe);
        checked.push(stamp);
    }
    same
}

/// Why a program couldn't be unpacked ("unpack") or started ("start"), in
/// words. On Windows, a file that's "infected" (Windows Security blocked it),
/// or one missing when it's started just after it was unpacked and checked
/// (Windows Security took it), is [`blocked`].
fn why(bin: Binary, e: &std::io::Error, doing: &str) -> String {
    // ERROR_VIRUS_INFECTED, ERROR_VIRUS_DELETED; ERROR_FILE_NOT_FOUND,
    // ERROR_PATH_NOT_FOUND.
    match e.raw_os_error() {
        Some(225 | 226) if cfg!(windows) => blocked(bin),
        Some(2 | 3) if cfg!(windows) && doing == "start" => blocked(bin),
        _ => format!("Couldn't {doing} {}: {e}", bin.name()),
    }
}

/// Unpacks an embedded program if the copy in `data/bin/` isn't exactly it.
fn exe_path(bin: Binary) -> Result<PathBuf, String> {
    // Builds for systems that aren't shipped (Linux, for the end-to-end
    // encryption check) embed nothing; that check names programs built for
    // this system. Windows and macOS builds never look at these.
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let var = match bin {
            Binary::Official => "KC_TEST_TAILCAT",
            Binary::Voip => "KC_TEST_KC_VOIP",
        };
        if let Some(p) = std::env::var_os(var) {
            return Ok(PathBuf::from(p));
        }
    }
    // One unpacking at a time: several tunnels can start at once (a scan,
    // the unpacking at start), and a copy half-replaced by one must not look
    // like Windows Security's work to another.
    static UNPACKING: Mutex<()> = Mutex::new(());
    let _one = UNPACKING.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = bin.bytes();
    let dir = data_dir().join("bin");
    let exe = dir.join(bin.file_name());
    if is_exactly(&exe, bytes) {
        return Ok(exe);
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    let tmp = dir.join(format!("{}.part", bin.file_name()));
    std::fs::write(&tmp, bytes).map_err(|e| why(bin, &e, "unpack"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| why(bin, &e, "unpack"))?;
    }
    let _ = std::fs::remove_file(&exe);
    std::fs::rename(&tmp, &exe).map_err(|e| why(bin, &e, "unpack"))?;
    // Windows Security can take it away the moment it's written.
    if !is_exactly(&exe, bytes) {
        return Err(if cfg!(windows) { blocked(bin) } else { format!("Couldn't unpack {}.", bin.name()) });
    }
    Ok(exe)
}

/// Unpacks both programs ahead of time so the first connection isn't slowed
/// by it, and deletes the helper copies other Portside versions unpacked
/// beside them.
pub fn prepare() -> Result<(), String> {
    remove_old_helpers(&data_dir().join("bin"), &Binary::Voip.file_name());
    exe_path(Binary::Official)?;
    exe_path(Binary::Voip).map(|_| ())
}

/// Deletes `kc-voip-…` programs (and half-unpacked `.part` copies) from
/// `bin` other than `keep`, which only other Portside versions put there.
/// Nothing else is touched.
fn remove_old_helpers(bin: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(bin) else { return };
    let keep = keep.to_ascii_lowercase();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with(HELPER_PREFIX) && name != keep && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn home(bin: Binary) -> PathBuf {
    let h = data_dir().join(bin.home_name());
    let _ = std::fs::create_dir_all(h.join(".config"));
    h
}

/// One of the programs, set up the way every run is: its own home and config
/// folder inside the portable folder, no window.
fn command(bin: Binary) -> Result<Command, String> {
    let exe = exe_path(bin)?;
    let home = home(bin);
    let mut cmd = Command::new(&exe);
    cmd.current_dir(&home)
        .stdin(Stdio::null())
        // Keep TailCat's keys and config inside the portable folder.
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("APPDATA", home.join(".config"))
        .env("LOCALAPPDATA", home.join(".config"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// Makes a saved key at `path` with the official TailCat, for a saved hub:
/// with TailCat's WireGuard pre-shared key (its default) and the nearest
/// relay region fixed into it, so its address is the same every time it's
/// served. Returns that address. Takes a few seconds (it measures the
/// relays): call it off the UI thread.
pub fn genkey(path: &std::path::Path) -> Result<String, String> {
    let mut cmd = command(Binary::Official)?;
    cmd.arg("genkey").arg(format!("--key={}", path.display())).arg("--fixed-region").stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| why(Binary::Official, &e, "start"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match stdout.lines().find_map(find_addr) {
        Some(addr) if !has_psk(&addr) => {
            let _ = std::fs::remove_file(path);
            Err(PSK_MISSING.into())
        }
        Some(addr) if out.status.success() && path.is_file() => Ok(addr),
        _ => {
            let err = String::from_utf8_lossy(&out.stderr);
            let why = err.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no address");
            Err(format!("Couldn't make the hub's key: {why}"))
        }
    }
}

pub fn spawn(role: Role, args: &[String], proxy: &EventLoopProxy<UserEvent>) -> Result<Proc, String> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut args = checked_args(role.binary(), args)?;
    if role.hybrid() {
        args = hybrid_args(args)?;
    }
    let mut cmd = command(role.binary())?;
    // --verbose (a root flag, so it goes first) is what makes TailCat log
    // "now using <ip:port>" when the tunnel goes direct; see [`Link`].
    cmd.arg("--verbose").args(&args).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| why(role.binary(), &e, "start"))?;
    #[cfg(windows)]
    job::adopt(&child);
    #[cfg(unix)]
    reaper::adopt(child.id());

    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    if let Some(out) = child.stdout.take() {
        pump(out, role, id, proxy.clone(), false);
    }
    if let Some(err) = child.stderr.take() {
        pump(err, role, id, proxy.clone(), true);
    }
    Ok(Proc { id, child })
}

const PSK_MISSING: &str =
    "That code has no WireGuard pre-shared key (an old or changed TailCat made it), so Portside won't use it.";

/// The arguments a TailCat program gets, with the pre-shared key made
/// certain at both ends of every tunnel:
///
/// - `serve` on the official TailCat gets `--psk=true`. It's TailCat's
///   default anyway, but said out loud TailCat refuses to start from a saved
///   key that has none, instead of quietly serving without one. (`kc-voip`
///   has no way to serve without one at all.)
/// - `forward` only goes to an address with a pre-shared key. TailCat itself
///   would connect to one without (for its versions 0.5.0 and earlier), which
///   leaves only the server's public key, something every relay sees,
///   between a stranger and the tunnel. Portside has never made such a
///   code, so one is either very old or made to look like ours.
/// - `forward` on `kc-voip` (rooms and game sessions) only goes to an
///   address for TailCat's hybrid post-quantum handshake, which `kc-voip`
///   always serves. One without is from an older Portside.
fn forward_addr(args: &[String]) -> Option<&str> {
    let mut rest = args.get(1..)?;
    if rest.first().map(String::as_str) == Some("--udp") {
        rest = &rest[1..];
    }
    rest.first().map(String::as_str)
}

pub fn checked_args(binary: Binary, args: &[String]) -> Result<Vec<String>, String> {
    let mut out = args.to_vec();
    match args.first().map(String::as_str) {
        Some("serve") if binary == Binary::Official => out.insert(1, "--psk=true".into()),
        Some("forward") if !forward_addr(args).is_some_and(has_psk) => return Err(PSK_MISSING.into()),
        Some("forward") if binary == Binary::Voip && !forward_addr(args).is_some_and(is_hybrid) => {
            return Err(HYBRID_MISSING.into())
        }
        _ => {}
    }
    Ok(out)
}

const HYBRID_MISSING: &str =
    "That code is from an older Portside without post-quantum encryption, so it won't be joined. Ask your friend to update Portside and send a new code.";

/// Makes a tunnel on the official TailCat use its hybrid (post-quantum,
/// ML-KEM-768) handshake at both ends, as `kc-voip` always does:
///
/// - `serve` gets `--hybrid` (still marked experimental in TailCat 0.8.0).
///   The WireGuard handshake adds ML-KEM-768, so traffic recorded today
///   stays private even from a future quantum computer that could break the
///   X25519 part, whether or not the code itself ever leaks. The code is
///   shorter, with a 16-byte pre-shared key.
/// - `forward` only goes to a hybrid code. TailCat would join an older one
///   too, without the post-quantum part; an older code is one to make again.
pub fn hybrid_args(mut args: Vec<String>) -> Result<Vec<String>, String> {
    match args.first().map(String::as_str) {
        Some("serve") => args.insert(1, "--hybrid".into()),
        Some("forward") if !forward_addr(&args).is_some_and(is_hybrid) => return Err(HYBRID_MISSING.into()),
        _ => {}
    }
    Ok(args)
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

/// Forwards each output line to the event loop. stderr closing means the
/// process has gone, which is reported as `Exited`.
fn pump(stream: impl Read + Send + 'static, role: Role, id: u64, proxy: EventLoopProxy<UserEvent>, last: bool) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                    if !line.is_empty() {
                        let _ = proxy.send_event(UserEvent::Tc(role, id, TcEvent::Line(line)));
                    }
                }
            }
        }
        if last {
            let _ = proxy.send_event(UserEvent::Tc(role, id, TcEvent::Exited));
        }
    });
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

/// A Go `log.Printf` line ("2026/11/12 01:02:03 ..."), which TailCat only
/// writes with --verbose. Most are networking chatter and stay out of the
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
    let ports = v["ports"].as_str().and_then(crate::peers::PortCheck::parse);
    Ok(Pong { rtt: t0.elapsed(), name, retry: v["retry"] == true, ports })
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

/// Ends TailCat children left behind by an earlier run that crashed (and whose
/// watchdog didn't get to them). Nothing to do on Windows, where the job
/// object ends them with us.
pub fn sweep_leftovers() {
    #[cfg(unix)]
    reaper::sweep();
}

/// macOS has no job objects, so a watchdog stands in: a tiny `sh` in its own
/// process group that waits for KittyConnect to exit, however it exits, then
/// ends every TailCat child it started (listed in `data/run/<pid>.pids`).
/// Only processes whose program is in `data/bin/` are ever ended, so a reused
/// process id can't take anything else down. A crash would otherwise leave an
/// opened port reachable through its code.
#[cfg(unix)]
mod reaper {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;

    pub(super) const SCRIPT: &str = r#"while kill -0 "$1" 2>/dev/null; do sleep 1; done
[ -f "$2" ] || exit 0
while read -r p; do
  case "$(ps -p "$p" -o command= 2>/dev/null)" in
    "$3"/*) kill -9 "$p" 2>/dev/null ;;
  esac
done < "$2"
rm -f "$2""#;

    fn run_dir() -> PathBuf {
        crate::portable::data_dir().join("run")
    }

    fn bin_dir() -> PathBuf {
        crate::portable::data_dir().join("bin")
    }

    fn list(pid: u32) -> PathBuf {
        run_dir().join(format!("{pid}.pids"))
    }

    pub(super) fn watch(parent: u32, list: &Path, bin: &Path) -> std::io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt;
        Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRIPT)
            .arg("kittyconnect-watchdog")
            .arg(parent.to_string())
            .arg(list)
            .arg(bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Its own group, so a Ctrl+C meant for KittyConnect doesn't end it too.
            .process_group(0)
            .spawn()
    }

    /// Notes a TailCat child, starting the watchdog with the first one.
    pub fn adopt(pid: u32) {
        static WATCHDOG: OnceLock<()> = OnceLock::new();
        let me = std::process::id();
        let _ = std::fs::create_dir_all(run_dir());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(list(me)) {
            let _ = writeln!(f, "{pid}");
        }
        WATCHDOG.get_or_init(|| {
            let _ = watch(me, &list(me), &bin_dir());
        });
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// Ends the TailCat children of earlier runs that are gone.
    pub fn sweep() {
        let Ok(entries) = std::fs::read_dir(run_dir()) else { return };
        let me = std::process::id().to_string();
        let bin = format!("{}/", bin_dir().display());
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(owner) = name.strip_suffix(".pids") else { continue };
            if owner == me || !owner.chars().all(|c| c.is_ascii_digit()) || alive(owner) {
                continue;
            }
            for pid in std::fs::read_to_string(e.path()).unwrap_or_default().lines().map(str::trim) {
                if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let command = Command::new("ps")
                    .args(["-p", pid, "-o", "command="])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .unwrap_or_default();
                if command.starts_with(&bin) {
                    let _ = Command::new("kill").args(["-9", pid]).status();
                }
            }
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A job object with kill-on-close: when KittyConnect exits, however it exits,
/// Windows ends every TailCat it started.
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::*;

    struct Job(HANDLE);
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    fn job() -> Option<&'static Job> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            Some(Job(h))
        })
        .as_ref()
    }

    pub fn adopt(child: &std::process::Child) {
        if let Some(j) = job() {
            unsafe {
                AssignProcessToJobObject(j.0, child.as_raw_handle() as HANDLE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only UDP traffic (VOIP voice/screen share and game sessions) runs the
    /// UDP TailCat; VOIP chat/files, the Hub, File Share, Ports and Mounts
    /// stay on the official tailcat.exe, each with its own home folder.
    #[test]
    fn udp_uses_the_helper_and_the_rest_the_official_build() {
        for r in [Role::VoipMediaHost, Role::VoipMediaJoin, Role::GameHost, Role::GameJoin] {
            assert_eq!(r.binary(), Binary::Voip, "{r:?}");
        }
        for r in [
            Role::VoipHost,
            Role::VoipJoin,
            Role::ShareHost,
            Role::RecvForward,
            Role::PortHost,
            Role::PortJoin,
            Role::HubHost,
            Role::HubJoin,
            Role::HubScan,
        ] {
            assert_eq!(r.binary(), Binary::Official, "{r:?}");
        }
        assert_ne!(Binary::Voip.file_name(), Binary::Official.file_name());
        assert_ne!(Binary::Voip.home_name(), Binary::Official.home_name());
    }

    /// What Windows builds embed as the TCP TailCat is the official
    /// tailcat.exe (build.rs checks it too, before anything is compiled).
    #[cfg(windows)]
    #[test]
    fn windows_embeds_the_official_tailcat() {
        assert_eq!(crate::api::sha256::hex(OFFICIAL), OFFICIAL_SHA256);
    }

    #[test]
    fn the_official_pin_is_a_sha256() {
        assert_eq!(OFFICIAL_SHA256.len(), 64);
        assert!(OFFICIAL_SHA256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    /// A copy in bin/ is only used if it's exactly the embedded program;
    /// a changed one is noticed even when its size didn't change.
    #[test]
    fn only_an_exact_copy_counts() {
        let dir = std::env::temp_dir().join(format!("kc-exact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("tailcat-test");
        let other = dir.join("kc-voip-test");
        let bytes = b"the official program".to_vec();
        let helper = b"the UDP helper".to_vec();
        assert!(!is_exactly(&exe, &bytes), "missing");
        std::fs::write(&exe, &bytes).unwrap();
        std::fs::write(&other, &helper).unwrap();
        assert!(is_exactly(&exe, &bytes));
        assert!(is_exactly(&other, &helper), "both remembered");
        assert!(is_exactly(&exe, &bytes), "and again, from what was checked");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&exe, b"the official PROGRAM").unwrap();
        assert!(!is_exactly(&exe, &bytes), "same size, different bytes");
        std::fs::write(&exe, b"short").unwrap();
        assert!(!is_exactly(&exe, &bytes));
        assert!(is_exactly(&other, &helper));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Other versions' kc-voip copies go; this version's, TailCat and
    /// anything else stay.
    #[test]
    fn other_versions_helpers_are_deleted() {
        let dir = std::env::temp_dir().join(format!("kc-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let keep = Binary::Voip.file_name();
        let names = ["kc-voip-0.18.0-tc0.8.0.exe", "KC-VOIP-0.6.0-tc0.5.0.EXE", "kc-voip-0.18.0-tc0.8.0.exe.part", "tailcat-0.8.0.exe", "notes.txt", &keep];
        for n in names {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        remove_old_helpers(&dir, &keep);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        let mut want = vec![keep.clone(), "notes.txt".to_string(), "tailcat-0.8.0.exe".to_string()];
        want.sort();
        assert_eq!(left, want);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows Security blocking or removing either program is said in
    /// words, naming the one it took.
    #[test]
    fn a_removed_program_is_explained() {
        for bin in [Binary::Official, Binary::Voip] {
            for code in [2, 3, 225, 226] {
                let e = std::io::Error::from_raw_os_error(code);
                let said = why(bin, &e, "start");
                assert_eq!(said == blocked(bin), cfg!(windows), "{code}: {said}");
            }
            // Unpacking into a folder that isn't there is just that.
            assert_ne!(why(bin, &std::io::Error::from_raw_os_error(3), "unpack"), blocked(bin));
            assert_eq!(why(bin, &std::io::Error::from_raw_os_error(225), "unpack") == blocked(bin), cfg!(windows));
            assert!(why(bin, &std::io::Error::other("disk full"), "unpack").starts_with("Couldn't unpack"));
            assert!(blocked(bin).contains("false positive") && blocked(bin).contains("Protection history"));
        }
        assert!(blocked(Binary::Voip).contains("kc-voip") && !blocked(Binary::Official).contains("kc-voip"));
    }

    /// The watchdog ends a child in `bin/` once its parent is gone, and
    /// leaves anything else alone.
    #[cfg(unix)]
    #[test]
    fn watchdog_ends_children_when_the_app_dies() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("kc-reaper-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sleeper = bin.join("tailcat-test");
        // A link, not a copy: a copy still open for writing while another test
        // starts a process can't be run ("text file busy").
        let _ = std::fs::remove_file(&sleeper);
        std::os::unix::fs::symlink("/bin/sleep", &sleeper).unwrap();

        let mut ours = Command::new(&sleeper).arg("60").spawn().unwrap();
        let mut other = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        // Stands in for KittyConnect: exits after a moment.
        let mut app = Command::new("/bin/sleep").arg("1").spawn().unwrap();
        let list = dir.join("app.pids");
        std::fs::write(&list, format!("{}\n{}\n", ours.id(), other.id())).unwrap();
        let mut dog = reaper::watch(app.id(), &list, &bin).unwrap();

        app.wait().unwrap();
        // The watchdog notices within a second and ends only the program in bin/.
        let _ = dog.wait();
        let gone = ours.wait().unwrap();
        assert!(!gone.success(), "the child in bin/ was ended");
        assert!(other.try_wait().unwrap().is_none(), "anything else is left running");
        assert!(!list.exists());
        let _ = other.kill();
        let _ = other.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn program_names_fit_the_system() {
        let name = Binary::Official.file_name();
        assert_eq!(name.ends_with(".exe"), cfg!(windows), "{name}");
        assert!(name.starts_with("tailcat-") && Binary::Voip.file_name().starts_with("kc-voip-"));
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
        // Cut short, a byte changed into nonsense, not an address at all.
        assert!(!has_psk(&PSK_07[..PSK_07.len() - 4]));
        assert!(!has_psk(&format!("{PSK_07}AA")));
        assert!(!has_psk("tc"));
        assert!(!has_psk("hello"));
        // A 32-byte key in an address that says hybrid (or the other way
        // round) isn't one TailCat would accept either.
        use base64::Engine as _;
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut b = e.decode(&PSK_07[2..]).unwrap();
        // The map gains "y": true at the end.
        b[0] += 1;
        b.extend([0x61, b'y', 0xf5]);
        assert!(!has_psk(&format!("tc{}", e.encode(&b))));
        // An all-zero key is no key.
        let mut b = e.decode(&PSK_07[2..]).unwrap();
        let at = b.windows(3).position(|w| w == [0x61, b'q', 0x58]).unwrap() + 4;
        b[at..at + 32].fill(0);
        assert!(!has_psk(&format!("tc{}", e.encode(&b))));
    }

    /// A saved key's address (from `genkey --fixed-region`) and what TailCat
    /// 0.8.0 prints serving that key with `--hybrid`, from its own
    /// ConnInfo.Addr: regions 1, 12 and 900.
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
            // Already hybrid: as it is.
            assert_eq!(to_hybrid(hybrid).as_deref(), Some(hybrid));
        }
        // Relays written into the address come along.
        let h = to_hybrid(EMBEDDED_07).unwrap();
        assert!(to_hybrid(&h).as_ref() == Some(&h) && h.len() < EMBEDDED_07.len());
        // No key, or not an address: nothing.
        for a in [NO_PSK_07, HYBRID_NO_PSK_08, "tc", "hello"] {
            assert_eq!(to_hybrid(a), None, "{a}");
        }
    }

    #[test]
    fn tunnels_always_have_a_pre_shared_key() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The official TailCat is told to serve with one, even from a saved key.
        assert_eq!(checked_args(Binary::Official, &v(&["serve", "--key=new", "8080"])).unwrap(), v(&["serve", "--psk=true", "--key=new", "8080"]));
        assert_eq!(checked_args(Binary::Official, &v(&["serve", "--key=/k.json", "1"])).unwrap()[1], "--psk=true");
        // kc-voip takes nothing else (and can't serve without one).
        assert_eq!(checked_args(Binary::Voip, &v(&["serve", "--key=new", "8080"])).unwrap(), v(&["serve", "--key=new", "8080"]));
        // Joining: only addresses with one, on either program.
        for b in [Binary::Official, Binary::Voip] {
            assert!(checked_args(b, &v(&["forward", HYBRID_08, "5000:80"])).is_ok());
            assert_eq!(checked_args(b, &v(&["forward", NO_PSK_07, "5000:80"])).unwrap_err(), PSK_MISSING);
            assert_eq!(checked_args(b, &v(&["forward", HYBRID_NO_PSK_08, "5000:80"])).unwrap_err(), PSK_MISSING);
            assert!(checked_args(b, &v(&["forward"])).is_err());
        }
        // Rooms and game sessions (kc-voip) join hybrid addresses only (with or without --udp).
        assert!(checked_args(Binary::Voip, &v(&["forward", "--udp", HYBRID_08, "5000:80"])).is_ok());
        assert_eq!(checked_args(Binary::Voip, &v(&["forward", "--udp", NO_PSK_07, "5000:80"])).unwrap_err(), PSK_MISSING);
        for a in [PSK_07, PSK_08, EMBEDDED_07] {
            assert_eq!(checked_args(Binary::Voip, &v(&["forward", a, "5000:80"])).unwrap_err(), HYBRID_MISSING);
            assert_eq!(checked_args(Binary::Voip, &v(&["forward", "--udp", a, "5000:80"])).unwrap_err(), HYBRID_MISSING);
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
    fn shares_and_ports_are_hybrid_at_both_ends() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for r in [Role::ShareHost, Role::RecvForward, Role::PortHost, Role::PortJoin, Role::VoipHost, Role::VoipJoin] {
            assert!(r.hybrid() && r.binary() == Binary::Official, "{r:?}");
        }
        // Serving: --hybrid, beside the pre-shared key.
        let a = checked_args(Binary::Official, &v(&["serve", "--key=new", "8080"])).unwrap();
        assert_eq!(hybrid_args(a).unwrap(), v(&["serve", "--hybrid", "--psk=true", "--key=new", "8080"]));
        // Joining: only a hybrid code.
        assert!(hybrid_args(v(&["forward", HYBRID_08, "5000:80"])).is_ok());
        for a in [PSK_07, EMBEDDED_07, PSK_08, NO_PSK_07, HYBRID_NO_PSK_08] {
            assert_eq!(hybrid_args(v(&["forward", a, "5000:80"])).unwrap_err(), HYBRID_MISSING);
        }
        assert!(hybrid_args(v(&["forward"])).is_err());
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
        // Never answered (an older host without the beacon): never "gone".
        assert!(!l.ping_result(Err("x".into())));
        assert!(!l.ping_result(Err("x".into())));
        assert!(!l.ping_result(Ok(std::time::Duration::from_millis(20))));
        assert_eq!(l.json()["path"], "relay");
        // Told the far end "unknown" when the check went out: tell it "relay" now.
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
        // Back to normal: two misses now mean it's gone.
        assert!(!l.ping_result(Err("x".into())));
        assert!(l.ping_result(Err("x".into())));
    }
}
