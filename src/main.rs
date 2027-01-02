// No console window in release builds; debug builds keep one for logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// The state snapshot is one big json! literal.
#![recursion_limit = "256"]

mod api;
mod app;
mod beacon;
// Native screen share; only built for Windows and macOS.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod capture;
mod code;
mod crashlog;
// The end-to-end encryption check (tools/encryption-check/run.sh).
#[cfg(all(test, target_os = "linux"))]
mod e2e;
// Windows Firewall only; on other systems its helpers are used by its tests.
#[cfg_attr(not(windows), allow(dead_code))]
mod firewall;
mod hub;
mod hubstore;
mod keybinds;
mod icon;
mod lan;
mod loopback;
mod mount;
mod notify;
mod overlay;
mod pack;
mod pack_scan;
mod peers;
mod portable;
mod prefs;
mod remote;
mod roomhist;
mod share;
mod swarm;
mod tailcat;
mod voip;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(target_os = "macos")]
use tao::platform::macos::WindowBuilderExtMacOS;
#[cfg(windows)]
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Icon, ResizeDirection, Theme as WinTheme, Window, WindowBuilder};
use wry::{DragDropEvent, WebContext, WebView, WebViewBuilder};
#[cfg(windows)]
use wry::{Theme as WryTheme, WebViewBuilderExtWindows, WebViewExtWindows};

use code::{Kind, Proto};
use peers::{Heard, PortCheck, Peers, Report};
use portable::data_dir;
use share::{Library, RecvEvent, Remote, Server, ShareEvent};
use tailcat::{Link, Proc, Role, TcEvent};
use voip::{Voip, VoipEvent};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_CSS: &str = include_str!("../ui/app.css");
const APP_JS: &str = include_str!("../ui/app.js");
const LOG_LINES: usize = 200;
/// Cap how many rows we serialize and render in the File Share lists so huge
/// folders (e.g. 80 GB Unreal projects with 50,000+ files) never freeze the UI.
const SHARE_UI_LIST_LIMIT: usize = 200;
const RECV_UI_LIST_LIMIT: usize = 200;

pub enum UserEvent {
    Ipc(String),
    /// A message from the overlay window's page.
    OverlayIpc(String),
    /// A message from one of remote control's windows (the request, the glow, the stop pill).
    RemoteIpc(String),
    /// The remote control stop shortcut was pressed on this computer's keyboard.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    RemoteStop,
    /// One of your keybinds (push to talk, toggle mute, toggle deafen).
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Keybind(keybinds::Action),
    /// A desktop notification was clicked: its tag (the conversation).
    #[cfg_attr(not(windows), allow(dead_code))]
    NotifyClick(String),
    /// The overlay's hotkey was pressed.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    OverlayHotkey,
    /// A menu bar item (macOS).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Menu(String),
    Tc(Role, u64, TcEvent),
    Share(ShareEvent),
    Recv(RecvEvent),
    Dropped(Vec<PathBuf>),
    /// Background folder/file scan finished adding paths to `share.lib`.
    SharePathsAdded {
        count: usize,
        notify_drop: bool,
        cancelled: bool,
    },
    Tick,
    Voip(u64, VoipEvent),
    /// A 30-second liveness ping came back (or didn't).
    Ping(PingTarget, Result<tailcat::Pong, String>),
    /// Someone connected to our file share (`share`) or one of our open
    /// ports checked in or said goodbye.
    Heard { share: bool, heard: Heard },
    /// A Minecraft host's beacon said which LAN worlds it has open.
    Lan(u64, Result<Vec<lan::World>, String>),
    /// "Ask for network permission again" finished (how many programs), or didn't.
    Firewall(Result<usize, String>),
    /// Whether something is listening on each port checked (see `App::probe`).
    Probed(Vec<((u16, Proto), bool)>),
    /// Our own drive for a Swap Folder we made (in memory) came up, or didn't.
    SwapMounted(Result<mount::Mounted, String>),
    /// A joined mount, by key: what the host said about it.
    MountInfo(u64, Result<mount::Info, String>),
    /// A joined mount was mounted (Some) or unmounted (None), or couldn't be.
    MountDone(u64, Result<Option<mount::Mounted>, String>),
    /// A folder's contents for the built-in browser: (key, path, entries).
    MountList(u64, String, Result<Vec<mount::Entry>, String>),
    /// A download or upload of a joined mount: (key, transfer id, what happened).
    MountXfer(u64, u64, Xfer),
    /// The largest file Windows' WebDAV opens (None: no limit here, or unknown).
    WebdavLimit(Option<u64>),
    /// Our hub connection (by generation) heard something.
    Hub(u64, hub::HubEvent),
    /// A saved hub's key was made (for the Hub with this tag): the hub, the
    /// key's address or why not, and whether to open it now.
    HubKey(u64, hubstore::Saved, Result<String, String>, bool),
    /// A saved hub's room key was made (for the Hub with this tag): the
    /// hub, the port picked, and the key's address or why not.
    RoomKey(u64, String, u16, Result<String, String>),
    /// A look at someone's room address (for that search): what answered.
    RoomPeek(u64, hub::RoomAddr, Result<voip::find::Peeked, String>),
    /// Scan: one code of a saved hub's address book (for that scan of that
    /// hub), and what answered there.
    HubScan(u64, String, u64, hubstore::Entry, Result<hub::Peeked, String>),
    /// The game API: a program on this PC connected, said something, or left.
    Api(api::ApiEvent),
    /// Saved room history was unlocked (or its password set), or wasn't.
    /// A saved room's password was checked (or set): what to do next.
    Hist(Result<roomhist::Opened, String>, app::history::HistThen),
    /// Lazy background hashing of a locally shared file finished for the hub swarm.
    SwarmOriginHashed {
        hub_id: String,
        path: PathBuf,
        zip_entry: Option<String>,
        result: Option<(swarm::Manifest, u64, u128)>,
    },
    /// Background per-file SHA-256 diff for a received `version.kittyconnect` pack finished.
    PackDiffReady {
        gen: u64,
        root: String,
        manifest: Result<pack::PackManifest, String>,
        diff: Option<pack::PackDiff>,
    },
    /// Local unpacking of unchanged files from an older `.zip` finished before pack update.
    PackLocalUnpackDone {
        gen: u64,
        root: String,
        delete_removed: bool,
        result: Result<usize, String>,
    },
    /// Background auto-discovery scan (NTFS MFT / Spotlight / quick / walk) finished.
    PackScanDone {
        output: pack_scan::ScanOutput,
        full: bool,
        for_root: Option<String>,
    },
    /// Proactive background indexing of a tracked pack for hub seeding finished.
    PackSeedIndexed {
        hub_id: String,
        pack_key: String,
        count: usize,
    },
    /// On-demand hub swarm file matching against tracked packs finished.
    PackOnDemandMatched {
        swarm_id: String,
        matched: bool,
    },
    /// Live progress of a VOIP room attachment downloading through the hub swarm.
    VoipSwarmProgress { aid: u32, gen: u64, got: u64, size: u64, peers: usize, direct_peers: usize, peer_names: Vec<String> },
    /// A VOIP room attachment swarm download finished.
    VoipSwarmDone { aid: u32, gen: u64, result: Result<PathBuf, String> },
    /// No hub peer could supply the manifest for a VOIP attachment: fall back to room stream.
    VoipSwarmFallback { aid: u32, gen: u64, dest: PathBuf },
    /// Background "Copy to…" operation completed.
    CopyDone { name: String, error: Option<String> },
}

pub enum Xfer {
    Progress(u64, u64),
    Done(Result<Option<PathBuf>, String>),
}

#[derive(Clone, Copy)]
pub enum PingTarget {
    /// The file share we're receiving from, by its local tunnel port.
    Recv(u16),
    /// A joined port set, by key.
    Join(u64),
}

/// Bytes per second, smoothed so the number doesn't jump around.
#[derive(Clone)]
struct Speed {
    at: Instant,
    done: u64,
    bps: f64,
}

impl Speed {
    fn new(done: u64) -> Speed {
        Speed { at: Instant::now(), done, bps: 0.0 }
    }

    fn update(&mut self, done: u64) {
        let dt = self.at.elapsed().as_secs_f64();
        if dt < 0.15 {
            return;
        }
        let rate = done.saturating_sub(self.done) as f64 / dt;
        self.bps = if self.bps == 0.0 { rate } else { self.bps * 0.6 + rate * 0.4 };
        self.at = Instant::now();
        self.done = done;
    }
}

struct Sending {
    xfer: u64,
    #[allow(dead_code)]
    file_id: u64,
    name: String,
    peer_name: String,
    done: u64,
    total: u64,
    conns: usize,
    retrying: bool,
    speed: Speed,
}

#[derive(Clone)]
struct ShareDone {
    id: u64,
    name: String,
    size: u64,
    peer_name: String,
}

#[derive(Clone)]
struct RecvSaved {
    id: u64,
    name: String,
    size: u64,
    path: PathBuf,
    swarm_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Off,
    Starting,
    Live,
    Error,
}

impl St {
    fn name(self) -> &'static str {
        match self {
            St::Off => "off",
            St::Starting => "starting",
            St::Live => "live",
            St::Error => "error",
        }
    }
}

#[derive(Default)]
pub(crate) struct Log(VecDeque<String>);

impl Log {
    pub(crate) fn push(&mut self, line: impl Into<String>) {
        if self.0.len() >= LOG_LINES {
            self.0.pop_front();
        }
        self.0.push_back(line.into());
    }
    pub(crate) fn json(&self) -> Value {
        json!(self.0)
    }
}

/// Handles one TailCat output line for a tunnel: updates its link (relay or
/// direct) and keeps the line in the visible log unless it's verbose chatter.
fn tc_line(log: &mut Log, link: &mut Link, line: String) {
    link.observe(&line);
    if !tailcat::is_verbose(&line) || tailcat::keep_verbose(&line) {
        log.push(line);
    }
}

/// Sharing files: our file server plus `tailcat serve <its port>`.
struct ShareHost {
    st: St,
    error: String,
    lib: Library,
    rev: Arc<AtomicU64>,
    /// Number of background folder/file scans currently running.
    scanning: usize,
    scan_stop: Arc<AtomicBool>,
    cached_rev: u64,
    cached_total_files: usize,
    cached_total_size: u64,
    cached_packs: Vec<share::SharedPackInfo>,
    cached_visible_files: Vec<share::Shared>,
    server: Option<Server>,
    proc: Option<Proc>,
    addr: Option<String>,
    /// Downloads in progress, aggregated by transfer ID across all parallel streams.
    sending: BTreeMap<u64, Sending>,
    /// Files confirmed downloaded in this share session.
    completed: Vec<ShareDone>,
    sent: u64,
    link: Link,
    /// Everyone receiving from us, with how each is connected.
    peers: Peers,
    log: Log,
}

#[derive(Clone)]
struct FileState {
    st: &'static str,
    done: u64,
    total: u64,
    reused_bytes: u64,
    speed: Speed,
    conns: usize,
    peers: usize,
    direct_peers: usize,
    from_peers: Vec<String>,
    swarm_id: Option<String>,
    eta: Option<u64>,
    #[allow(dead_code)]
    path: Option<PathBuf>,
    error: String,
}

struct RecvPackState {
    summary: pack::PackSummary,
    checking: bool,
    error: String,
    manifest: Option<pack::PackManifest>,
    diff: Option<pack::PackDiff>,
    custom_dir: Option<PathBuf>,
    unpacking_local: bool,
    auto_sync_after_check: Option<bool>,
}

struct ActivePackSync {
    root: String,
    version: String,
    id: Option<String>,
    name: Option<String>,
    target_dir: PathBuf,
    version_file_id: Option<u64>,
    remaining_ids: HashSet<u64>,
    had_error: bool,
    delete_removed: bool,
    removed_rels: Vec<String>,
    all_remote_rels: Vec<String>,
}

/// Receiving files: `tailcat forward <addr> <local>:<remote>` and our client.
struct Recv {
    st: St,
    error: String,
    proc: Option<Proc>,
    port: u16,
    cancel: Arc<AtomicBool>,
    jobs: Option<share::DownloadQueue>,
    proto_v: u8,
    rev: u64,
    refreshing: bool,
    reconnecting: bool,
    idle_ping_fails: u8,
    last_auto_retry: Option<Instant>,
    /// Files already saved this session. They stay listed, to download again.
    completed_ids: HashSet<u64>,
    saved: Vec<RecvSaved>,
    files: Vec<Remote>,
    states: BTreeMap<u64, FileState>,
    packs: BTreeMap<String, RecvPackState>,
    active_pack_syncs: HashMap<String, ActivePackSync>,
    pack_gen: u64,
    inbox: PathBuf,
    link: Link,
    /// The `tailcat forward` arguments, to reconnect with ("Retry direct").
    args: Vec<String>,
    /// Who we are to the sharer, and who they are to us.
    peer: u64,
    addr: String,
    host_name: Option<String>,
    from_hub: Option<String>,
    host_stopped_logged: bool,
    log: Log,
}

/// One opened port (or set of ports): `tailcat serve <ports>`. Each has its own
/// TailCat process and code, and is listed until stopped.
struct PortHost {
    key: u64,
    st: St,
    error: String,
    warn: String,
    proc: Option<Proc>,
    ports: Vec<u16>,
    /// What the ports carry.
    proto: Proto,
    addr: Option<String>,
    link: Link,
    /// Everyone who joined this one, with how each is connected.
    peers: Peers,
    /// A one-click game server ("minecraft"), or None for a manual port.
    game: Option<String>,
    /// A shared folder (Mounts tab): its WebDAV server is the port served.
    mount: Option<MountShare>,
    /// Its ports have been checked for a server at least once.
    probed: bool,
    /// For Minecraft: what friends see, once it's showing.
    lan_note: String,
    log: Log,
}

/// A folder shared from the Mounts tab.
struct MountShare {
    dir: PathBuf,
    write: bool,
    /// Held so the server runs while the share is on; dropping it stops it.
    #[allow(dead_code)]
    server: mount::MountServer,
}

/// A joined mount: what the host said, and how it's open on this PC.
#[derive(Default)]
struct MountJoin {
    info: Option<mount::Info>,
    asking: bool,
    asked_at: Option<Instant>,
    mounted: Option<mount::Mounted>,
    /// "mounting", "unmounting", or "".
    busy: &'static str,
    error: String,
    browse: Option<Browse>,
    transfers: Vec<Transfer>,
}

/// The built-in browser's place in a joined mount.
struct Browse {
    path: String,
    entries: Vec<mount::Entry>,
    loading: bool,
    error: String,
}

struct Transfer {
    id: u64,
    name: String,
    up: bool,
    done: u64,
    total: u64,
    /// "going", "done" or "error".
    st: &'static str,
    error: String,
    path: Option<PathBuf>,
    speed: Speed,
    cancel: Arc<AtomicBool>,
}

