//! Remote control: someone watching your screen share in a voice room asks to
//! control your computer (for tech support), and you let them by typing the
//! code they read out to you.
//!
//! ```text
//! asker                                   sharer
//! picks a random 4-digit code, shows it
//!   rc.ask {sid, salt, hash}  ──────────► chime, popup with four boxes
//!                                         you type the code: hash(salt, typed) = hash?
//!   ◄──────────  rc.answer {sid, ok}      yes: blue glow and the stop pill
//!   rc.in {sid, seq, ev: [...]} ────────► clicks and keys, on the shared screen only
//!   rc.hb {sid, seq} every second ──────► nothing heard for 5 s: it ends
//!   ◄──────────── rc.stop {sid} ────────► either side ends it
//! ```
//!
//! What keeps it safe:
//! - Nothing but a person typing the code into the popup starts it: the sharer's
//!   own app checks what was typed, and nothing the asker's app sends can skip
//!   that. The code itself never travels, only a salted hash of it.
//! - Three wrong tries, 60 seconds, or Decline end the request; after a
//!   Decline the same person can't ask again for 30 seconds.
//! - Every message is sealed with the two members' own pair key (see
//!   `voip::crypt`), so the room's host can neither read nor forge one, and
//!   input carries a session id and a rising number, so none can be replayed.
//! - Only whole-screen native shares can be controlled, and the pointer never
//!   leaves the shared screen.
//! - The stop shortcut (Ctrl+C unless changed in Settings) is watched only
//!   while a session runs, on the real keyboard: keys Portside types for the
//!   person controlling are told apart and never stop it. The Stop button, the
//!   share ending, either person leaving, or 5 seconds without a word end it too.
//! - The glow and the stop pill are Portside's own windows, kept out of
//!   screen shares, so the person controlling never sees them.

pub mod keys;

#[cfg(windows)]
#[path = "windows.rs"]
mod sys;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod sys;
#[cfg(not(any(windows, target_os = "macos")))]
mod sys {
    //! Other systems: nothing can be controlled (asks are answered "os").
    use super::{Input, Screen};
    pub fn screen(_source: &str) -> Option<Screen> {
        None
    }
    pub fn can_inject() -> bool {
        false
    }
    pub fn ask_permission() {}
    pub struct Injector;
    impl Injector {
        pub fn new(_s: Screen) -> Injector {
            Injector
        }
        pub fn apply(&mut self, _i: &Input) {}
        pub fn release_all(&mut self) {}
    }
    pub struct StopWatch;
    impl StopWatch {
        pub fn start(_combo: Vec<String>, _fire: Box<dyn Fn() + Send>) -> Result<StopWatch, String> {
            Err("Remote control isn't available on this system.".into())
        }
    }
}

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::monitor::MonitorHandle;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{WebContext, WebView, WebViewBuilder};

use crate::voip::Voip;
use crate::UserEvent;

const REMOTE_HTML: &str = include_str!("../../ui/remote.html");

/// Whether this OS can be controlled (anyone can ask, from any OS).
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "macos"));
const MAC: bool = cfg!(target_os = "macos");

/// How long a request waits for the code.
const ASK_FOR: Duration = Duration::from_secs(60);
/// Wrong codes allowed before the request ends.
const TRIES: u8 = 3;
/// After a Decline (or the tries running out), how long before the same person can ask again.
const QUIET_AFTER_NO: Duration = Duration::from_secs(30);
/// A session ends when nothing has come from the person controlling for this long.
const HEARD_WITHIN: Duration = Duration::from_secs(5);
/// The asker gives up when no answer comes (an older Portside doesn't answer at all).
const ANSWER_WAIT: Duration = Duration::from_secs(75);
/// Input events in one message.
const MAX_BATCH: usize = 64;

// ------------------------------------------------------------------ settings

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// Let people ask to control this computer (asks are refused without a popup when off).
    pub allow: bool,
    /// The keys that stop a session, held together (see [`keys::clean_combo`]).
    pub stop_keys: Vec<String>,
    /// Keep a Swap Folder in Portside's own folder on disk instead of in memory.
    pub swap_on_disk: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config { allow: true, stop_keys: vec!["Ctrl".into(), "KeyC".into()], swap_on_disk: false }
    }
}

impl Config {
    /// Takes the fields the page sent, keeping the rest; a shortcut that isn't
    /// a usable one is refused (the old one stays).
    pub fn merge(&mut self, v: &Value) -> Result<(), String> {
        if let Some(b) = v["allow"].as_bool() {
            self.allow = b;
        }
        if let Some(b) = v["swapOnDisk"].as_bool() {
            self.swap_on_disk = b;
        }
        if let Some(a) = v["stopKeys"].as_array() {
            let keys: Vec<String> = a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect();
            match keys::clean_combo(&keys) {
                Some(c) => self.stop_keys = c,
                None => return Err("Use one to four keys, with at least one that isn't Ctrl, Shift, Alt or Win/Command.".into()),
            }
        }
        Ok(())
    }

    pub fn stop_label(&self) -> String {
        keys::label(&self.stop_keys, MAC)
    }

    /// A settings file edited by hand can't leave the shortcut unusable.
    fn checked(mut self) -> Config {
        self.stop_keys = keys::clean_combo(&self.stop_keys).unwrap_or_else(|| Config::default().stop_keys);
        self
    }
}

