//! Saved rooms that find each other and hand hosting over cleanly.
//!
//! Each person who saved a hub hosts that hub's saved rooms at their own
//! fixed address (see `hub::rooms`), and everyone's address is in the hub's
//! address book. So:
//!
//! - **Open** checks any live offer in the room's hub and looks at everyone's
//!   fixed address at once ([`find`]). The moment an open copy is found, it is
//!   shown to join while any remaining addresses finish scanning — preventing
//!   duplicate rooms. Only once every check finishes with none found does our
//!   own copy open.
//! - **Two copies open at once join up**: while we host a saved room we
//!   watch hub offers and look now and then for another open copy. The copy
//!   at the lower address stays, whoever is in which (so both sides agree,
//!   and it never flips as people come and go). The other copy's host tells
//!   everyone in it where to go ("moved"), and they all follow, back into
//!   the voice channel of the same name, muted or deafened as they were.
//! - **The host leaves or drops**: when the host leaves cleanly, they hand
//!   hosting over to the lowest-numbered eligible member who saved the hub;
//!   on an unexpected drop, eligible members follow the same deterministic
//!   order, so the room carries on cleanly.
//!
//! A screen share stops in a move, and has to be started again.

use super::find::{self, Finding, Hit, Peeked, Why};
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
/// Someone in a saved room who hasn't said a saved-room hello by now hasn't
/// saved its hub.
pub const QUIET_HELLO: Duration = Duration::from_secs(20);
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
    /// The last member list: (id, host?, can_host?) for who's next in line.
    pub(super) last_members: Vec<(u16, bool, bool)>,
    /// And everyone's name in it, by id.
    pub(super) names: HashMap<u16, String>,
    /// Last saved-room hosting address advertised to the current room (`Some(code)`).
    pub(super) reported_saved_addr: Option<Option<String>>,
    /// Handover join in progress: falls back to search/takeover if unreachable.
    /// Not cleared in `Moves::reset()` because `join_copy` resets the old session.
    pub(super) following: Option<Following>,
}

pub(super) struct Following {
    pub(super) room: SavedRoom,
    pub(super) voice: Option<String>,
    pub(super) since: Instant,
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
    /// what's being moved or followed, stay).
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
        self.reported_saved_addr = None;
    }
}

impl Voip {
    /// Opens a brand-new saved room immediately as host (no peers can have it open yet).
    pub fn host_new_saved(&mut self, o: Opened, name: &str, proxy: &EventLoopProxy<UserEvent>) -> (String, &'static str) {
        let room = o.room().clone();
        self.mv.find = None;
        self.mv.following = None;
        if self.is_on() {
            self.leave();
        }
        self.proxy = Some(proxy.clone());
        self.my_name = name.to_string();
        self.host_saved_now(room, Some(o));
        ("Opening the saved room…".into(), "busy")
    }

    /// Opens an existing saved room, its copy on this PC unlocked: checks live
    /// hub offers and everyone's fixed room addresses first, showing any open
    /// copy as soon as it is found while the rest finish scanning. Only opens
    /// our own copy if no open copy exists.
    pub fn open_saved(
        &mut self,
        o: Opened,
        hub_offers: Vec<(String, String)>,
        name: &str,
        proxy: &EventLoopProxy<UserEvent>,
    ) -> (String, &'static str) {
        let room = o.room().clone();
        if self.saved_room().is_some_and(|(r, _)| r == room.id) {
            self.hist.on_opened(o);
            return (String::new(), "");
        }
        self.mv.find = None;
        self.mv.following = None;
        if self.is_on() {
            self.leave();
        }
        self.proxy = Some(proxy.clone());
        self.my_name = name.to_string();

        let mut hits: Vec<Hit> = Vec::new();
        for (host, code) in hub_offers {
            if !hits.iter().any(|h| h.code == code) {
                hits.push(Hit { code, host, members: None, from_hub: true });
            }
        }
        let targets: Vec<RoomAddr> = self
            .hist
            .hub_ctx(&room.hub)
            .map(|c| c.rooms.iter().filter(|a| !hits.iter().any(|h| h.code == a.code)).cloned().collect())
            .unwrap_or_default();

        if hits.is_empty() && targets.is_empty() {
            self.host_saved_now(room, Some(o));
            return ("Opening the saved room…".into(), "busy");
        }
        let found_now = !hits.is_empty();
        let name = room.name.clone();
        self.start_find(Why::Open, room, targets, hits, None, Some(o), None);
        if found_now {
            (format!("{name} is already open."), "ok")
        } else {
            (format!("Looking for whoever has {name} open…"), "busy")
        }
    }