impl PortHost {
    /// The code is closing: its ports check as wrong, and joiners hear of no
    /// more LAN worlds on it.
    fn unserve(&mut self) {
        if let Some(addr) = &self.addr {
            peers::unserve(addr);
            if self.game.is_some() {
                lan::unserve(addr);
            }
        }
    }
}

impl Drop for PortHost {
    fn drop(&mut self) {
        self.unserve();
    }
}

/// One joined port set: `tailcat forward <addr> <local>:<remote>…`, plus a
/// mapping to the host's beacon for the 30-second check.
struct PortJoin {
    key: u64,
    st: St,
    error: String,
    proc: Option<Proc>,
    maps: Vec<(u16, u16)>,
    /// What the ports carry.
    proto: Proto,
    lan: bool,
    started: Instant,
    beacon: Option<u16>,
    link: Link,
    /// The page has been told it can't reach the host (so it's told once).
    told_unreachable: bool,
    /// The host said its code opened every port we forward (or it's an older
    /// version that can't say). Until then it isn't "Connected".
    ports_checked: bool,
    /// The `tailcat forward` arguments, to reconnect with ("Retry direct").
    args: Vec<String>,
    peer: u64,
    addr: String,
    host_name: Option<String>,
    /// A one-click game server, from the code.
    game: Option<String>,
    /// Minecraft: the host's LAN worlds, asked for every few seconds.
    worlds: Vec<lan::World>,
    lan_next: Instant,
    lan_asking: bool,
    /// A joined mount (Mounts tab).
    mount: Option<MountJoin>,
    /// "Share on my network": the picked ports on every address of this PC.
    relays: Vec<loopback::Shared>,
    log: Log,
}

/// Where a join comes from: the forms differ in what codes they take.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JoinFrom {
    Manual,
    Game,
    Mount,
}

/// Something open on this PC that the hub can invite people to.
struct Invitable {
    /// What the page calls it: "voip", "share" or "host:<key>".
    what: String,
    kind: &'static str,
    title: String,
    code: String,
}

/// The one-click games' names, for invites and the Connections list (the
/// page has the same list).
fn game_name(id: &str) -> &str {
    match id {
        "minecraft" => "Minecraft: Java Edition",
        "terraria" => "Terraria",
        "starbound" => "Starbound",
        "vintagestory" => "Vintage Story",
        other => other,
    }
}

/// "Port 25565", "Ports 25565, 8080" or "Port 7777 (UDP)".
fn ports_title(ports: &[u16], proto: Proto) -> String {
    let what = if proto == Proto::Tcp { String::new() } else { format!(" ({})", proto.label()) };
    format!("Port{} {}{what}", if ports.len() == 1 { "" } else { "s" }, join_ports(ports, ", "))
}

fn join_ports(ports: &[u16], sep: &str) -> String {
    ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(sep)
}

/// A hub code pasted somewhere else.
const HUB_CODE_HERE: &str = "That's a hub code. Paste it in the Hub tab.";

/// What one check of a joined port came to.
#[derive(Debug, PartialEq, Eq)]
enum Checked {
    Nothing,
    Connected,
    /// The host stopped answering: it closed the port or went offline.
    Gone,
    /// The host said the port typed isn't open on its code.
    WrongPorts,
}

/// A joined port that hasn't heard from the host in this long says so (it
/// keeps trying).
const UNREACHED: Duration = Duration::from_secs(30);

impl PortJoin {
    /// The host has answered through the tunnel and said the ports we typed
    /// are open on its code. TailCat listens on this PC before it has even
    /// tried to reach anyone, and a tunnel that's up (even a direct one) only
    /// proves the code is right, not the port number: TailCat on the host
    /// silently drops a port it wasn't told to open. Without a beacon to ask
    /// (the friend's own port is the beacon's), a few quiet seconds have to do.
    fn reached(&self) -> bool {
        match self.beacon {
            Some(_) => self.ports_checked,
            None => self.link.peer_seen || self.link.direct.is_some() || self.started.elapsed() > Duration::from_secs(3),
        }
    }

    /// Takes in what a check through the tunnel said: whether it came back,
    /// and the host's answer about the ports.
    fn checked(&mut self, result: Result<Duration, String>, ports: Option<PortCheck>) -> Checked {
        if result.is_ok() {
            match ports {
                Some(PortCheck::Wrong) => {
                    self.wrong_ports();
                    return Checked::WrongPorts;
                }
                Some(PortCheck::OtherProto(open)) => {
                    let list = ports_title(&self.remotes(), Proto::Tcp);
                    self.stop_join(format!(
                        "{list} on this code {} open for {}, not {}. Pick {} above and connect again.",
                        if self.maps.len() == 1 { "is" } else { "are" },
                        open.label(),
                        self.proto.label(),
                        open.label(),
                    ));
                    return Checked::WrongPorts;
                }
                // An older host only carries TCP: UDP would go nowhere.
                Some(PortCheck::OpenOld) | None if self.proto.udp() && !self.ports_checked => {
                    self.stop_join("Your friend's Portside is an older version that can't open UDP ports. Ask them to update it and send a new code.".into());
                    return Checked::WrongPorts;
                }
                // Open, or an older host that can't check (it never says).
                Some(PortCheck::Open(_) | PortCheck::OpenOld) | None => self.ports_checked = true,
                // Asked too often just now: the next check asks again.
                Some(PortCheck::Busy) => {}
            }
        }
        if self.link.ping_result(result) {
            self.proc = None;
            self.relays.clear();
            self.st = St::Error;
            self.error = "Your friend closed this port or went offline.".into();
            return Checked::Gone;
        }
        if self.promote() {
            Checked::Connected
        } else {
            Checked::Nothing
        }
    }

    /// The host said a port we typed isn't open on its code: stop, so nothing
    /// on this PC listens for it.
    fn wrong_ports(&mut self) {
        let list: Vec<String> = self.maps.iter().map(|(_, r)| r.to_string()).collect();
        self.stop_join(if list.len() == 1 {
            format!("Port {} isn't open on this code. Check the port number with your friend.", list[0])
        } else {
            format!("Not every one of ports {} is open on this code. Check the numbers with your friend.", list.join(", "))
        });
    }

    fn stop_join(&mut self, why: String) {
        self.proc = None;
        self.relays.clear();
        self.st = St::Error;
        self.log.push(&format!("Portside: stopped. {why}"));
        self.error = why;
    }

    fn remotes(&self) -> Vec<u16> {
        self.maps.iter().map(|(_, r)| *r).collect()
    }

    /// Joining, and nothing has answered for a while.
    fn unreachable(&self) -> bool {
        self.proc.is_some() && self.st == St::Starting && self.started.elapsed() > UNREACHED
    }

    /// Becomes "Connected" once the host has answered. True if it just did.
    fn promote(&mut self) -> bool {
        if self.st == St::Starting && self.proc.is_some() && self.reached() {
            self.st = St::Live;
            return true;
        }
        false
    }

    fn report(&self) -> Report<'_> {
        // The port numbers go along until the host has said they're open.
        let ports = if self.ports_checked { Vec::new() } else { self.remotes() };
        Report { peer: self.peer, addr: &self.addr, path: self.link.path(), rtt: self.link.rtt_ms, ports, proto: self.proto }
    }
}