fn settings_path() -> std::path::PathBuf {
    crate::portable::data_dir().join("settings.json")
}

pub fn load() -> Config {
    std::fs::read(settings_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| serde_json::from_value::<Config>(v["remote"].clone()).ok())
        .unwrap_or_default()
        .checked()
}

fn save(c: &Config) {
    let path = settings_path();
    let mut v = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object).unwrap_or(json!({}));
    v["remote"] = json!(c);
    let tmp = path.with_extension("json.part");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

// ------------------------------------------------------------ the protocol

/// The shared screen in the OS's own input coordinates (pixels on Windows,
/// points on macOS).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Screen {
    /// A point on the shared picture (0 to 1 each way) on this screen. It
    /// can't land anywhere else.
    #[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
    pub fn at(&self, nx: f64, ny: f64) -> (f64, f64) {
        let (nx, ny) = (nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0));
        (self.x + nx * (self.w - 1.0).max(0.0), self.y + ny * (self.h - 1.0).max(0.0))
    }
}

/// One thing the person controlling did.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Move { x: f64, y: f64 },
    /// Button 0 left, 1 right, 2 middle.
    Button { b: u8, down: bool, x: f64, y: f64 },
    /// In the page's pixels (about 100 for one notch of a wheel); down and right are positive.
    Wheel { dx: f64, dy: f64 },
    Key { code: &'static str, down: bool },
}

fn coord(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite()).map(|f| f.clamp(0.0, 1.0))
}

/// An input event from the wire, if it's a well-formed one.
pub fn parse_input(v: &Value) -> Option<Input> {
    Some(match v["t"].as_str()? {
        "m" => Input::Move { x: coord(&v["x"])?, y: coord(&v["y"])? },
        "b" => Input::Button { b: v["b"].as_u64().filter(|b| *b <= 2)? as u8, down: v["d"].as_bool()?, x: coord(&v["x"])?, y: coord(&v["y"])? },
        "w" => {
            let d = |k: &str| v[k].as_f64().filter(|f| f.is_finite()).unwrap_or(0.0).clamp(-2000.0, 2000.0);
            Input::Wheel { dx: d("dx"), dy: d("dy") }
        }
        "k" => Input::Key { code: keys::find(v["c"].as_str()?)?.0, down: v["d"].as_bool()? },
        _ => return None,
    })
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the OS's random source");
    b
}

/// A random 4-digit code, every one as likely as the next.
pub fn random_code() -> String {
    loop {
        let n = u16::from_le_bytes(random::<2>());
        // Below 60000 (six times 10000), so no four digits are likelier than others.
        if n < 60000 {
            return format!("{:04}", n % 10000);
        }
    }
}

/// What the request carries instead of the code: bound to who asks whom.
pub fn code_hash(salt: &[u8], code: &str, asker: u16, sharer: u16) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"portside remote control code v1");
    h.update(salt);
    h.update(asker.to_be_bytes());
    h.update(sharer.to_be_bytes());
    h.update(code.as_bytes());
    h.finalize().into()
}

/// Our request, while it waits for an answer.
pub struct Ask {
    pub peer: u16,
    pub name: String,
    pub sid: String,
    pub code: String,
    pub tries_left: u8,
    pub at: Instant,
}

impl Ask {
    /// A new request to `peer`, and the message that goes to them.
    pub fn new(me: u16, peer: u16, name: String) -> (Ask, Value) {
        let (code, salt, sid) = (random_code(), random::<16>(), b64(&random::<16>()));
        let hash = code_hash(&salt, &code, me, peer);
        let msg = json!({ "k": "rc.ask", "sid": sid, "salt": b64(&salt), "hash": b64(&hash) });
        (Ask { peer, name, sid, code, tries_left: TRIES, at: Instant::now() }, msg)
    }
}

/// Someone's request to control this computer, while the popup is up.
pub struct Incoming {
    pub from: u16,
    pub name: String,
    pub sid: String,
    salt: Vec<u8>,
    hash: [u8; 32],
    pub tries_left: u8,
    pub at: Instant,
    pub error: String,
}

#[derive(Debug, PartialEq)]
pub enum Check {
    Right,
    /// Wrong; this many tries are left.
    Wrong(u8),
    /// Wrong, and that was the last try.
    Out,
}

impl Incoming {
    /// From an rc.ask message, if it's well formed.
    pub fn from_msg(from: u16, name: String, m: &Value) -> Option<Incoming> {
        let sid = m["sid"].as_str().filter(|s| s.len() <= 32 && unb64(s).is_some_and(|b| b.len() == 16))?.to_string();
        let salt = unb64(m["salt"].as_str()?).filter(|b| b.len() == 16)?;
        let hash: [u8; 32] = unb64(m["hash"].as_str()?)?.try_into().ok()?;
        Some(Incoming { from, name, sid, salt, hash, tries_left: TRIES, at: Instant::now(), error: String::new() })
    }

