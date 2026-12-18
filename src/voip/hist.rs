//! Saved room history, inside a room: keeping what's said in a saved room
//! (see [`crate::roomhist`] for how it's stored), and merging it with the
//! other members who kept it.
//!
//! - **Saving**: in a saved room, each message we send carries, sealed with
//!   it, a record of it signed with our key for the room's hub. Members who
//!   keep the room's history check the record (it says the same as the
//!   message, the signature is good, and the key is in the hub's address
//!   book) and add it to their copy. Messages in channels with disappearing
//!   messages on, and DMs, carry no record, so nobody can save them.
//! - **Who we merge with**: only members of the hub. Once a member's pair key
//!   is made (hybrid X25519 + ML-KEM-768, see `crypt`), each side sends the
//!   other a hello, sealed with that pair key: its hub key, and a signature
//!   with it over the room's id and the two members' safety code. That
//!   proves the key in the address book is theirs, in this room, with no one
//!   in the middle. Someone who joined with a one-off room code isn't in the
//!   address book, so they get nothing.
//! - **Merging**: each side sends a fingerprint of each day of its copy;
//!   for days that differ, each sends its records, sealed with the pair key
//!   (the host passes them on without being able to read them). Every record
//!   is checked again on arrival.
//! - **Keeping a copy**: each member keeps their own copy, locked with their
//!   own password for the room ([`crate::roomhist::Store`]); one who doesn't
//!   (or hasn't unlocked it) still signs what they say, so others can keep it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::crypt::Crypt;
use crate::roomhist::{self, History, Identity, Opened, Rec, SavedRoom, Store, Stub};

/// A saved hub, as saved room history needs it.
#[derive(Clone, Debug, Default)]
pub struct HubCtx {
    pub hub: String,
    pub name: String,
    /// When it expires (seconds since 1970): its saved rooms go with it.
    pub expires: u64,
    /// Everyone's signing keys in its address book, with their names.
    pub keys: HashMap<String, String>,
    /// Its folder (our signing key for it lives there).
    pub dir: Option<PathBuf>,
    /// Everyone else's fixed room address in it (0.20.9 on), to look for
    /// whoever has one of its saved rooms open.
    pub rooms: Vec<crate::hub::RoomAddr>,
    /// Ours: the port, TailCat's key file and the code (None until made).
    pub mine: Option<(u16, PathBuf, String)>,
    /// Our copy of its address book (and deleted codes), to pass on to the
    /// people in a saved room who are in it too, and our own hub code.
    pub book: Vec<crate::hubstore::Entry>,
    pub gone: Vec<crate::hubstore::Gone>,
    pub my_code: String,
}

/// The room we're in, when it's a saved one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomRef {
    pub id: String,
    pub hub: String,
    pub owner: String,
}

impl RoomRef {
    /// From a welcome's or member list's "saved".
    pub fn from_json(v: &Value) -> Option<RoomRef> {
        let id = v["id"].as_str().filter(|s| roomhist::is_uid(s))?;
        let hub = v["hub"].as_str().filter(|s| crate::hubstore::is_id(s))?;
        let owner = v["owner"].as_str().filter(|s| roomhist::is_key(s)).unwrap_or("");
        Some(RoomRef { id: id.into(), hub: hub.into(), owner: owner.into() })
    }
}

/// Records sent in one sealed batch (well under the room's limit once sealed).
const BATCH_BYTES: usize = 300_000;
/// How often old history is dropped while a room is open.
const PURGE_EVERY: Duration = Duration::from_secs(600);
/// The log is written again whole after this many changes.
const COMPACT_AFTER: usize = 200;
/// The page is shown this many of a channel's saved messages.
const VIEW: usize = 500;
/// How often who's here is written to our copy (when nobody came or went).
const SEEN_EVERY: Duration = Duration::from_secs(60);
/// Signed chat records buffered while waiting for unlock or peer signing keys.
const MAX_PENDING: usize = 500;

#[derive(Default)]
pub struct Hist {
    pub store: Store,
    /// The saved room we're in, unlocked (its key is cleared from memory
    /// when we leave it).
    opened: Option<Opened>,
    /// "unlock" or "create" while Argon2id runs (on its own thread).
    pub busy: &'static str,
    pub error: String,
    pub notice: String,
    /// The saved room we're in wasn't kept on this PC this time ("Not now").
    declined: bool,
    hubs: HashMap<String, HubCtx>,
    ids: HashMap<String, Identity>,
    room: Option<RoomRef>,
    /// The room we're in, as it would be saved (name and channels).
    details: Option<SavedRoom>,
    /// The saved rooms on this PC (read again when they change).
    stubs: Vec<Stub>,
    /// The room's history, when it's saved here and unlocked.
    history: Option<History>,
    /// Signed records from this session waiting for unlock or hub key sync.
    pending: Vec<Rec>,
    /// Those of a room we're moving to another copy of: (room id, records).
    carry: Option<(String, Vec<Rec>)>,
    /// Address book entries people in the room passed on, for the Hub to
    /// merge into our saved copy: (hub, entries, deleted codes).
    book_in: Vec<(String, Vec<crate::hubstore::Entry>, Vec<crate::hubstore::Gone>)>,
    /// Members we've passed our address book to.
    books_sent: HashSet<u16>,
    /// Members whose hello checked out: their hub key.
    claims: HashMap<u16, String>,
    helloed: HashSet<u16>,
    days_sent: HashSet<u16>,
    last_purge: Option<Instant>,
    /// The Hub has said which hubs are saved (until then nothing is swept).
    hubs_known: bool,
    /// Who has been in the room and when they were last here (by their hub
    /// key), merged with what other members' copies remember.
    seen: Vec<roomhist::Seen>,
    /// When `seen` was last brought up to date (and kept).
    seen_at: Option<Instant>,
}