struct App {
    proxy: EventLoopProxy<UserEvent>,
    /// The note the last crash left, until it's dismissed.
    crash: Option<String>,
    share: ShareHost,
    recv: Recv,
    hosts: Vec<PortHost>,
    joins: Vec<PortJoin>,
    /// An error from the last Open/Connect press, shown under its form.
    host_error: String,
    join_error: String,
    next_key: u64,
    voip: Voip,
    hub: hub::Hub,
    /// The game API, for games on this PC (Settings).
    api: api::Api,
    /// The tab on screen, so a drop lands where the user expects.
    page: String,
    status: (String, &'static str),
    /// The name picked at startup: shown in rooms, and to whoever's port or
    /// file share we join. Empty until picked.
    name: String,
    /// LAN worlds we're showing in this PC's Minecraft: (local port, MOTD).
    adverts: Vec<(u16, String)>,
    /// Whether a server is listening on each port we opened, as last checked.
    /// Checked off the UI thread: on Windows a refused connection to this PC
    /// takes about a second, which froze the window when done here.
    listening: HashMap<(u16, Proto), bool>,
    probing: bool,
    probe_at: Instant,
    /// Mounts tab: the folder chosen to share next, and the forms' errors.
    mount_pick: Option<PathBuf>,
    mount_host_error: String,
    mount_join_error: String,
    /// Windows' WebDAV file size limit (None on a Mac, or unknown).
    webdav_limit: Option<u64>,
    /// A Swap Folder with someone in the room (see `app::swap`), and what to tell the person about the last one.
    swap: Option<app::swap::Swap>,
    swap_notice: String,
    next_xfer: u64,
    /// Hub-scoped torrent/swarm download & persistent seeding runtime.
    swarm: app::swarm_mgr::SwarmMgr,
    /// True while a background `version.kittyconnect` discovery scan is running.
    pack_scanning: bool,
    pack_scan_note: String,
    /// Duplicate copies of a tracked pack found on disk during scans (`pack_key -> dirs`).
    pack_alternates: HashMap<String, Vec<PathBuf>>,
    /// Missing tracked pack dirs we already silently quick-scanned once this session.
    auto_quick_scanned_missing: HashSet<String>,
}

fn main() {
    // Run as administrator by "Allow big files" (Mounts): raise Windows'
    // WebDAV file size limit, then exit. Nothing else.
    if std::env::args().any(|a| a == "--kc-webdav-big-files") {
        std::process::exit(mount::raise_limit_elevated());
    }
    // Run as short-lived administrator helper for fast NTFS MFT `version.kittyconnect`
    // discovery: scans NTFS drives without saving any NTFS table, writes ONLY the
    // discovered `version.kittyconnect` paths to the output JSON file, and exits.
    {
        let mut args = std::env::args_os();
        while let Some(arg) = args.next() {
            if arg == pack_scan::SCAN_CLI_FLAG {
                let code = match args.next() {
                    Some(out) => pack_scan::run_elevated_cli(std::path::Path::new(&out)),
                    None => 2,
                };
                std::process::exit(code);
            }
        }
    }
    // A fixed-version WebView2 runtime in a `WebView2` folder beside the exe is
    // used in preference to the system one, for machines without Edge.
    #[cfg(windows)]
    {
        let fixed = portable::app_dir().join("WebView2");
        if fixed.join("msedgewebview2.exe").exists() {
            std::env::set_var("WEBVIEW2_BROWSER_EXECUTABLE_FOLDER", &fixed);
        }
    }

    crashlog::install();
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let initial_theme = saved_theme();
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
    let mut window_builder = WindowBuilder::new()
        .with_title("Portside")
        .with_inner_size(LogicalSize::new(1060.0, 720.0))
        .with_min_inner_size(LogicalSize::new(760.0, 520.0))
        .with_decorations(false)
        .with_visible(false)
        .with_theme(tao_theme(&initial_theme))
        .with_window_icon(Icon::from_rgba(icon::rgba(64), 64, 64).ok());
    #[cfg(windows)]
    {
        window_builder = window_builder.with_undecorated_shadow(true);
    }
    // A real titled window under a see-through title bar: macOS draws the
    // traffic lights, rounded corners and shadow and resizes from the edges,
    // and the page runs up underneath (the masthead leaves the lights room).
    #[cfg(target_os = "macos")]
    {
        window_builder = window_builder
            .with_decorations(true)
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
            .with_traffic_light_inset(tao::dpi::LogicalPosition::new(18.0, 22.0));
    }
    let window = window_builder.build(&event_loop).expect("create window");
    #[cfg(target_os = "macos")]
    let menu = menu_bar(proxy.clone());

    let sys_theme = (initial_theme == "auto").then(|| system_theme_str(&window));
    let resolved_init = resolved_theme(&initial_theme, sys_theme.unwrap_or("light"));
    let mut web_context = WebContext::new(Some(data_dir().join("webview")));
    let ipc_proxy = proxy.clone();
    let drop_proxy = proxy.clone();
    // Room files and image previews are kept in memory now; these folders
    // are left over from older versions or a run that didn't close cleanly.
    let _ = std::fs::remove_dir_all(data_dir().join("rooms"));
    let _ = std::fs::remove_dir_all(data_dir().join("cache"));
    // The page is served from kc://localhost, which WebView2 loads as
    // https://kc.localhost: a secure origin, which screen capture and the
    // browser's video encoder and decoder require. Nothing here is fetched
    // from the network; the handler answers from memory.
    let html = std::sync::Arc::new(page_html(&initial_theme, sys_theme));
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut webview_builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_custom_protocol("kc".into(), move |_id, req| {
            let range = req.headers().get("range").and_then(|v| v.to_str().ok()).map(str::to_string);
            serve_page(&html, req.uri().path(), range.as_deref())
        })
        .with_url("kc://localhost/")
        .with_background_color(theme_bg(resolved_init))
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.into_body()));
        })
        .with_drag_drop_handler(move |event| {
            if let DragDropEvent::Drop { paths, .. } = event {
                let _ = drop_proxy.send_event(UserEvent::Dropped(paths));
            }
            true
        });
    #[cfg(windows)]
    {
        webview_builder = webview_builder
            .with_browser_accelerator_keys(false)
            .with_https_scheme(true)
            .with_theme(wry_theme(&initial_theme));
    }
    let webview = match webview_builder.build(&window) {
        Ok(w) => w,
        Err(e) => {
            missing_webview2(&e.to_string());
            return;
        }
    };

    // Unpack TailCat in the background so the first Start is quick, and end
    // any TailCat an earlier run that crashed left behind (macOS).
    let limits = proxy.clone();
    std::thread::spawn(move || {
        tailcat::sweep_leftovers();
        mount::sweep_leftovers();
        app::swap::sweep_leftovers();
        let _ = tailcat::prepare();
        let _ = limits.send_event(UserEvent::WebdavLimit(mount::size_limit()));
    });
    let ticker = proxy.clone();
    std::thread::spawn(move || {
        while ticker.send_event(UserEvent::Tick).is_ok() {
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    // Shows the window even if the page never says it's ready.
    let revealer = proxy.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let _ = revealer.send_event(UserEvent::Ipc(r#"{"cmd":"reveal"}"#.into()));
    });

    let mut overlay = overlay::Overlay::new(proxy.clone());
    let mut remote = remote::Remote::new(proxy.clone());
    let mut keys = keybinds::Keybinds::new(proxy.clone());
    share::load_download_prefs();
    let mut app = App::new(proxy);
    // The name from last time, so nobody is asked again.
    let name = saved_name();
    if !name.is_empty() {
        app.set_name(&name);
    }
    // If any previously tracked pack moved while the app was closed, silently run a
    // fast zero-UAC Tier 1 local check in the background to relocate it automatically.
    if pack::load_installed_packs(&portable::swarm_dir())
        .iter()
        .any(|p| !p.dir.is_dir())
    {
        app.start_pack_scan(false, false, None);
    }

    event_loop.run(move |event, target, flow| {
        *flow = ControlFlow::Wait;
        let changed = match event {
            Event::NewEvents(tao::event::StartCause::Init) => {
                // NSApp only exists once the loop is running.
                #[cfg(target_os = "macos")]
                menu.init_for_nsapp();
                overlay.apply(target, &mut web_context);
                false
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if overlay.is_window(window_id) => {
                overlay.close_edit();
                false
            }
            Event::WindowEvent { window_id, .. } if overlay.is_window(window_id) => false,
            // Alt+F4 on the request is a No; the glow and the pill stay until it ends.
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if remote.is_window(window_id) => {
                remote.on_window(&json!({ "cmd": "decline" }), &app.voip, target, &mut web_context);
                false
            }
            Event::WindowEvent { window_id, .. } if remote.is_window(window_id) => false,
            Event::UserEvent(UserEvent::RemoteIpc(body)) => {
                if let Ok(msg) = serde_json::from_str::<Value>(&body) {
                    remote.on_window(&msg, &app.voip, target, &mut web_context);
                }
                false
            }
            Event::UserEvent(UserEvent::RemoteStop) => {
                remote.on_stop_key(&app.voip);
                false
            }
            Event::UserEvent(UserEvent::Keybind(a)) => match a {
                keybinds::Action::PttDown | keybinds::Action::PttUp => {
                    app.voip.push_to_talk(a == keybinds::Action::PttDown);
                    send(&webview, json!({ "type": "ptt", "held": a == keybinds::Action::PttDown }));
                    false
                }
                // Toggled here, not by the page, so it works whatever the
                // page is doing (hidden behind a game, minimised, busy).
                keybinds::Action::Mute => {
                    app.voip.toggle_mute();
                    true
                }
                keybinds::Action::Deafen => {
                    app.voip.toggle_deaf();
                    true
                }
            }
            Event::UserEvent(UserEvent::NotifyClick(tag)) => {
                window.set_visible(true);
                window.set_minimized(false);
                window.set_focus();
                send(&webview, json!({ "type": "notifyOpen", "tag": tag }));
                false
            }
            Event::UserEvent(UserEvent::OverlayHotkey) => {
                overlay.toggle_edit();
                send(&webview, overlay.config_json());
                false
            }
            Event::UserEvent(UserEvent::OverlayIpc(body)) => {
                let Ok(msg) = serde_json::from_str::<Value>(&body) else { return };
                match overlay.on_overlay(&msg) {
                    overlay::FromOverlay::Nothing => {}
                    overlay::FromOverlay::Config => send(&webview, overlay.config_json()),
                    overlay::FromOverlay::App(cmd) => {
                        app.on_message(&cmd, &window, &webview);
                        send(&webview, overlay.config_json());
                    }
                }
                overlay.push_state(&app.voip.json());
                !matches!(msg["cmd"].as_str(), Some("voip.keyframe" | "ready" | "close" | "set"))
            }
            Event::UserEvent(UserEvent::Ipc(body)) if body.contains("\"overlay.") => {
                if let Ok(msg) = serde_json::from_str::<Value>(&body) {
                    if let Some(cmd) = overlay.on_main(&msg, target, &mut web_context) {
                        app.on_message(&cmd, &window, &webview);
                    }
                    send(&webview, overlay.config_json());
                }
                true
            }
            Event::UserEvent(UserEvent::Menu(id)) => {
                if id == MENU_QUIT {
                    remote.shutdown(&app.voip);
                    app.shutdown();
                    *flow = ControlFlow::Exit;
                }
                false
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                remote.shutdown(&app.voip);
                app.shutdown();
                *flow = ControlFlow::Exit;
                false
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), .. } => {
                send(&webview, json!({ "type": "window", "maximized": window.is_maximized() }));
                false
            }
            Event::WindowEvent { event: WindowEvent::ThemeChanged(t), .. } => {
                if saved_theme() == "auto" {
                    let sys = if matches!(t, WinTheme::Dark) { "dark" } else { "light" };
                    let _ = webview.set_background_color(theme_bg(sys));
                    send(&webview, json!({ "type": "systemTheme", "theme": sys }));
                }
                false
            }
            Event::UserEvent(UserEvent::Ipc(body)) => match serde_json::from_str::<Value>(&body) {
                Ok(msg) if msg["cmd"].as_str().is_some_and(|c| c.starts_with("remote.")) => {
                    remote.on_page(&msg, &app.voip, target, &mut web_context);
                    // Input goes many times a second and changes nothing shown.
                    msg["cmd"] == "remote.config"
                }
                Ok(msg) if msg["cmd"].as_str().is_some_and(|c| c.starts_with("keys.")) => {
                    keys.on_page(&msg);
                    send(&webview, keys.page_json());
                    false
                }
                Ok(msg) if msg["cmd"].as_str().is_some_and(|c| c.starts_with("swap.")) => {
                    app.swap_page(&msg, &remote.config);
                    true
                }
                Ok(msg) => {
                    if msg["cmd"] == "ready" {
                        send(&webview, remote.page_json(&app.voip));
                    }
                    if app.on_message(&msg, &window, &webview) {
                        remote.shutdown(&app.voip);
                        app.shutdown();
                        *flow = ControlFlow::Exit;
                    }
                    if msg["cmd"] == "ready" {
                        app.voip.pics_again();
                        send(&webview, overlay.config_json());
                        send(&webview, keys.page_json());
                        send(&webview, share::download_prefs_json());
                        if pack::load_installed_packs(&portable::swarm_dir()).is_empty() {
                            app.start_pack_scan(false, false, None);
                        }
                    }
                    // Screen video chunks, typing pings, theme changes, and tab switches change nothing in the full snapshot.
                    !matches!(msg["cmd"].as_str(), Some("voip.video" | "voip.keyframe" | "voip.typing" | "voip.selectTextChannel" | "page" | "theme.set"))
                }
                Err(_) => false,
            },
            Event::UserEvent(UserEvent::Tc(role, id, ev)) => app.on_tailcat(role, id, ev),
            Event::UserEvent(UserEvent::Share(ev)) => {
                let (dirty, live_msg) = app.on_share(ev);
                if let Some(m) = live_msg {
                    send(&webview, m);
                }
                dirty
            }
            Event::UserEvent(UserEvent::Recv(ev)) => {
                let (dirty, live_msg) = app.on_recv(ev);
                if let Some(m) = live_msg {
                    send(&webview, m);
                }
                dirty
            }
            Event::UserEvent(UserEvent::Dropped(paths)) if app.page == "voip" && app.voip.is_live() => {
                // Dropped on a room: send them into the active text channel (manifest hashing runs off the UI thread).
                let to = app.voip.active_target();
                let files: Vec<PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
                let swarm_ctx = app.voip_attach_swarm_ctx();
                app.voip.attach_with_swarm_ctx(files, swarm_ctx, to, String::new(), None, &app.proxy);
                true
            }
            Event::UserEvent(UserEvent::Dropped(paths)) => {
                app.spawn_add_paths(paths, true, "Scanning dropped files".into());
                true
            }
            Event::UserEvent(UserEvent::SharePathsAdded { count, notify_drop, cancelled }) => {
                app.on_share_paths_added(count, cancelled);
                if notify_drop && !cancelled {
                    send(&webview, json!({ "type": "dropped", "count": count }));
                }
                true
            }
            Event::UserEvent(UserEvent::Tick) => {
                remote.tick(&app.voip);
                app.on_tick() | app.swap_open_now()
            }
            Event::UserEvent(UserEvent::Ping(target, result)) => app.on_ping(target, result),
            Event::UserEvent(UserEvent::Heard { share, heard }) => app.on_heard(share, heard),
            Event::UserEvent(UserEvent::Lan(key, result)) => app.on_lan(key, result),
            Event::UserEvent(UserEvent::Probed(found)) => app.on_probed(found),
            Event::UserEvent(UserEvent::MountInfo(key, r)) => app.on_mount_info(key, r),
            Event::UserEvent(UserEvent::SwapMounted(r)) => app.on_swap_mounted(r),
            Event::UserEvent(UserEvent::MountDone(key, r)) => app.on_mount_done(key, r),
            Event::UserEvent(UserEvent::MountList(key, path, r)) => app.on_mount_list(key, path, r),
            Event::UserEvent(UserEvent::MountXfer(key, id, x)) => app.on_mount_xfer(key, id, x),
            Event::UserEvent(UserEvent::Api(ev)) => {
                let changed = app.on_api(ev);
                // Someone's asking to be allowed: the window comes up to ask.
                if app.api.take_attention() {
                    if !window.is_visible() || window.is_minimized() {
                        window.set_visible(true);
                        window.set_minimized(false);
                    }
                    window.request_user_attention(Some(tao::window::UserAttentionType::Critical));
                }
                changed
            }
            // A game message: straight to the game API.
            Event::UserEvent(UserEvent::Hub(gen, hub::HubEvent::App(msg))) => {
                if gen == app.hub.generation() {
                    app.api.deliver(&msg);
                }
                false
            }
            Event::UserEvent(UserEvent::Hub(gen, ev)) => {
                if let Some((text, kind)) = app.hub.on_event(gen, ev) {
                    app.set_status(text, kind);
                }
                app.swarm_tick();
                true
            }
            Event::UserEvent(UserEvent::SwarmOriginHashed { hub_id, path, zip_entry, result }) => {
                app.on_swarm_origin_hashed(hub_id, path, zip_entry, result)
            }
            Event::UserEvent(UserEvent::PackDiffReady { gen, root, manifest, diff }) => {
                app.on_pack_diff_ready(gen, root, manifest, diff)
            }
            Event::UserEvent(UserEvent::PackLocalUnpackDone { gen, root, delete_removed, result }) => {
                app.on_pack_local_unpack_done(gen, root, delete_removed, result)
            }
            Event::UserEvent(UserEvent::PackScanDone { output, full, for_root }) => {
                app.on_pack_scan_done(output, full, for_root)
            }
            Event::UserEvent(UserEvent::PackSeedIndexed { hub_id, pack_key, count }) => {
                app.on_pack_seed_indexed(hub_id, pack_key, count)
            }
            Event::UserEvent(UserEvent::PackOnDemandMatched { swarm_id, matched }) => {
                app.on_demand_swarm_matched(swarm_id, matched)
            }
            Event::UserEvent(UserEvent::VoipSwarmProgress { aid, gen, got, size, peers, direct_peers, peer_names }) => {
                if gen == app.voip.generation() {
                    if let Some(v) = app.swarm.voip_swarms.get_mut(&aid) {
                        v.peers_count = peers;
                        v.direct_peers = direct_peers;
                    }
                    app.voip.on_swarm_progress(aid, gen, got, size, peers, direct_peers, peer_names);
                }
                true
            }
            Event::UserEvent(UserEvent::VoipSwarmDone { aid, gen, result }) => {
                app.swarm.voip_swarms.remove(&aid);
                if let Ok(ref p) = result {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    app.set_status(format!("Downloaded {name}"), "ok");
                }
                app.voip.on_swarm_done(aid, gen, result);
                app.swarm.spawn_storage_scan();
                app.swarm_tick();
                let stats = app.swarm.cached_storage_stats();
                send(&webview, share::download_prefs_json_with_stats(&stats));
                true
            }
            Event::UserEvent(UserEvent::VoipSwarmFallback { aid, gen, dest }) => {
                app.swarm.voip_swarms.remove(&aid);
                if app.voip.clear_swarm_downloading(aid, gen) {
                    app.voip.download(aid, dest);
                }
                true
            }
            Event::UserEvent(UserEvent::CopyDone { name, error }) => {
                match error {
                    None => app.set_status(format!("Saved a copy of {name}."), "ok"),
                    Some(e) => app.set_status(format!("Couldn't copy {name}: {e}"), "bad"),
                }
                true
            }
            Event::UserEvent(UserEvent::Hist(r, then)) => {
                app.on_hist(r, then);
                true
            }
            Event::UserEvent(UserEvent::HubKey(_, saved, result, open_after)) => {
                app.on_hub_key(saved, result, open_after);
                true
            }
            Event::UserEvent(UserEvent::RoomPeek(no, addr, result)) => {
                app.on_room_peek(no, addr, result);
                true
            }
            Event::UserEvent(UserEvent::RoomKey(_, id, port, result)) => {
                app.hub.on_room_key(&id, port, result);
                true
            }
            Event::UserEvent(UserEvent::HubScan(_, id, no, entry, result)) => {
                app.on_hub_scan(&id, no, entry, result);
                true
            }
            Event::UserEvent(UserEvent::WebdavLimit(limit)) => {
                app.webdav_limit = limit;
                true
            }
            Event::UserEvent(UserEvent::Firewall(result)) => {
                match result {
                    Ok(_) => app.set_status(
                        "Done. Windows asks again the next time a connection starts: reconnect, and press Allow.",
                        "ok",
                    ),
                    Err(e) => app.set_status(e, "bad"),
                }
                send(&webview, json!({ "type": "firewall", "ok": app.status.1 == "ok" }));
                true
            }
            Event::UserEvent(UserEvent::Voip(gen, ev)) => {
                let was_live = app.voip.is_live();
                let prev_err = app.voip.status_error().map(str::to_string);
                let finished_room_file = match &ev {
                    VoipEvent::Fetched { aid, result: Ok(path), preview: false } => Some((*aid, path.clone())),
                    _ => None,
                };
                let upload_finished = matches!(&ev, VoipEvent::Upload { error: None, .. });
                let dirty = match app.voip.on_event(gen, ev) {
                    // A direct message: remote control or a Swap Folder.
                    Some(v) if v.is_null() => {
                        let mut swap = false;
                        for (from, m) in app.voip.take_directs() {
                            let k = m["k"].as_str().unwrap_or("");
                            if k.starts_with("rc.") {
                                remote.on_direct(from, &m, &app.voip, target, &mut web_context);
                            } else if k.starts_with("swap.") {
                                app.on_swap_direct(from, &m, &remote.config);
                                swap = true;
                            }
                        }
                        swap
                    }
                    // Talking lights and the mic meter go on their own, many times a second.
                    Some(live) => {
                        if live["type"] == "voipLive" {
                            app.api.speaking(&live["speaking"]);
                        }
                        if !live.is_null() {
                            overlay.forward(&live);
                            send(&webview, live);
                        }
                        false
                    }
                    None => true,
                };
                if upload_finished {
                    app.swarm_tick();
                }
                if let Some((aid, path)) = finished_room_file {
                    if gen == app.voip.generation() && app.voip.attachment_allows_swarm(aid) {
                        let room_id = app.voip.saved_room().map(|(r, _)| r).unwrap_or_default();
                        app.index_voip_finished(path, room_id);
                    }
                    app.swarm.spawn_storage_scan();
                    let stats = app.swarm.cached_storage_stats();
                    send(&webview, share::download_prefs_json_with_stats(&stats));
                }
                if !was_live && app.voip.is_live() {
                    if app.voip.has_code() && !app.voip.is_host() {
                        app.set_status("Connected to room", "ok");
                    } else if app.voip.has_code() {
                        app.set_status("Room ready — share the invite code", "ok");
                    }
                } else if let Some(err) = app.voip.status_error() {
                    if prev_err.as_deref() != Some(err) {
                        app.set_status(err.to_string(), "bad");
                    }
                }
                dirty
            }
            _ => false,
        };
        // What no longer holds (a share ended, someone left) ends remote control.
        remote.check(&app.voip);
        let changed = app.swap_check(&remote.config) || changed;
        if remote.take_dirty() {
            send(&webview, remote.page_json(&app.voip));
        }
        if let Some(p) = app.voip.take_pics() {
            send(&webview, p);
        }
        if changed {
            app.api_push();
            send(&webview, app.snapshot());
            if overlay.active() {
                overlay.push_state(&app.voip.json());
            }
        }
    });
}

/// The menu bar's Quit, the one item KittyConnect handles itself.
const MENU_QUIT: &str = "quit";

/// The macOS menu bar. The app menu is shown under the app's name; Edit is
/// there because WebKit only gets ⌘C/⌘V/⌘X/⌘A/⌘Z through menu items.
#[cfg(target_os = "macos")]
fn menu_bar(proxy: EventLoopProxy<UserEvent>) -> muda::Menu {
    use muda::accelerator::{Accelerator, Code, Modifiers};
    use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};

    let quit = Accelerator::new(Modifiers::META, Code::KeyQ);
    let app_menu = Submenu::with_items(
        "Portside",
        true,
        &[
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(MENU_QUIT, "Quit Portside", true, Some(quit)),
        ],
    )
    .expect("app menu");
    let edit_menu = Submenu::with_items(
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(None),
            &PredefinedMenuItem::redo(None),
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::cut(None),
            &PredefinedMenuItem::copy(None),
            &PredefinedMenuItem::paste(None),
            &PredefinedMenuItem::select_all(None),
        ],
    )
    .expect("edit menu");
    let window_menu = Submenu::with_items(
        "Window",
        true,
        &[&PredefinedMenuItem::minimize(None), &PredefinedMenuItem::maximize(None), &PredefinedMenuItem::close_window(None)],
    )
    .expect("window menu");
    let menu = Menu::with_items(&[&app_menu, &edit_menu, &window_menu]).expect("menu bar");
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let _ = proxy.send_event(UserEvent::Menu(e.id.0));
    }));
    menu
}

