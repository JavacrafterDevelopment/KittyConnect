//! Saved hubs: a hub kept for up to 13 weeks, so it can be opened again
//! with the same code, by anyone in it who saved it.
//!
//! Each person who saves a hub has their own TailCat key for it, made with
//! the official `tailcat genkey --fixed-region` (with TailCat's WireGuard
//! pre-shared key, as always), so their code is the same every time they
//! open it; and a fixed local port, which the code names. It's served with
//! `--hybrid` (TailCat's post-quantum handshake, 0.18.0 on), and the code is
//! that hybrid address: [`crate::tailcat::to_hybrid`] works it out from the
//! key's own address, so it's known before the hub is first opened.
//!
//! Hub codes saved before 0.18.0 aren't hybrid. Every hub code that's
//! loaded or comes in is turned into its hybrid form ([`clean_code`]), which
//! is exactly the code its owner's 0.18.0 serves with the same key: so saved
//! hubs and address books move over by themselves, keys, names and times
//! kept, on each PC, without anyone being online. What everyone's
//! copies share is the hub's id, name and expiry, and its address book:
//! each person's hub code, so anyone can scan for whoever has it open.
//! What's shared *in* a hub (rooms, files, ports, folders) still gets new
//! keys every time.
//!
//! The address book is versioned: every entry (someone saved it, or changed
//! their name) and every deletion carries when it happened, and copies merge
//! code by code, newest wins. So whatever order people come back in, after
//! weeks away or not, everyone ends up with the same book: an old copy can't
//! bring back someone deleted or an old name, and saving again after a
//! delete brings them back.
//!
//! On disk, in the data folder: `hubs/<id>/hub.json` and
//! `hubs/<id>/key.private.json` (TailCat's own key file). An expired hub is
//! deleted, key and all.
//!
//! Every saved hub and every address book entry also says which format it
//! was made in (`v`; a file or message from before formats were numbered
//! has none, which reads as 0, the oldest). That's so a release that breaks
//! old saved hubs can drop them: raise [`HUB_FORMAT`], set
//! [`MIN_HUB_FORMAT`] to the oldest format that still works, and turn on
//! [`DROP_OUTDATED`]. With it off (the default) nothing is ever dropped for
//! its format, whatever the numbers say.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::code::{self, Kind};

/// The longest a hub can be kept: 13 weeks.
pub const MAX_LIFE: u64 = 13 * 7 * 24 * 3600;
/// And the shortest: an hour.
pub const MIN_LIFE: u64 = 3600;
/// The most people an address book remembers.
pub const MAX_BOOK: usize = 64;
/// Codes deleted from a hub, remembered so an old copy can't bring them back.
pub const MAX_GONE: usize = 128;

/// The format this version saves hubs and address book entries in. Raise it
/// whenever saved hubs or codes change in a way older ones can't follow.
/// (0: from before formats were numbered, up to 0.17.0; 1: 0.18.0 on, with
/// hybrid hub codes.)
pub const HUB_FORMAT: u32 = 1;
/// The oldest format still kept, when [`DROP_OUTDATED`] is on.
pub const MIN_HUB_FORMAT: u32 = 0;
/// Off by default. Turn it on in a release that breaks old saved hubs: then
/// at startup every saved hub older than [`MIN_HUB_FORMAT`] is deleted, key
/// and all, and address book entries older than it are dropped (from our
/// own books, and from whatever books arrive).
pub const DROP_OUTDATED: bool = false;

/// The oldest format kept right now: None if nothing is dropped.
pub fn keep_from() -> Option<u32> {
    DROP_OUTDATED.then_some(MIN_HUB_FORMAT)
}

fn outdated(v: u32, keep_from: Option<u32>) -> bool {
    keep_from.is_some_and(|min| v < min)
}

/// One person's code for the hub.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub code: String,
    /// When they saved it, or last changed their name (seconds since 1970;
    /// 0 from KittyConnect 0.12.0, which didn't say).
    #[serde(default)]
    pub at: u64,
    /// The format the code was made in ([`HUB_FORMAT`]; 0 if it didn't say).
    #[serde(default)]
    pub v: u32,
    /// Their key for signing saved room history in this hub (base64
    /// Ed25519, 0.20.7 on; empty before), so everyone can check that a
    /// merged message really is theirs (see [`crate::roomhist`]).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sign: String,
    /// Their fixed address for the saved rooms of this hub they host (a
    /// `kitty:voip:` code, 0.20.9 on; empty before), so anyone opening a
    /// saved room can look for whoever has it open, hub open or not.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room: String,
}