    /// What the person typed: four digits that match the asker's code?
    pub fn check(&mut self, typed: &str, me: u16) -> Check {
        let typed: String = typed.chars().filter(char::is_ascii_digit).collect();
        let want = code_hash(&self.salt, &typed, self.from, me);
        // Compared in full every time, however early it differs.
        let same = typed.len() == 4 && want.iter().zip(self.hash.iter()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
        if same {
            return Check::Right;
        }
        self.tries_left = self.tries_left.saturating_sub(1);
        if self.tries_left == 0 {
            Check::Out
        } else {
            Check::Wrong(self.tries_left)
        }
    }

    pub fn expired(&self) -> bool {
        self.at.elapsed() > ASK_FOR
    }
}

/// Set the moment the stop shortcut is pressed: no more clicks or keys from
/// the person in control go in after that.
static HALT: AtomicBool = AtomicBool::new(false);

/// What lets a message into a running session: from the one person, for
/// this session, and newer than the last.
pub struct Gate {
    pub peer: u16,
    pub sid: String,
    last_seq: u64,
    heard: Instant,
}

impl Gate {
    pub fn new(peer: u16, sid: String) -> Gate {
        Gate { peer, sid, last_seq: 0, heard: Instant::now() }
    }

    pub fn accept(&mut self, from: u16, m: &Value) -> bool {
        let seq = m["seq"].as_u64().unwrap_or(0);
        if from != self.peer || m["sid"].as_str() != Some(self.sid.as_str()) || seq <= self.last_seq {
            return false;
        }
        self.last_seq = seq;
        self.heard = Instant::now();
        true
    }

    pub fn quiet(&self) -> bool {
        self.heard.elapsed() > HEARD_WITHIN
    }
}

/// Why a request didn't go ahead, as the asker is told.
fn why_text(why: &str, name: &str) -> String {
    match why {
        "declined" => format!("{name} said no."),
        "wrong" => "The code was typed wrong three times. Ask again to get a new code.".into(),
        "expired" => format!("{name} didn't enter the code in time. Ask again to get a new code."),
        "off" => format!("{name} has remote control turned off in Settings."),
        "busy" => format!("{name} already has a remote control request or session."),
        "wait" => format!("{name} just said no. Wait a little before asking again."),
        "window" => format!("{name} is sharing a single window. Remote control needs a whole screen shared."),
        "web" => format!("{name} is sharing from the browser picker. Ask them to share a whole screen with Portside's own picker."),
        "noshare" => format!("{name} isn't sharing their screen any more."),
        "os" => format!("{name}'s computer can't be controlled (only Windows and macOS can)."),
        "failed" => format!("Remote control couldn't start on {name}'s computer."),
        _ => format!("{name} can't be controlled right now."),
    }
}

// --------------------------------------------------------------- windows

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// The request: who's asking, the four code boxes, Allow and Decline.
    Ask,
    /// The blue edges of the screen being controlled (the mouse passes through).
    Glow,
    /// "Alex is controlling your computer · Press Ctrl + C to stop" and Stop.
    Pill,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Ask => "ask",
            Kind::Glow => "glow",
            Kind::Pill => "pill",
        }
    }
}

struct Win {
    kind: Kind,
    window: Window,
    webview: WebView,
    ready: bool,
}

/// The monitor showing `screen`, as the window system knows it.
fn monitor_of(target: &EventLoopWindowTarget<UserEvent>, screen: Option<Screen>) -> Option<MonitorHandle> {
    let found = screen.and_then(|s| {
        target.available_monitors().find(|m| {
            let p = m.position();
            if MAC {
                // macOS input is in points; the window system gives pixels.
                let l = p.to_logical::<f64>(m.scale_factor());
                (l.x - s.x).abs() < 2.0 && (l.y - s.y).abs() < 2.0
            } else {
                (p.x as f64 - s.x).abs() < 1.0 && (p.y as f64 - s.y).abs() < 1.0
            }
        })
    });
    found.or_else(|| target.primary_monitor()).or_else(|| target.available_monitors().next())
}

// ------------------------------------------------------------------ Remote

/// Our session controlling someone.
struct Ctl {
    peer: u16,
    name: String,
    sid: String,
    seq: u64,
}

/// Someone controlling this computer.
struct Live {
    gate: Gate,
    name: String,
    /// The share being controlled ("screen:<n>"): it ends if that share does.
    source: String,
    inj: sys::Injector,
    _stop: sys::StopWatch,
}

pub struct Remote {
    pub config: Config,
    proxy: EventLoopProxy<UserEvent>,
    /// Something the page shows changed.
    dirty: bool,
    ask: Option<Ask>,
    ctl: Option<Ctl>,
    /// For the person asking: how the last request went.
    notice: String,
    incoming: Option<Incoming>,
    live: Option<Live>,
    said_no: HashMap<u16, Instant>,
    /// The settings shortcut couldn't be saved: why.
    config_error: String,
    wins: Vec<Win>,
}

impl Remote {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Remote {
        Remote {
            config: load(),
            proxy,
            dirty: false,
            ask: None,
            ctl: None,
            notice: String::new(),
            incoming: None,
            live: None,
            said_no: HashMap::new(),
            config_error: String::new(),
            wins: Vec::new(),
        }
    }

    pub fn is_window(&self, id: WindowId) -> bool {
        self.wins.iter().any(|w| w.window.id() == id)
    }