/// "windows" or "macos", for the page.
const OS: &str = if cfg!(target_os = "macos") { "macos" } else { "windows" };

/// The name picked last time, kept in the data folder (`settings.json`) so
/// it isn't asked for every time.
fn saved_name() -> String {
    std::fs::read(data_dir().join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["name"].as_str().map(peers::clean_name))
        .unwrap_or_default()
}

fn save_name(name: &str) {
    let path = data_dir().join("settings.json");
    let mut v = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object).unwrap_or(json!({}));
    v["name"] = json!(name);
    let tmp = data_dir().join("settings.json.part");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn normalize_theme(raw: &str) -> &'static str {
    match raw.trim() {
        "light" => "light",
        "dark" => "dark",
        _ => "auto",
    }
}

fn saved_theme() -> String {
    std::fs::read_to_string(data_dir().join("theme.txt"))
        .map(|s| normalize_theme(&s).to_string())
        .unwrap_or_else(|_| "auto".to_string())
}

fn save_theme(pref: &str) {
    let pref = normalize_theme(pref);
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("theme.txt");
    let tmp = dir.join("theme.txt.part");
    if std::fs::write(&tmp, pref).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn tao_theme(pref: &str) -> Option<WinTheme> {
    match normalize_theme(pref) {
        "light" => Some(WinTheme::Light),
        "dark" => Some(WinTheme::Dark),
        _ => None,
    }
}

#[cfg(windows)]
fn wry_theme(pref: &str) -> WryTheme {
    match normalize_theme(pref) {
        "light" => WryTheme::Light,
        "dark" => WryTheme::Dark,
        _ => WryTheme::Auto,
    }
}

fn system_theme_str(window: &Window) -> &'static str {
    match window.theme() {
        WinTheme::Dark => "dark",
        _ => "light",
    }
}

fn resolved_theme<'a>(pref: &'a str, sys: &'a str) -> &'a str {
    match normalize_theme(pref) {
        "light" => "light",
        "dark" => "dark",
        _ => sys,
    }
}

fn theme_bg(resolved: &str) -> (u8, u8, u8, u8) {
    if resolved == "dark" {
        (20, 22, 27, 255)
    } else {
        (248, 246, 242, 255)
    }
}

fn apply_native_theme(window: &Window, webview: &WebView, pref: &str) {
    let pref = normalize_theme(pref);
    window.set_theme(tao_theme(pref));
    let sys = system_theme_str(window);
    let resolved = resolved_theme(pref, sys);
    #[cfg(windows)]
    let _ = webview.set_theme(wry_theme(pref));
    let _ = webview.set_background_color(theme_bg(resolved));
}

fn page_html(theme: &str, sys_theme: Option<&str>) -> String {
    let pref = normalize_theme(theme);
    let resolved = resolved_theme(pref, sys_theme.unwrap_or("light"));
    let boot = json!({
        "version": VERSION,
        "tailcat": tailcat::VERSION,
        "dataDir": data_dir().display().to_string(),
        "os": OS,
        // The name from last time: used without asking again.
        "name": saved_name(),
        "theme": pref,
        "systemTheme": sys_theme,
    });
    INDEX_HTML
        .replace("/*{{CSS}}*/", APP_CSS)
        .replace("/*{{BOOT}}*/", &format!("window.BOOT = {boot}; document.documentElement.dataset.theme = '{resolved}';"))
        .replace("/*{{JS}}*/", APP_JS)
}

/// Answers the page's own requests: the app itself, and the photos and videos
/// shown in room chat (already fetched through the tunnel into memory).
/// Videos are played in byte ranges, which macOS's player insists on.
fn serve_page(html: &str, path: &str, range: Option<&str>) -> wry::http::Response<std::borrow::Cow<'static, [u8]>> {
    use wry::http::Response;
    let reply = |status: u16, mime: &str, body: Vec<u8>| {
        Response::builder()
            .status(status)
            .header("Content-Type", mime)
            .header("Cache-Control", "no-store")
            .body(std::borrow::Cow::Owned(body))
            .unwrap()
    };
    if path == "/" || path == "/index.html" {
        return reply(200, "text/html; charset=utf-8", html.as_bytes().to_vec());
    }
    // /att/<room generation>/<attachment id>: numbers only, looked up in the in-memory previews.
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    if let ["att", gen, aid] = parts[..] {
        if let (Ok(gen), Ok(aid)) = (gen.parse::<u64>(), aid.parse::<u32>()) {
            if let Some(bytes) = voip::preview(gen, aid) {
                let mime = media_type(&bytes);
                let total = bytes.len();
                let Some((start, end)) = range.and_then(|r| byte_range(r, total)) else {
                    if range.is_some() {
                        return Response::builder()
                            .status(416)
                            .header("Content-Range", format!("bytes */{total}"))
                            .body(std::borrow::Cow::Owned(Vec::new()))
                            .unwrap();
                    }
                    return Response::builder()
                        .status(200)
                        .header("Content-Type", mime)
                        .header("Accept-Ranges", "bytes")
                        .header("Cache-Control", "no-store")
                        .body(std::borrow::Cow::Owned(bytes.to_vec()))
                        .unwrap();
                };
                return Response::builder()
                    .status(206)
                    .header("Content-Type", mime)
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Range", format!("bytes {start}-{end}/{total}"))
                    .header("Cache-Control", "no-store")
                    .body(std::borrow::Cow::Owned(bytes[start..=end].to_vec()))
                    .unwrap();
            }
        }
    }
    reply(404, "text/plain", b"not found".to_vec())
}

/// What a photo or video in chat is, from its first bytes.
fn media_type(bytes: &[u8]) -> &'static str {
    match bytes.get(..12) {
        Some([0x89, b'P', b'N', b'G', ..]) => "image/png",
        Some([0xFF, 0xD8, ..]) => "image/jpeg",
        Some([b'G', b'I', b'F', ..]) => "image/gif",
        Some([b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P']) => "image/webp",
        Some([b'B', b'M', ..]) => "image/bmp",
        Some([0, 0, 1, 0, ..]) => "image/x-icon",
        Some([_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f' | b's']) => "image/avif",
        Some([_, _, _, _, b'f', b't', b'y', b'p', b'q', b't', b' ', b' ']) => "video/quicktime",
        Some([_, _, _, _, b'f', b't', b'y', b'p', ..]) => "video/mp4",
        Some([0x1A, 0x45, 0xDF, 0xA3, ..]) => "video/webm",
        Some([b'O', b'g', b'g', b'S', ..]) => "video/ogg",
        _ => "application/octet-stream",
    }
}

/// The part of a `total`-byte file a `Range: bytes=...` header asks for, as
/// first and last byte. Open-ended asks get at most 8 MB, so playing a big
/// video copies it a piece at a time rather than whole.
fn byte_range(header: &str, total: usize) -> Option<(usize, usize)> {
    const MOST: usize = 8 * 1024 * 1024;
    let spec = header.trim().strip_prefix("bytes=")?;
    // One range only; players don't ask for more.
    let (a, b) = spec.split(',').next()?.trim().split_once('-')?;
    if total == 0 {
        return None;
    }
    let (start, end) = if a.is_empty() {
        // The last n bytes.
        let n: usize = b.parse().ok()?;
        (total.saturating_sub(n), total - 1)
    } else {
        let start: usize = a.parse().ok()?;
        let end = if b.is_empty() { (start + MOST - 1).min(total - 1) } else { b.parse::<usize>().ok()?.min(total - 1) };
        (start, end)
    };
    (start <= end && start < total).then_some((start, end))
}

fn send(webview: &WebView, msg: Value) {
    let _ = webview.evaluate_script(&format!("window.onHost && window.onHost({msg})"));
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

pub(crate) fn free_port() -> Result<u16, String> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("Couldn't find a free local port: {e}"))
}

/// A local port nothing uses, for what it will carry.
pub(crate) fn free_port_for(proto: Proto) -> Result<u16, String> {
    let mut port = free_port()?;
    for _ in 0..50 {
        if !proto.udp() || !udp_in_use(port) {
            break;
        }
        port = free_port()?;
    }
    Ok(port)
}

fn port_free(port: u16, lan: bool, proto: Proto) -> bool {
    let ip = if lan { Ipv4Addr::UNSPECIFIED } else { Ipv4Addr::LOCALHOST };
    (!proto.tcp() || TcpListener::bind((ip, port)).is_ok()) && (!proto.udp() || !udp_in_use(port))
}

/// Whether a program on this PC has UDP port `port`. UDP has no connection to
/// try, so this asks for the port itself for an instant, on each address a
/// game may have it on: Windows lets 127.0.0.1 be taken beside a program on
/// every address, so that one alone wouldn't tell.
fn udp_in_use(port: u16) -> bool {
    use std::net::{IpAddr, Ipv6Addr, UdpSocket};
    [IpAddr::from(Ipv4Addr::LOCALHOST), Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()]
        .into_iter()
        .any(|ip| UdpSocket::bind((ip, port)).is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse))
}

fn something_listening(port: u16) -> bool {
    let v4 = std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let v6 = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&v4, Duration::from_millis(250)).is_ok()
        || TcpStream::connect_timeout(&v6, Duration::from_millis(250)).is_ok()
}

/// The last useful thing TailCat said, for an error message.
pub(crate) fn last_words(log: &Log) -> String {
    log.0
        .iter()
        .rev()
        .find(|l| !l.starts_with("Portside:"))
        .map(|l| l.trim_start_matches('#').trim().to_string())
        .unwrap_or_default()
}

impl App {
    fn new(proxy: EventLoopProxy<UserEvent>) -> App {
        let api_proxy = Mutex::new(proxy.clone());
        let emit: api::Emit = Arc::new(move |ev| {
            let _ = api_proxy.lock().unwrap().send_event(UserEvent::Api(ev));
        });
        App {
            api: api::Api::new(api::load(), emit),
            crash: crashlog::last(),
            proxy,
            share: ShareHost {
                st: St::Off,
                error: String::new(),
                lib: Arc::new(Mutex::new(Vec::new())),
                rev: Arc::new(AtomicU64::new(1)),
                scanning: 0,
                scan_stop: Arc::new(AtomicBool::new(false)),
                cached_rev: 1,
                cached_total_files: 0,
                cached_total_size: 0,
                cached_packs: Vec::new(),
                cached_visible_files: Vec::new(),
                server: None,
                proc: None,
                addr: None,
                sending: BTreeMap::new(),
                completed: Vec::new(),
                sent: 0,
                link: Link::default(),
                peers: Peers::default(),
                log: Log::default(),
            },
            recv: Recv {
                st: St::Off,
                error: String::new(),
                proc: None,
                port: 0,
                cancel: Arc::new(AtomicBool::new(false)),
                jobs: None,
                proto_v: 1,
                rev: 0,
                refreshing: false,
                reconnecting: false,
                idle_ping_fails: 0,
                last_auto_retry: None,
                completed_ids: HashSet::new(),
                saved: Vec::new(),
                files: Vec::new(),
                states: BTreeMap::new(),
                packs: BTreeMap::new(),
                active_pack_syncs: HashMap::new(),
                pack_gen: 0,
                inbox: share::saved_inbox(),
                link: Link::default(),
                args: Vec::new(),
                peer: 0,
                addr: String::new(),
                host_name: None,
                from_hub: None,
                host_stopped_logged: false,
                log: Log::default(),
            },
            hosts: Vec::new(),
            joins: Vec::new(),
            host_error: String::new(),
            join_error: String::new(),
            next_key: 1,
            voip: Voip::default(),
            hub: hub::Hub::with_store(hubstore::Store::default()),
            page: "hub".into(),
            status: ("Ready. Everything runs from this folder.".into(), "idle"),
            name: String::new(),
            adverts: Vec::new(),
            listening: HashMap::new(),
            probing: false,
            probe_at: Instant::now(),
            mount_pick: None,
            mount_host_error: String::new(),
            swap: None,
            swap_notice: String::new(),
            mount_join_error: String::new(),
            webdav_limit: None,
            next_xfer: 1,
            swarm: app::swarm_mgr::SwarmMgr::default(),
            pack_scanning: false,
            pack_scan_note: String::new(),
            pack_alternates: HashMap::new(),
            auto_quick_scanned_missing: HashSet::new(),
        }
    }

