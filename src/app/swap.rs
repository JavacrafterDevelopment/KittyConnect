//! Swap Folder: a temporary shared folder between you and the person whose
//! screen you're watching, for moving files over during tech support.
//!
//! It's a Mounts share underneath (the same WebDAV server, served through its
//! own TailCat tunnel), with three differences: it starts empty and is held in
//! this PC's memory (or, if Settings say so, in Portside's own folder on disk,
//! wiped when it closes); its code goes to the one person only, sealed end to
//! end in the room (`swap.offer`); and both sides open it as a drive straight
//! away. Closing it, either person leaving, or the room ending deletes it all.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::remote::Config;
use crate::*;

/// The most a Swap Folder holds in memory.
const RAM_MAX: u64 = 2 * 1024 * 1024 * 1024;
/// Never less than this, however little memory looks free.
const RAM_MIN: u64 = 256 * 1024 * 1024;

pub(crate) struct Swap {
    /// The other person.
    peer: u16,
    name: String,
    st: SwapSt,
    error: String,
}

enum SwapSt {
    /// We made it. `key` is its PortHost; `sent`, whether its code went to them.
    Hosting {
        key: u64,
        sent: bool,
        /// In memory: how much it holds, and the most it can.
        used: Option<Arc<AtomicU64>>,
        cap: u64,
        /// On disk: the folder (deleted when it closes).
        dir: Option<PathBuf>,
        /// Our own drive for it (in memory, that's how we put files in).
        mounted: Option<mount::Mounted>,
        mounting: bool,
    },
    /// They made one for us: waiting for Open or No thanks.
    Offered { code: String, ram: bool },
    /// We opened theirs. `key` is its PortJoin; `mapped`, whether we asked for the drive yet.
    Joined { key: u64, mapped: bool },
}

/// How much a Swap Folder in memory may hold: up to 2 GB, at most half the memory free now.
pub(crate) fn ram_budget() -> u64 {
    free_memory().map_or(RAM_MIN * 4, |f| f / 2).clamp(RAM_MIN, RAM_MAX)
}

#[cfg(windows)]
fn free_memory() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m.ullAvailPhys)
}

#[cfg(target_os = "macos")]
fn free_memory() -> Option<u64> {
    // macOS keeps memory busy with caches it gives back on demand, so "free"
    // says little there: an eighth of all memory is a fair share.
    extern "C" {
        fn sysctlbyname(name: *const std::ffi::c_char, old: *mut std::ffi::c_void, oldlen: *mut usize, new: *mut std::ffi::c_void, newlen: usize) -> i32;
    }
    let mut total: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let ok = unsafe { sysctlbyname(c"hw.memsize".as_ptr(), &mut total as *mut u64 as *mut _, &mut len, std::ptr::null_mut(), 0) } == 0;
    ok.then_some(total / 4)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn free_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with("MemAvailable:"))?;
    line.split_whitespace().nth(1)?.parse::<u64>().ok().map(|kb| kb * 1024)
}

/// Where Swap Folders on disk go: inside Portside's own (portable) data folder.
fn disk_root() -> PathBuf {
    crate::portable::data_dir().join("swap")
}