    /// Whether the page needs a new [`page_json`]; clears the mark.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// For the main page: requests, sessions and settings.
    pub fn page_json(&self, v: &Voip) -> Value {
        json!({
            "type": "remote",
            "supported": SUPPORTED,
            "mac": MAC,
            "direct": v.direct_ok(),
            "config": self.config,
            "stopLabel": self.config.stop_label(),
            "configError": self.config_error,
            "notice": self.notice,
            "ask": self.ask.as_ref().map(|a| json!({
                "peer": a.peer, "name": a.name, "code": a.code, "triesLeft": a.tries_left,
                "left": ASK_FOR.saturating_sub(a.at.elapsed()).as_secs(),
            })),
            "ctl": self.ctl.as_ref().map(|c| json!({ "peer": c.peer, "name": c.name })),
            "incoming": self.incoming.as_ref().map(|i| json!({ "from": i.from, "name": i.name, "sid": i.sid, "error": i.error, "tries": i.tries_left })),
            "live": self.live.as_ref().map(|l| json!({ "peer": l.gate.peer, "name": l.name })),
        })
    }

    // ------------------------------------------------- from the main page

    /// `remote.*` commands from the main page.
    pub fn on_page(&mut self, msg: &Value, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        match msg["cmd"].as_str().unwrap_or("") {
            "remote.ask" => self.ask(msg["id"].as_u64().unwrap_or(0) as u16, v),
            "remote.cancel" => {
                if let Some(a) = self.ask.take() {
                    v.direct(a.peer, &json!({ "k": "rc.cancel", "sid": a.sid }));
                }
                self.notice.clear();
                self.dirty = true;
            }
            "remote.input" => {
                let Some(c) = self.ctl.as_mut() else { return };
                let Some(ev) = msg["ev"].as_array().filter(|e| !e.is_empty()) else { return };
                let ev: Vec<Value> = ev.iter().filter(|e| parse_input(e).is_some()).take(MAX_BATCH).cloned().collect();
                c.seq += 1;
                v.direct(c.peer, &json!({ "k": "rc.in", "sid": c.sid, "seq": c.seq, "ev": ev }));
            }
            "remote.stop" => {
                // Ours, or someone controlling us (the page's own Stop).
                if let Some(c) = self.ctl.take() {
                    v.direct(c.peer, &json!({ "k": "rc.stop", "sid": c.sid }));
                    self.dirty = true;
                }
                if msg["here"] == true {
                    self.end_live(v, "");
                }
            }
            "remote.dismiss" => {
                self.notice.clear();
                self.dirty = true;
            }
            "remote.config" => {
                self.config_error = match self.config.merge(&msg["config"]) {
                    Ok(()) => String::new(),
                    Err(e) => e,
                };
                save(&self.config);
                // Turned off: a request waiting now is refused too.
                if !self.config.allow {
                    if let Some(i) = self.incoming.take() {
                        v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": "off" }));
                        self.close(Kind::Ask);
                    }
                }
                self.refresh_windows();
                self.dirty = true;
            }
            // The same request answered from the main window instead of the popup.
            "remote.code" => self.on_code(msg["code"].as_str().unwrap_or(""), v, target, ctx),
            "remote.decline" => self.on_window(&json!({ "cmd": "decline" }), v, target, ctx),
            "remote.focus" => {
                // The page's "Show it" when the popup went behind something.
                if self.incoming.is_some() {
                    self.open(Kind::Ask, v, target, ctx);
                }
            }
            _ => {}
        }
    }

    fn ask(&mut self, peer: u16, v: &Voip) {
        self.notice.clear();
        self.dirty = true;
        let Some(name) = v.member_name(peer).filter(|_| peer != v.me()) else { return };
        if self.ctl.is_some() || self.ask.as_ref().is_some_and(|a| a.peer == peer) {
            return;
        }
        if !v.direct_ok() {
            self.notice = "The room's host needs Portside 0.21.2 or newer for remote control.".into();
            return;
        }
        if !v.member_sharing(peer) {
            self.notice = format!("{name} isn't sharing their screen.");
            return;
        }
        if let Some(old) = self.ask.take() {
            v.direct(old.peer, &json!({ "k": "rc.cancel", "sid": old.sid }));
        }
        let (ask, msg) = Ask::new(v.me(), peer, name);
        if !v.direct(peer, &msg) {
            self.notice = "Still setting up encryption with them. Try again in a moment.".into();
            return;
        }
        self.ask = Some(ask);
    }

    // ------------------------------------------------- from the room

    /// A direct message whose kind starts "rc.".
    pub fn on_direct(&mut self, from: u16, m: &Value, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        let sid = m["sid"].as_str().unwrap_or("");
        match m["k"].as_str().unwrap_or("") {
            // ---- we're the one sharing
            "rc.ask" => self.on_ask(from, m, v, target, ctx),
            "rc.cancel" => {
                if self.incoming.as_ref().is_some_and(|i| i.from == from && i.sid == sid) {
                    self.incoming = None;
                    self.close(Kind::Ask);
                    self.dirty = true;
                }
            }
            "rc.in" => {
                let Some(l) = self.live.as_mut() else { return };
                if HALT.load(Ordering::SeqCst) || !l.gate.accept(from, m) {
                    return;
                }
                for e in m["ev"].as_array().into_iter().flatten().take(MAX_BATCH) {
                    if let Some(i) = parse_input(e) {
                        l.inj.apply(&i);
                    }
                }
            }
            "rc.hb" => {
                if let Some(l) = self.live.as_mut() {
                    l.gate.accept(from, m);
                }
            }
            // ---- we're the one asking or controlling
            "rc.answer" => {
                let Some(a) = self.ask.take_if(|a| a.peer == from && a.sid == sid) else { return };
                if m["ok"] == true {
                    self.ctl = Some(Ctl { peer: a.peer, name: a.name, sid: a.sid, seq: 0 });
                    self.notice.clear();
                } else {
                    self.notice = why_text(m["why"].as_str().unwrap_or(""), &a.name);
                }
                self.dirty = true;
            }
            "rc.tries" => {
                if let Some(a) = self.ask.as_mut().filter(|a| a.peer == from && a.sid == sid) {
                    a.tries_left = m["left"].as_u64().unwrap_or(0).min(TRIES as u64) as u8;
                    self.notice = format!("{} typed a wrong code. {} {} left.", a.name, a.tries_left, if a.tries_left == 1 { "try" } else { "tries" });
                    self.dirty = true;
                }
            }
            // ---- either side
            "rc.stop" => {
                if self.ctl.as_ref().is_some_and(|c| c.peer == from && c.sid == sid) {
                    let c = self.ctl.take().unwrap();
                    self.notice = format!("{} stopped remote control.", c.name);
                    self.dirty = true;
                }
                if self.live.as_ref().is_some_and(|l| l.gate.peer == from && l.gate.sid == sid) {
                    self.end_live(v, "");
                }
            }
            _ => {}
        }
    }