    fn set_status(&mut self, text: impl Into<String>, kind: &'static str) {
        self.status = (text.into(), kind);
    }

    fn shutdown(&mut self) {
        // Say goodbye to everyone we joined, all at once, so closing takes at
        // most about a second.
        let mut byes = vec![self.recv_bye()];
        byes.extend(self.joins.iter_mut().map(join_bye));
        for t in byes.into_iter().flatten() {
            let _ = t.join();
        }
        self.share.scan_stop.store(true, Ordering::Relaxed);
        self.swarm.stop_all_network();
        self.stop_share();
        self.stop_recv();
        self.hosts.clear();
        self.joins.clear();
        let voip_handed = self.voip.shutdown();
        // Games' sessions end (their tunnels close).
        self.api.hosted.clear();
        self.api.joined.clear();
        // Hosting a saved hub or room: someone in it takes over; in someone
        // else's hub: they see us go. Either way, a moment for them to hear.
        let joined = self.hub.is_on() && !self.hub.is_host();
        if self.hub.leave() || joined || voip_handed {
            std::thread::sleep(Duration::from_millis(800));
        }
    }

    /// Tells the sharer we're leaving, then closes the tunnel.
    fn recv_bye(&mut self) -> Option<std::thread::JoinHandle<()>> {
        if self.recv.st != St::Live || !self.recv.link.ok_once {
            return None;
        }
        let proc = self.recv.proc.take()?;
        let report = Report { peer: self.recv.peer, addr: &self.recv.addr, path: "unknown", rtt: None, ports: Vec::new(), proto: Proto::Tcp }.bye();
        let port = self.recv.port;
        Some(std::thread::spawn(move || {
            tailcat::say_bye(port, &report);
            drop(proc);
        }))
    }

    fn set_name(&mut self, name: &str) {
        let name = peers::clean_name(name);
        if name.is_empty() || name == self.name {
            return;
        }
        self.name = name;
        peers::set_my_name(&self.name);
        save_name(&self.name);
        self.hub.rename(&self.name);
        // Everyone we're connected to hears the new name now.
        let now = Instant::now();
        if self.recv.link.ok_once && !self.recv.link.pinging {
            self.recv.link.next_ping = Some(now);
        }
        for j in &mut self.joins {
            if !j.link.pinging {
                j.link.next_ping = Some(now);
            }
        }
    }

    /// Returns true when the app should exit.
    fn on_message(&mut self, msg: &Value, window: &Window, webview: &WebView) -> bool {
        let cmd = msg["cmd"].as_str().unwrap_or_default();
        let s = |k: &str| msg[k].as_str().unwrap_or_default().to_string();
        match cmd {
            "ready" | "reveal" => {
                // For build checks: proves the page loaded and its script ran.
                if cmd == "ready" {
                    if let Some(marker) = std::env::var_os("KC_READY_MARKER") {
                        let _ = std::fs::write(marker, format!("ready {}", s("origin")));
                    }
                }
                if !window.is_visible() {
                    window.set_visible(true);
                    window.set_focus();
                }
            }
            // A mention or DM the page decided to tell you about. Not when
            // you're already looking at that conversation.
            "notify" => {
                let focused = window.is_focused() && window.is_visible() && !window.is_minimized();
                if !(focused && msg["viewing"] == true) {
                    notify::show(
                        notify::Note { title: notify::clip(&s("title"), 80), body: notify::clip(&s("body"), 160), tag: s("tag") },
                        &self.proxy,
                    );
                    if !focused {
                        window.request_user_attention(Some(tao::window::UserAttentionType::Informational));
                    }
                }
            }
            "window" => match s("action").as_str() {
                "drag" => {
                    let _ = window.drag_window();
                }
                "minimize" => window.set_minimized(true),
                "maximize" => window.set_maximized(!window.is_maximized()),
                "close" => return true,
                _ => {}
            },
            "resize" => {
                let dir = match s("dir").as_str() {
                    "n" => ResizeDirection::North,
                    "s" => ResizeDirection::South,
                    "e" => ResizeDirection::East,
                    "w" => ResizeDirection::West,
                    "ne" => ResizeDirection::NorthEast,
                    "nw" => ResizeDirection::NorthWest,
                    "se" => ResizeDirection::SouthEast,
                    "sw" => ResizeDirection::SouthWest,
                    _ => return false,
                };
                if !window.is_maximized() {
                    let _ = window.drag_resize_window(dir);
                }
            }
            "theme.set" => {
                let pref = normalize_theme(&s("theme"));
                save_theme(pref);
                apply_native_theme(window, webview, pref);
                if pref == "auto" {
                    send(webview, json!({ "type": "systemTheme", "theme": system_theme_str(window) }));
                }
            }

            // ------------------------------------------------ file share
            "share.addFiles" => {
                if let Some(files) = rfd::FileDialog::new().set_title("Choose files to share").set_parent(window).pick_files() {
                    self.spawn_add_paths(files, false, "Scanning files".into());
                }
            }
            "share.addFolder" => {
                if let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder to share").set_parent(window).pick_folder() {
                    self.spawn_add_paths(vec![dir], false, "Scanning folder".into());
                }
            }
            "share.remove" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                let mut lib = self.share.lib.lock().unwrap();
                let before = lib.len();
                lib.retain(|f| f.id != id);
                let changed = lib.len() != before;
                drop(lib);
                if changed {
                    self.share.rev.fetch_add(1, Ordering::Relaxed);
                    self.refresh_share_cache();
                }
                if let Some(srv) = &self.share.server {
                    srv.cancel_file(id);
                }
            }
            "share.clear" => {
                // Cancel any background folder scan currently walking an old folder.
                self.share.scan_stop.store(true, Ordering::Relaxed);
                self.share.scan_stop = Arc::new(AtomicBool::new(false));
                let mut lib = self.share.lib.lock().unwrap();
                let changed = !lib.is_empty();
                lib.clear();
                drop(lib);
                pack::clear_zip_cache();
                if changed {
                    self.share.rev.fetch_add(1, Ordering::Relaxed);
                }
                self.refresh_share_cache();
                if let Some(srv) = &self.share.server {
                    srv.cancel_all_xfers();
                }
            }
            "share.createVersionFile" => {
                if let Some(dir) = rfd::FileDialog::new()
                    .set_title("Choose a folder for version.kittyconnect")
                    .set_parent(window)
                    .pick_folder()
                {
                    let version = s("version");
                    let id = Some(s("id")).filter(|x| !x.is_empty());
                    let name = Some(s("name")).filter(|x| !x.is_empty());
                    let ignore = s("ignore");
                    self.create_version_file_in_dir(dir, version, id, name, ignore);
                }
            }
            "share.bumpPack" => {
                self.bump_shared_pack(&s("root"), s("version"));
            }
            "share.cancelXfer" => {
                let xfer = msg["xfer"].as_u64().unwrap_or(0);
                if let Some(srv) = &self.share.server {
                    srv.cancel_xfer(xfer);
                }
            }
            "share.clearDone" => self.share.completed.clear(),
            "share.start" => self.start_share(),
            "share.stop" => {
                self.stop_share();
                self.set_status("Stopped sharing. The old code no longer works.", "idle");
            }

