//! Saved rooms that find each other (0.20.9).
//!
//! Each person who saved a hub hosts that hub's saved rooms at their own
//! fixed address (see `hub::rooms`), and everyone's address is in the hub's
//! address book. So:
//!
//! - **Open** looks at everyone's address at once ([`find`]) and joins the
//!   first copy of the room that answers. If nobody has answered within
//!   [`find::OPEN_WAIT`], our own copy opens, and the looks go on.
//! - **Two copies open at once join up**: while we host a saved room we
//!   look now and then for another open copy. The copy at the lower address
//!   stays, whoever is in which (so both sides agree, and it never flips as
//!   people come and go). The other copy's host tells everyone in it where
//!   to go ("moved"), and they all follow, back into the voice channel of
//!   the same name, muted or deafened as they were. If anyone is talking in
//!   voice, the move waits for a quiet moment (nobody has talked for
//!   [`QUIET`], at most [`QUIET_MAX`]), with a banner and Move now.
//! - **The host leaves or drops**: whoever is next in line (the lowest
//!   member number left) opens their copy straight away, and everyone else
//!   looks for it, opening their own only if nobody has one open within
//!   [`find::FOLLOW_WAIT`] (copies opened at once then join up as above).
//!
//! A screen share stops in a move, and has to be started again.

use super::find::{self, Finding, Peeked, Why};
use super::*;
use crate::hub::RoomAddr;
use crate::roomhist::{Opened, SavedRoom};

/// A move waits until nobody has talked in voice for this long...
pub const QUIET: Duration = Duration::from_secs(30);
/// ...but no longer than this.
pub const QUIET_MAX: Duration = Duration::from_secs(600);
/// How long someone new to the room shows as "Connecting" before it says
/// they're having trouble.
pub const CONNECTING_SLOW: Duration = Duration::from_secs(45);
/// People who left a temporary room, remembered while it's open.
const MAX_OFFLINE: usize = 64;

#[derive(Default)]
pub struct Moves {
    /// Our fixed room address, while we host a saved room at it.
    pub(super) fixed: Option<String>,
    pub(super) find: Option<Finding>,
    pub(super) find_no: u64,
    /// While we host a saved room: when we next look for another open copy,
    /// and how many looks so far.
    pub(super) watch: Option<(Instant, u32)>,
    /// Our copy is joining another one, at a quiet moment.
    pub(super) moving: Option<Moving>,
    /// Once we're in the room we moved to: the voice channel to go back
    /// into, and (if we hosted the copy that moved) its channels, so ones
    /// made while the copies were apart are added.
    pub(super) after: Option<After>,
    pub(super) last_talk: Option<Instant>,
    /// The host of the room we're in is moving it at the next quiet moment
    /// (their name).
    pub(super) note: Option<String>,
    /// When each member was first in the member list.
    pub(super) first_seen: HashMap<u16, Instant>,
    /// Temporary rooms: who left, and when (only in memory, while open).
    pub(super) offline: Vec<(String, u64)>,
    /// The last member list: (id, host?) for who's next in line.
    pub(super) last_members: Vec<(u16, bool)>,
    /// And everyone's name in it, by id.
    pub(super) names: HashMap<u16, String>,
}

pub(super) struct Moving {
    code: String,
    host: String,
    since: Instant,
}

pub(super) struct After {
    voice: Option<String>,
    chans: Option<SavedRoom>,
}

impl Moves {
    /// A room ended or we left it: what belonged to it goes (a search, and
    /// what's being moved, stay).
    pub(super) fn reset(&mut self) {
        self.fixed = None;
        self.watch = None;
        self.moving = None;
        self.note = None;
        self.last_talk = None;
        self.first_seen.clear();
        self.offline.clear();
        self.last_members.clear();
        self.names.clear();
    }
}