/// A room address from a message: a hybrid `kitty:voip:` code written out
/// clean, or nothing.
pub fn clean_room(s: &str) -> String {
    code::parse(s)
        .ok()
        .filter(|c| c.kind == Kind::Voip && crate::tailcat::to_hybrid(&c.addr).as_deref() == Some(c.addr.as_str()))
        .and_then(|c| code::canonical(&c))
        .unwrap_or_default()
}

/// A signing key from a message: a real Ed25519 key, or nothing.
pub fn clean_sign(s: &str) -> String {
    if crate::roomhist::is_key(s) {
        s.to_string()
    } else {
        String::new()
    }
}

/// A code deleted from the hub, and when.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gone {
    pub code: String,
    #[serde(default)]
    pub at: u64,
}

/// Reads deleted codes saved by 0.12.0 (plain codes) or later (with times).
fn gone_any<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Gone>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Any {
        Code(String),
        Full(Gone),
    }
    let v: Vec<Any> = Vec::deserialize(d)?;
    Ok(v.into_iter().map(|a| match a {
        Any::Code(code) => Gone { code, at: 0 },
        Any::Full(g) => g,
    }).collect())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Saved {
    /// The hub's id, the same in everyone's copy (32 hex digits).
    pub id: String,
    pub name: String,
    /// When it's deleted, in seconds since 1970.
    pub expires: u64,
    /// The local port our copy's server listens on (our code names it).
    pub port: u16,
    /// Our own code for it.
    pub code: String,
    #[serde(default)]
    pub book: Vec<Entry>,
    #[serde(default, deserialize_with = "gone_any")]
    pub gone: Vec<Gone>,
    /// When the address book last changed (0: not since it was saved).
    #[serde(default)]
    pub updated: u64,
    /// The format it was saved in ([`HUB_FORMAT`]; 0 if it didn't say).
    #[serde(default)]
    pub v: u32,
    /// Our fixed address for the saved rooms of this hub we host: the local
    /// port the room listens on, and its code (our own TailCat key for it,
    /// `room.key.private.json`, made with `tailcat genkey` like the hub's).
    /// 0 and empty until it's made (0.20.9 on).
    #[serde(default)]
    pub room_port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub room_code: String,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A hub id: exactly 32 lowercase hex digits (it names a folder, and comes
/// over the network).
pub fn is_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn new_id() -> String {
    crate::peers::secret()[..32].to_string()
}

/// How long to keep a hub, kept within an hour and 13 weeks.
pub fn clamp_life(secs: u64) -> u64 {
    secs.clamp(MIN_LIFE, MAX_LIFE)
}

/// Where saved hubs live: `hubs/` in the data folder.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    /// The oldest format kept ([`keep_from`]).
    keep_from: Option<u32>,
}

impl Default for Store {
    fn default() -> Store {
        Store { root: crate::portable::data_dir().join("hubs"), keep_from: keep_from() }
    }
}

impl Store {
    /// Somewhere else (the end-to-end check runs two apps on one PC).
    #[cfg(test)]
    pub fn at(root: PathBuf) -> Store {
        Store { root, keep_from: keep_from() }
    }

    /// As if [`DROP_OUTDATED`] were on, keeping `min` and newer.
    #[cfg(test)]
    pub fn keeping_from(mut self, min: u32) -> Store {
        self.keep_from = Some(min);
        self
    }

    fn dir(&self, id: &str) -> Option<PathBuf> {
        is_id(id).then(|| self.root.join(id))
    }

    /// A saved hub's folder, if it's saved here (our signing key for its
    /// saved rooms' history lives there too).
    pub fn dir_of(&self, id: &str) -> Option<PathBuf> {
        self.dir(id).filter(|d| d.is_dir())
    }

    /// Where TailCat keeps our key for this hub.
    pub fn key_path(&self, id: &str) -> Option<PathBuf> {
        self.dir(id).map(|d| d.join("key.private.json"))
    }

    /// Where TailCat keeps our key for hosting this hub's saved rooms.
    pub fn room_key_path(&self, id: &str) -> Option<PathBuf> {
        self.dir(id).map(|d| d.join("room.key.private.json"))
    }

    /// Every saved hub that hasn't expired, soonest to expire first. Expired
    /// or broken ones are deleted, and so are outdated ones when
    /// [`DROP_OUTDATED`] is on (and their outdated address book entries
    /// dropped).
    pub fn load_all(&self) -> Vec<Saved> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&self.root) else { return out };
    let now = now();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !is_id(&name) {
            continue;
        }
        let saved = std::fs::read(e.path().join("hub.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Saved>(&b).ok())
            .filter(|s| s.id == name && s.expires > now && self.key_path(&s.id).is_some_and(|k| k.is_file()))
            .filter(|s| !outdated(s.v, self.keep_from));
        match saved.and_then(|mut s| {
            let migrated = migrate(&mut s)?;
            if drop_outdated(&mut s.book, self.keep_from) || migrated {
                let _ = self.store(&s);
            }
            Some(s)
        }) {
            Some(s) => out.push(s),
            None => self.delete(&name),
        }
    }
    out.sort_by_key(|s| s.expires);
    out
    }

    pub fn store(&self, s: &Saved) -> Result<(), String> {
    let d = self.dir(&s.id).ok_or("Bad hub id.")?;
    std::fs::create_dir_all(&d).map_err(|e| format!("Couldn't save the hub: {e}"))?;
    let tmp = d.join("hub.json.part");
    let json = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, json).map_err(|e| format!("Couldn't save the hub: {e}"))?;
    std::fs::rename(&tmp, d.join("hub.json")).map_err(|e| format!("Couldn't save the hub: {e}"))
    }

    /// Deletes a saved hub, key and all.
    pub fn delete(&self, id: &str) {
        if let Some(d) = self.dir(id) {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// Makes the folder for a new saved hub, so TailCat can write its key there.
    pub fn prepare(&self, id: &str) -> Result<PathBuf, String> {
        let d = self.dir(id).ok_or("Bad hub id.")?;
        std::fs::create_dir_all(&d).map_err(|e| format!("Couldn't save the hub: {e}"))?;
        self.key_path(id).ok_or_else(|| "Bad hub id.".into())
    }
}

/// An address book entry as it arrives: a hub code (written out clean), a
/// name, when, and the format the code was made in. None if it isn't one.
pub fn entry(name: &str, code_text: &str, at: u64, v: u32) -> Option<Entry> {
    let mut name = crate::hub::clean(name, crate::peers::MAX_NAME);
    if name.is_empty() {
        name = "Someone".into();
    }
    Some(Entry { name, code: clean_code(code_text)?, at: when(at), v, ..Entry::default() })
}

/// A format number from a message (`"v"`): 0 if it doesn't say.
pub fn format_from(msg: &serde_json::Value) -> u32 {
    msg["v"].as_u64().and_then(|v| u32::try_from(v).ok()).unwrap_or(0)
}

/// Drops address book entries older than `keep_from`. True if any went.
fn drop_outdated(book: &mut Vec<Entry>, keep_from: Option<u32>) -> bool {
    let before = book.len();
    book.retain(|e| !outdated(e.v, keep_from));
    book.len() != before
}

/// A hub code written out clean, in its hybrid form (one from before
/// 0.18.0 turns into the code the same key has now). None if it isn't one.
pub fn clean_code(code_text: &str) -> Option<String> {
    let mut c = code::parse(code_text).ok().filter(|c| c.kind == Kind::Hub)?;
    c.addr = crate::tailcat::to_hybrid(&c.addr)?;
    code::canonical(&c)
}

/// Moves a saved hub from before 0.18.0 to hybrid codes: our own code, and
/// every code in its address book and deletions, each turned into its
/// hybrid form (names and times kept, so everyone's copies still merge the
/// same), and the hub marked as this version's format ([`HUB_FORMAT`]),
/// since it's now just what this version saves. Some(true) if anything
/// changed; None if our own code can't be.
pub fn migrate(s: &mut Saved) -> Option<bool> {
    let before = (s.code.clone(), s.book.clone(), s.gone.clone(), s.v);
    s.code = clean_code(&s.code)?;
    let (mut book, mut gone) = (Vec::new(), Vec::new());
    let entries: Vec<Entry> = s.book.iter().filter_map(|e| Some(Entry { code: clean_code(&e.code)?, ..e.clone() })).collect();
    let deletes: Vec<Gone> = s.gone.iter().filter_map(|g| Some(Gone { code: clean_code(&g.code)?, at: g.at })).collect();
    merge(&mut book, &mut gone, &entries, &deletes);
    // Merging from nothing keeps each entry's own time (from our copy, so
    // no later than a day ahead anyway); the order stays as it was.
    s.book = book;
    s.gone = gone;
    s.v = s.v.max(HUB_FORMAT);
    Some((s.code.clone(), s.book.clone(), s.gone.clone(), s.v) != before)
}

/// A time from someone else's copy: never more than a day ahead of ours, so a
/// wrong clock can't make its change win for good.
fn when(at: u64) -> u64 {
    at.min(now() + 24 * 3600)
}

/// Merges another copy's book into ours, code by code, newest wins: an entry
/// (someone saved it, or renamed) against our entry for that code, or
/// against a deletion. A deletion wins a tie. Keeps the book within
/// [`MAX_BOOK`] and the deletions within [`MAX_GONE`]. With
/// [`DROP_OUTDATED`] on, outdated entries are dropped, ours and theirs. True
/// if anything changed.
pub fn merge(book: &mut Vec<Entry>, gone: &mut Vec<Gone>, entries: &[Entry], deletes: &[Gone]) -> bool {
    merge_keeping(book, gone, entries, deletes, keep_from())
}

fn merge_keeping(book: &mut Vec<Entry>, gone: &mut Vec<Gone>, entries: &[Entry], deletes: &[Gone], keep_from: Option<u32>) -> bool {
    let (book_before, gone_before) = (book.clone(), gone.clone());
    drop_outdated(book, keep_from);
    for d in deletes {
        let Some(code) = clean_code(&d.code) else { continue };
        let at = when(d.at);
        match gone.iter_mut().find(|g| g.code == code) {
            Some(g) => g.at = g.at.max(at),
            None => gone.push(Gone { code: code.clone(), at }),
        }
        let at = gone.iter().find(|g| g.code == code).map_or(at, |g| g.at);
        book.retain(|e| !(e.code == code && e.at <= at));
    }
    for e in entries {
        if outdated(e.v, keep_from) {
            continue;
        }
        let (sign, room) = (clean_sign(&e.sign), clean_room(&e.room));
        let Some(mut e) = entry(&e.name, &e.code, e.at, e.v) else { continue };
        e.sign = sign;
        e.room = room;
        if let Some(g) = gone.iter().find(|g| g.code == e.code) {
            if g.at >= e.at {
                continue;
            }
            // Saved again after it was deleted.
            gone.retain(|g| g.code != e.code);
        }
        if let Some(b) = book.iter_mut().find(|b| b.code == e.code) {
            // The same code is the same format, whoever says so; an old copy
            // that doesn't say can't make it look older.
            let v = b.v.max(e.v);
            if e.at > b.at {
                // A newer entry from an app (or a clock slightly ahead / name
                // change) that leaves out the signing key or room address
                // keeps the ones we already know.
                let sign = if e.sign.is_empty() { std::mem::take(&mut b.sign) } else { e.sign.clone() };
                let room = if e.room.is_empty() { std::mem::take(&mut b.room) } else { e.room.clone() };
                *b = e;
                b.sign = sign;
                b.room = room;
            } else {
                // An entry from a copy that knows their signing key or room
                // address heals one that lost them (e.g. clock skew or rename).
                if b.sign.is_empty() && !e.sign.is_empty() {
                    b.sign = e.sign;
                }
                if b.room.is_empty() && !e.room.is_empty() {
                    b.room = e.room;
                }
            }
            b.v = v;
        } else if book.len() < MAX_BOOK {
            book.push(e);
        }
    }
    if gone.len() > MAX_GONE {
        gone.sort_by_key(|g| std::cmp::Reverse(g.at));
        gone.truncate(MAX_GONE);
    }
    *book != book_before || *gone != gone_before
}

/// Deleted codes as 0.12.0 reads them (plain codes, no times).
pub fn gone_codes(gone: &[Gone]) -> Vec<&str> {
    gone.iter().map(|g| g.code.as_str()).collect()
}

/// Deleted codes from a message: `goneAt` (with times) if it has it, else
/// `gone` (0.12.0: plain codes).
pub fn gone_from(msg: &serde_json::Value) -> Vec<Gone> {
    if let Some(list) = msg["goneAt"].as_array() {
        return list.iter().filter_map(|v| serde_json::from_value::<Gone>(v.clone()).ok()).collect();
    }
    msg["gone"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).map(|c| Gone { code: c.to_string(), at: 0 }).collect()).unwrap_or_default()
}