            // ---------------------------------------------- file receive
            "recv.connect" => self.start_recv(&s("code")),
            "recv.stop" => {
                self.recv_bye();
                self.stop_recv();
                self.set_status("Disconnected", "idle");
            }
            "recv.refresh" => {
                if self.recv.st == St::Live && !self.recv.refreshing {
                    self.recv.refreshing = true;
                    share::fetch_list_bg(self.recv.port, self.recv.cancel.clone(), self.proxy.clone());
                }
            }
            "recv.syncPack" => {
                let root = s("root");
                let delete_removed = msg["deleteRemoved"].as_bool().unwrap_or(false);
                self.start_pack_sync(&root, delete_removed);
            }
            "recv.pickPackDir" => {
                let root = s("root");
                self.pick_pack_dir(&root, window);
            }
            "recv.locatePackVersion" => {
                let root = s("root");
                let root_opt = (!root.is_empty()).then_some(root.as_str());
                self.locate_pack_version_file(root_opt, window);
            }
            "recv.autoFindPack" => {
                let root = s("root");
                let root_opt = (!root.is_empty()).then_some(root);
                self.start_pack_scan(true, true, root_opt);
            }
            "recv.openPackDir" => {
                let root = s("root");
                self.open_pack_dir(&root);
            }
            "packs.scanPc" => {
                self.start_pack_scan(true, true, None);
            }
            "packs.locateVersionFile" => {
                self.locate_pack_version_file(None, window);
            }
            "packs.toggleSeed" => {
                let key = s("key");
                let auto_seed = msg["autoSeed"].as_bool().unwrap_or(true);
                self.toggle_tracked_pack_seed(&key, auto_seed);
            }
            "packs.forget" => {
                let key = s("key");
                self.forget_tracked_pack(&key);
            }
            "packs.open" => {
                let key = s("key");
                self.open_tracked_pack(&key);
            }
            "packs.switchDir" => {
                let key = s("key");
                let dir = s("dir");
                if !dir.is_empty() {
                    self.switch_tracked_pack_dir(&key, PathBuf::from(dir));
                }
            }
            "downloads.config" => {
                share::set_download_prefs(&msg["config"]);
                self.swarm_tick();
                let stats = self.swarm.cached_storage_stats();
                send(webview, share::download_prefs_json_with_stats(&stats));
            }
            "downloads.pickInbox" => {
                if self.pick_inbox_dir(window) {
                    let stats = self.swarm.cached_storage_stats();
                    send(webview, share::download_prefs_json_with_stats(&stats));
                }
            }
            "downloads.resetInbox" => {
                if self.reset_inbox_dir() {
                    let stats = self.swarm.cached_storage_stats();
                    send(webview, share::download_prefs_json_with_stats(&stats));
                }
            }
            "downloads.clearParts" => {
                let n = self.clear_unfinished_downloads();
                let stats = self.swarm.cached_storage_stats();
                send(webview, share::download_prefs_json_with_stats(&stats));
                if n > 0 {
                    self.set_status(format!("Cleared {n} unfinished download{}.", plural(n)), "ok");
                } else {
                    self.set_status("No leftover unfinished downloads to clear.", "idle");
                }
            }
            "recv.get" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                self.queue_file_smart(id);
            }
            "recv.getAll" => {
                let mut delete_removed_by_root: HashMap<String, bool> = HashMap::new();
                if let Some(obj) = msg["deleteRemovedByRoot"].as_object() {
                    for (k, v) in obj {
                        if let Some(b) = v.as_bool() {
                            delete_removed_by_root.insert(k.clone(), b);
                        }
                    }
                }
                self.queue_all_smart(&delete_removed_by_root);
            }
            "recv.cancel" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                self.cancel_recv_file(id);
            }
            "recv.openInbox" => {
                let _ = std::fs::create_dir_all(&self.recv.inbox);
                open_in_shell(&self.recv.inbox);
            }
            "recv.reveal" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                if let Some(path) = self
                    .recv
                    .saved
                    .iter()
                    .find(|s| s.id == id)
                    .map(|s| s.path.clone())
                    .or_else(|| self.recv.states.get(&id).and_then(|s| s.path.clone()))
                {
                    reveal_in_shell(&path);
                }
            }
            "recv.revealSaved" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                if let Some(saved) = self.recv.saved.iter().find(|s| s.id == id) {
                    reveal_in_shell(&saved.path);
                }
            }
            "recv.copySaved" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                if let Some(saved) = self.recv.saved.iter().find(|s| s.id == id).cloned() {
                    self.copy_file_dialog(&saved.path, window);
                }
            }
            "recv.clearSaved" => self.recv.saved.clear(),
            "swarm.toggleSeed" => {
                let sid = s("swarmId");
                let paused = msg["paused"].as_bool().unwrap_or(true);
                self.set_seed_paused(&sid, paused);
            }
            "swarm.openSeed" => {
                let sid = s("swarmId");
                if let Some(rec) = self.swarm.registry.index().find_valid_file(&sid) {
                    reveal_in_shell(&rec.path);
                }
            }
            "swarm.copySeed" => {
                let sid = s("swarmId");
                if let Some(rec) = self.swarm.registry.index().find_valid_file(&sid) {
                    self.copy_file_dialog(&rec.path, window);
                }
            }

            // ------------------------------------------------------ ports
            "port.host" => self.start_port_host(&s("ports"), Proto::parse(&s("proto")).unwrap_or_default(), None),
            "game.host" => {
                let game = s("game");
                if code::is_game_id(&game) {
                    self.start_port_host(&s("port"), Proto::Tcp, Some(game));
                }
            }
            "game.join" => self.start_port_join(&s("code"), "", &[], None, false, JoinFrom::Game),
            "port.hostStop" => {
                let key = msg["key"].as_u64().unwrap_or(0);
                if let Some(h) = self.hosts.iter().find(|h| h.key == key) {
                    if let Some(m) = &h.mount {
                        let name = m.dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        self.set_status(format!("Stopped sharing {name}. Its code no longer works."), "idle");
                    } else {
                        let list = h.ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
                        self.set_status(format!("Closed port {list}. Its code no longer works."), "idle");
                    }
                }
                self.hosts.retain(|h| h.key != key);
            }
            "port.join" => {
                let locals: Vec<u16> = msg["locals"]
                    .as_array()
                    .map(|a| a.iter().map(|v| v.as_u64().unwrap_or(0) as u16).collect())
                    .unwrap_or_default();
                let lan = msg["lan"].as_bool().unwrap_or(false);
                self.start_port_join(&s("code"), &s("ports"), &locals, Proto::parse(&s("proto")), lan, JoinFrom::Manual);
            }
            "port.joinStop" => {
                let key = msg["key"].as_u64().unwrap_or(0);
                if let Some(j) = self.joins.iter_mut().find(|j| j.key == key) {
                    join_bye(j);
                }
                self.joins.retain(|j| j.key != key);
                self.set_status("Disconnected", "idle");
            }

            // ------------------------------------------------------ mounts
            "mount.pick" => {
                if let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder to share").set_parent(window).pick_folder() {
                    self.mount_host_error.clear();
                    self.mount_pick = Some(dir);
                }
            }
            "mount.host" => self.start_mount_host(msg["write"].as_bool().unwrap_or(false)),
            "mount.join" => {
                self.start_port_join(&s("code"), "", &[], None, false, JoinFrom::Mount);
                self.mount_join_error = std::mem::take(&mut self.join_error);
            }
            "mount.map" => self.mount_map(msg["key"].as_u64().unwrap_or(0)),
            "mount.unmap" => self.mount_unmap(msg["key"].as_u64().unwrap_or(0)),
            "mount.open" => {
                let key = msg["key"].as_u64().unwrap_or(0);
                if let Some(m) = self.joins.iter().find(|j| j.key == key).and_then(|j| j.mount.as_ref()?.mounted.as_ref()) {
                    mount::open(m);
                }
            }
            // No path: stay where it is (Refresh).
            "mount.browse" => self.mount_browse(msg["key"].as_u64().unwrap_or(0), msg["path"].as_str().map(str::to_string)),
            "mount.browseClose" => {
                let key = msg["key"].as_u64().unwrap_or(0);
                if let Some(m) = self.joins.iter_mut().find(|j| j.key == key).and_then(|j| j.mount.as_mut()) {
                    m.browse = None;
                }
            }
            "mount.get" => self.mount_get(msg["key"].as_u64().unwrap_or(0), &s("path"), msg["dir"].as_bool().unwrap_or(false)),
            "mount.put" => {
                let key = msg["key"].as_u64().unwrap_or(0);
                if let Some(files) = rfd::FileDialog::new().set_title("Upload to the shared folder").set_parent(window).pick_files() {
                    self.mount_put(key, &s("path"), files);
                }
            }
            "mount.cancel" => {
                let (key, id) = (msg["key"].as_u64().unwrap_or(0), msg["id"].as_u64().unwrap_or(0));
                if let Some(t) = self.joins.iter().find(|j| j.key == key).and_then(|j| j.mount.as_ref()?.transfers.iter().find(|t| t.id == id)) {
                    t.cancel.store(true, Ordering::Relaxed);
                }
            }
            "mount.reveal" => {
                let (key, id) = (msg["key"].as_u64().unwrap_or(0), msg["id"].as_u64().unwrap_or(0));
                if let Some(p) = self.joins.iter().find(|j| j.key == key).and_then(|j| j.mount.as_ref()?.transfers.iter().find(|t| t.id == id)?.path.clone()) {
                    reveal_in_shell(&p);
                }
            }
            "mount.bigFiles" => {
                let proxy = self.proxy.clone();
                self.set_status("Waiting for Windows to allow bigger files…", "busy");
                std::thread::spawn(move || {
                    #[cfg(windows)]
                    {
                        let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
                        let _ = firewall::run_elevated(&me, "--kc-webdav-big-files", "change how big a file Windows' WebDAV opens");
                    }
                    let _ = proxy.send_event(UserEvent::WebdavLimit(mount::size_limit()));
                });
            }

            // ------------------------------------------------------- voip
            "name.set" => self.set_name(&s("name")),

            // ------------------------------------------- relay → direct
            "recv.retry" => self.retry_recv(),
            "port.retry" => self.retry_join(msg["key"].as_u64().unwrap_or(0)),
            "peer.retry" => {
                // Ids go to the page as strings: they don't fit in a JS number.
                if let Ok(id) = s("id").parse::<u64>() {
                    let _ = self.share.peers.retry(id) || self.hosts.iter_mut().any(|h| h.peers.retry(id));
                }
            }
            // Windows Firewall only; the page doesn't offer it elsewhere.
            "firewall.reset" if cfg!(windows) => {
                let proxy = self.proxy.clone();
                self.set_status("Waiting for Windows to allow the change…", "busy");
                std::thread::spawn(move || {
                    let _ = proxy.send_event(UserEvent::Firewall(firewall::reset()));
                });
            }
            // A saved room: made in one of our hubs, kept with a password
            // (checked on its own thread; the room opens after).
            "voip.host" if !s("hub").is_empty() => self.host_new_saved(&s("room"), &s("hub"), s("password")),
            "voip.host" => {
                self.voip.host(&s("room"), &self.name, &self.proxy);
                if let Some(err) = self.voip.status_error() {
                    self.set_status(err.to_string(), "bad");
                } else {
                    self.set_status("Opening your room…", "busy");
                }
            }
            "voip.join" => {
                self.voip.join(&s("code"), &self.name, &self.proxy);
                if let Some(err) = self.voip.status_error() {
                    self.set_status(err.to_string(), "bad");
                } else {
                    self.set_status("Joining the room through TailCat…", "busy");
                }
            }
            "crash.dismiss" => {
                crashlog::dismiss();
                self.crash = None;
            }
            "voip.retry" => {
                if let Some(code) = self.voip.retry.take() {
                    self.voip.join(&code, &self.name, &self.proxy);
                    self.set_status("Joining the room through TailCat…", "busy");
                }
            }
            // Join an open copy found during saved-room Open discovery.
            "voip.findJoin" => {
                if let Some((text, kind)) = self.voip.join_found(&s("code")) {
                    self.set_status(text, kind);
                }
            }
            // Stop looking for whoever has a saved room open.
            "voip.findCancel" => {
                self.voip.cancel_find();
                self.set_status("Stopped looking.", "idle");
            }
            // Move this saved room to the other open copy now, not at a quiet moment.
            "voip.moveNow" => {
                if let Some((text, kind)) = self.voip.move_now() {
                    self.set_status(text, kind);
                }
            }
            "voip.leave" => {
                if self.voip.leave() && !self.voip.notice.is_empty() {
                    self.set_status(self.voip.notice.clone(), "idle");
                } else {
                    self.set_status("Left the room", "idle");
                }
            }
            // Saved room history.
            // Saved rooms.
            "hist.create" => self.hist_create(s("password")),
            "hist.unlock" => self.hist_unlock(s("password")),
            "hist.skip" => self.voip.hist.decline(),
            "hist.open" => self.hist_open(&s("id"), s("password"), msg["fresh"] == true),
            "hist.remove" => self.hist_remove(&s("id")),
            "hist.dismiss" => {
                self.voip.hist.error.clear();
                self.voip.hist.notice.clear();
            }
            // Each of these goes to a text channel ("channel") or a DM ("dm").
            "voip.chat" => self.voip.chat(voip::client::Tgt::of(msg), &s("text"), msg["replyTo"].as_u64()),
            "voip.edit" => self.voip.edit_chat(voip::client::Tgt::of(msg), msg["id"].as_u64().unwrap_or(0), &s("text")),
            "voip.delete" => self.voip.delete_chat(voip::client::Tgt::of(msg), msg["id"].as_u64().unwrap_or(0)),
            "voip.react" => self.voip.react_chat(voip::client::Tgt::of(msg), msg["id"].as_u64().unwrap_or(0), &s("emoji")),
            "voip.pin" => self.voip.pin_chat(voip::client::Tgt::of(msg), msg["id"].as_u64().unwrap_or(0), msg["pin"].as_bool().unwrap_or(true)),
            "voip.typing" => self.voip.typing(voip::client::Tgt::of(msg)),
            "voip.dmTimer" => self.voip.dm_timer(msg["dm"].as_u64().unwrap_or(0) as u16, msg["ttl"].as_u64().unwrap_or(0)),
            "voip.tchannels" => self.voip.text_channels(msg),
            "voip.renameRoom" => self.voip.rename_room(&s("name")),
            "voip.selectTextChannel" => self.voip.select_target(voip::client::Tgt::of(msg)),
            "voip.voice" => self.voip.voice(msg["on"].as_bool().unwrap_or(false), msg["channel"].as_u64().map(|c| c as u16), &self.proxy),
            "voip.ring" => self.voip.ring(msg["id"].as_u64().unwrap_or(0) as u16),
            "voip.channels" => self.voip.channels(msg),
            "voip.toggle" => match s("what").as_str() {
                "mute" => self.voip.toggle_mute(),
                "deaf" => self.voip.toggle_deaf(),
                _ => {}
            },
            "avatar.set" => {
                let img = s("img");
                let img = if voip::valid_pic(&img) { img } else { String::new() };
                crate::prefs::save("avatar", json!(img));
                self.voip.set_pic(&img);
            }
            "voip.mute" => self.voip.set_mute(msg["muted"].as_bool().unwrap_or(false), msg["deaf"].as_bool().unwrap_or(false)),
            "voip.devices" => self.voip.refresh_devices(),
            "voip.micTest" => self.voip.mic_test(msg["on"].as_bool().unwrap_or(false), &self.proxy),
            "voip.ptt" => self.voip.push_to_talk(msg["held"].as_bool().unwrap_or(false)),
            "voip.setDevices" => self.voip.set_devices(
                msg["input"].as_str().map(str::to_string),
                msg["output"].as_str().map(str::to_string),
                &self.proxy,
            ),
            "voip.screen" => self.voip.screen(msg.get("info").filter(|v| v.is_object()).cloned()),
            "voip.video" => {
                use base64::Engine as _;
                if let Ok(data) = base64::engine::general_purpose::STANDARD.decode(s("data")) {
                    // Fell behind: the page's encoder makes a key frame to recover from.
                    let layer = msg["layer"].as_u64().unwrap_or(0).min(3) as u8;
                    if self.voip.video(msg["key"].as_bool().unwrap_or(false), layer, msg["ts"].as_u64().unwrap_or(0), &data) {
                        send(webview, json!({ "type": "keyframe" }));
                    }
                }
            }
            // {id, on}: start or stop watching one share (several can be watched).
            "voip.watch" => match msg["id"].as_u64() {
                Some(id) => self.voip.watch(id as u16, msg["on"].as_bool().unwrap_or(true)),
                None => self.voip.set_watching(Vec::new()),
            },
            // Native screen share: list what can be shared, start, stop.
            "voip.sources" => self.voip.list_sources(&self.proxy),
            "voip.thumbs" => {
                let ids: Vec<String> = msg["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                self.voip.thumbnails(&ids, msg["icons"] == true, &self.proxy);
            }
            "voip.share" => self.voip.share(msg, &self.proxy),
            "voip.unshare" => self.voip.unshare(),
            "voip.preview" => self.voip.set_preview(msg["on"].as_bool().unwrap_or(false)),
            "voip.shareVolume" => self.voip.set_share_volume(
                msg["id"].as_u64().unwrap_or(0) as u16,
                msg["volume"].as_f64().map(|v| v as f32),
                msg["muted"].as_bool(),
            ),
            "voip.keyframe" => self.voip.request_keyframe(msg["id"].as_u64().unwrap_or(0) as u16),
            "voip.attach" => {
                let ch = if msg["channel"].is_null() && msg["dm"].is_null() { self.voip.active_target() } else { voip::client::Tgt::of(msg) };
                let reply_to = msg["replyTo"].as_u64();
                if let Some(files) = rfd::FileDialog::new().set_title("Send files in chat").set_parent(window).pick_files() {
                    if !files.is_empty() && self.voip.is_live() {
                        let swarm_ctx = self.voip_attach_swarm_ctx();
                        self.voip.attach_with_swarm_ctx(files, swarm_ctx, ch, s("text"), reply_to, &self.proxy);
                        send(webview, json!({ "type": "voipAttached" }));
                    }
                }
            }
            "voip.download" => self.start_voip_download(msg["aid"].as_u64().unwrap_or(0) as u32),
            "voip.load" => self.voip.load(msg["aid"].as_u64().unwrap_or(0) as u32),
            "voip.reveal" => {
                if let Some(path) = self.voip.download_path(msg["aid"].as_u64().unwrap_or(0) as u32) {
                    reveal_in_shell(&path);
                }
            }
            "voip.copySaved" => {
                if let Some(path) = self.voip.download_path(msg["aid"].as_u64().unwrap_or(0) as u32) {
                    self.copy_file_dialog(&path, window);
                }
            }
            "voip.volume" => self.voip.set_volume(msg["id"].as_u64().unwrap_or(0) as u16, msg["gain"].as_f64().unwrap_or(1.0) as f32),
            "voip.mod" => self.voip.moderate(&s("action"), msg["id"].as_u64().unwrap_or(0) as u16),
            "voip.audio" => self.voip.set_audio(&msg["settings"]),
            "window.fullscreen" => {
                let on = msg["on"].as_bool().unwrap_or(false);
                window.set_fullscreen(on.then_some(tao::window::Fullscreen::Borderless(None)));
            }
            "page" => self.page = s("page"),

            // --------------------------------------------------------- hub
            // A new hub: temporary (gone when it closes), or saved for `secs`.
            "hub.host" => {
                if msg["kind"] == "saved" {
                    let secs = msg["secs"].as_u64().unwrap_or(0);
                    self.hub.create_saved(&s("name"), secs, &self.name, &self.proxy);
                    if self.hub.error.is_empty() {
                        self.set_status("Making your hub's key (a few seconds)…", "busy");
                    }
                } else {
                    self.hub.host_temporary(&s("name"), &self.name, &self.proxy);
                    if self.hub.error.is_empty() {
                        self.set_status("Opening your hub…", "busy");
                    }
                }
            }
            // A saved hub: Open looks for whoever has it open first.
            "hub.open" => {
                let id = s("id");
                match self.hub.scan(&id, true, &self.proxy) {
                    Some(hub::AfterScan::OpenOwn(id)) => self.open_saved_hub(&id),
                    Some(hub::AfterScan::Said(text, kind)) => self.set_status(text, kind),
                    None => self.set_status("Checking whether it's already online… This can take some time.", "busy"),
                }
            }
            "hub.scan" => {
                let id = s("id");
                if self.hub.scan(&id, false, &self.proxy).is_none() {
                    self.set_status("Scanning for whoever has it open… This can take some time.", "busy");
                }
            }
            "hub.joinCode" => {
                self.hub.join(&s("code"), &self.name, &self.proxy);
                if self.hub.error.is_empty() {
                    self.set_status("Joining the hub through TailCat…", "busy");
                }
            }
            "hub.dismissPrompt" => self.hub.dismiss_prompt(),
            "hub.save" => {
                self.hub.save_joined(&self.proxy);
                if self.hub.error.is_empty() {
                    self.set_status("Saving the hub (a few seconds)…", "busy");
                }
            }
            "hub.close" => {
                if self.hub.leave() {
                    self.set_status("Closed your copy. Someone else in it took over, so it's still open for everyone; Scan finds it.", "ok");
                } else {
                    self.set_status("Closed the hub. It's still saved: open it again any time before it expires.", "idle");
                }
            }
            "hub.delete" => {
                if let Some((text, kind)) = self.hub.delete(&s("id"), msg["everyone"] == true) {
                    self.set_status(text, kind);
                }
            }
            "hub.openToHub" => self.hub.set_show("all", msg["on"] == true),
            "hub.show" => self.hub.set_show(&s("kind"), msg["on"] == true),
            "hub.acceptOffer" => {
                if let Some(a) = self.hub.accept_offer(msg["from"].as_u64().unwrap_or(0), &s("oid")) {
                    let (page, view) = self.join_invite(&a);
                    send(webview, json!({ "type": "goto", "page": page, "view": view }));
                }
            }
            "hub.join" => {
                self.hub.join(&s("code"), &self.name, &self.proxy);
                if self.hub.error.is_empty() {
                    self.set_status("Joining the hub through TailCat…", "busy");
                }
            }
            "hub.leave" => {
                let closing = self.hub.is_host();
                self.hub.leave();
                self.set_status(if closing { "Deleted your hub. Its code no longer works." } else { "Left the hub" }, "idle");
            }
            "hub.invite" => {
                let to: Vec<u64> = msg["to"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
                let what = s("what");
                let found = self.invitables().into_iter().find(|i| i.what == what);
                let result = match found {
                    Some(i) => self.hub.invite(&i.code, &i.title, to),
                    None => Err("That isn't open any more.".into()),
                };
                if let Err(e) = result {
                    self.set_status(e, "bad");
                }
            }
            "hub.accept" => {
                if let Some(a) = self.hub.accept(msg["id"].as_u64().unwrap_or(0)) {
                    let (page, view) = self.join_invite(&a);
                    send(webview, json!({ "type": "goto", "page": page, "view": view }));
                }
            }
            "hub.dismiss" => self.hub.dismiss(msg["id"].as_u64().unwrap_or(0)),
            "hub.kick" => self.hub.kick(msg["id"].as_u64().unwrap_or(0)),
            "conn.drop" => self.drop_connection(&s("id")),

            // ------------------------------------------------------- misc
            "copy" => {
                let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(s("text"))).is_ok();
                if ok {
                    self.set_status(if msg["code"].as_bool() == Some(true) {
                        "Code copied. Send it to your friend (it's safe to paste into Discord)."
                    } else {
                        "Copied to the clipboard"
                    }, "ok");
                } else {
                    self.set_status(if cfg!(target_os = "macos") {
                        "Couldn't reach the clipboard. Select the code and press \u{2318}C."
                    } else {
                        "Couldn't reach the clipboard. Select the code and press Ctrl+C."
                    }, "bad");
                }
            }
            "paste" => {
                let text = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
                send(webview, json!({ "type": "paste", "target": s("target"), "text": text }));
                return false;
            }
            "openData" => open_in_shell(data_dir()),
            // Settings › Game API.
            "api.enable" => {
                self.api.set_enabled(msg["on"] == true);
                self.api_push();
            }
            "api.allow" => {
                self.api.allow(msg["conn"].as_u64().unwrap_or(0));
                self.api_push();
            }
            "api.deny" => self.api.deny(msg["conn"].as_u64().unwrap_or(0)),
            "api.remove" => self.api.remove(&s("id")),
            _ => return false,
        }
        false
    }

    /// Someone connected to what we opened checked in or left.
    fn on_heard(&mut self, share: bool, heard: Heard) -> bool {
        if !heard.is_named() {
            return false;
        }
        if share {
            return self.share.st == St::Live && self.share.peers.heard(&heard);
        }
        // All open ports share one beacon; the code they joined with says which.
        match self.hosts.iter_mut().find(|h| h.proc.is_some() && h.addr.as_deref() == Some(heard.addr.as_str())) {
            Some(h) => h.peers.heard(&heard),
            None => false,
        }
    }

    fn copy_file_dialog(&mut self, src: &std::path::Path, window: &Window) {
        if !src.is_file() {
            self.set_status("That file isn't in downloads any more.", "bad");
            return;
        }
        let fname = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        if let Some(dest) = rfd::FileDialog::new()
            .set_title("Save a copy to")
            .set_file_name(&fname)
            .set_parent(window)
            .save_file()
        {
            let same = std::fs::canonicalize(src)
                .ok()
                .zip(std::fs::canonicalize(&dest).ok())
                .is_some_and(|(a, b)| a == b)
                || src == dest;
            if same {
                self.set_status(format!("{fname} is already saved there."), "ok");
                return;
            }
            let src_path = src.to_path_buf();
            let proxy = self.proxy.clone();
            self.set_status(format!("Copying {fname}…"), "busy");
            std::thread::spawn(move || {
                let error = std::fs::copy(&src_path, &dest).err().map(|e| e.to_string());
                let _ = proxy.send_event(UserEvent::CopyDone { name: fname, error });
            });
        }
    }

    fn snapshot(&self) -> Value {
        let share_total_files = self.share.cached_total_files;
        let share_total_size = self.share.cached_total_size;
        let share_files_truncated = share_total_files > self.share.cached_visible_files.len();
        let share_packs: Vec<Value> = self
            .share
            .cached_packs
            .iter()
            .map(|p| {
                let next_ver = pack::bump_version_string(&p.summary.version);
                json!({
                    "root": p.summary.root,
                    "version": p.summary.version,
                    "nextVersion": next_ver,
                    "id": p.summary.id,
                    "name": p.summary.name,
                    "ignore": p.summary.ignore,
                    "fileCount": p.summary.file_count,
                    "totalSize": p.summary.total_size,
                    "fromZip": p.summary.from_zip,
                    "canBump": p.folder_dir.is_some(),
                })
            })
            .collect();
        let share_code = match (&self.share.addr, &self.share.server) {
            (Some(a), Some(s)) => Some(code::file(s.port, a)),
            _ => None,
        };
        let hub_id = self.hub.has_swarm().then(|| self.hub.hub_id().to_string()).unwrap_or_default();
        let hub_swarm_active = !hub_id.is_empty() && swarm::swarm_enabled() && swarm::seed_after();
        let hub_seeds: HashMap<String, bool> = if !hub_id.is_empty() {
            self.swarm.registry.index().for_hub_cached(&hub_id).into_iter().map(|r| (r.swarm_id, r.paused)).collect()
        } else {
            HashMap::new()
        };
        let tracked_packs: Vec<Value> = pack::load_installed_packs(&portable::swarm_dir())
            .into_iter()
            .map(|p| {
                let (exists, live_spec) = pack::pack_dir_status(&p);
                let live_ver = live_spec.as_ref().map(|s| s.version.clone()).unwrap_or_else(|| p.version.clone());
                let seeded_files = if !hub_id.is_empty() && exists {
                    self.swarm.registry.index().count_valid_for_pack(&hub_id, &p.key, &p.dir)
                } else {
                    0
                };
                let indexing = self.swarm.indexing_packs.contains(&p.key);
                let alts: Vec<String> = self
                    .pack_alternates
                    .get(&p.key)
                    .map(|v| v.iter().filter(|d| d.is_dir()).map(|d| d.display().to_string()).collect())
                    .unwrap_or_default();
                json!({
                    "key": p.key,
                    "root": p.root,
                    "id": p.id,
                    "name": p.name,
                    "displayName": p.display_name(),
                    "dir": p.dir.display().to_string(),
                    "version": live_ver,
                    "exists": exists,
                    "autoSeed": p.auto_seed,
                    "indexing": indexing,
                    "seededFiles": seeded_files,
                    "seedingActive": hub_swarm_active && exists && p.auto_seed,
                    "alternates": alts,
                })
            })
            .collect();
        let mut file_pack_statuses: HashMap<u64, &'static str> = HashMap::new();
        let recv_packs: Vec<Value> = self
            .recv
            .packs
            .values()
            .map(|p| {
                if let Some(d) = &p.diff {
                    for (&fid, &st) in &d.file_statuses {
                        file_pack_statuses.insert(fid, st);
                    }
                }
                let syncing = self.recv.active_pack_syncs.contains_key(&p.summary.root);
                let sync_remaining = self
                    .recv
                    .active_pack_syncs
                    .get(&p.summary.root)
                    .map(|s| s.remaining_ids.len())
                    .unwrap_or(0);
                let diff_json = p.diff.as_ref().map(|d| {
                    let changed_count = d
                        .changed_ids
                        .iter()
                        .filter(|&&id| Some(id) != d.version_file_id)
                        .count();
                    let new_count = d
                        .new_ids
                        .iter()
                        .filter(|&&id| Some(id) != d.version_file_id)
                        .count();
                    let removed_preview: Vec<&String> = d.removed_rels.iter().take(20).collect();
                    json!({
                        "status": d.status,
                        "localVersion": d.local_version,
                        "remoteVersion": d.remote_version,
                        "targetDir": d.target_dir.display().to_string(),
                        "missingPrevDir": d.missing_prev_dir.as_ref().map(|p| p.display().to_string()),
                        "localZip": d.local_zip.as_ref().and_then(|z| z.file_name()).map(|n| n.to_string_lossy().to_string()),
                        "localZipUnpackCount": d.local_zip_extract.len(),
                        "changedCount": changed_count,
                        "newCount": new_count,
                        "unchangedCount": d.unchanged_ids.len(),
                        "ignoredCount": d.ignored_ids.len(),
                        "removedCount": d.removed_rels.len(),
                        "removedFiles": removed_preview,
                        "downloadBytes": d.download_bytes,
                        "savedBytes": d.saved_bytes,
                        "totalBytes": d.total_bytes,
                    })
                });
                json!({
                    "root": p.summary.root,
                    "version": p.summary.version,
                    "id": p.summary.id,
                    "name": p.summary.name,
                    "ignore": p.summary.ignore,
                    "fileCount": p.summary.file_count,
                    "totalSize": p.summary.total_size,
                    "fromZip": p.summary.from_zip,
                    "checking": p.checking,
                    "unpackingLocal": p.unpacking_local,
                    "syncing": syncing,
                    "syncRemaining": sync_remaining,
                    "error": p.error,
                    "diff": diff_json,
                })
            })
            .collect();
        let recv_total_files = self.recv.files.len();
        let recv_total_size: u64 = self.recv.files.iter().map(|f| f.size).fold(0u64, u64::saturating_add);
        let recv_selected: Vec<&Remote> = if recv_total_files <= RECV_UI_LIST_LIMIT {
            self.recv.files.iter().collect()
        } else {
            let mut picked: Vec<&Remote> = Vec::with_capacity(RECV_UI_LIST_LIMIT);
            let mut picked_ids: HashSet<u64> = HashSet::with_capacity(RECV_UI_LIST_LIMIT);
            // 1. Active / errored transfers first so progress and errors stay visible.
            for f in &self.recv.files {
                if picked.len() >= RECV_UI_LIST_LIMIT {
                    break;
                }
                if self.recv.states.contains_key(&f.id) && picked_ids.insert(f.id) {
                    picked.push(f);
                }
            }
            // 2. Changed / new / version pack entries next.
            if picked.len() < RECV_UI_LIST_LIMIT {
                for f in &self.recv.files {
                    if picked.len() >= RECV_UI_LIST_LIMIT {
                        break;
                    }
                    let interesting = matches!(
                        file_pack_statuses.get(&f.id).copied(),
                        Some("changed" | "new" | "version")
                    );
                    if interesting && picked_ids.insert(f.id) {
                        picked.push(f);
                    }
                }
            }
            // 3. Fill remaining slots in list order.
            if picked.len() < RECV_UI_LIST_LIMIT {
                for f in &self.recv.files {
                    if picked.len() >= RECV_UI_LIST_LIMIT {
                        break;
                    }
                    if picked_ids.insert(f.id) {
                        picked.push(f);
                    }
                }
            }
            picked
        };
        let recv_files_truncated = recv_total_files > recv_selected.len();
        let recv_files: Vec<Value> = recv_selected
            .into_iter()
            .map(|f| {
                let s = self.recv.states.get(&f.id);
                let up = s
                    .and_then(|s| s.swarm_id.as_deref())
                    .map(|sid| self.swarm.registry.upload_stat(sid))
                    .unwrap_or_default();
                json!({
                    "id": f.id, "name": f.name, "size": f.size,
                    "st": s.map(|s| s.st).unwrap_or("idle"),
                    "got": self.recv.completed_ids.contains(&f.id),
                    "packStatus": file_pack_statuses.get(&f.id).copied(),
                    "done": s.map(|s| s.done).unwrap_or(0),
                    "total": s.map(|s| s.total).unwrap_or(f.size),
                    "reusedBytes": s.map(|s| s.reused_bytes).unwrap_or(0),
                    "speed": s.map(|s| s.speed.bps as u64).unwrap_or(0),
                    "upSpeed": up.bps as u64,
                    "uploadTo": up.peer_names,
                    "conns": s.map(|s| s.conns).unwrap_or(0),
                    "peers": s.map(|s| s.peers).unwrap_or(0),
                    "directPeers": s.map(|s| s.direct_peers).unwrap_or(0),
                    "fromPeers": s.map(|s| s.from_peers.clone()).unwrap_or_default(),
                    "eta": s.and_then(|s| s.eta),
                    "error": s.map(|s| s.error.clone()).unwrap_or_default(),
                })
            })
            .collect();
        let recv_saved: Vec<Value> = self
            .recv
            .saved
            .iter()
            .map(|s| {
                let sid = s.swarm_id.as_deref();
                let paused = sid.and_then(|id| hub_seeds.get(id)).copied().unwrap_or(false);
                let seeding = sid.is_some_and(|id| hub_seeds.contains_key(id))
                    && !paused
                    && swarm::swarm_enabled()
                    && swarm::seed_after()
                    && self.hub.has_swarm();
                let up = sid.map(|id| self.swarm.registry.upload_stat(id)).unwrap_or_default();
                json!({
                    "id": s.id,
                    "name": s.name,
                    "size": s.size,
                    "swarmId": s.swarm_id,
                    "seeding": seeding,
                    "paused": paused,
                    "uploadBps": up.bps as u64,
                    "activePeers": up.active_peers,
                    "uploadTo": up.peer_names,
                })
            })
            .collect();
        let share_completed: Vec<Value> = self
            .share
            .completed
            .iter()
            .map(|c| json!({ "id": c.id, "name": c.name, "size": c.size, "peerName": c.peer_name }))
            .collect();
        let share_sending: Vec<Value> = self
            .share
            .sending
            .values()
            .map(|s| {
                let bps = if s.retrying { 0.0 } else { s.speed.bps };
                let eta = if !s.retrying && bps > 1.0 && s.done < s.total {
                    Some(((s.total - s.done) as f64 / bps).ceil() as u64)
                } else {
                    None
                };
                json!({
                    "xfer": s.xfer,
                    "fileId": s.file_id,
                    "name": s.name,
                    "peerName": s.peer_name,
                    "done": s.done,
                    "total": s.total,
                    "conns": s.conns,
                    "retrying": s.retrying,
                    "speed": bps as u64,
                    "eta": eta,
                })
            })
            .collect();
        json!({
            "type": "state",
            "status": { "text": self.status.0, "kind": self.status.1 },
            "crash": self.crash,
            "name": self.name,
            "share": {
                "st": self.share.st.name(),
                "error": self.share.error,
                "code": share_code,
                "scanning": self.share.scanning > 0,
                "files": &self.share.cached_visible_files,
                "fileCount": share_total_files,
                "filesTruncated": share_files_truncated,
                "packs": share_packs,
                "totalSize": share_total_size,
                "sending": share_sending,
                "completed": share_completed,
                "sent": self.share.sent,
                "peers": self.share.peers.json(),
                "log": self.share.log.json(),
            },
            "recv": {
                "st": self.recv.st.name(),
                "error": self.recv.error,
                "refreshing": self.recv.refreshing,
                "reconnecting": self.recv.reconnecting,
                "files": recv_files,
                "fileCount": recv_total_files,
                "filesTruncated": recv_files_truncated,
                "totalSize": recv_total_size,
                "packs": recv_packs,
                "saved": recv_saved,
                "inbox": self.recv.inbox.display().to_string(),
                "inboxCustom": share::is_custom_inbox(),
                "link": self.recv.link.json(),
                "hostName": self.recv.host_name,
                "log": self.recv.log.json(),
            },
            "trackedPacks": tracked_packs,
            "packScanning": self.pack_scanning,
            "packScanNote": self.pack_scan_note,
            "swarm": self.swarm_json(),
            "voip": self.voip.json(),
            "swap": self.swap_json(),
            "hub": self.hub.json(),
            "gameApi": self.api.json(),
            "invitables": self.invitables().iter().map(|i| json!({ "what": i.what, "kind": i.kind, "title": i.title })).collect::<Vec<_>>(),
            "connections": self.connections(),
            "hostError": self.host_error,
            "joinError": self.join_error,
            "mounts": {
                "pick": self.mount_pick.as_ref().map(|p| p.display().to_string()),
                "hostError": self.mount_host_error,
                "joinError": self.mount_join_error,
                // Windows' WebDAV limit on file size (None on a Mac).
                "limit": self.webdav_limit,
                "os": OS,
            },
            "hosts": self.hosts.iter().map(|h| json!({
                "key": h.key,
                "st": h.st.name(),
                "error": h.error,
                "warn": h.warn,
                "ports": h.ports,
                "proto": h.proto.name(),
                "code": match (&h.game, &h.mount, &h.addr) {
                    (Some(g), _, Some(a)) => Some(code::game(g, h.ports[0], a)),
                    (_, Some(_), Some(a)) => Some(code::mount(h.ports[0], a)),
                    _ => h.addr.clone(),
                },
                "game": h.game,
                "mount": h.mount.as_ref().map(|m| json!({
                    "folder": m.dir.display().to_string(),
                    "name": m.dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    "write": m.write,
                })),
                "lanNote": h.lan_note,
                "peers": h.peers.json(),
                "log": h.log.json(),
            })).collect::<Vec<_>>(),
            "joins": self.joins.iter().map(|j| json!({
                "key": j.key,
                // "unreachable": joining, and the host hasn't answered for a while.
                "st": if j.unreachable() { "unreachable" } else { j.st.name() },
                "error": j.error,
                "lan": j.lan,
                "proto": j.proto.name(),
                "maps": j.maps.iter().map(|(l, r)| json!({ "local": l, "remote": r })).collect::<Vec<_>>(),
                "link": j.link.json(),
                "hostName": j.host_name,
                "game": j.game,
                "worlds": j.worlds,
                "mount": j.mount.as_ref().map(|m| json!({
                    "name": m.info.as_ref().map(|i| if i.title.is_empty() { i.name.clone() } else { i.title.clone() }),
                    "write": m.info.as_ref().is_some_and(|i| i.write),
                    "mounted": m.mounted.as_ref().map(mount::Mounted::label),
                    "busy": m.busy,
                    "error": m.error,
                    "browse": m.browse.as_ref().map(|b| json!({
                        "path": b.path, "entries": b.entries, "loading": b.loading, "error": b.error,
                    })),
                    "transfers": m.transfers.iter().map(|t| json!({
                        "id": t.id, "name": t.name, "up": t.up, "done": t.done, "total": t.total,
                        "st": t.st, "error": t.error, "speed": t.speed.bps as u64, "saved": t.path.is_some(),
                    })).collect::<Vec<_>>(),
                })),
                "checks": j.beacon.is_some(),
                "log": j.log.json(),
            })).collect::<Vec<_>>(),
        })
    }
}