impl Voip {
    /// Opens a saved room, its copy on this PC unlocked: joins whoever has
    /// it open, or opens ours. Returns what to say.
    pub fn open_saved(&mut self, o: Opened, name: &str, proxy: &EventLoopProxy<UserEvent>) -> (String, &'static str) {
        let room = o.room().clone();
        if self.saved_room().is_some_and(|(r, _)| r == room.id) {
            self.hist.on_opened(o);
            return (String::new(), "");
        }
        self.mv.find = None;
        if self.is_on() {
            self.leave();
        }
        self.proxy = Some(proxy.clone());
        self.my_name = name.to_string();
        let targets = self.hist.hub_ctx(&room.hub).map(|c| c.rooms.clone()).unwrap_or_default();
        if targets.is_empty() {
            self.host_saved_now(room, Some(o));
            return ("Opening the saved room…".into(), "busy");
        }
        let what = format!("Looking for whoever has {} open…", room.name);
        self.start_find(Why::Open, room, targets, Some(find::OPEN_WAIT), Some(o), None);
        (what, "busy")
    }

    fn start_find(&mut self, why: Why, room: SavedRoom, targets: Vec<RoomAddr>, wait: Option<Duration>, opened: Option<Opened>, voice: Option<String>) {
        let Some(proxy) = self.proxy.clone() else { return };
        self.mv.find_no += 1;
        let no = self.mv.find_no;
        let stop = Arc::new(crate::hub::Stop::default());
        let left = targets.len();
        find::look(targets, no, stop.clone(), &proxy);
        self.mv.find = Some(Finding { room, why, no, started: Instant::now(), wait, left, stop, opened, voice });
    }

    /// Cancel on the page: stop looking (our copy is locked again).
    pub fn cancel_find(&mut self) {
        if self.mv.find.as_ref().is_some_and(|f| f.why != Why::Watch) {
            self.mv.find = None;
        }
    }

    /// Opens our copy of a saved room on this PC, at our fixed address in
    /// its hub if we have one.
    fn host_saved_now(&mut self, mut room: SavedRoom, opened: Option<Opened>) {
        let Some(proxy) = self.proxy.clone() else { return };
        // A fresh copy (its password was forgotten) whose owner nobody told
        // us: it's ours now.
        if room.owner.is_empty() {
            room.owner = self.hist.key_for(&room.hub).unwrap_or_default();
        }
        let fixed = self.hist.hub_ctx(&room.hub).and_then(|c| c.mine.clone());
        let name = self.my_name.clone();
        self.host_with(Some(&room), &room.name.clone(), &name, fixed, &proxy);
        if let Some(o) = opened {
            if self.is_on() {
                self.hist.on_opened(o);
            }
        }
        self.mv.watch = Some((Instant::now() + find::look_after(0), 0));
    }

    /// Joins another copy of the room we're keeping, our copy staying
    /// unlocked.
    fn join_copy(&mut self, code: &str, opened: Option<Opened>, after: Option<After>) {
        let Some(proxy) = self.proxy.clone() else { return };
        let name = self.my_name.clone();
        self.join(code, &name, &proxy);
        if let Some(o) = opened {
            if self.is_on() {
                self.hist.on_opened(o);
            }
        }
        self.mv.after = after;
    }

    /// The voice channel we're in, by name (to go back into it elsewhere).
    fn voice_name(&self) -> Option<String> {
        if !self.in_voice {
            return None;
        }
        self.channels.iter().find(|c| c["id"].as_u64() == Some(self.channel as u64)).and_then(|c| c["name"].as_str()).map(str::to_string).or_else(|| Some("General".into()))
    }