fn aad(from: u16, to: u16) -> Vec<u8> {
    let mut a = b"portside-hist".to_vec();
    a.extend_from_slice(&from.to_be_bytes());
    a.extend_from_slice(&to.to_be_bytes());
    a
}

impl Hist {
    #[cfg(test)]
    pub fn with_store(store: Store) -> Hist {
        Hist { store, ..Default::default() }
    }

    fn ctx(&self) -> Option<&HubCtx> {
        self.hubs.get(&self.room.as_ref()?.hub)
    }

    /// Our signing key for the room's hub.
    fn me(&mut self) -> Option<&Identity> {
        let hub = self.room.as_ref()?.hub.clone();
        if !self.ids.contains_key(&hub) {
            let id = Identity::load_or_make(self.hubs.get(&hub)?.dir.as_ref()?).ok()?;
            self.ids.insert(hub.clone(), id);
        }
        self.ids.get(&hub)
    }

    fn my_key(&mut self) -> Option<String> {
        self.me().map(Identity::public)
    }

    /// A key we accept records from: in the hub's address book, or ours.
    fn known(&self, key: &str) -> bool {
        let Some(c) = self.ctx() else { return false };
        c.keys.contains_key(key) || self.room.as_ref().and_then(|r| self.ids.get(&r.hub)).is_some_and(|i| i.public() == key)
    }

    /// The oldest a record may be (ms): a saved room lasts as long as its
    /// hub, and a hub 13 weeks at most.
    fn cutoff(&self) -> Option<u64> {
        self.ctx()?;
        Some(roomhist::now_ms().saturating_sub(crate::hubstore::MAX_LIFE * 1000))
    }

    /// In a saved room whose hub is saved here: our messages are signed so
    /// the others can keep them, whether or not we keep them ourselves.
    pub fn keeping(&self) -> bool {
        self.room.is_some() && self.ctx().is_some()
    }

    pub fn room(&self) -> Option<&RoomRef> {
        self.room.as_ref()
    }

    /// One of our saved hubs, as the Hub last said.
    pub fn hub_ctx(&self, hub: &str) -> Option<&HubCtx> {
        self.hubs.get(hub)
    }