    fn on_ask(&mut self, from: u16, m: &Value, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        let Some(sid) = m["sid"].as_str().filter(|s| s.len() <= 32) else { return };
        let no = |why: &str| {
            v.direct(from, &json!({ "k": "rc.answer", "sid": sid, "ok": false, "why": why }));
        };
        let Some(name) = v.member_name(from) else { return };
        if !SUPPORTED {
            return no("os");
        }
        if !self.config.allow {
            return no("off");
        }
        if self.live.is_some() || self.incoming.as_ref().is_some_and(|i| i.from != from) {
            return no("busy");
        }
        if self.said_no.get(&from).is_some_and(|t| t.elapsed() < QUIET_AFTER_NO) {
            return no("wait");
        }
        match v.native_source() {
            Some(s) if s.starts_with("screen:") => {}
            Some(_) => return no("window"),
            None if v.sharing_any() => return no("web"),
            None => return no("noshare"),
        }
        let Some(inc) = Incoming::from_msg(from, name, m) else { return };
        self.incoming = Some(inc);
        self.dirty = true;
        // A fresh popup each time (the same person asking again gets new boxes).
        self.close(Kind::Ask);
        self.open(Kind::Ask, v, target, ctx);
    }

    // ------------------------------------------------- from our windows

    /// A message from one of the request, glow or pill windows.
    pub fn on_window(&mut self, msg: &Value, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        match msg["cmd"].as_str().unwrap_or("") {
            "ready" => {
                let kind = match msg["kind"].as_str() {
                    Some("ask") => Kind::Ask,
                    Some("glow") => Kind::Glow,
                    Some("pill") => Kind::Pill,
                    _ => return,
                };
                if let Some(w) = self.wins.iter_mut().find(|w| w.kind == kind) {
                    w.ready = true;
                }
                self.refresh_windows();
            }
            "code" => self.on_code(msg["code"].as_str().unwrap_or(""), v, target, ctx),
            "decline" => {
                if let Some(i) = self.incoming.take() {
                    v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": "declined" }));
                    self.said_no.insert(i.from, Instant::now());
                }
                self.close(Kind::Ask);
                self.dirty = true;
            }
            "permission" => sys::ask_permission(),
            "stop" => self.end_live(v, ""),
            _ => {}
        }
    }

    fn on_code(&mut self, typed: &str, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        let me = v.me();
        let Some(inc) = self.incoming.as_mut() else { return };
        // macOS: nothing can be clicked or typed for them until Portside is
        // allowed to; that doesn't use up a try.
        if !sys::can_inject() {
            inc.error = "Portside needs permission to control this Mac first. Allow it in System Settings, then press Allow again.".into();
            sys::ask_permission();
            self.refresh_windows();
            return;
        }
        match inc.check(typed, me) {
            Check::Right => {}
            Check::Wrong(left) => {
                inc.error = format!("That code isn't right. {left} {} left.", if left == 1 { "try" } else { "tries" });
                let (from, sid) = (inc.from, inc.sid.clone());
                v.direct(from, &json!({ "k": "rc.tries", "sid": sid, "left": left }));
                self.refresh_windows();
                return;
            }
            Check::Out => {
                let i = self.incoming.take().unwrap();
                v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": "wrong" }));
                self.said_no.insert(i.from, Instant::now());
                self.close(Kind::Ask);
                self.dirty = true;
                return;
            }
        }
        let i = self.incoming.take().unwrap();
        self.close(Kind::Ask);
        self.dirty = true;
        let fail = |why: &str| {
            v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": why }));
        };
        let Some(source) = v.native_source().filter(|s| s.starts_with("screen:")).map(str::to_string) else { return fail("noshare") };
        let Some(screen) = sys::screen(&source) else { return fail("failed") };
        let proxy = self.proxy.clone();
        HALT.store(false, Ordering::SeqCst);
        let stop = match sys::StopWatch::start(self.config.stop_keys.clone(), Box::new(move || {
            // Typing and clicking stop this instant, on the keyboard watcher's
            // own thread, even if the app is busy; the rest follows.
            HALT.store(true, Ordering::SeqCst);
            let _ = proxy.send_event(UserEvent::RemoteStop);
        })) {
            Ok(s) => s,
            // No way to stop it from the keyboard: it doesn't start.
            Err(e) => {
                self.notice = format!("Remote control couldn't start: {e}");
                return fail("failed");
            }
        };
        let inj = sys::Injector::new(screen);
        v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": true }));
        self.live = Some(Live { gate: Gate::new(i.from, i.sid), name: i.name, source, inj, _stop: stop });
        self.open(Kind::Glow, v, target, ctx);
        self.open(Kind::Pill, v, target, ctx);
    }