    /// A look at someone's room address answered (or didn't).
    pub fn on_peek(&mut self, no: u64, addr: RoomAddr, r: Result<Peeked, String>) -> Option<(String, &'static str)> {
        let f = self.mv.find.as_mut().filter(|f| f.no == no)?;
        f.left = f.left.saturating_sub(1);
        let hit = r.ok().filter(|p| p.room == f.room.id && p.hub == f.room.hub);
        match (f.why, hit) {
            (Why::Open | Why::Follow, Some(p)) => {
                let mut f = self.mv.find.take()?;
                let host = if p.host.is_empty() { addr.name.clone() } else { p.host.clone() };
                let after = f.voice.take().map(|v| After { voice: Some(v), chans: None });
                self.join_copy(&addr.code, f.opened.take(), after);
                Some((format!("{host} has it open: joining…"), "busy"))
            }
            (Why::Open | Why::Follow, None) if f.left == 0 => {
                // Nobody has it open: ours opens now.
                let mut f = self.mv.find.take()?;
                let (room, opened) = (f.room.clone(), f.opened.take());
                self.host_saved_now(room, opened);
                Some(("Nobody else has it open: opening yours.".into(), "busy"))
            }
            (Why::Watch, Some(p)) => {
                let theirs = addr.code.clone();
                let wins = self.mv.fixed.as_deref().is_none_or(|mine| find::theirs_wins(mine, &theirs));
                if f.left == 0 {
                    self.mv.find = None;
                }
                if wins && self.is_hosting() && self.saved_room().is_some_and(|(id, _)| id == p.room) {
                    let host = if p.host.is_empty() { addr.name } else { p.host };
                    return self.begin_move(theirs, host);
                }
                None
            }
            (_, None) => {
                if f.left == 0 && f.why == Why::Watch {
                    self.mv.find = None;
                }
                None
            }
        }
    }

    /// Another copy of the room we host is where everyone should be: move
    /// there now, or at the next quiet moment if anyone is in voice.
    fn begin_move(&mut self, code: String, host: String) -> Option<(String, &'static str)> {
        if self.mv.moving.is_some() {
            return None;
        }
        let anyone_in_voice = self.members.iter().any(|m| m["voice"] == true);
        if !anyone_in_voice {
            return Some(self.do_move(&code, &host));
        }
        if let Some(srv) = &self.server {
            srv.send_moving(&host, true);
        }
        self.mv.moving = Some(Moving { code, host: host.clone(), since: Instant::now() });
        Some((format!("{host} has this saved room open too. Everyone here moves there at the next quiet moment in voice."), "busy"))
    }

    /// Move now (the banner's button, for the host).
    pub fn move_now(&mut self) -> Option<(String, &'static str)> {
        let m = self.mv.moving.take()?;
        Some(self.do_move(&m.code, &m.host))
    }