    /// True if the unlocked copy is of the room we're in.
    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.opened.is_some()
    }

    /// Our saved hubs (from the Hub). Saved rooms of hubs that are gone go,
    /// history and all.
    pub fn set_hubs(&mut self, list: Vec<HubCtx>) {
        let before: HashSet<String> = self.hubs.keys().cloned().collect();
        self.hubs = list.into_iter().map(|h| (h.hub.clone(), h)).collect();
        self.ids.retain(|hub, _| self.hubs.contains_key(hub));
        let now: HashSet<String> = self.hubs.keys().cloned().collect();
        if before != now || !self.hubs_known {
            self.hubs_known = true;
            let mut hubs: Vec<String> = now.into_iter().collect();
            // The room we're in stays until we leave it, even if its hub
            // has just expired.
            if let Some(r) = self.room.as_ref().filter(|r| !hubs.contains(&r.hub)) {
                hubs.push(r.hub.clone());
            }
            self.store.sweep(&hubs);
            if self.opened.as_ref().is_some_and(|o| !hubs.contains(&o.room().hub)) {
                self.opened = None;
                self.history = None;
            }
            self.refresh_list();
        }
        if self.history.is_none() && self.keeping() && self.opened.is_some() {
            self.load_history();
        }
        self.drain_pending();
    }

    /// Reads the saved rooms on this PC again.
    pub fn refresh_list(&mut self) {
        self.stubs = self.store.list();
    }

    /// A saved room on this PC, as listed (before it's unlocked).
    pub fn stub(&self, id: &str) -> Option<&Stub> {
        self.stubs.iter().find(|s| s.id == id)
    }

    /// The saved room we're in, as it would be saved now: for keeping it on
    /// this PC with a new password.
    pub fn details(&self) -> Option<SavedRoom> {
        self.details.clone()
    }

    /// A new saved room in one of our saved hubs, with us as its owner.
    pub fn new_room(&mut self, hub: &str, name: &str) -> Result<SavedRoom, String> {
        if !self.hubs.contains_key(hub) {
            return Err("Pick one of your saved hubs.".into());
        }
        let owner = self.key_for(hub).ok_or("Couldn't make your key for that hub.")?;
        SavedRoom { id: roomhist::new_uid(), hub: hub.into(), name: name.into(), owner, ..Default::default() }
            .clean()
            .ok_or_else(|| "That room can't be saved.".to_string())
    }

    /// A saved room was unlocked, or kept here with a new password: if it's
    /// the room we're in (or about to be), its history loads and merges.
    pub fn on_opened(&mut self, o: Opened) {
        self.busy = "";
        self.error.clear();
        self.declined = false;
        self.history = None;
        roomhist::merge_seen(&mut self.seen, &o.room().seen);
        self.seen_at = None;
        // Messages still waiting when we moved here come along.
        if let Some((id, recs)) = self.carry.take() {
            if id == o.room().id {
                for r in recs {
                    self.buffer_pending(r);
                }
            }
        }
        self.opened = Some(o);
        self.refresh_list();
        self.days_sent.clear();
        // Hello again: now we have something to merge.
        self.helloed.clear();
        self.load_history();
    }

    /// The unlocked room, taken out to move to another copy of the same
    /// room (its log written first).
    pub fn take_opened(&mut self) -> Option<Opened> {
        self.note_seen(true);
        // Messages waiting for someone's key go with the copy (they're
        // saved once it arrives, in the copy we move to).
        if let (Some(r), false) = (self.room.as_ref(), self.pending.is_empty()) {
            self.carry = Some((r.id.clone(), std::mem::take(&mut self.pending)));
        }
        self.flush();
        self.history = None;
        self.opened.take()
    }

    /// "Not now": the saved room we're in isn't kept on this PC this time.
    pub fn decline(&mut self) {
        self.declined = true;
    }

    /// Deletes a saved room from this PC, history and all.
    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.opened.as_ref().is_some_and(|o| o.room().id == id) {
            self.opened = None;
            self.history = None;
        }
        let r = self.store.delete(id);
        self.refresh_list();
        r
    }

    /// We left the room (or it closed): the room's key goes from memory.
    pub fn leave_room(&mut self) {
        self.note_seen(true);
        self.flush();
        // A hub that expired while we were in one of its rooms: its rooms
        // go now that we've left.
        self.hubs_known = false;
        self.seen.clear();
        self.seen_at = None;
        self.room = None;
        self.details = None;
        self.opened = None;
        self.history = None;
        self.declined = false;
        self.pending.clear();
        self.claims.clear();
        self.helloed.clear();
        self.days_sent.clear();
        self.books_sent.clear();
    }

    /// Everyone here (whose hub key checked out) and us were seen now: kept
    /// in memory, and in our copy once a minute (or `now`, when someone
    /// came or went, or we leave).
    fn note_seen(&mut self, now: bool) {
        if !self.keeping() || (!now && self.seen_at.is_some_and(|t| t.elapsed() < SEEN_EVERY)) {
            return;
        }
        self.seen_at = Some(Instant::now());
        let at = crate::hubstore::now();
        let mut here: Vec<roomhist::Seen> = self.claims.values().filter(|k| self.known(k)).map(|k| roomhist::Seen { k: k.clone(), at }).collect();
        if let Some(k) = self.my_key() {
            here.push(roomhist::Seen { k, at });
        }
        roomhist::merge_seen(&mut self.seen, &here);
        let id = self.room.as_ref().map(|r| r.id.clone());
        if let Some(o) = self.opened.as_mut().filter(|o| Some(&o.room().id) == id.as_ref()) {
            let _ = o.put_seen(&self.seen);
        }
    }

    /// People in the room's hub who have been in it but aren't now, with
    /// when they were last here (latest first).
    pub fn offline(&self, _members: &[Value]) -> Vec<(String, u64)> {
        let Some(c) = self.ctx() else { return Vec::new() };
        let here: HashSet<&String> = self.claims.values().collect();
        let me = self.room.as_ref().and_then(|r| self.ids.get(&r.hub)).map(Identity::public);
        let mut out: Vec<(String, u64)> = self
            .seen
            .iter()
            .filter(|s| !here.contains(&s.k) && Some(&s.k) != me.as_ref())
            .filter_map(|s| Some((c.keys.get(&s.k)?.clone(), s.at)))
            .collect();
        out.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        out
    }

    /// Writes the room's log whole if it changed a lot.
    fn flush(&mut self) {
        let (Some(o), Some(h)) = (self.opened.as_ref(), self.history.as_mut()) else { return };
        if h.dirty > 0 || h.damaged {
            let _ = o.compact(h);
        }
    }

    /// The room said whether it's saved, its name and channels (welcome or
    /// member list). If it's unlocked here, its details are kept up to date
    /// and its history loads.
    pub fn on_room(&mut self, saved: Option<RoomRef>, name: &str, text_channels: &[Value], voice: &[Value]) {
        if saved != self.room {
            // A room we unlocked just before opening or joining it stays unlocked.
            let keep = self.opened.take().filter(|o| saved.as_ref().is_some_and(|r| r.id == o.room().id));
            // And so do its messages still waiting for someone's key.
            let waiting = if keep.is_some() { std::mem::take(&mut self.pending) } else { Vec::new() };
            self.leave_room();
            self.opened = keep;
            self.pending = waiting;
            self.room = saved;
        }
        let Some(r) = self.room.clone() else { return };
        let chans: Vec<roomhist::Chan> = text_channels
            .iter()
            .filter_map(|c| {
                let uid = c["uid"].as_str().filter(|s| roomhist::is_uid(s))?;
                Some(roomhist::Chan {
                    uid: uid.into(),
                    name: c["name"].as_str().unwrap_or("").into(),
                    topic: c["topic"].as_str().unwrap_or("").into(),
                    ttl: c["ttl"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        let voice: Vec<String> = voice.iter().filter_map(|v| v["name"].as_str().map(str::to_string)).collect();
        self.details = Some(SavedRoom { id: r.id.clone(), hub: r.hub.clone(), name: name.to_string(), owner: r.owner.clone(), chans, voice, seen: Vec::new() });
        if !self.hubs.contains_key(&r.hub) {
            return;
        }
        self.load_history();
    }

    /// The unlocked room's details follow the room's, and its history loads.
    fn load_history(&mut self) {
        let (Some(r), Some(d)) = (self.room.as_ref(), self.details.clone()) else { return };
        let Some(o) = self.opened.as_mut().filter(|o| o.room().id == r.id) else { return };
        if let Err(e) = o.put_room(d) {
            self.error = e;
            return;
        }
        if self.history.is_none() {
            let mut h = o.load();
            if let Some(cut) = self.cutoff() {
                h.purge(cut);
            }
            self.history = Some(h);
        }
        self.drain_pending();
    }

    /// A text channel's permanent id, from the room's list.
    pub fn chan_uid(text_channels: &[Value], channel: u16) -> Option<String> {
        text_channels
            .iter()
            .find(|c| c["id"].as_u64() == Some(channel as u64))
            .and_then(|c| c["uid"].as_str())
            .filter(|s| roomhist::is_uid(s))
            .map(str::to_string)
    }

    fn sign(&mut self, rec: Rec) -> Option<Rec> {
        if !self.keeping() {
            return None;
        }
        let room = self.room.as_ref()?.id.clone();
        Some(rec.signed(&room, self.me()?))
    }

    /// The signed record to send sealed with a new message, in a saved room
    /// (None anywhere else, so nobody can save it).
    pub fn sign_msg(&mut self, chan: &str, name: &str, text: &str, file: &str, reply: Option<(String, String, String)>) -> Option<Value> {
        let (r, ra, rt) = reply.unwrap_or_default();
        let rec = Rec {
            k: "m".into(),
            u: roomhist::new_uid(),
            c: chan.into(),
            t: roomhist::now_ms(),
            n: crate::voip::server::clean(name, 32),
            x: text.into(),
            f: file.into(),
            r,
            ra: crate::voip::server::clean(&ra, 32),
            rt: crate::voip::server::clean(&rt, 120),
            ..Default::default()
        };
        serde_json::to_value(self.sign(rec)?).ok()
    }

    /// The signed record to send sealed with an edit of a saved message.
    pub fn sign_edit(&mut self, uid: &str, text: &str) -> Option<Value> {
        let rec = Rec { k: "e".into(), u: uid.into(), t: roomhist::now_ms(), x: text.into(), ..Default::default() };
        serde_json::to_value(self.sign(rec)?).ok()
    }

    /// A delete ("d") or a pin ("p") of a saved message, by us: kept, and
    /// sent to every member we merge with. Returns the messages to send.
    pub fn local(&mut self, kind: &str, uid: &str, pin: bool, crypt: &Crypt) -> Vec<Value> {
        if !roomhist::is_uid(uid) {
            return Vec::new();
        }
        let rec = Rec { k: kind.into(), u: uid.into(), t: roomhist::now_ms(), p: pin && kind == "p", ..Default::default() };
        let Some(rec) = self.sign(rec) else { return Vec::new() };
        self.keep_recs(vec![rec.clone()]);
        let peers: Vec<u16> = self.claims.keys().copied().filter(|p| self.trusted(*p)).collect();
        peers.into_iter().filter_map(|p| self.sealed(crypt, p, &json!({ "t": "recs", "r": [rec] }))).collect()
    }

    fn buffer_pending(&mut self, rec: Rec) {
        if self.pending.iter().any(|p| p.k == rec.k && p.u == rec.u && p.t == rec.t) {
            return;
        }
        if self.pending.len() >= MAX_PENDING {
            self.pending.remove(0);
        }
        self.pending.push(rec);
    }

    fn drain_pending(&mut self) {
        if self.hubs_known && self.room.is_some() && !self.keeping() {
            self.pending.clear();
            return;
        }
        if self.opened.is_none() || self.history.is_none() || self.pending.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        let mut wait = Vec::new();
        for rec in std::mem::take(&mut self.pending) {
            if self.known(&rec.a) {
                ready.push(rec);
            } else {
                wait.push(rec);
            }
        }
        self.pending = wait;
        if !ready.is_empty() {
            self.keep_recs(ready);
        }
    }

    /// Checks a record that came with a chat message (`m`, opened) and keeps
    /// it. Sets the message's permanent id ("uid") either way it checks out.
    pub fn on_chat(&mut self, m: &mut Value, chan: Option<String>) {
        let h = m.as_object_mut().and_then(|o| o.remove("h"));
        let Some(rec) = h.and_then(|h| serde_json::from_value::<Rec>(h).ok()) else {
            // No signed record: a guest (not in the hub, so no key of their
            // own) wrote it. We keep it as we saw it, if we keep this room.
            return self.keep_guest(m, chan);
        };
        let Some(room) = self.room.as_ref().map(|r| r.id.clone()) else { return };
        // Disappearing messages and DMs are never saved.
        if !m["expires"].is_null() || !m["dm"].is_null() || m["system"] == true {
            return;
        }
        let file_ok = match m["file"]["name"].as_str() {
            Some(name) => rec.f == roomhist::file_kind(name),
            None => rec.f.is_empty() && m["file"].is_null(),
        };
        let fair = rec.k == "m"
            && Some(&rec.c) == chan.as_ref()
            && m["text"].as_str() == Some(rec.x.as_str())
            && file_ok
            && rec.t <= roomhist::now_ms() + 86_400_000
            && rec.verify(&room);
        if !fair {
            return;
        }
        m["uid"] = json!(rec.u);
        if self.known(&rec.a) && self.opened.is_some() && self.history.is_some() {
            self.keep_recs(vec![rec]);
        } else if self.keeping() || !self.hubs_known {
            self.buffer_pending(rec);
        }
    }

    /// A message from a guest in a saved room we keep: kept, signed by us
    /// as the one who saw it, and marked a guest's. Never on the guest's own
    /// PC (they don't have the hub, so they keep nothing), never a DM or a
    /// disappearing message, and never one we couldn't open.
    fn keep_guest(&mut self, m: &mut Value, chan: Option<String>) {
        let (Some(chan), Some(room)) = (chan, self.room.as_ref().map(|r| r.id.clone())) else { return };
        if !self.keeping() || !m["expires"].is_null() || !m["dm"].is_null() || m["system"] == true || m["locked"] == true || m["enc"].is_string() {
            return;
        }
        let (Some(id), Some(ts)) = (m["id"].as_u64(), m["ts"].as_u64()) else { return };
        let name = crate::voip::server::clean(m["name"].as_str().unwrap_or("Guest"), 32);
        let text = m["text"].as_str().unwrap_or("").to_string();
        let f = m["file"]["name"].as_str().map(|n| roomhist::file_kind(n).to_string()).unwrap_or_default();
        if text.is_empty() && f.is_empty() {
            return;
        }
        let u = roomhist::guest_uid(&room, &chan, id, ts, &name, &text);
        let rec = Rec { k: "m".into(), u: u.clone(), c: chan, t: ts.saturating_mul(1000).max(1), n: name, x: text, f, g: true, ..Default::default() };
        let Some(rec) = self.sign(rec) else { return };
        m["uid"] = json!(u);
        if self.opened.is_some() && self.history.is_some() {
            self.keep_recs(vec![rec]);
        } else {
            self.buffer_pending(rec);
        }
    }

    /// True if saved message `uid` is a guest's (deleted by anyone who kept it).
    pub fn is_guests(&self, uid: &str) -> bool {
        self.history.as_ref().is_some_and(|h| h.is_guests(uid))
    }

    /// Checks a record that came with an edit of saved message `uid`, and keeps it.
    pub fn on_edit(&mut self, m: &Value, uid: Option<&str>) {
        let Some(rec) = m.get("h").and_then(|h| serde_json::from_value::<Rec>(h.clone()).ok()) else { return };
        let Some(room) = self.room.as_ref().map(|r| r.id.clone()) else { return };
        let fair = rec.k == "e"
            && Some(rec.u.as_str()) == uid
            && m["text"].as_str() == Some(rec.x.as_str())
            && rec.t <= roomhist::now_ms() + 86_400_000
            && rec.verify(&room);
        if !fair {
            return;
        }
        if self.known(&rec.a) && self.opened.is_some() && self.history.is_some() {
            self.keep_recs(vec![rec]);
        } else if self.keeping() || !self.hubs_known {
            self.buffer_pending(rec);
        }
    }

    /// The room said a message was deleted (its author or the host): gone
    /// from our copy too. (A signed delete, if one comes, keeps it gone.)
    pub fn forget(&mut self, uid: &str) {
        if let Some(h) = self.history.as_mut() {
            h.forget(uid);
        }
    }

    /// Adds checked records to our copy, if we keep one.
    fn keep_recs(&mut self, recs: Vec<Rec>) -> usize {
        let Some(cut) = self.cutoff() else { return 0 };
        let (Some(o), Some(h)) = (self.opened.as_ref(), self.history.as_mut()) else { return 0 };
        let recs: Vec<Rec> = recs.into_iter().filter(|x| x.t >= cut).collect();
        let changed = h.apply_all(recs);
        if let Err(e) = o.append(&changed) {
            self.error = e;
        }
        changed.len()
    }

    fn trusted(&self, peer: u16) -> bool {
        self.claims.get(&peer).is_some_and(|k| self.known(k))
    }

    /// Seals `v` for one member with our pair key, as the room passes it on.
    fn sealed(&self, crypt: &Crypt, to: u16, v: &Value) -> Option<Value> {
        let plain = serde_json::to_vec(v).ok()?;
        let b = crypt.seal_dm(to, &aad(crypt.me(), to), &plain)?;
        Some(json!({ "t": "hist", "to": to, "b": b }))
    }

    /// Our entry in the room's hub's address book, with our signing key.
    fn my_entry(&self, key: &str) -> Option<crate::hubstore::Entry> {
        let c = self.ctx()?;
        let mut e = c.book.iter().find(|e| e.code == c.my_code)?.clone();
        e.sign = key.to_string();
        Some(e)
    }

    /// Someone's own address book entry, from their checked hello (their
    /// key `k`): kept if they're already in our copy of the hub's book (by
    /// their hub code) and we don't have a different key for them. So
    /// people in the hub get each other's keys in the room itself, hub open
    /// or not, and nobody outside the hub gets in this way.
    fn learn_entry(&mut self, me: &Value, k: &str) {
        let Ok(e) = serde_json::from_value::<crate::hubstore::Entry>(me.clone()) else { return };
        let Some(c) = self.ctx() else { return };
        if e.sign != k || c.gone.iter().any(|g| g.code == e.code && g.at >= e.at) {
            return;
        }
        let Some(ours) = c.book.iter().find(|b| b.code == e.code) else { return };
        if !ours.sign.is_empty() && ours.sign != k {
            return;
        }
        if ours.sign == k && e.at <= ours.at {
            return;
        }
        // Our entry for them is as new or newer: it just gains their key.
        let e = if e.at <= ours.at { crate::hubstore::Entry { sign: k.to_string(), ..ours.clone() } } else { e };
        let hub = c.hub.clone();
        self.book_in.push((hub, vec![e], Vec::new()));
    }

    /// Our copy of the hub's address book, for a member we trust.
    fn book_msg(&mut self, crypt: &Crypt, to: u16) -> Option<Value> {
        self.books_sent.insert(to);
        let c = self.ctx()?;
        let msg = json!({ "t": "book", "b": c.book, "g": c.gone });
        self.sealed(crypt, to, &msg)
    }

    /// Address book entries people in the room passed on, for the Hub.
    pub fn take_books(&mut self) -> Vec<(String, Vec<crate::hubstore::Entry>, Vec<crate::hubstore::Gone>)> {
        std::mem::take(&mut self.book_in)
    }

    /// Who in the room isn't having their messages kept here yet, for the
    /// page: members whose key isn't in our copy of the hub's address book
    /// (held until it is), and how many messages are waiting.
    pub fn untrusted(&self) -> Vec<u16> {
        self.claims.keys().copied().filter(|p| !self.trusted(*p)).collect()
    }

    pub fn has_said_hello(&self, member: u16) -> bool {
        self.claims.contains_key(&member)
    }

    pub fn waiting(&self) -> usize {
        self.pending.len()
    }

    fn days_msg(&mut self, crypt: &Crypt, to: u16) -> Option<Value> {
        let days: BTreeMap<String, String> = self.history.as_ref()?.days().into_iter().map(|(d, h)| (d.to_string(), h)).collect();
        self.days_sent.insert(to);
        self.sealed(crypt, to, &json!({ "t": "days", "d": days }))
    }

    /// Hellos to members we can merge with, merging with those whose key has
    /// since come into the address book, and dropping old history. Returns
    /// the messages to send.
    pub fn tick(&mut self, crypt: &Crypt, members: &[u16]) -> Vec<Value> {
        let mut out = Vec::new();
        // Someone left: when they were last here is kept now.
        if self.claims.keys().any(|m| !members.contains(m)) {
            self.note_seen(true);
        }
        self.claims.retain(|m, _| members.contains(m));
        self.helloed.retain(|m| members.contains(m));
        self.days_sent.retain(|m| members.contains(m));
        self.books_sent.retain(|m| members.contains(m));
        let Some(room) = self.room.as_ref().map(|r| r.id.clone()) else { return out };
        if self.ctx().is_none() {
            return out;
        }
        if let Some(key) = self.my_key() {
            for &m in members.iter().filter(|m| **m != crypt.me()) {
                if self.helloed.contains(&m) || !crypt.paired(m) {
                    continue;
                }
                let Some(safety) = crypt.safety(m) else { continue };
                let Some(me) = self.me() else { break };
                let s = me.sign(&roomhist::hello_bytes(&room, &safety, &key));
                // Our own address book entry, with our key, for anyone in
                // the hub whose copy doesn't have our key yet.
                let entry = self.my_entry(&key);
                if let Some(msg) = self.sealed(crypt, m, &json!({ "t": "hello", "room": room, "k": key, "s": s, "me": entry })) {
                    out.push(msg);
                    self.helloed.insert(m);
                }
            }
        }
        // Someone whose key wasn't in our address book yet, and now is.
        if self.history.is_some() {
            let ready: Vec<u16> = self.claims.keys().copied().filter(|p| self.trusted(*p) && !self.days_sent.contains(p)).collect();
            for p in ready {
                out.extend(self.days_msg(crypt, p));
            }
        }
        let ready: Vec<u16> = self.claims.keys().copied().filter(|p| self.trusted(*p) && !self.books_sent.contains(p)).collect();
        for p in ready {
            out.extend(self.book_msg(crypt, p));
        }
        self.note_seen(false);
        if self.last_purge.is_none_or(|t| t.elapsed() > PURGE_EVERY) {
            self.last_purge = Some(Instant::now());
            if let (Some(cut), Some(h)) = (self.cutoff(), self.history.as_mut()) {
                h.purge(cut);
            }
        }
        if self.history.as_ref().is_some_and(|h| h.dirty > COMPACT_AFTER || h.damaged) {
            self.flush();
        }
        out
    }

    /// Saved room history from member `from`, sealed with our pair key.
    /// Returns the messages to send back. True in the second place if our
    /// copy changed (the page shows it).
    pub fn on_hist(&mut self, from: u16, b: &str, crypt: &Crypt) -> (Vec<Value>, bool) {
        let mut out = Vec::new();
        let Some(room) = self.room.as_ref().map(|r| r.id.clone()) else { return (out, false) };
        let Some(v) = crypt.open_dm(from, &aad(from, crypt.me()), b).and_then(|p| serde_json::from_slice::<Value>(&p).ok()) else {
            return (out, false);
        };
        match v["t"].as_str().unwrap_or("") {
            "hello" => {
                let (Some(k), Some(s)) = (v["k"].as_str().filter(|k| roomhist::is_key(k)), v["s"].as_str()) else { return (out, false) };
                let Some(safety) = crypt.safety(from) else { return (out, false) };
                if v["room"] != room.as_str() || !roomhist::verify(k, &roomhist::hello_bytes(&room, &safety, k), s) {
                    return (out, false);
                }
                self.claims.insert(from, k.to_string());
                self.learn_entry(&v["me"], k);
                if self.trusted(from) {
                    out.extend(self.book_msg(crypt, from));
                    self.seen_at = None;
                    out.extend(self.sealed(crypt, from, &json!({ "t": "seen", "l": self.seen })));
                    if self.history.is_some() {
                        out.extend(self.days_msg(crypt, from));
                    }
                }
            }
            // Their copy of the hub's address book: anyone in it we didn't
            // know about yet (or whose key we were missing) is kept.
            "book" => {
                if !self.trusted(from) {
                    return (out, false);
                }
                let (Some(hub), Ok(book), gone) = (
                    self.room.as_ref().map(|r| r.hub.clone()),
                    serde_json::from_value::<Vec<crate::hubstore::Entry>>(v["b"].clone()),
                    crate::hubstore::gone_from(&json!({ "goneAt": v["g"] })),
                ) else {
                    return (out, false);
                };
                self.book_in.push((hub, book.into_iter().take(crate::hubstore::MAX_BOOK).collect(), gone));
            }
            // Who their copy remembers being here, and when.
            "seen" => {
                if !self.trusted(from) {
                    return (out, false);
                }
                let theirs: Vec<roomhist::Seen> = serde_json::from_value(v["l"].clone()).unwrap_or_default();
                let theirs: Vec<roomhist::Seen> = theirs.into_iter().filter(|s| self.known(&s.k)).collect();
                if roomhist::merge_seen(&mut self.seen, &theirs) {
                    self.seen_at = None;
                    return (out, true);
                }
            }
            "days" => {
                if !self.trusted(from) || self.history.is_none() {
                    return (out, false);
                }
                let theirs: BTreeMap<u64, String> = v["d"]
                    .as_object()
                    .map(|o| o.iter().filter_map(|(d, h)| Some((d.parse().ok()?, h.as_str()?.to_string()))).collect())
                    .unwrap_or_default();
                let recs = self.history.as_ref().map(|h| h.differing(&theirs)).unwrap_or_default();
                let mut batch: Vec<Rec> = Vec::new();
                let mut size = 0;
                for r in recs {
                    size += serde_json::to_string(&r).map_or(0, |s| s.len());
                    batch.push(r);
                    if size > BATCH_BYTES {
                        out.extend(self.sealed(crypt, from, &json!({ "t": "recs", "r": std::mem::take(&mut batch) })));
                        size = 0;
                    }
                }
                if !batch.is_empty() {
                    out.extend(self.sealed(crypt, from, &json!({ "t": "recs", "r": batch })));
                }
                if !self.days_sent.contains(&from) {
                    out.extend(self.days_msg(crypt, from));
                }
            }
            "recs" => {
                if !self.trusted(from) {
                    return (out, false);
                }
                let recs: Vec<Rec> = v["r"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| serde_json::from_value::<Rec>(r.clone()).ok())
                    .filter(|r| r.t <= roomhist::now_ms() + 86_400_000 && r.verify(&room) && self.known(&r.a))
                    .collect();
                return (out, self.keep_recs(recs) > 0);
            }
            _ => {}
        }
        (out, false)
    }

    /// A text channel's saved messages for the page, leaving out the ones
    /// the room still has (shown as they are).
    pub fn view(&self, chan: Option<&str>, live: &HashSet<String>) -> Vec<Value> {
        let (Some(h), Some(c)) = (self.history.as_ref(), chan) else { return Vec::new() };
        h.view(c, VIEW).into_iter().filter(|m| !m["uid"].as_str().is_some_and(|u| live.contains(u))).collect()
    }

    /// True if we're the saved room's owner.
    pub fn am_owner(&mut self) -> bool {
        let owner = self.room.as_ref().map(|r| r.owner.clone()).unwrap_or_default();
        !owner.is_empty() && self.my_key().is_some_and(|k| k == owner)
    }

    /// Our key for one saved hub (to make a room in it as its owner).
    pub fn key_for(&mut self, hub: &str) -> Option<String> {
        if let Some(i) = self.ids.get(hub) {
            return Some(i.public());
        }
        let id = Identity::load_or_make(self.hubs.get(hub)?.dir.as_ref()?).ok()?;
        let k = id.public();
        self.ids.insert(hub.to_string(), id);
        Some(k)
    }

    /// For the page: the saved room we're in (whether it's kept here, or
    /// the page should ask for its password), our saved hubs (to make a
    /// saved room in), and the saved rooms on this PC.
    pub fn json(&self) -> Value {
        let ctx = self.ctx();
        let now = crate::hubstore::now();
        let hub_json = |h: &HubCtx| json!({ "id": h.hub, "name": h.name, "expiresIn": h.expires.saturating_sub(now) });
        let mut hubs: Vec<&HubCtx> = self.hubs.values().collect();
        hubs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.hub.cmp(&b.hub)));
        json!({
            "busy": self.busy,
            // Passwords shorter than this are called weak (but allowed).
            "weakBelow": roomhist::WEAK_BELOW,
            "error": self.error,
            "notice": self.notice,
            "room": self.room.as_ref().map(|r| json!({
                "id": r.id,
                "hub": r.hub,
                "hubName": ctx.map(|c| c.name.clone()),
                "expiresIn": ctx.map(|c| c.expires.saturating_sub(now)),
                "inHub": ctx.is_some(),
                // A copy is on this PC (ask for its password), or not (ask
                // for a new one).
                "saved": self.stub(&r.id).is_some(),
                "open": self.opened.as_ref().is_some_and(|o| o.room().id == r.id),
                "declined": self.declined,
                "count": self.history.as_ref().map_or(0, |h| h.len()),
            })),
            "hubs": hubs.iter().map(|h| hub_json(h)).collect::<Vec<_>>(),
            "rooms": self.stubs.iter().filter_map(|s| {
                let h = self.hubs.get(&s.hub)?;
                Some(json!({ "id": s.id, "name": s.name, "hub": s.hub, "hubName": h.name, "expiresIn": h.expires.saturating_sub(now) }))
            }).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_hub_setup() -> (PathBuf, String, String, String, Identity, Identity, SavedRoom) {
        let root = std::env::temp_dir().join(format!("kc-voip-hist-{}", roomhist::new_uid()));
        let my_dir = root.join("hub-me");
        let peer_dir = root.join("hub-peer");
        std::fs::create_dir_all(&my_dir).unwrap();
        std::fs::create_dir_all(&peer_dir).unwrap();
        let me = Identity::load_or_make(&my_dir).unwrap();
        let peer = Identity::load_or_make(&peer_dir).unwrap();
        let hub = crate::hubstore::new_id();
        let room_id = roomhist::new_uid();
        let chan_uid = roomhist::new_uid();
        let room = SavedRoom {
            id: room_id,
            hub: hub.clone(),
            name: "Hangout".into(),
            owner: me.public(),
            chans: vec![roomhist::Chan { uid: chan_uid.clone(), name: "general".into(), topic: String::new(), ttl: 0 }],
            voice: vec!["General".into()],
            seen: Vec::new(),
        };
        (root, hub, chan_uid, my_dir.to_string_lossy().to_string(), me, peer, room)
    }

    fn hub_ctx(hub: &str, dir: &PathBuf, peer: Option<(&Identity, &str)>, me: (&Identity, &str)) -> HubCtx {
        let mut keys = HashMap::new();
        keys.insert(me.0.public(), me.1.to_string());
        if let Some((p, name)) = peer {
            keys.insert(p.public(), name.to_string());
        }
        HubCtx {
            hub: hub.to_string(),
            name: "Test Hub".into(),
            expires: crate::hubstore::now() + 3600,
            keys,
            dir: Some(dir.clone()),
            rooms: Vec::new(),
            mine: None,
            ..Default::default()
        }
    }

    fn signed_chat(room: &str, chan: &str, sender: &Identity, who: &str, text: &str, ts: u64) -> Value {
        let rec = Rec {
            k: "m".into(),
            u: roomhist::new_uid(),
            c: chan.into(),
            t: ts,
            n: who.into(),
            x: text.into(),
            ..Default::default()
        }
        .signed(room, sender);
        json!({ "text": text, "from": 2, "channel": 1, "h": rec })
    }

    #[test]
    fn saves_other_members_messages_and_buffers_until_unlocked_or_key_arrives() {
        let (root, hub, chan, my_dir, me, peer, room) = test_hub_setup();
        let store = Store::at(root.join("voip"));
        let mut hist = Hist::with_store(store.clone());

        // Set hub WITH peer's signing key already known.
        let mut peer_ctx = Hist::with_store(Store::at(root.join("peer-sender")));
        peer_ctx.set_hubs(vec![hub_ctx(&hub, &root.join("hub-peer"), Some((&me, "Me")), (&peer, "Friend"))]);

        hist.set_hubs(vec![hub_ctx(&hub, &PathBuf::from(&my_dir), Some((&peer, "Friend")), (&me, "Me"))]);
        let tcs = vec![json!({ "id": 1, "uid": chan, "name": "general", "topic": "", "ttl": 0 })];
        let vcs = vec![json!({ "id": 1, "name": "General" })];
        hist.on_room(
            Some(RoomRef { id: room.id.clone(), hub: hub.clone(), owner: room.owner.clone() }),
            "Hangout",
            &tcs,
            &vcs,
        );

        // 1. Message arrives BEFORE unlock: buffered in memory, saved as soon as unlocked.
        let now = roomhist::now_ms();
        let mut early = signed_chat(&room.id, &chan, &peer, "Friend", "before unlock", now);
        hist.on_chat(&mut early, Some(chan.clone()));
        assert!(early["uid"].as_str().is_some(), "uid should still be assigned");

        let opened = store.create(room.clone(), "pw").unwrap();
        hist.on_opened(opened);

        // 2. Peer message while unlocked saves immediately.
        let mut live_peer = signed_chat(&room.id, &chan, &peer, "Friend", "after unlock", now + 1);
        hist.on_chat(&mut live_peer, Some(chan.clone()));

        // 3. Message from a hub member whose key wasn't in c.keys yet buffers until set_hubs delivers it.
        let late_dir = root.join("hub-late");
        std::fs::create_dir_all(&late_dir).unwrap();
        let late_peer = Identity::load_or_make(&late_dir).unwrap();
        let mut late_msg = signed_chat(&room.id, &chan, &late_peer, "Late", "late key", now + 2);
        hist.on_chat(&mut late_msg, Some(chan.clone()));

        // Stranger whose key is never added to the hub must not be saved.
        let stranger = Identity::new_random();
        let mut stranger_msg = signed_chat(&room.id, &chan, &stranger, "Stranger", "untrusted", now + 3);
        hist.on_chat(&mut stranger_msg, Some(chan.clone()));

        // Not saved yet for late_peer or stranger.
        let saved_now: Vec<String> = hist
            .view(Some(&chan), &HashSet::new())
            .into_iter()
            .filter_map(|v| v["text"].as_str().map(str::to_string))
            .collect();
        assert_eq!(saved_now, vec!["before unlock", "after unlock"]);

        // Now hub sync brings late_peer's key into c.keys.
        let mut updated_ctx = hub_ctx(&hub, &PathBuf::from(&my_dir), Some((&peer, "Friend")), (&me, "Me"));
        updated_ctx.keys.insert(late_peer.public(), "Late".into());
        hist.set_hubs(vec![updated_ctx]);

        // Re-open fresh from encrypted store on disk to prove persistence.
        hist.leave_room();
        let unlocked = store.unlock(&room.id, "pw").unwrap();
        let mut verify_hist = Hist::with_store(store);
        verify_hist.set_hubs(vec![hub_ctx(&hub, &PathBuf::from(&my_dir), Some((&peer, "Friend")), (&me, "Me"))]);
        verify_hist.on_room(
            Some(RoomRef { id: room.id.clone(), hub: hub.clone(), owner: room.owner.clone() }),
            "Hangout",
            &tcs,
            &vcs,
        );
        verify_hist.on_opened(unlocked);

        let texts: Vec<String> = verify_hist
            .view(Some(&chan), &HashSet::new())
            .into_iter()
            .filter_map(|v| v["text"].as_str().map(str::to_string))
            .collect();
        assert_eq!(texts, vec!["before unlock", "after unlock", "late key"]);
        let _ = std::fs::remove_dir_all(root);
    }
}