    /// The stop shortcut was pressed on this computer's own keyboard.
    pub fn on_stop_key(&mut self, v: &Voip) {
        self.end_live(v, "");
    }

    /// Ends someone's control of this computer: their held keys and buttons
    /// are let go, the shortcut stops being watched, the glow goes.
    fn end_live(&mut self, v: &Voip, _why: &str) {
        let Some(mut l) = self.live.take() else { return };
        l.inj.release_all();
        v.direct(l.gate.peer, &json!({ "k": "rc.stop", "sid": l.gate.sid }));
        drop(l);
        self.close(Kind::Glow);
        self.close(Kind::Pill);
        self.dirty = true;
    }

    // ------------------------------------------------- upkeep

    /// After anything changed in the room: what no longer holds ends.
    pub fn check(&mut self, v: &Voip) {
        let live_room = v.is_live();
        let live_gone = self.live.as_ref().is_some_and(|l| !live_room || v.member_name(l.gate.peer).is_none() || v.native_source() != Some(l.source.as_str()));
        if live_gone {
            self.end_live(v, "");
        }
        let sharing_screen = v.native_source().is_some_and(|s| s.starts_with("screen:"));
        if let Some(from) = self.incoming.as_ref().map(|i| i.from) {
            if !live_room || v.member_name(from).is_none() || !sharing_screen {
                if let Some(i) = self.incoming.take() {
                    v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": "noshare" }));
                }
                self.close(Kind::Ask);
                self.dirty = true;
            }
        }
        if let Some(peer) = self.ctl.as_ref().map(|c| c.peer) {
            if !live_room || v.member_name(peer).is_none() || !v.watching().contains(&peer) {
                let c = self.ctl.take().unwrap();
                v.direct(c.peer, &json!({ "k": "rc.stop", "sid": c.sid }));
                if live_room && v.member_name(c.peer).is_some() && !v.member_sharing(c.peer) {
                    self.notice = format!("{} stopped sharing, so remote control ended.", c.name);
                }
                self.dirty = true;
            }
        }
        if let Some(peer) = self.ask.as_ref().map(|a| a.peer) {
            if !live_room || v.member_name(peer).is_none() {
                self.ask = None;
                self.dirty = true;
            }
        }
        if !live_room && !self.notice.is_empty() {
            self.notice.clear();
            self.dirty = true;
        }
    }

    /// Once a second: timeouts, and our heartbeat while we control someone.
    pub fn tick(&mut self, v: &Voip) {
        if let Some(c) = self.ctl.as_mut() {
            c.seq += 1;
            v.direct(c.peer, &json!({ "k": "rc.hb", "sid": c.sid, "seq": c.seq }));
        }
        if self.live.as_ref().is_some_and(|l| l.gate.quiet()) {
            self.end_live(v, "");
        }
        if self.incoming.as_ref().is_some_and(Incoming::expired) {
            let i = self.incoming.take().unwrap();
            v.direct(i.from, &json!({ "k": "rc.answer", "sid": i.sid, "ok": false, "why": "expired" }));
            self.close(Kind::Ask);
            self.dirty = true;
        }
        if let Some(a) = &self.ask {
            if a.at.elapsed() > ANSWER_WAIT {
                self.notice = format!("No answer from {}. They may need to update Portside.", a.name);
                self.ask = None;
            }
            // The countdown on the page.
            self.dirty = true;
        }
        self.said_no.retain(|_, t| t.elapsed() < QUIET_AFTER_NO);
        self.refresh_windows();
    }

    /// Before quitting: nobody keeps control of a closing app.
    pub fn shutdown(&mut self, v: &Voip) {
        self.end_live(v, "");
        if let Some(c) = self.ctl.take() {
            v.direct(c.peer, &json!({ "k": "rc.stop", "sid": c.sid }));
        }
    }

    // ------------------------------------------------- windows

    fn window_state(&self, kind: Kind) -> Value {
        match kind {
            Kind::Ask => match &self.incoming {
                Some(i) => json!({
                    "kind": "ask", "name": i.name, "error": i.error, "tries": i.tries_left,
                    "left": ASK_FOR.saturating_sub(i.at.elapsed()).as_secs(),
                    "mac": MAC, "permission": sys::can_inject(), "stop": self.config.stop_label(),
                }),
                None => json!({ "kind": "ask" }),
            },
            Kind::Glow => json!({ "kind": "glow" }),
            Kind::Pill => json!({
                "kind": "pill",
                "name": self.live.as_ref().map(|l| l.name.clone()).unwrap_or_default(),
                "stop": self.config.stop_label(),
            }),
        }
    }

    fn refresh_windows(&mut self) {
        // The glow strips show nothing that changes.
        let states: Vec<(usize, Value)> = self.wins.iter().enumerate().filter(|(_, w)| w.ready && w.kind != Kind::Glow).map(|(i, w)| (i, self.window_state(w.kind))).collect();
        for (i, s) in states {
            let _ = self.wins[i].webview.evaluate_script(&format!("window.onHost && window.onHost({s})"));
        }
    }