/// Swap Folders left on disk by a run that didn't close cleanly.
pub(crate) fn sweep_leftovers() {
    let _ = std::fs::remove_dir_all(disk_root());
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl App {
    /// The page's `swap.*` commands.
    pub(crate) fn swap_page(&mut self, msg: &Value, cfg: &Config) {
        match msg["cmd"].as_str().unwrap_or("") {
            "swap.open" => self.swap_open(msg["id"].as_u64().unwrap_or(0) as u16, cfg),
            "swap.accept" => self.swap_accept(),
            "swap.decline" => {
                if let Some(s) = self.swap.take_if(|s| matches!(s.st, SwapSt::Offered { .. })) {
                    self.voip.direct(s.peer, &json!({ "k": "swap.no" }));
                }
            }
            "swap.close" => {
                if let Some(s) = self.swap.as_ref() {
                    self.voip.direct(s.peer, &json!({ "k": "swap.end" }));
                }
                self.swap_end(None);
            }
            "swap.show" => self.swap_show(),
            "swap.dismiss" => {
                self.swap_notice.clear();
                if self.swap.as_ref().is_some_and(|s| !s.error.is_empty()) {
                    self.swap_end(None);
                }
            }
            _ => {}
        }
    }

    fn swap_open(&mut self, peer: u16, cfg: &Config) {
        self.swap_notice.clear();
        if self.swap.is_some() {
            self.swap_notice = "A Swap Folder is already open. Close it first.".into();
            return;
        }
        let Some(name) = self.voip.member_name(peer).filter(|_| peer != self.voip.me()) else { return };
        if !self.voip.direct_ok() {
            self.swap_notice = "The room's host needs Portside 0.21.2 or newer for Swap Folders.".into();
            return;
        }
        // In memory, or in Portside's own folder on disk.
        let (server, used, cap, dir) = if cfg.swap_on_disk {
            let dir = disk_root().join(hex(&getrandom_bytes()));
            if let Err(e) = std::fs::create_dir_all(&dir) {
                self.swap_notice = format!("Couldn't make the Swap Folder: {e}");
                return;
            }
            match mount::MountServer::start(&dir, true) {
                Ok(s) => (s, None, 0, Some(dir)),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    self.swap_notice = e;
                    return;
                }
            }
        } else {
            let cap = ram_budget();
            match mount::MountServer::start_mem("Swap Folder", cap) {
                Ok((s, used)) => (s, Some(used), cap, None),
                Err(e) => {
                    self.swap_notice = e;
                    return;
                }
            }
        };
        let mut list = vec![server.port.to_string()];
        if let Some(b) = beacon::ensure(&self.proxy) {
            list.push(b.to_string());
        }
        let args = vec!["serve".into(), "--key=new".into(), list.join(",")];
        let proc = match tailcat::spawn(Role::PortHost, &args, &self.proxy) {
            Ok(p) => p,
            Err(e) => {
                if let Some(d) = &dir {
                    let _ = std::fs::remove_dir_all(d);
                }
                self.swap_notice = e;
                return;
            }
        };
        let key = self.key();
        let port = server.port;
        let label = dir.clone().unwrap_or_else(|| PathBuf::from(format!("Swap Folder with {name} (in memory)")));
        self.hosts.insert(0, PortHost {
            key,
            st: St::Starting,
            error: String::new(),
            warn: String::new(),
            proc: Some(proc),
            ports: vec![port],
            proto: Proto::Tcp,
            addr: None,
            link: Link::default(),
            peers: Peers::default(),
            game: None,
            mount: Some(MountShare { dir: label, write: true, server }),
            probed: true,
            lan_note: String::new(),
            log: Log::default(),
        });
        // In memory, our own drive is how files go in from this side.
        let mounting = dir.is_none();
        if mounting {
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let _ = proxy.send_event(UserEvent::SwapMounted(mount::mount(port, "Swap-Folder")));
            });
        } else if let Some(d) = &dir {
            open_in_shell(d);
        }
        self.swap = Some(Swap { peer, name, st: SwapSt::Hosting { key, sent: false, used, cap, dir, mounted: None, mounting }, error: String::new() });
    }

    fn swap_accept(&mut self) {
        let Some(Swap { st: SwapSt::Offered { code, .. }, .. }) = &self.swap else { return };
        let code = code.clone();
        self.start_port_join(&code, "", &[], None, false, JoinFrom::Mount);
        let err = std::mem::take(&mut self.join_error);
        let Some(s) = self.swap.as_mut() else { return };
        if !err.is_empty() {
            s.error = err;
            return;
        }
        let key = self.joins.first().map(|j| j.key).unwrap_or(0);
        s.st = SwapSt::Joined { key, mapped: false };
    }

    /// Opens it in Explorer or Finder (our drive, or the folder on disk).
    fn swap_show(&mut self) {
        let Some(s) = self.swap.as_ref() else { return };
        match &s.st {
            SwapSt::Hosting { mounted: Some(m), .. } => mount::open(m),
            SwapSt::Hosting { dir: Some(d), .. } => open_in_shell(d),
            SwapSt::Joined { key, .. } => {
                let key = *key;
                if let Some(m) = self.joins.iter().find(|j| j.key == key).and_then(|j| j.mount.as_ref()?.mounted.as_ref()) {
                    mount::open(m);
                } else {
                    self.mount_map(key);
                }
            }
            _ => {}
        }
    }

    /// Ends our side: the drive goes, the share or the connection closes, and
    /// a folder on disk is deleted. `note` is what to tell the person.
    fn swap_end(&mut self, note: Option<String>) {
        let Some(s) = self.swap.take() else { return };
        match s.st {
            SwapSt::Hosting { key, mounted, dir, .. } => {
                self.hosts.retain(|h| h.key != key);
                std::thread::spawn(move || {
                    if let Some(m) = mounted {
                        mount::unmount(&m);
                    }
                    if let Some(d) = dir {
                        // The server lets go of its files within a moment.
                        for _ in 0..10 {
                            if std::fs::remove_dir_all(&d).is_ok() || !d.exists() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(300));
                        }
                    }
                });
            }
            SwapSt::Joined { key, .. } => {
                if let Some(j) = self.joins.iter_mut().find(|j| j.key == key) {
                    join_bye(j);
                }
                self.joins.retain(|j| j.key != key);
            }
            SwapSt::Offered { .. } => {}
        }
        if let Some(n) = note {
            self.swap_notice = n;
        }
    }

    /// Our own drive for a Swap Folder we made came up (or didn't).
    pub(crate) fn on_swap_mounted(&mut self, r: Result<mount::Mounted, String>) -> bool {
        match (self.swap.as_mut().map(|s| (&mut s.st, &mut s.error)), r) {
            (Some((SwapSt::Hosting { mounted, mounting, .. }, _)), Ok(m)) => {
                mount::open(&m);
                *mounted = Some(m);
                *mounting = false;
            }
            (Some((SwapSt::Hosting { mounting, .. }, error)), Err(e)) => {
                *mounting = false;
                *error = e;
            }
            // Closed meanwhile: don't leave a drive behind.
            (_, Ok(m)) => {
                std::thread::spawn(move || mount::unmount(&m));
            }
            _ => {}
        }
        true
    }

    /// A direct message whose kind starts "swap.".
    pub(crate) fn on_swap_direct(&mut self, from: u16, m: &Value, _cfg: &Config) {
        let ours = self.swap.as_ref().is_some_and(|s| s.peer == from);
        let name = self.voip.member_name(from).unwrap_or_else(|| "They".into());
        match m["k"].as_str().unwrap_or("") {
            "swap.offer" => {
                let Some(code) = m["code"].as_str().filter(|c| code::parse(c).is_ok_and(|c| c.kind == Kind::Mount)) else { return };
                if self.swap.is_some() && !ours {
                    self.voip.direct(from, &json!({ "k": "swap.busy" }));
                    return;
                }
                if ours {
                    self.swap_end(None);
                }
                self.swap_notice.clear();
                self.swap = Some(Swap { peer: from, name, st: SwapSt::Offered { code: code.to_string(), ram: m["ram"] != false }, error: String::new() });
            }
            "swap.no" if ours => self.swap_end(Some(format!("{name} said no thanks to the Swap Folder."))),
            "swap.busy" if ours => self.swap_end(Some(format!("{name} already has a Swap Folder open."))),
            "swap.end" if ours => self.swap_end(Some(format!("{name} closed the Swap Folder. Anything in it is gone."))),
            _ => {}
        }
    }

    /// After anything changed: the code goes out once the tunnel is up, our
    /// drive for theirs is asked for once it answers, and it ends with the room.
    /// True when something the page shows changed.
    pub(crate) fn swap_check(&mut self, _cfg: &Config) -> bool {
        let Some(s) = self.swap.as_ref() else { return false };
        let peer = s.peer;
        if !self.voip.is_live() || self.voip.member_name(peer).is_none() {
            let gone = self.voip.is_live().then(|| format!("{} left, so the Swap Folder closed.", s.name));
            self.swap_end(gone);
            return true;
        }
        let mut send_code = None;
        let mut map = None;
        let mut failed = None;
        match &s.st {
            SwapSt::Hosting { key, sent: false, dir, .. } => {
                if let Some(h) = self.hosts.iter().find(|h| h.key == *key) {
                    if let Some(a) = &h.addr {
                        send_code = Some((code::mount(h.ports[0], a), dir.is_none()));
                    } else if h.st == St::Error {
                        failed = Some(if h.error.is_empty() { "The Swap Folder couldn't start.".to_string() } else { h.error.clone() });
                    }
                } else {
                    failed = Some("The Swap Folder was stopped.".into());
                }
            }
            SwapSt::Joined { key, mapped: false } => {
                if let Some(j) = self.joins.iter().find(|j| j.key == *key) {
                    if j.mount.as_ref().is_some_and(|m| m.info.is_some()) {
                        map = Some(*key);
                    }
                } else {
                    failed = Some("The connection to the Swap Folder closed.".into());
                }
            }
            SwapSt::Joined { key, mapped: true } if !self.joins.iter().any(|j| j.key == *key) => {
                failed = Some("The connection to the Swap Folder closed.".into());
            }
            _ => {}
        }
        if let Some(e) = failed {
            if let Some(s) = self.swap.as_ref() {
                self.voip.direct(s.peer, &json!({ "k": "swap.end" }));
            }
            self.swap_end(Some(e));
            return true;
        }
        let changed = send_code.is_some() || map.is_some();
        if let Some((code, ram)) = send_code {
            let title = format!("Swap Folder from {}", self.name);
            if self.voip.direct(peer, &json!({ "k": "swap.offer", "code": code, "ram": ram, "title": title })) {
                if let Some(Swap { st: SwapSt::Hosting { sent, .. }, .. }) = self.swap.as_mut() {
                    *sent = true;
                }
            }
        }
        if let Some(key) = map {
            if let Some(Swap { st: SwapSt::Joined { mapped, .. }, .. }) = self.swap.as_mut() {
                *mapped = true;
            }
            self.mount_map(key);
        }
        changed
    }

    /// A Swap Folder is open (its numbers change by themselves: refreshed each second).
    pub(crate) fn swap_open_now(&self) -> bool {
        self.swap.is_some()
    }

    /// For the page.
    pub(crate) fn swap_json(&self) -> Value {
        let s = self.swap.as_ref().map(|s| {
            let mut v = json!({ "peer": s.peer, "name": s.name, "error": s.error });
            match &s.st {
                SwapSt::Hosting { sent, used, cap, dir, mounted, mounting, .. } => {
                    v["st"] = json!("hosting");
                    v["ready"] = json!(sent);
                    v["ram"] = json!(dir.is_none());
                    v["used"] = json!(used.as_ref().map(|u| u.load(Ordering::Relaxed)));
                    v["cap"] = json!(cap);
                    v["drive"] = json!(mounted.as_ref().map(mount::Mounted::label));
                    v["busy"] = json!(*mounting);
                }
                SwapSt::Offered { ram, .. } => {
                    v["st"] = json!("offered");
                    v["ram"] = json!(ram);
                }
                SwapSt::Joined { key, .. } => {
                    v["st"] = json!("joined");
                    let m = self.joins.iter().find(|j| j.key == *key).and_then(|j| j.mount.as_ref());
                    v["drive"] = json!(m.and_then(|m| m.mounted.as_ref()).map(mount::Mounted::label));
                    v["busy"] = json!(m.is_some_and(|m| !m.busy.is_empty()) || m.is_some_and(|m| m.info.is_none()));
                    if let Some(e) = m.map(|m| m.error.clone()).filter(|e| !e.is_empty()) {
                        v["error"] = json!(e);
                    }
                    v["key"] = json!(key);
                }
            }
            v
        });
        json!({ "now": s, "notice": self.swap_notice, "budget": ram_budget() })
    }
}

fn getrandom_bytes() -> [u8; 8] {
    let mut b = [0u8; 8];
    let _ = getrandom::fill(&mut b);
    b
}