/// Tells a port host we're leaving, then closes the tunnel. A mounted share
/// is unmounted first: a drive whose server is gone makes Explorer and Finder
/// wait on it.
fn join_bye(j: &mut PortJoin) -> Option<std::thread::JoinHandle<()>> {
    let mounted = j.mount.as_mut().and_then(|m| m.mounted.take());
    let bye = j.beacon.filter(|_| j.link.ok_once).map(|port| (port, j.report().bye()));
    if mounted.is_none() && bye.is_none() {
        return None;
    }
    let proc = j.proc.take();
    Some(std::thread::spawn(move || {
        if let Some(m) = mounted {
            mount::unmount(&m);
        }
        if let Some((port, report)) = bye {
            tailcat::say_bye(port, &report);
        }
        drop(proc);
    }))
}

/// Opens a folder (or a web page) the way double-clicking it would.
pub(crate) fn open_in_shell(target: impl AsRef<std::ffi::OsStr>) {
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(target).spawn();
}

/// Shows a file selected in its folder: Explorer on Windows, Finder on a Mac.
fn reveal_in_shell(path: &std::path::Path) {
    if cfg!(windows) {
        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    } else if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    } else if let Some(dir) = path.parent() {
        open_in_shell(dir);
    }
}

#[cfg(windows)]
fn missing_webview2(detail: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDOK, MB_ICONWARNING, MB_OKCANCEL};
    let text = format!(
        "Portside needs the Microsoft Edge WebView2 Runtime, which comes with Windows 11 \
         and most Windows 10 installs, but couldn't start it here.\n\n\
         Press OK to open Microsoft's download page.\n\n({detail})"
    );
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (wide(&text), wide("Portside"));
    let choice = unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OKCANCEL | MB_ICONWARNING) };
    if choice == IDOK {
        open_in_shell("https://developer.microsoft.com/microsoft-edge/webview2/");
    }
}