    fn close(&mut self, kind: Kind) {
        self.wins.retain(|w| w.kind != kind);
    }

    /// Opens one of our windows on the shared screen (or brings it up again).
    fn open(&mut self, kind: Kind, v: &Voip, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) {
        if let Some(w) = self.wins.iter().find(|w| w.kind == kind) {
            if kind == Kind::Ask {
                w.window.set_visible(true);
                w.window.set_minimized(false);
                w.window.set_focus();
            }
            return;
        }
        let screen = v.native_source().and_then(sys::screen);
        let Some(mon) = monitor_of(target, screen) else { return };
        // The glow is four thin strips along the edges, not one window over the
        // whole screen: nothing covers the middle (where the clicks go), and
        // there's far less for the window system to draw and keep out of the share.
        let edges: &[Edge] = if kind == Kind::Glow { &[Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] } else { &[Edge::None] };
        for &edge in edges {
            match build(kind, edge, &mon, &self.proxy, target, ctx) {
                Ok(w) => self.wins.push(w),
                Err(e) => {
                    self.notice = format!("Portside couldn't open its remote control window: {e}");
                    self.dirty = true;
                    return;
                }
            }
        }
    }
}

/// Which edge of the screen a strip of the glow runs along.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Edge {
    None,
    Top,
    Bottom,
    Left,
    Right,
}

impl Edge {
    fn name(self) -> &'static str {
        match self {
            Edge::None => "",
            Edge::Top => "top",
            Edge::Bottom => "bottom",
            Edge::Left => "left",
            Edge::Right => "right",
        }
    }
}

/// How far the glow reaches in from each edge (logical pixels).
const GLOW_DEPTH: f64 = 44.0;