    /// Our copy joins the other one: everyone here is told where to go,
    /// our copy stays up a moment so they hear it, and we go too.
    fn do_move(&mut self, code: &str, host: &str) -> (String, &'static str) {
        self.mv.moving = None;
        let (server, proc, media) = (self.server.take(), self.proc.take(), self.media_proc.take());
        if let Some(s) = &server {
            s.send_moved(code, host);
        }
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2000));
            drop(server);
            drop(proc);
            drop(media);
        });
        let others = self.members.len().saturating_sub(1);
        let after = After { voice: self.voice_name(), chans: self.hist.details() };
        let opened = self.hist.take_opened();
        self.join_copy(code, opened, Some(after));
        let with = match others {
            0 => String::new(),
            1 => ", and so did the one person in yours".into(),
            n => format!(", and so did the {n} people in yours"),
        };
        self.room_notice = format!("{host} had this saved room open too: you moved there{with}.");
        (self.room_notice.clone(), "ok")
    }

    /// The host of the room we're in says it moved to another copy at
    /// `code`: follow, if it's an address in the room's hub.
    pub(super) fn on_moved(&mut self, code: &str, host: &str) {
        let Some((_, hub)) = self.saved_room() else { return };
        let known = self.hist.hub_ctx(&hub).is_some_and(|c| c.rooms.iter().any(|r| r.code == code) || c.mine.as_ref().is_some_and(|m| m.2 == code));
        if !known || !self.hist.is_open() {
            return;
        }
        let host = server::clean(host, 32);
        let after = After { voice: self.voice_name(), chans: None };
        let opened = self.hist.take_opened();
        self.join_copy(code, opened, Some(after));
        self.room_notice = format!("This saved room moved to {host}'s copy (two copies were open), and you came along.");
    }

    /// The room ended while we were in it (not because we left): if it's a
    /// saved room kept on this PC, it carries on. Whoever is next in line
    /// opens their copy; everyone else looks for it.
    pub(super) fn plan_follow(&mut self) -> Option<(SavedRoom, Option<Opened>, bool, Option<String>)> {
        if self.mode != Mode::Joined || self.st != "live" || !self.hist.is_open() {
            return None;
        }
        let room = self.hist.details()?;
        self.hist.hub_ctx(&room.hub)?;
        let next = self.mv.last_members.iter().filter(|(_, host)| !host).map(|(id, _)| *id).min() == Some(self.me);
        let voice = self.voice_name();
        Some((room, self.hist.take_opened(), next, voice))
    }

    pub(super) fn follow(&mut self, room: SavedRoom, opened: Option<Opened>, next: bool, voice: Option<String>) {
        let targets = self.hist.hub_ctx(&room.hub).map(|c| c.rooms.clone()).unwrap_or_default();
        if next || targets.is_empty() {
            self.host_saved_now(room, opened);
            self.mv.after = voice.map(|v| After { voice: Some(v), chans: None });
            self.room_notice = "The host left, so this saved room carries on here, on your PC.".into();
        } else {
            self.notice = "The host left. Looking for where the room carries on…".into();
            self.start_find(Why::Follow, room, targets, Some(find::FOLLOW_WAIT), opened, voice);
        }
    }

    /// Every second: open our copy if nobody answered in time, look for
    /// other open copies while we host, and move at a quiet moment.
    pub(super) fn mv_tick(&mut self) -> bool {
        let now = Instant::now();
        if !self.speaking.is_empty() {
            self.mv.last_talk = Some(now);
        }
        let mut changed = false;
        // Nobody answered in time: ours opens (the looks go on, and if one
        // finds another open copy the two join up).
        let due = self.mv.find.as_ref().is_some_and(|f| f.why != Why::Watch && f.wait.is_some_and(|w| f.started.elapsed() >= w));
        if due {
            if let Some(f) = self.mv.find.as_mut() {
                f.why = Why::Watch;
                let (room, opened, voice) = (f.room.clone(), f.opened.take(), f.voice.take());
                self.host_saved_now(room, opened);
                self.mv.after = voice.map(|v| After { voice: Some(v), chans: None });
                changed = true;
            }
        }
        // While we host a saved room: is another copy open too?
        if self.is_hosting() && self.is_live() && self.mv.find.is_none() {
            if let (Some((t, n)), Some((_, hub))) = (self.mv.watch, self.saved_room()) {
                if now >= t {
                    self.mv.watch = Some((now + find::look_after(n + 1), n + 1));
                    let targets = self.hist.hub_ctx(&hub).map(|c| c.rooms.clone()).unwrap_or_default();
                    if let (false, Some(room)) = (targets.is_empty(), self.hist.details()) {
                        self.start_find(Why::Watch, room, targets, None, None, None);
                    }
                }
            }
        }
        // A move waiting for a quiet moment.
        if let Some(m) = &self.mv.moving {
            let in_voice = self.members.iter().any(|m| m["voice"] == true);
            let quiet = self.mv.last_talk.is_none_or(|t| t.elapsed() >= QUIET);
            if !in_voice || (quiet && m.since.elapsed() >= Duration::from_secs(3)) || m.since.elapsed() >= QUIET_MAX {
                let (code, host) = (m.code.clone(), m.host.clone());
                self.do_move(&code, &host);
                changed = true;
            }
        }
        changed
    }

    /// The member list came: who's new, who left, and (after a move) back
    /// into voice and channels made while apart.
    pub(super) fn on_members(&mut self) {
        let now = Instant::now();
        let ids: Vec<u16> = self.members.iter().filter_map(|m| m["id"].as_u64()).map(|i| i as u16).collect();
        if !self.hist.keeping() {
            let now_s = crate::hubstore::now();
            for (id, _) in self.mv.last_members.iter().filter(|(id, _)| !ids.contains(id)) {
                if let Some(name) = self.mv.names.get(id) {
                    self.mv.offline.retain(|(n, _)| n != name);
                    self.mv.offline.insert(0, (name.clone(), now_s));
                }
            }
            self.mv.offline.truncate(MAX_OFFLINE);
            let here: Vec<String> = self.members.iter().filter_map(|m| m["name"].as_str().map(str::to_string)).collect();
            self.mv.offline.retain(|(n, _)| !here.contains(n));
        }
        self.mv.names = self.members.iter().filter_map(|m| Some((m["id"].as_u64()? as u16, m["name"].as_str()?.to_string()))).collect();
        self.mv.first_seen.retain(|id, _| ids.contains(id));
        for id in &ids {
            self.mv.first_seen.entry(*id).or_insert(now);
        }
        self.mv.last_members = self.members.iter().filter_map(|m| Some((m["id"].as_u64()? as u16, m["host"] == true))).collect();
        if let Some(a) = self.mv.after.take() {
            if let Some(ch) = a.voice {
                let id = self.channels.iter().find(|c| c["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&ch))).and_then(|c| c["id"].as_u64()).unwrap_or(server::GENERAL as u64);
                if let Some(p) = self.proxy.clone() {
                    self.voice(true, Some(id as u16), &p);
                }
            }
            if let (Some(d), Some(c)) = (a.chans, &self.conn) {
                let text: Vec<Value> = d.chans.iter().map(|c| json!({ "uid": c.uid, "name": c.name, "topic": c.topic, "ttl": c.ttl })).collect();
                c.send(json!({ "t": "chans.merge", "text": text, "voice": d.voice }));
            }
        }
    }

    /// For the page: a search under way, a move waiting, and each member's
    /// connecting state.
    pub(super) fn moves_json(&self) -> Value {
        let finding = self.mv.find.as_ref().filter(|f| f.why != Why::Watch).map(|f| json!({ "room": f.room.name, "follow": f.why == Why::Follow }));
        let moving = match (&self.mv.moving, &self.mv.note) {
            (Some(m), _) => Some(json!({ "host": m.host, "mine": true })),
            (None, Some(h)) => Some(json!({ "host": h, "mine": false })),
            _ => None,
        };
        let connecting: Vec<Value> = self
            .members
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_u64()? as u16;
                if id == self.me || m["host"] == true {
                    return None;
                }
                let paired = self.conn.as_ref().is_some_and(|c| c.sealing.crypt.paired(id));
                let linked = m["path"].as_str().is_some_and(|p| p != "unknown");
                if paired && linked {
                    return None;
                }
                let slow = self.mv.first_seen.get(&id).is_some_and(|t| t.elapsed() >= CONNECTING_SLOW);
                Some(json!({ "id": id, "slow": slow }))
            })
            .collect();
        let now = crate::hubstore::now();
        // Someone here whose keys are still being checked isn't offline.
        let here: Vec<&str> = self.members.iter().filter_map(|m| m["name"].as_str()).collect();
        let offline: Vec<Value> = if self.hist.keeping() {
            self.hist.offline(&self.members).into_iter().filter(|(n, _)| !here.contains(&n.as_str())).map(|(n, at)| json!({ "name": n, "ago": now.saturating_sub(at) })).collect()
        } else {
            self.mv.offline.iter().map(|(n, at)| json!({ "name": n, "ago": now.saturating_sub(*at) })).collect()
        };
        json!({ "finding": finding, "moving": moving, "connecting": connecting, "offline": offline })
    }
}