    fn start_find(
        &mut self,
        why: Why,
        room: SavedRoom,
        targets: Vec<RoomAddr>,
        hits: Vec<Hit>,
        wait: Option<Duration>,
        opened: Option<Opened>,
        voice: Option<String>,
    ) {
        let Some(proxy) = self.proxy.clone() else { return };
        self.mv.find_no += 1;
        let no = self.mv.find_no;
        let stop = Arc::new(crate::hub::Stop::default());
        let total = targets.len();
        if !targets.is_empty() {
            find::look(targets, no, stop.clone(), &proxy);
        }
        self.mv.find = Some(Finding {
            room,
            why,
            no,
            started: Instant::now(),
            wait,
            total,
            checked: 0,
            left: total,
            hits,
            stop,
            opened,
            voice,
            done: (total == 0).then(Instant::now),
        });
    }

    /// An Open that found copies looks at everyone's address again, keeping
    /// what it shows until each answers: a copy that has closed goes, and if
    /// none is left ours opens, as Open does when nobody has it open.
    fn recheck_open(&mut self) {
        let Some(proxy) = self.proxy.clone() else { return };
        let Some(hub) = self.mv.find.as_ref().map(|f| f.room.hub.clone()) else { return };
        let targets: Vec<RoomAddr> = self.hist.hub_ctx(&hub).map(|c| c.rooms.clone()).unwrap_or_default();
        self.mv.find_no += 1;
        let no = self.mv.find_no;
        let Some(f) = self.mv.find.as_mut() else { return };
        if targets.is_empty() {
            f.done = Some(Instant::now());
            return;
        }
        f.stop.stop();
        let stop = Arc::new(crate::hub::Stop::default());
        f.no = no;
        f.stop = stop.clone();
        f.total = targets.len();
        f.checked = 0;
        f.left = targets.len();
        f.done = None;
        find::look(targets, no, stop, &proxy);
    }

    /// Cancel on the page: stop looking (our copy is locked again).
    pub fn cancel_find(&mut self) {
        if self.mv.find.as_ref().is_some_and(|f| f.why != Why::Watch) {
            self.mv.find = None;
        }
    }

    /// Cancels an active Open/Follow search if it targets `room_id` (used on remove).
    pub fn cancel_find_for(&mut self, room_id: &str) {
        if self.mv.find.as_ref().is_some_and(|f| f.why != Why::Watch && f.room.id == room_id) {
            self.mv.find = None;
        }
    }

    /// Joins an open copy discovered during Open (`voip.findJoin`).
    pub fn join_found(&mut self, code: &str) -> Option<(String, &'static str)> {
        let hit = self
            .mv
            .find
            .as_ref()
            .filter(|f| f.why == Why::Open)
            .and_then(|f| f.hits.iter().find(|h| h.code == code).cloned())?;
        let mut f = self.mv.find.take()?;
        let room_name = f.room.name.clone();
        self.join_copy(&hit.code, f.opened.take(), None);
        Some((format!("Joining {}'s copy of {room_name}…", hit.host), "busy"))
    }

    /// Currently hosted saved room or active Open/Follow target, as `(room_id, hub_id)`.
    pub fn active_saved_room(&self) -> Option<(String, String)> {
        self.saved_room()
            .or_else(|| self.mv.find.as_ref().map(|f| (f.room.id.clone(), f.room.hub.clone())))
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
    /// unlocked if one was already unlocked.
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
        self.channels
            .iter()
            .find(|c| c["id"].as_u64() == Some(self.channel as u64))
            .and_then(|c| c["name"].as_str())
            .map(str::to_string)
            .or_else(|| Some("General".into()))
    }