fn build(kind: Kind, edge: Edge, mon: &MonitorHandle, proxy: &EventLoopProxy<UserEvent>, target: &EventLoopWindowTarget<UserEvent>, ctx: &mut WebContext) -> Result<Win, String> {
    let scale = mon.scale_factor();
    let (mpos, msize) = (mon.position(), mon.size());
    let (mw, mh) = (msize.width as f64 / scale, msize.height as f64 / scale);
    let depth = GLOW_DEPTH.min(mw / 4.0).min(mh / 4.0);
    // Size (logical) and where on the monitor. The side strips run the full
    // height; the top and bottom ones fit between them.
    let (w, h) = match (kind, edge) {
        (Kind::Ask, _) => (440.0, 420.0),
        (Kind::Pill, _) => (700.0, 64.0),
        (Kind::Glow, Edge::Left | Edge::Right) => (depth, mh),
        (Kind::Glow, _) => (mw - 2.0 * depth, depth),
    };
    let (pw, ph) = ((w * scale) as i32, (h * scale) as i32);
    let pd = (depth * scale) as i32;
    let pos = match (kind, edge) {
        (Kind::Ask, _) => PhysicalPosition::new(mpos.x + (msize.width as i32 - pw) / 2, mpos.y + (msize.height as i32 - ph) / 2),
        (Kind::Pill, _) => PhysicalPosition::new(mpos.x + (msize.width as i32 - pw) / 2, mpos.y + msize.height as i32 - ph - (56.0 * scale) as i32),
        (Kind::Glow, Edge::Left) => mpos,
        (Kind::Glow, Edge::Right) => PhysicalPosition::new(mpos.x + msize.width as i32 - pw, mpos.y),
        (Kind::Glow, Edge::Bottom) => PhysicalPosition::new(mpos.x + pd, mpos.y + msize.height as i32 - ph),
        (Kind::Glow, _) => PhysicalPosition::new(mpos.x + pd, mpos.y),
    };
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut b = WindowBuilder::new()
        .with_title(match kind {
            Kind::Ask => "Portside: remote control request",
            _ => "Portside: remote control",
        })
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top(true)
        .with_resizable(false)
        .with_focused(kind == Kind::Ask)
        .with_focusable(kind == Kind::Ask)
        .with_visible_on_all_workspaces(true)
        .with_inner_size(LogicalSize::new(w, h))
        .with_position(pos)
        .with_visible(false);
    #[cfg(windows)]
    {
        use tao::platform::windows::WindowBuilderExtWindows;
        b = b.with_skip_taskbar(kind != Kind::Ask).with_undecorated_shadow(false);
    }
    let window = b.build(target).map_err(|e| e.to_string())?;
    if kind == Kind::Glow {
        let _ = window.set_ignore_cursor_events(true);
    }
    crate::overlay::platform::prepare(&window);
    // Never in a screen share: the person controlling doesn't see any of this.
    crate::overlay::platform::hide_from_capture(&window, true);

    let proxy = proxy.clone();
    let page = REMOTE_HTML.replace("{{KIND}}", kind.name()).replace("{{EDGE}}", edge.name());
    let webview = WebViewBuilder::new_with_web_context(ctx)
        .with_custom_protocol("kcr".into(), move |_id, _req| {
            wry::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(std::borrow::Cow::Owned(page.as_bytes().to_vec()))
                .unwrap()
        })
        .with_url("kcr://localhost/")
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| {
            let _ = proxy.send_event(UserEvent::RemoteIpc(req.into_body()));
        })
        .build(&window)
        .map_err(|e| e.to_string())?;
    window.set_visible(true);
    if kind == Kind::Ask {
        window.set_focus();
        let _ = webview.focus();
        window.request_user_attention(Some(tao::window::UserAttentionType::Critical));
    }
    Ok(Win { kind, window, webview, ready: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_four_digits() {
        for _ in 0..200 {
            let c = random_code();
            assert_eq!(c.len(), 4);
            assert!(c.chars().all(|d| d.is_ascii_digit()));
        }
    }

    #[test]
    fn only_the_right_code_from_the_right_people_lets_them_in() {
        let (ask, msg) = Ask::new(3, 7, "Alex".into());
        assert!(!msg.to_string().contains(&format!("\"{}\"", ask.code)), "the code itself never travels");
        let mut inc = Incoming::from_msg(3, "Alex".into(), &msg).unwrap();
        // Typed on a different member's PC (or for a different asker), it doesn't match.
        let mut other = Incoming::from_msg(4, "Sam".into(), &msg).unwrap();
        assert_ne!(other.check(&ask.code, 7), Check::Right);
        assert_ne!(Incoming::from_msg(3, "Alex".into(), &msg).unwrap().check(&ask.code, 8), Check::Right);
        let wrong = if ask.code == "0000" { "1111" } else { "0000" };
        assert_eq!(inc.check(wrong, 7), Check::Wrong(2));
        assert_eq!(inc.check("12", 7), Check::Wrong(1));
        assert_eq!(inc.check(&format!(" {} ", ask.code), 7), Check::Right, "spaces don't matter");
        assert_eq!(inc.check(wrong, 7), Check::Out, "the third wrong try ends it");
    }

    #[test]
    fn bad_asks_are_ignored() {
        assert!(Incoming::from_msg(1, "x".into(), &json!({ "k": "rc.ask" })).is_none());
        assert!(Incoming::from_msg(1, "x".into(), &json!({ "sid": b64(&[1; 16]), "salt": b64(&[1; 8]), "hash": b64(&[0; 32]) })).is_none());
        assert!(Incoming::from_msg(1, "x".into(), &json!({ "sid": b64(&[1; 16]), "salt": b64(&[1; 16]), "hash": b64(&[0; 31]) })).is_none());
    }

    #[test]
    fn the_gate_takes_only_the_session_in_order() {
        let mut g = Gate::new(5, "abc".into());
        assert!(!g.accept(6, &json!({ "sid": "abc", "seq": 1 })), "someone else");
        assert!(!g.accept(5, &json!({ "sid": "abd", "seq": 1 })), "another session");
        assert!(g.accept(5, &json!({ "sid": "abc", "seq": 1 })));
        assert!(!g.accept(5, &json!({ "sid": "abc", "seq": 1 })), "a replay");
        assert!(g.accept(5, &json!({ "sid": "abc", "seq": 9 })));
        assert!(!g.accept(5, &json!({ "sid": "abc", "seq": 4 })), "an old one");
        assert!(!g.quiet());
    }

    #[test]
    fn input_is_checked_and_kept_on_the_screen() {
        assert_eq!(parse_input(&json!({ "t": "m", "x": 0.5, "y": 2.0 })), Some(Input::Move { x: 0.5, y: 1.0 }));
        assert_eq!(parse_input(&json!({ "t": "b", "b": 3, "d": true, "x": 0, "y": 0 })), None);
        assert_eq!(parse_input(&json!({ "t": "k", "c": "KeyC", "d": true })), Some(Input::Key { code: "KeyC", down: true }));
        assert_eq!(parse_input(&json!({ "t": "k", "c": "Power", "d": true })), None);
        assert_eq!(parse_input(&json!({ "t": "w", "dy": 1e9 })), Some(Input::Wheel { dx: 0.0, dy: 2000.0 }));
        assert_eq!(parse_input(&json!({ "t": "x" })), None);
        let s = Screen { x: -1920.0, y: 0.0, w: 1920.0, h: 1080.0 };
        assert_eq!(s.at(0.0, 0.0), (-1920.0, 0.0));
        assert_eq!(s.at(1.0, 1.0), (-1.0, 1079.0));
        assert_eq!(s.at(-5.0, 9.0), (-1920.0, 1079.0));
    }

    #[test]
    fn settings_merge_safely() {
        let mut c = Config::default();
        assert!(c.allow);
        assert_eq!(c.stop_label(), if MAC { "Control + C" } else { "Ctrl + C" });
        assert!(c.merge(&json!({ "stopKeys": ["ControlLeft", "ShiftLeft", "KeyY"] })).is_ok());
        assert_eq!(c.stop_keys, vec!["Ctrl", "Shift", "KeyY"]);
        assert!(c.merge(&json!({ "stopKeys": ["ShiftLeft"] })).is_err());
        assert_eq!(c.stop_keys, vec!["Ctrl", "Shift", "KeyY"], "a bad one keeps the old");
        c.merge(&json!({ "allow": false, "swapOnDisk": true })).unwrap();
        assert!(!c.allow && c.swap_on_disk);
        let back: Config = serde_json::from_value(json!(c)).unwrap();
        assert_eq!(back, c);
        let broken: Config = serde_json::from_value(json!({ "stopKeys": ["Nope"] })).unwrap();
        assert_eq!(broken.checked().stop_keys, Config::default().stop_keys);
    }
}