/// A local port for a new saved hub, kept for its whole life (its code
/// names it). Out of the range systems hand out for outgoing connections,
/// and free on both 127.0.0.1 and ::1 right now.
pub fn pick_port() -> Result<u16, String> {
    use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
    for _ in 0..200 {
        let mut b = [0u8; 2];
        let _ = getrandom::fill(&mut b);
        let port = 21000 + (u16::from_le_bytes(b) % 11000);
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port));
        let v6_free = match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::AddrInUse,
        };
        if v4.is_ok() && v6_free {
            return Ok(port);
        }
    }
    Err("Couldn't find a free port for the hub.".into())
}

/// A made-up tailcat address with a pre-shared key, `n` in every byte of
/// its keys, hybrid or not (as TailCat 0.8.0 lays one out), for tests.
#[cfg(test)]
pub fn test_addr(n: u8, hybrid: bool) -> String {
    use base64::Engine as _;
    let mut b = vec![if hybrid { 0xa5 } else { 0xa4 }];
    for k in [b'p', b'k'] {
        b.extend([0x61, k, 0x58, 0x20]);
        b.extend([n; 32]);
    }
    if hybrid {
        b.extend([0x61, b'q', 0x50]);
        b.extend([n; 16]);
        b.extend([0x61, b'y', 0xf5]);
    } else {
        b.extend([0x61, b'q', 0x58, 0x20]);
        b.extend([n; 32]);
    }
    b.extend([0x61, b'i', 0x01]);
    format!("tc{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr_a() -> String {
        test_addr(1, true)
    }

    fn addr_b() -> String {
        test_addr(2, true)
    }

    #[test]
    fn ids_and_lives() {
        assert!(is_id(&new_id()));
        assert!(!is_id("../../etc"));
        assert!(!is_id(&"A".repeat(32)));
        assert!(!is_id(&"a".repeat(31)));
        assert_eq!(clamp_life(10), MIN_LIFE);
        assert_eq!(clamp_life(MAX_LIFE * 4), MAX_LIFE);
        assert_eq!(clamp_life(3 * 24 * 3600), 3 * 24 * 3600);
        assert!(Store::default().key_path("../x").is_none());
    }

    fn e(name: &str, code: &str, at: u64) -> Entry {
        Entry { name: name.into(), code: code.into(), at, ..Entry::default() }
    }

    fn g(code: &str, at: u64) -> Gone {
        Gone { code: code.into(), at }
    }

    #[test]
    fn the_address_book_merges_and_remembers_deletions() {
        let a = code::hub(21001, &addr_a());
        let b = code::hub(21002, &addr_b());
        let (mut book, mut gone) = (Vec::new(), Vec::new());
        assert!(merge(&mut book, &mut gone, &[e("Kit", &format!("`{a}`"), 100)], &[]));
        assert_eq!(book, vec![e("Kit", &a, 100)]);
        // Not a hub code: left out.
        assert!(!merge(&mut book, &mut gone, &[e("x", &code::voip(1, &addr_a()), 100)], &[]));
        // A newer name for the same code replaces it.
        assert!(merge(&mut book, &mut gone, &[e("Kitty", &a, 200)], &[]));
        assert_eq!(book.len(), 1);
        // Deleted codes go, and an old copy can't bring them back.
        assert!(merge(&mut book, &mut gone, &[e("Jo", &b, 300)], &[g(&a, 250)]));
        assert_eq!(book, vec![e("Jo", &b, 300)]);
        assert!(!merge(&mut book, &mut gone, &[e("Kitty", &a, 200)], &[]));
    }

    /// Away for two weeks with an old book: rejoining brings the new people
    /// in, and the old book changes nothing that's newer.
    #[test]
    fn room_addresses_ride_along_in_the_book_and_old_apps_cant_drop_them() {
        let room = code::voip(23000, &crate::tailcat::to_hybrid(&addr_a()).unwrap());
        assert_eq!(clean_room(&room), room);
        assert_eq!(clean_room("kitty:voip:nonsense"), "");
        assert_eq!(clean_room(&code::hub(23000, &addr_a())), "", "a hub code isn't a room address");
        let (mut book, mut gone) = (vec![e("Kit", &code::hub(21001, &addr_a()), 10)], Vec::new());
        // Kit's room address arrives with the same entry from a newer app.
        let with = Entry { room: room.clone(), ..e("Kit", &code::hub(21001, &addr_a()), 10) };
        assert!(merge(&mut book, &mut gone, &[with], &[]));
        assert_eq!(book[0].room, room);
        // A newer entry from an older app (a name change) keeps it.
        assert!(merge(&mut book, &mut gone, &[e("Kitty", &code::hub(21001, &addr_a()), 20)], &[]));
        assert_eq!((book[0].name.as_str(), book[0].room.as_str()), ("Kitty", room.as_str()));
        // Junk is never kept.
        let junk = Entry { room: "kitty:voip:junk".into(), ..e("Kitty", &code::hub(21001, &addr_a()), 30) };
        merge(&mut book, &mut gone, &[junk], &[]);
        assert_eq!(book[0].room, room);
    }

    #[test]
    fn signing_keys_survive_newer_entries_and_backfill_on_older_entries() {
        let kit = code::hub(21001, &addr_a());
        let dir = std::env::temp_dir().join(format!("kc-sign-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sign = crate::roomhist::Identity::load_or_make(&dir).unwrap().public();
        let (mut book, mut gone) = (vec![Entry { sign: sign.clone(), ..e("Kit", &kit, 100) }], Vec::new());

        // Newer entry from clock skew, rename, or room_key update omits sign: kept!
        assert!(merge(&mut book, &mut gone, &[e("Kitty", &kit, 200)], &[]));
        assert_eq!((book[0].name.as_str(), book[0].sign.as_str()), ("Kitty", sign.as_str()));

        // Invalid sign never overwrites valid sign.
        merge(&mut book, &mut gone, &[Entry { sign: "bad-key".into(), ..e("Kitty", &kit, 300) }], &[]);
        assert_eq!(book[0].sign, sign);

        // A copy whose entry lost its sign heals even if the entry carrying sign has an older timestamp.
        let (mut stale_book, mut stale_gone) = (vec![e("Kit", &kit, 500)], Vec::new());
        assert!(merge(&mut stale_book, &mut stale_gone, &[Entry { sign: sign.clone(), ..e("KitOld", &kit, 100) }], &[]));
        assert_eq!((stale_book[0].name.as_str(), stale_book[0].sign.as_str()), ("Kit", sign.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_copy_catches_up_and_cant_undo_anything() {
        let (kit, jo, sam, zed) = (code::hub(21001, &addr_a()), code::hub(21002, &addr_b()), code::hub(21003, &addr_a()), code::hub(21004, &addr_b()));
        // The hub's book now: Jo renamed, Sam joined, Zed joined and later left.
        let mut hub = vec![e("Kit", &kit, 10), e("Jo (new name)", &jo, 500), e("Sam", &sam, 600)];
        let mut hub_gone = vec![g(&zed, 700)];
        // Ours, from two weeks ago: Jo's old name, Zed still in it.
        let (mut mine, mut mine_gone) = (vec![e("Kit", &kit, 10), e("Jo", &jo, 20), e("Zed", &zed, 30)], vec![]);
        // We come back: we merge theirs, they merge ours.
        assert!(merge(&mut mine, &mut mine_gone, &hub, &hub_gone));
        merge(&mut hub, &mut hub_gone, &mine.clone(), &mine_gone.clone());
        for b in [&mine, &hub] {
            let names: Vec<&str> = b.iter().map(|x| x.name.as_str()).collect();
            assert_eq!(names, ["Kit", "Jo (new name)", "Sam"], "new people in, new name kept, Zed stays out");
        }
        // Zed saves it again later: they're back, for everyone.
        assert!(merge(&mut mine, &mut mine_gone, &[e("Zed", &zed, 800)], &[]));
        assert!(mine.iter().any(|x| x.code == zed));
        assert!(mine_gone.is_empty());
        // A clock far in the future can't win for good.
        merge(&mut mine, &mut mine_gone, &[e("Sam (from the future)", &sam, u64::MAX)], &[]);
        assert!(merge(&mut mine, &mut mine_gone, &[], &[g(&sam, now() + 2 * 24 * 3600)]), "a later delete still wins");
    }

    #[test]
    fn old_saved_files_still_load() {
        let old = r#"{"id":"00000000000000000000000000000000","name":"x","expires":1,"port":21000,"code":"c","book":[{"name":"Kit","code":"c"}],"gone":["d"]}"#;
        let s: Saved = serde_json::from_str(old).unwrap();
        assert_eq!((s.book[0].at, s.gone[0].clone()), (0, g("d", 0)));
        let msg = serde_json::json!({ "gone": ["d"] });
        assert_eq!(gone_from(&msg), vec![g("d", 0)]);
        let msg = serde_json::json!({ "gone": ["d"], "goneAt": [{ "code": "d", "at": 5 }] });
        assert_eq!(gone_from(&msg), vec![g("d", 5)]);
    }

    #[test]
    fn hub_codes_from_before_hybrid_turn_into_hybrid_ones() {
        let (old, new) = (code::hub(21001, &test_addr(1, false)), code::hub(21001, &addr_a()));
        assert_eq!(clean_code(&format!("`{old}`")), Some(new.clone()));
        assert_eq!(clean_code(&new), Some(new.clone()));
        // Someone's old code and their new one are the same person in a book.
        let (mut book, mut gone) = (Vec::new(), Vec::new());
        merge(&mut book, &mut gone, &[e("Kit", &old, 100)], &[]);
        assert!(!merge(&mut book, &mut gone, &[e("Kit", &new, 100)], &[]));
        assert_eq!(book, vec![e("Kit", &new, 100)]);
        // No pre-shared key: not a hub code we take.
        assert_eq!(clean_code("kitty:hub:21001:tcomFwWCCcjS5nKNqAod034nWoJZW0LZqDhhC8U_dKdnDRYQ8uNGFpGQEu"), None);
    }

    /// A hub saved by 0.17.0: on load, our code, the book and the deletions
    /// are hybrid codes, names and times as they were, saved that way, and
    /// the key untouched.
    #[test]
    fn a_saved_hub_from_before_hybrid_moves_over_on_load() {
        let st = Store::at(std::env::temp_dir().join(format!("kc-hubs-{}", new_id())));
        let old = |n: u8| code::hub(21000 + n as u16, &test_addr(n, false));
        let new = |n: u8| code::hub(21000 + n as u16, &test_addr(n, true));
        let s = Saved {
            id: new_id(),
            name: "Minecraft Hub".into(),
            expires: now() + 3600,
            port: 21001,
            code: old(1),
            book: vec![e("Kit", &old(1), 10), e("Jo", &old(2), 20), e("Sam (already new)", &new(3), 30)],
            gone: vec![g(&old(4), 40)],
            updated: 5,
            v: 0,
            room_port: 0,
            room_code: String::new(),
        };
        let key = st.prepare(&s.id).unwrap();
        std::fs::write(&key, "the key").unwrap();
        st.store(&s).unwrap();
        let check = |x: &Saved| {
            assert_eq!(x.code, new(1));
            assert_eq!(x.book, vec![e("Kit", &new(1), 10), e("Jo", &new(2), 20), e("Sam (already new)", &new(3), 30)]);
            assert_eq!(x.gone, vec![g(&new(4), 40)]);
            assert_eq!((x.port, x.updated, x.v), (21001, 5, HUB_FORMAT));
        };
        let loaded = st.load_all();
        check(&loaded[0]);
        // Saved that way, and the next load changes nothing.
        let on_disk: Saved = serde_json::from_slice(&std::fs::read(key.with_file_name("hub.json")).unwrap()).unwrap();
        check(&on_disk);
        let mut again = on_disk.clone();
        assert_eq!(migrate(&mut again), Some(false));
        assert_eq!(std::fs::read_to_string(&key).unwrap(), "the key");
        st.delete(&s.id);
    }

    #[test]
    fn saved_hubs_round_trip_and_expire() {
        let st = Store::at(std::env::temp_dir().join(format!("kc-hubs-{}", new_id())));
        let mut s = Saved {
            id: new_id(),
            name: "Minecraft Hub".into(),
            expires: now() + 3600,
            port: pick_port().unwrap(),
            code: code::hub(21001, &addr_a()),
            book: Vec::new(),
            gone: Vec::new(),
            updated: 0,
            v: HUB_FORMAT,
            room_port: 0,
            room_code: String::new(),
        };
        let key = st.prepare(&s.id).unwrap();
        std::fs::write(&key, "{}").unwrap();
        st.store(&s).unwrap();
        assert!(st.load_all().iter().any(|x| x.id == s.id && x.name == "Minecraft Hub"));
        s.expires = now() - 1;
        st.store(&s).unwrap();
        assert!(!st.load_all().iter().any(|x| x.id == s.id), "an expired hub is gone");
        assert!(!key.exists(), "key and all");
    }

    #[test]
    fn nothing_is_dropped_for_its_format_unless_turned_on() {
        assert!(!DROP_OUTDATED, "only a release that breaks old saved hubs turns this on");
        let old = r#"{"id":"00000000000000000000000000000000","name":"x","expires":1,"port":21000,"code":"c","book":[{"name":"Kit","code":"c"}]}"#;
        let s: Saved = serde_json::from_str(old).unwrap();
        assert_eq!((s.v, s.book[0].v), (0, 0), "no format: the oldest");
        assert_eq!(format_from(&serde_json::json!({ "op": "address" })), 0);
        assert_eq!(format_from(&serde_json::json!({ "v": 3 })), 3);
        // Off: an old entry merges like any other.
        let (mut book, mut gone) = (Vec::new(), Vec::new());
        assert!(merge(&mut book, &mut gone, &[e("Kit", &code::hub(21001, &addr_a()), 100)], &[]));
    }

    #[test]
    fn outdated_entries_are_dropped_when_turned_on() {
        let (kit, jo) = (code::hub(21001, &addr_a()), code::hub(21002, &addr_b()));
        let new = |name: &str, code: &str, at| Entry { v: 2, ..e(name, code, at) };
        let (mut book, mut gone) = (vec![e("Kit", &kit, 10), new("Jo", &jo, 20)], Vec::new());
        // Ours: Kit's entry is too old and goes; theirs: an old one doesn't come in.
        assert!(merge_keeping(&mut book, &mut gone, &[e("Sam", &code::hub(21003, &addr_a()), 30)], &[], Some(2)));
        assert_eq!(book, vec![new("Jo", &jo, 20)]);
        // A newer name from a copy that doesn't say its format: still format 2.
        let mut b2 = vec![new("Jo", &jo, 20)];
        merge(&mut b2, &mut Vec::new(), &[e("Joanna", &jo, 40)], &[]);
        assert_eq!(b2, vec![new("Joanna", &jo, 40)]);
    }

    #[test]
    fn outdated_saved_hubs_are_deleted_when_turned_on() {
        let root = std::env::temp_dir().join(format!("kc-hubs-{}", new_id()));
        let st = Store::at(root.clone());
        let save = |v: u32, book: Vec<Entry>| {
            let s = Saved { id: new_id(), name: format!("v{v}"), expires: now() + 3600, port: 21000, code: code::hub(21001, &addr_a()), book, gone: Vec::new(), updated: 0, v, room_port: 0, room_code: String::new() };
            std::fs::write(st.prepare(&s.id).unwrap(), "{}").unwrap();
            st.store(&s).unwrap();
            s
        };
        let old = save(0, Vec::new());
        let new = save(2, vec![e("Kit", &code::hub(21001, &addr_a()), 10), Entry { v: 2, ..e("Jo", &code::hub(21002, &addr_b()), 20) }]);
        // Off: both kept, as they are.
        assert_eq!(st.load_all().len(), 2);
        // On: the old hub is deleted, key and all; the new one keeps only its new entries.
        let loaded = Store::at(root).keeping_from(2).load_all();
        assert_eq!(loaded.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [new.id.as_str()]);
        assert_eq!(loaded[0].book.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["Jo"]);
        assert!(!st.key_path(&old.id).unwrap().exists());
        assert_eq!(st.load_all()[0].book.len(), 1, "and that's kept");
    }
}