    /// A look at someone's room address answered (or didn't).
    pub fn on_peek(&mut self, no: u64, addr: RoomAddr, r: Result<Peeked, String>) -> Option<(String, &'static str)> {
        let f = self.mv.find.as_mut().filter(|f| f.no == no)?;
        f.checked += 1;
        f.left = f.left.saturating_sub(1);
        if f.left == 0 {
            f.done = Some(Instant::now());
        }
        let hit = r.ok().filter(|p| p.room == f.room.id && p.hub == f.room.hub);
        // Nobody has it open at this address (any more): it isn't listed.
        if hit.is_none() && f.why == Why::Open {
            f.hits.retain(|h| h.from_hub || h.code != addr.code);
        }
        match (f.why, hit) {
            (Why::Open, Some(p)) => {
                let host = if p.host.is_empty() { addr.name.clone() } else { p.host.clone() };
                let room_name = f.room.name.clone();
                if let Some(existing) = f.hits.iter_mut().find(|h| h.code == addr.code) {
                    existing.host = host.clone();
                    existing.members = Some(p.members);
                    existing.from_hub = false;
                } else {
                    f.hits.push(Hit {
                        code: addr.code,
                        host: host.clone(),
                        members: Some(p.members),
                        from_hub: false,
                    });
                }
                Some((format!("{host} has {room_name} open."), "ok"))
            }
            (Why::Open, None) if f.left == 0 => {
                if f.hits.is_empty() {
                    let mut f = self.mv.find.take()?;
                    let (room, opened) = (f.room.clone(), f.opened.take());
                    self.host_saved_now(room, opened);
                    return Some(("Nobody else has it open: opening yours.".into(), "busy"));
                }
                None
            }
            (Why::Follow, Some(p)) => {
                let mut f = self.mv.find.take()?;
                let host = if p.host.is_empty() { addr.name } else { p.host };
                let after = f.voice.take().map(|v| After { voice: Some(v), chans: None });
                self.join_copy(&addr.code, f.opened.take(), after);
                Some((format!("{host} has it open: joining…"), "busy"))
            }
            (Why::Follow, None) if f.left == 0 => {
                let mut f = self.mv.find.take()?;
                let (room, opened, voice) = (f.room.clone(), f.opened.take(), f.voice.take());
                self.host_saved_now(room, opened);
                self.mv.after = voice.map(|v| After { voice: Some(v), chans: None });
                Some(("Nobody else has it open: opening yours.".into(), "busy"))
            }
            (Why::Watch, Some(p)) => {
                let theirs = addr.code.clone();
                let mine = self.mv.fixed.as_deref().or(self.code.as_deref());
                let wins = mine.is_none_or(|m| m != theirs && find::theirs_wins(m, &theirs));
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

    /// Hub offers for our active saved room (during Open, Follow, or Watch).
    pub fn on_hub_room_offers(&mut self, hub_id: &str, offers: &[(String, String)]) -> bool {
        // Open: a copy the hub listed that it doesn't list any more has
        // closed (unless a look at its address found it open itself).
        let mut dropped = false;
        if let Some(f) = self.mv.find.as_mut().filter(|f| f.room.hub == hub_id && f.why == Why::Open) {
            let before = f.hits.len();
            f.hits.retain(|h| !h.from_hub || offers.iter().any(|(_, c)| *c == h.code));
            dropped = f.hits.len() != before;
            if dropped && f.hits.is_empty() && f.left == 0 {
                if let Some(mut f) = self.mv.find.take() {
                    let (room, opened) = (f.room.clone(), f.opened.take());
                    self.host_saved_now(room, opened);
                    return true;
                }
            }
        }
        if offers.is_empty() {
            return dropped;
        }
        if let Some(f) = self.mv.find.as_mut().filter(|f| f.room.hub == hub_id) {
            match f.why {
                Why::Open => {
                    let mut changed = dropped;
                    for (host, code) in offers {
                        if !f.hits.iter().any(|h| h.code == *code) {
                            f.hits.push(Hit {
                                code: code.clone(),
                                host: host.clone(),
                                members: None,
                                from_hub: true,
                            });
                            changed = true;
                        }
                    }
                    return changed;
                }
                Why::Follow => {
                    let (_, code) = offers[0].clone();
                    if let Some(mut f) = self.mv.find.take() {
                        let after = f.voice.take().map(|v| After { voice: Some(v), chans: None });
                        self.join_copy(&code, f.opened.take(), after);
                        return true;
                    }
                }
                Why::Watch => {}
            }
        }
        if self.is_hosting() && self.is_live() && self.saved_room().is_some_and(|(_, h)| h == hub_id) {
            let mine = self.mv.fixed.clone().or_else(|| self.code.clone());
            for (host, code) in offers {
                if mine.as_deref().is_some_and(|m| m != code && find::theirs_wins(m, code)) {
                    if self.begin_move(code.clone(), host.clone()).is_some() {
                        return true;
                    }
                }
            }
        }
        false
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
        if !known {
            return;
        }
        let host = server::clean(host, 32);
        let after = After { voice: self.voice_name(), chans: None };
        let opened = self.hist.take_opened();
        self.join_copy(code, opened, Some(after));
        self.room_notice = format!("This saved room moved to {host}'s copy (two copies were open), and you came along.");
    }

    /// Tells the room we're in that we saved its hub and can host if the host
    /// leaves, along with our fixed room address if ready.
    pub(super) fn report_saved_ready(&mut self) {
        if self.mode != Mode::Joined || !self.is_live() || !self.hist.keeping() {
            return;
        }
        let Some((_, hub)) = self.saved_room() else { return };
        let mine = self.hist.hub_ctx(&hub).and_then(|c| c.mine.as_ref().map(|m| m.2.clone()));
        if self.mv.reported_saved_addr.as_ref() == Some(&mine) {
            return;
        }
        if let Some(c) = &self.conn {
            c.send(json!({ "t": "saved.ready", "code": mine.as_deref().unwrap_or("") }));
            self.mv.reported_saved_addr = Some(mine);
        }
    }

    /// The host of this saved room left and named `to` as the next host.
    pub(super) fn on_handover(&mut self, to: u16, code: &str, host: &str) {
        if self.mode != Mode::Joined || self.st != "live" || !self.hist.keeping() {
            return;
        }
        let Some(room) = self.hist.details() else { return };
        let voice = self.voice_name();
        let opened = self.hist.take_opened();
        if to == self.me {
            self.mv.following = None;
            self.host_saved_now(room, opened);
            self.mv.after = voice.map(|v| After { voice: Some(v), chans: None });
            self.room_notice = "The host left, so this saved room carries on here, on your PC.".into();
            return;
        }
        let known = !code.is_empty()
            && self
                .hist
                .hub_ctx(&room.hub)
                .is_some_and(|c| c.rooms.iter().any(|r| r.code == code) || c.mine.as_ref().is_some_and(|m| m.2 == code));
        if known {
            let host = server::clean(host, 32);
            let after = voice.clone().map(|v| After { voice: Some(v), chans: None });
            self.join_copy(code, opened, after);
            self.mv.following = Some(Following { room, voice, since: Instant::now() });
            self.room_notice = format!("The host left: moving to {host}'s copy…");
        } else {
            self.follow(room, opened, false, voice);
        }
    }

    fn am_next_host(&self) -> bool {
        let any_eligible = self.mv.last_members.iter().any(|(_, host, can_host)| !host && *can_host);
        let pick = self
            .mv
            .last_members
            .iter()
            .filter(|(_, host, can_host)| !host && (!any_eligible || *can_host))
            .map(|(id, _, _)| *id)
            .min();
        pick == Some(self.me)
    }

    /// The room ended while we were in it (not because we left): if it's a
    /// saved room whose hub is saved on this PC, it carries on. Whoever is next
    /// in line opens their copy; everyone else looks for it.
    pub(super) fn plan_follow(&mut self) -> Option<(SavedRoom, Option<Opened>, bool, Option<String>)> {
        if self.mode != Mode::Joined || self.st != "live" || !self.hist.keeping() {
            return None;
        }
        let room = self.hist.details()?;
        let next = self.am_next_host();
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
            self.start_find(Why::Follow, room, targets, Vec::new(), Some(find::FOLLOW_WAIT), opened, voice);
        }
    }

    /// Every second: open our copy if Follow timed out, report readiness,
    /// watch for other open copies while we host, and move at a quiet moment.
    pub(super) fn mv_tick(&mut self) -> bool {
        let now = Instant::now();
        if !self.speaking.is_empty() {
            self.mv.last_talk = Some(now);
        }
        self.report_saved_ready();
        let mut changed = false;
        // Handover target never came up in time: scan all hub members / take over.
        if self.mode == Mode::Joined && self.st == "starting" && self.mv.following.as_ref().is_some_and(|f| f.since.elapsed() >= find::FOLLOW_WAIT) {
            if let Some(f) = self.mv.following.take() {
                let opened = self.hist.take_opened();
                self.reset();
                self.st = "ended";
                self.follow(f.room, opened, false, f.voice);
                return true;
            }
        }
        // Nobody answered a Follow in time: ours opens (the looks go on, and
        // if one finds another open copy the two join up).
        let due = self.mv.find.as_ref().is_some_and(|f| f.why == Why::Follow && f.wait.is_some_and(|w| f.started.elapsed() >= w));
        if due {
            if let Some(f) = self.mv.find.as_mut() {
                f.why = Why::Watch;
                let (room, opened, voice) = (f.room.clone(), f.opened.take(), f.voice.take());
                self.host_saved_now(room, opened);
                self.mv.after = voice.map(|v| After { voice: Some(v), chans: None });
                changed = true;
            }
        }
        // Open found copies and waits for Join: look again now and then.
        if self.mv.find.as_ref().is_some_and(|f| f.why == Why::Open && !f.hits.is_empty() && f.done.is_some_and(|t| t.elapsed() >= find::RECHECK)) {
            self.recheck_open();
            changed = true;
        }
        // While we host a saved room: is another copy open too?
        if self.is_hosting() && self.is_live() && self.mv.find.is_none() {
            if let (Some((t, n)), Some((_, hub))) = (self.mv.watch, self.saved_room()) {
                if now >= t {
                    self.mv.watch = Some((now + find::look_after(n + 1), n + 1));
                    let targets = self.hist.hub_ctx(&hub).map(|c| c.rooms.clone()).unwrap_or_default();
                    if let (false, Some(room)) = (targets.is_empty(), self.hist.details()) {
                        self.start_find(Why::Watch, room, targets, Vec::new(), None, None, None);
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
            for (id, _, _) in self.mv.last_members.iter().filter(|(id, _, _)| !ids.contains(id)) {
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
        self.mv.last_members = self
            .members
            .iter()
            .filter_map(|m| Some((m["id"].as_u64()? as u16, m["host"] == true, m["canHost"] == true)))
            .collect();
        if let Some(a) = self.mv.after.take() {
            if let Some(ch) = a.voice {
                let id = self
                    .channels
                    .iter()
                    .find(|c| c["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&ch)))
                    .and_then(|c| c["id"].as_u64())
                    .unwrap_or(server::GENERAL as u64);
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
        let finding = self.mv.find.as_ref().filter(|f| f.why != Why::Watch).map(|f| {
            json!({
                "room": f.room.name,
                "roomId": f.room.id,
                "follow": f.why == Why::Follow,
                "checked": f.checked,
                "total": f.total,
                "running": f.left > 0,
                "hits": f.hits.iter().map(|h| json!({
                    "code": h.code,
                    "host": h.host,
                    "members": h.members,
                    "fromHub": h.from_hub,
                })).collect::<Vec<_>>(),
            })
        });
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
            self.hist
                .offline(&self.members)
                .into_iter()
                .filter(|(n, _)| !here.contains(&n.as_str()))
                .map(|(n, at)| json!({ "name": n, "ago": now.saturating_sub(at) }))
                .collect()
        } else {
            self.mv.offline.iter().map(|(n, at)| json!({ "name": n, "ago": now.saturating_sub(*at) })).collect()
        };
        json!({ "finding": finding, "moving": moving, "connecting": connecting, "offline": offline })
    }

    /// In a saved room we keep: people whose messages aren't kept here
    /// (yet). `untrusted`: their key isn't in our copy of the hub's address
    /// book yet (their messages are held until it comes). `quiet`: no
    /// saved-room hello from them after [`QUIET_HELLO`], so they haven't
    /// saved the hub (or are on an older Portside), and nobody keeps what
    /// they write. `waiting`: messages held for a key.
    pub(super) fn saving_json(&self) -> Value {
        if !self.hist.keeping() || !self.is_live() {
            return Value::Null;
        }
        let name = |id: u16| self.members.iter().find(|m| m["id"] == id).and_then(|m| m["name"].as_str()).map(str::to_string);
        let untrusted: Vec<String> = self.hist.untrusted().into_iter().filter_map(name).collect();
        let paired = |id: u16| self.conn.as_ref().is_some_and(|c| c.sealing.crypt.paired(id));
        let quiet: Vec<String> = self
            .members
            .iter()
            .filter_map(|m| m["id"].as_u64().map(|i| i as u16))
            .filter(|id| *id != self.me && paired(*id) && !self.hist.has_said_hello(*id))
            .filter(|id| self.mv.first_seen.get(id).is_some_and(|t| t.elapsed() >= QUIET_HELLO))
            .filter_map(name)
            .collect();
        json!({ "waiting": self.hist.waiting(), "untrusted": untrusted, "quiet": quiet })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_room() -> (String, String, SavedRoom) {
        let hub = crate::hubstore::new_id();
        let room_id = crate::roomhist::new_uid();
        let room = SavedRoom {
            id: room_id.clone(),
            hub: hub.clone(),
            name: "Hangout".into(),
            owner: String::new(),
            chans: vec![crate::roomhist::Chan { uid: crate::roomhist::new_uid(), name: "general".into(), topic: String::new(), ttl: 0 }],
            voice: vec!["General".into()],
            seen: Vec::new(),
        };
        (hub, room_id, room)
    }

    #[test]
    fn open_discovery_collects_hits_without_opening_duplicate_and_allows_follow_without_unlock() {
        let (hub, room_id, room) = test_room();
        let mut voip = Voip::default();
        voip.me = 3;

        // Seed an Open search with 2 addresses to peek and 1 hub offer already found.
        let win_code = "kitty:voip:23001:win";
        let mac_code = "kitty:voip:23002:mac";
        voip.mv.find = Some(Finding {
            room: room.clone(),
            why: Why::Open,
            no: 1,
            started: Instant::now(),
            wait: None,
            total: 2,
            checked: 0,
            left: 2,
            hits: vec![Hit { code: win_code.into(), host: "Win".into(), members: None, from_hub: true }],
            stop: Arc::default(),
            opened: None,
            voice: None,
            done: None,
        });

        // Hub tick announces Mac has it open too -> immediately appended to hits.
        assert!(voip.on_hub_room_offers(&hub, &[("Win".into(), win_code.into()), ("Mac".into(), mac_code.into())]));
        assert_eq!(voip.mv.find.as_ref().unwrap().hits.len(), 2);

        // First peek finishes for Win -> enriches member count while second peek is still running.
        let note = voip.on_peek(
            1,
            RoomAddr { name: "Win".into(), code: win_code.into() },
            Ok(Peeked { room: room_id.clone(), hub: hub.clone(), host: "Win".into(), members: 2 }),
        );
        assert!(note.is_some());
        let f = voip.mv.find.as_ref().unwrap();
        assert_eq!((f.checked, f.left), (1, 1));
        assert_eq!(f.hits[0].members, Some(2));
        assert!(!f.hits[0].from_hub);

        // Second peek times out (Mac closed): hits remain shown, no duplicate host opens!
        assert!(voip.on_peek(1, RoomAddr { name: "Mac".into(), code: mac_code.into() }, Err("not open".into())).is_none());
        let f = voip.mv.find.as_ref().unwrap();
        assert_eq!((f.checked, f.left, f.hits.len()), (2, 0, 2));
        assert!(!voip.is_hosting(), "must never auto-open duplicate while hits exist");
        let mj = voip.moves_json();
        assert_eq!(mj["finding"]["running"], false);
        assert_eq!(mj["finding"]["hits"].as_array().unwrap().len(), 2);

        // The hub stops listing Mac (its copy closed): it isn't shown any
        // more. Win stays, since a look at its address found it open.
        assert!(voip.on_hub_room_offers(&hub, &[]));
        let f = voip.mv.find.as_ref().unwrap();
        assert_eq!(f.hits.iter().map(|h| h.host.as_str()).collect::<Vec<_>>(), vec!["Win"]);
        assert!(f.done.is_some());
        // A later look finds nobody at Win's address either: it goes too.
        voip.mv.find.as_mut().unwrap().left = 1;
        let _ = voip.on_peek(1, RoomAddr { name: "Win".into(), code: win_code.into() }, Err("not open".into()));
        assert!(voip.mv.find.is_none() || voip.mv.find.as_ref().unwrap().hits.is_empty());

        // Handover eligibility prefers canHost member over lower-id guest, and falls back otherwise.
        voip.mv.last_members = vec![(1, true, false), (2, false, false), (3, false, true)];
        assert!(voip.am_next_host());
        voip.mv.last_members = vec![(1, true, false), (2, false, false), (3, false, false)];
        assert!(!voip.am_next_host(), "fallback picks member 2 when no member reported canHost");

        // Even when copy is NOT unlocked yet, a live joined hub member plans follow on drop.
        voip.mode = Mode::Joined;
        voip.st = "live";
        voip.mv.last_members = vec![(1, true, false), (2, false, false), (3, false, true)];
        voip.hist.set_hubs(vec![crate::voip::hist::HubCtx { hub: hub.clone(), name: "Hub".into(), ..Default::default() }]);
        voip.hist.on_room(
            Some(crate::voip::hist::RoomRef { id: room_id, hub, owner: String::new() }),
            "Hangout",
            &[json!({ "id": 1, "uid": room.chans[0].uid, "name": "general", "topic": "", "ttl": 0 })],
            &[json!({ "id": 1, "name": "General" })],
        );
        assert!(!voip.hist.is_open());
        let plan = voip.plan_follow().expect("un-unlocked hub member still follows/takes over");
        assert!(plan.1.is_none());
        assert!(plan.2, "member 3 is next eligible host");
    }

}