#[cfg(not(windows))]
fn missing_webview2(detail: &str) {
    eprintln!("Portside couldn't start the system WebView ({detail})");
}

#[cfg(test)]
mod tests {
    use super::{byte_range, media_type, APP_JS, INDEX_HTML};

    /// app.js is one script: looking up an element index.html doesn't have
    /// throws while it loads, nothing after that line runs, and no tab or
    /// button works (0.21.6 shipped like that).
    #[test]
    fn every_element_the_page_script_uses_exists() {
        // The ids in `text` between `open` and the next quote. Ones put together
        // in the script (`id="msg-${id}"`) can't be checked and are skipped.
        let ids = |text: &'static str, open: &str| -> Vec<&'static str> {
            text.split(open).skip(1).filter_map(|s| s.split(['"', '\'']).next()).filter(|id| !id.contains('$')).collect()
        };
        let mut there = ids(INDEX_HTML, " id=\"");
        there.extend(ids(APP_JS, " id=\""));
        let used = ids(APP_JS, "$('");
        assert!(used.len() > 100, "found only {} lookups; does app.js still use $('id')?", used.len());
        let missing: std::collections::BTreeSet<_> = used.into_iter().filter(|id| !there.contains(id)).collect();
        assert!(missing.is_empty(), "app.js uses elements index.html doesn't have: {missing:?}");
    }

    #[test]
    fn videos_play_in_byte_ranges() {
        assert_eq!(byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(byte_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(byte_range("bytes=0-", 20 << 20), Some((0, (8 << 20) - 1)), "open-ended asks get a piece");
        assert_eq!(byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(byte_range("bytes=1000-", 1000), None);
        assert_eq!(byte_range("items=0-1", 1000), None);
        assert_eq!(media_type(b"\0\0\0\x18ftypmp42\0\0"), "video/mp4");
        assert_eq!(media_type(b"\0\0\0\x14ftypqt  \0\0"), "video/quicktime");
        assert_eq!(media_type(b"\0\0\0\x1cftypavif\0\0"), "image/avif");
        assert_eq!(media_type(&[0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0, 0, 0, 0, 0]), "video/webm");
    }

    use super::*;

    fn joining(since: Duration, beacon: Option<u16>) -> PortJoin {
        let now = Instant::now();
        PortJoin {
            key: 1,
            st: St::Starting,
            error: String::new(),
            proc: Some(Proc::stand_in()),
            maps: vec![(12345, 12345)],
            proto: Proto::Tcp,
            lan: false,
            started: now.checked_sub(since).unwrap_or(now),
            beacon,
            link: Link::default(),
            told_unreachable: false,
            ports_checked: false,
            args: Vec::new(),
            peer: 1,
            addr: String::new(),
            host_name: None,
            game: None,
            worlds: Vec::new(),
            lan_next: now,
            lan_asking: false,
            mount: None,
            relays: Vec::new(),
            log: Log::default(),
        }
    }

    const PONG: Result<Duration, String> = Ok(Duration::from_millis(20));

    /// TailCat listening on this PC proves nothing (a wrong code does that
    /// too), and nor does a tunnel to the host, even a direct one (a wrong
    /// port number does that): "Connected" waits for the host to answer and
    /// say the port is open on its code.
    #[test]
    fn a_joined_port_is_connected_only_once_the_host_says_the_port_is_open() {
        let mut j = joining(Duration::from_secs(10), Some(40000));
        assert!(!j.promote() && !j.unreachable());
        assert_eq!(j.st, St::Starting);
        assert_eq!(j.checked(Err("no answer".into()), None), Checked::Nothing);
        assert_eq!(j.checked(PONG, Some(PortCheck::Open(Proto::Tcp))), Checked::Connected);
        assert_eq!(j.st, St::Live);
        // The check passed: later checks don't send the ports again.
        assert!(j.report().ports.is_empty());

        let mut j = joining(Duration::from_secs(1), Some(40000));
        assert_eq!(j.report().ports, vec![12345]);
        j.link.observe("2026/11/12 01:02:03 magicsock: disco: node [a] d:1 now using 10.0.0.5:41641 mtu=1360");
        assert!(!j.promote(), "a direct path proves the code, not the port");
        assert_eq!(j.link.path(), "direct");
        // An older host answers without a port check: as before, the answer is enough.
        assert_eq!(j.checked(PONG, None), Checked::Connected);
    }

    /// The 25566 case: the code is right, the port isn't. It stops with an
    /// error instead of showing "Connected · Direct", and the tunnel closes,
    /// so nothing on this PC is left listening on that port.
    #[test]
    fn a_port_the_host_did_not_open_stops_the_join() {
        let mut j = joining(Duration::from_secs(5), Some(40000));
        j.maps = vec![(25566, 25566)];
        // Shared on the network too.
        j.relays.push(loopback::Shared::Tcp(loopback::lan_relay_anywhere(free_port().unwrap()).0));
        j.link.observe("2026/11/12 01:02:03 magicsock: disco: node [a] d:1 now using 10.0.0.5:41641 mtu=1360");
        assert_eq!(j.checked(PONG, Some(PortCheck::Wrong)), Checked::WrongPorts);
        assert_eq!(j.st, St::Error);
        assert!(j.proc.is_none(), "the tunnel (and its listener on 25566) is closed");
        assert!(j.relays.is_empty(), "and nothing is left shared on the network");
        assert!(j.error.contains("25566"), "{}", j.error);
        assert!(!j.promote());

        // Asked too often just now: still waiting, not connected.
        let mut j = joining(Duration::from_secs(5), Some(40000));
        assert_eq!(j.checked(PONG, Some(PortCheck::Busy)), Checked::Nothing);
        assert_eq!(j.st, St::Starting);
        assert_eq!(j.checked(PONG, Some(PortCheck::Open(Proto::Tcp))), Checked::Connected);
    }

    /// Right port, wrong kind: it says what to pick, and an older host (which
    /// would drop UDP without a word) is never shown as connected for UDP.
    #[test]
    fn a_udp_join_needs_the_port_open_for_udp() {
        let udp = || PortJoin { proto: Proto::Udp, ..joining(Duration::from_secs(5), Some(40000)) };
        let mut j = udp();
        assert_eq!(j.report().proto, Proto::Udp);
        assert_eq!(j.checked(PONG, Some(PortCheck::Open(Proto::Both))), Checked::Connected);
        // Later answers say nothing about ports: still connected.
        assert_eq!(j.checked(PONG, None), Checked::Nothing);
        assert_eq!(j.st, St::Live);

        let mut j = udp();
        assert_eq!(j.checked(PONG, Some(PortCheck::OtherProto(Proto::Tcp))), Checked::WrongPorts);
        assert!(j.proc.is_none() && j.error.contains("open for TCP, not UDP"), "{}", j.error);
        for old in [Some(PortCheck::OpenOld), None] {
            let mut j = udp();
            assert_eq!(j.checked(PONG, old), Checked::WrongPorts);
            assert!(j.proc.is_none() && j.error.contains("older version"), "{}", j.error);
        }
        let mut j = joining(Duration::from_secs(5), Some(40000));
        assert_eq!(j.checked(PONG, Some(PortCheck::OpenOld)), Checked::Connected);
    }

    #[test]
    fn udp_ports_in_use_are_seen_on_any_address() {
        for ip in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
            let s = std::net::UdpSocket::bind((ip, 0)).unwrap();
            let port = s.local_addr().unwrap().port();
            assert!(udp_in_use(port), "{ip}");
            assert!(!port_free(port, false, Proto::Udp) && !port_free(port, true, Proto::Both));
        }
        assert!(!udp_in_use(free_port_for(Proto::Both).unwrap()));
    }

    /// Nothing answers for 30 seconds: it says so, and keeps trying.
    #[test]
    fn a_host_that_never_answers_is_said_to_be_unreachable() {
        let j = joining(Duration::from_secs(29), Some(40000));
        assert!(!j.unreachable());
        let mut j = joining(UNREACHED + Duration::from_secs(1), Some(40000));
        assert_eq!(j.checked(Err("no answer".into()), None), Checked::Nothing);
        assert!(j.unreachable());
        // They come online after all.
        assert_eq!(j.checked(PONG, Some(PortCheck::Open(Proto::Tcp))), Checked::Connected);
        assert!(!j.unreachable());
    }

    /// Only joining waits: with no beacon to ask (the friend's own port is
    /// the beacon's), a few quiet seconds have to do.
    #[test]
    fn without_a_beacon_a_few_quiet_seconds_do() {
        assert!(!joining(Duration::from_secs(1), None).promote());
        assert!(joining(Duration::from_secs(4), None).promote());
    }
}
