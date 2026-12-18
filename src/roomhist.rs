//! Saved voice room history: what was said in a saved room, kept on this PC
//! encrypted, and merged with the copies other members kept.
//!
//! Nothing here is ever written to disk in plain text, not even for a moment,
//! except a saved room's id, its hub and its name (so it can be listed and
//! found before it's unlocked):
//!
//! - **Each saved room has its own password**, set by each person for their
//!   own copy (it's never sent anywhere). The room's key, 32 random bytes,
//!   is kept only locked with a key made from that password by **Argon2id**
//!   (memory-hard, so guessing passwords on a GPU is slow and expensive).
//!   There is no recovery key: forgetting the password means deleting that
//!   room's copy ([`Store::create`] over it) and getting it back from friends.
//! - **Sealing**: **AES-256-GCM** with a fresh random 96-bit nonce for every
//!   piece, bound (as associated data) to what it is and which room it's
//!   for. Any change to a sealed piece, even one bit, makes it refuse to open.
//! - **On disk**, in the data folder: one folder per saved room,
//!   `voip/rooms/<room id>/`, with `room.json` (id, hub, name, the Argon2id
//!   settings and salt, the locked key, and the room's channels and owner,
//!   sealed) and `log.bin`: every message, edit, pin and delete, each sealed
//!   on its own and padded to a multiple of [`PAD`] bytes, added to the end.
//! - A saved room lasts as long as its hub: when the hub expires or is
//!   deleted, its rooms are deleted too ([`Store::sweep`]).
//!
//! What's saved is only what members could read anyway, in a saved room's
//! text channels: never DMs, never disappearing messages (they aren't even
//! signed for saving), and never files. A file, photo or video is saved as
//! just its kind, and shows as "Old file no longer available".
//!
//! **Merging**: every saved message has a permanent random id and is signed
//! (Ed25519) by whoever wrote it, with their key for the hub the room belongs
//! to (its public half is in the hub's address book). Records are merged one
//! by one, like the address book: a message is kept once by its id, the
//! newest edit by its author wins, the newest pin wins, and a delete (by the
//! author, or by the room's owner) always wins, so an old copy can never
//! bring a message back. Records anyone could have forged (a signature that
//! doesn't match, or a key that isn't in the address book) are dropped by the
//! caller before they get here; [`Rec::verify`] checks the signature.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Argon2id settings for new vaults: 256 MiB of memory, 3 passes, one lane.
/// About a second on a recent PC; every password guess costs the same.
pub const KDF_MEM_KIB: u32 = 256 * 1024;
pub const KDF_PASSES: u32 = 3;
pub const KDF_LANES: u32 = 1;
/// The weakest settings a vault file may ask for: a changed file can't make
/// guessing cheap.
const KDF_MIN_MEM_KIB: u32 = 19 * 1024;
const KDF_MAX_MEM_KIB: u32 = 4 * 1024 * 1024;
/// Passwords shorter than this are allowed, but the page calls them weak.
pub const WEAK_BELOW: usize = 8;
/// Records are padded to a multiple of this many bytes before sealing, so
/// the log doesn't give away how long each message is.
pub const PAD: usize = 128;
/// The most messages one saved room keeps (the oldest go first).
pub const MAX_MESSAGES: usize = 20_000;
/// Limits on what a record may hold (as the room allows).
const MAX_TEXT: usize = 2000;
const MAX_NAME: usize = 32;
const MAX_QUOTE: usize = 120;
const MAX_ROOM_NAME: usize = 40;
const MAX_CHANNELS: usize = 12;
const NONCE: usize = 12;
const TAG: usize = 16;

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

/// 32 lowercase hex digits: a room's, channel's or message's permanent id.
pub fn is_uid(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A new permanent id (16 random bytes, hex).
pub fn new_uid() -> String {
    crate::peers::secret()[..32].to_string()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

// ------------------------------------------------------------------ sealing

/// Seals with AES-256-GCM and a fresh random nonce: [nonce 12][ciphertext][tag 16].
fn seal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; NONCE];
    OsRng.fill_bytes(&mut nonce);
    let c = Aes256Gcm::new(key.into());
    let ct = c.encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad }).expect("AES-GCM sealing can't fail for these sizes");
    let mut out = Vec::with_capacity(NONCE + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

/// Opens what [`seal`] made. None if the key, the associated data or a single
/// bit of it is wrong.
fn open(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if sealed.len() < NONCE + TAG {
        return None;
    }
    let c = Aes256Gcm::new(key.into());
    c.decrypt(Nonce::from_slice(&sealed[..NONCE]), Payload { msg: &sealed[NONCE..], aad }).ok().map(Zeroizing::new)
}

/// A key of its own for one use of the history key (HKDF-SHA256).
fn subkey(master: &[u8; 32], label: &str, id: &str) -> Zeroizing<[u8; 32]> {
    let mut info = Vec::with_capacity(label.len() + id.len() + 1);
    info.extend_from_slice(label.as_bytes());
    info.push(0);
    info.extend_from_slice(id.as_bytes());
    let mut out = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(b"portside-history-v1"), master).expand(&info, out.as_mut()).expect("32 bytes is a valid length");
    out
}

/// The key that locks the history key, from the password (Argon2id).
fn password_key(password: &str, salt: &[u8], mem_kib: u32, passes: u32, lanes: u32) -> Result<Zeroizing<[u8; 32]>, String> {
    let params = argon2::Params::new(mem_kib, passes, lanes, Some(32)).map_err(|e| e.to_string())?;
    let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    a.hash_password_into(password.as_bytes(), salt, out.as_mut()).map_err(|e| e.to_string())?;
    Ok(out)
}

/// Writes a file whole or not at all (a `.part` file renamed over it).
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("Couldn't save the history: {e}"))?;
    }
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes).map_err(|e| format!("Couldn't save the history: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("Couldn't save the history: {e}"))
}

// -------------------------------------------------------------------- store

/// A saved room's file, `voip/rooms/<room id>/room.json`. Only what's needed
/// to find it without the password is in the clear (the room's id, its hub
/// and its name); its key is locked with the room password and its details
/// (owner, channels) are sealed.
#[derive(Clone, Serialize, Deserialize)]
struct RoomFile {
    v: u32,
    id: String,
    hub: String,
    name: String,
    kdf: String,
    m: u32,
    t: u32,
    p: u32,
    salt: String,
    /// The room's key, sealed with the password's key.
    key: String,
    /// The room's details ([`SavedRoom`]), sealed with the room's key.
    meta: String,
}

const ROOM_FORMAT: u32 = 2;

fn aad_for(label: &[u8], id: &str) -> Vec<u8> {
    let mut a = label.to_vec();
    a.extend_from_slice(id.as_bytes());
    a
}

/// A saved room on this PC, as it's listed before it's unlocked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stub {
    pub id: String,
    pub hub: String,
    pub name: String,
}

/// Saved rooms on this PC (`voip/` in the data folder), each locked with its
/// own password.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
    /// Argon2id memory for new rooms (tests use less).
    mem_kib: u32,
}

impl Default for Store {
    fn default() -> Store {
        Store { root: crate::portable::data_dir().join("voip"), mem_kib: KDF_MEM_KIB }
    }
}

impl Store {
    /// Somewhere else, with cheaper Argon2id (tests).
    #[cfg(test)]
    pub fn at(root: PathBuf) -> Store {
        Store { root, mem_kib: KDF_MIN_MEM_KIB }
    }

    fn dir(&self, id: &str) -> Option<PathBuf> {
        is_uid(id).then(|| self.root.join("rooms").join(id))
    }

    fn read(&self, id: &str) -> Option<RoomFile> {
        let bytes = std::fs::read(self.dir(id)?.join("room.json")).ok()?;
        let f: RoomFile = serde_json::from_slice(&bytes).ok()?;
        (f.v == ROOM_FORMAT && f.id == id && crate::hubstore::is_id(&f.hub)).then_some(f)
    }

    /// True if this room is saved on this PC.
    #[cfg(test)]
    pub fn exists(&self, id: &str) -> bool {
        self.read(id).is_some()
    }

    /// The saved rooms on this PC.
    pub fn list(&self) -> Vec<Stub> {
        let mut out: Vec<Stub> = std::fs::read_dir(self.root.join("rooms"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| self.read(&e.file_name().to_string_lossy()))
            .map(|f| Stub { name: clean_room_name(&f.name), id: f.id, hub: f.hub })
            .collect();
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        out
    }

    /// Saves a room with a new password, and opens it. Any copy already on
    /// this PC (its password forgotten) is deleted first.
    pub fn create(&self, room: SavedRoom, password: &str) -> Result<Opened, String> {
        if password.is_empty() {
            return Err("Type a password.".into());
        }
        let room = room.clean().ok_or("That room can't be saved.")?;
        self.delete(&room.id)?;
        let mut key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(key.as_mut());
        let mut salt = [0u8; 16];
        OsRng.fill_bytes(&mut salt);
        let pk = password_key(password, &salt, self.mem_kib, KDF_PASSES, KDF_LANES)?;
        let file = RoomFile {
            v: ROOM_FORMAT,
            id: room.id.clone(),
            hub: room.hub.clone(),
            name: String::new(),
            kdf: "argon2id".into(),
            m: self.mem_kib,
            t: KDF_PASSES,
            p: KDF_LANES,
            salt: b64(&salt),
            key: b64(&seal(&pk, &aad_for(KEY_AAD, &room.id), key.as_ref())),
            meta: String::new(),
        };
        let dir = self.dir(&room.id).ok_or("That room can't be saved.")?;
        let mut o = Opened { dir, key, room: room.clone(), file };
        o.write()?;
        Ok(o)
    }

    /// Opens a saved room with its password. Takes about a second (on purpose).
    pub fn unlock(&self, id: &str, password: &str) -> Result<Opened, String> {
        let f = self.read(id).ok_or("That room isn't saved on this PC.")?;
        if f.kdf != "argon2id" || !(KDF_MIN_MEM_KIB..=KDF_MAX_MEM_KIB).contains(&f.m) || !(1..=10).contains(&f.t) || !(1..=8).contains(&f.p) {
            return Err("This room's saved copy is damaged.".into());
        }
        let salt = unb64(&f.salt).filter(|s| s.len() >= 16).ok_or("This room's saved copy is damaged.")?;
        let pk = password_key(password, &salt, f.m, f.t, f.p)?;
        let plain = unb64(&f.key).and_then(|k| open(&pk, &aad_for(KEY_AAD, id), &k)).ok_or("That's not this room's password.")?;
        let key: [u8; 32] = plain.as_slice().try_into().map_err(|_| "This room's saved copy is damaged.".to_string())?;
        let key = Zeroizing::new(key);
        let meta = unb64(&f.meta).and_then(|m| open(&key, &aad_for(META_AAD, id), &m)).ok_or("This room's saved copy is damaged.")?;
        let room: SavedRoom = serde_json::from_slice(&meta).map_err(|_| "This room's saved copy is damaged.".to_string())?;
        let room = room.clean().filter(|r| r.id == id && r.hub == f.hub).ok_or("This room's saved copy is damaged.")?;
        Ok(Opened { dir: self.dir(id).ok_or("That room isn't saved on this PC.")?, key, room, file: f })
    }

    /// Deletes a saved room from this PC, history and all.
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let Some(dir) = self.dir(id) else { return Ok(()) };
        match std::fs::remove_dir_all(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Couldn't delete the saved room: {e}")),
        }
    }

    /// Deletes the saved rooms of hubs that are gone (expired or deleted),
    /// and anything else in the folder that isn't a saved room (cut short by
    /// a crash, or 0.20.7's single history password, whose rooms can't be
    /// moved over without it). Returns how many rooms went.
    pub fn sweep(&self, hubs: &[String]) -> usize {
        let mut gone = 0;
        for e in std::fs::read_dir(self.root.join("rooms")).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            match self.read(&name) {
                Some(f) if hubs.contains(&f.hub) => {}
                Some(_) => {
                    gone += 1;
                    let _ = std::fs::remove_dir_all(e.path());
                }
                None => {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        for old in ["vault.json", "index.bin", "vault.part", "index.part"] {
            let _ = std::fs::remove_file(self.root.join(old));
        }
        gone
    }
}

const KEY_AAD: &[u8] = b"portside-room-key-v2";
const META_AAD: &[u8] = b"portside-room-meta-v2";
const LOG_AAD: &[u8] = b"portside-room-log-v2";

fn clean_room_name(name: &str) -> String {
    let n = crate::voip::server::clean(name, MAX_ROOM_NAME);
    if n.is_empty() { "Hangout".into() } else { n }
}

// ------------------------------------------------------------- saved rooms

/// One of a saved room's text channels.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Chan {
    pub uid: String,
    pub name: String,
    #[serde(default)]
    pub topic: String,
    /// Its disappearing timer (seconds; 0: off).
    #[serde(default)]
    pub ttl: u64,
}

/// When someone in a saved room was last there: their signing key for the
/// hub (so their name comes from the hub's address book) and when (seconds
/// since 1970). Kept sealed with the room's details, and merged between
/// copies, latest wins.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Seen {
    pub k: String,
    pub at: u64,
}

/// The most people a saved room remembers as last seen.
pub const MAX_SEEN: usize = 64;

/// Merges `theirs` into `ours`, latest wins. True if ours changed.
pub fn merge_seen(ours: &mut Vec<Seen>, theirs: &[Seen]) -> bool {
    let mut changed = false;
    let now = crate::hubstore::now();
    for t in theirs.iter().filter(|t| is_key(&t.k) && t.at <= now + 86_400) {
        match ours.iter_mut().find(|o| o.k == t.k) {
            Some(o) if t.at > o.at => {
                o.at = t.at;
                changed = true;
            }
            Some(_) => {}
            None => {
                ours.push(t.clone());
                changed = true;
            }
        }
    }
    if ours.len() > MAX_SEEN {
        ours.sort_by_key(|o| std::cmp::Reverse(o.at));
        ours.truncate(MAX_SEEN);
    }
    changed
}

/// A saved room: everything needed to open it again.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedRoom {
    pub id: String,
    /// The saved hub it belongs to (its life, its address book).
    pub hub: String,
    pub name: String,
    /// The signing key (base64) of whoever made it: they can delete
    /// anyone's message for everyone, like a host.
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub chans: Vec<Chan>,
    /// Voice channel names, General first.
    #[serde(default)]
    pub voice: Vec<String>,
    /// Who has been in it, and when they were last there (0.20.9 on).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seen: Vec<Seen>,
}

impl SavedRoom {
    /// Checks a room's details as they come from the room or the page.
    pub fn clean(mut self) -> Option<SavedRoom> {
        if !is_uid(&self.id) || !crate::hubstore::is_id(&self.hub) {
            return None;
        }
        self.name = clean_room_name(&self.name);
        if !self.owner.is_empty() && !is_key(&self.owner) {
            self.owner.clear();
        }
        let mut seen = BTreeSet::new();
        self.chans.retain(|c| is_uid(&c.uid) && seen.insert(c.uid.clone()));
        self.chans.truncate(MAX_CHANNELS);
        for c in &mut self.chans {
            c.name = crate::voip::server::clean_text_channel(&c.name);
            if c.name.is_empty() {
                c.name = "channel".into();
            }
            c.topic = crate::voip::server::clean(&c.topic, 200);
            c.ttl = if crate::voip::server::TIMERS.contains(&c.ttl) { c.ttl } else { 0 };
        }
        self.voice = self.voice.iter().map(|v| crate::voip::server::clean(v, 32)).filter(|v| !v.is_empty()).take(8).collect();
        let seen = std::mem::take(&mut self.seen);
        merge_seen(&mut self.seen, &seen);
        Some(self)
    }
}

/// True if `s` is a base64 Ed25519 public key.
pub fn is_key(s: &str) -> bool {
    s.len() == 44 && unb64(s).is_some_and(|b| b.len() == 32 && VerifyingKey::from_bytes(b.as_slice().try_into().unwrap()).is_ok())
}

/// A saved room, unlocked: its key (cleared from memory when dropped), its
/// details, and its history log.
pub struct Opened {
    dir: PathBuf,
    key: Zeroizing<[u8; 32]>,
    room: SavedRoom,
    file: RoomFile,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened").field("room", &self.room.id).finish_non_exhaustive()
    }
}

impl Opened {
    pub fn room(&self) -> &SavedRoom {
        &self.room
    }

    /// Writes `room.json` again: its name and sealed details.
    fn write(&mut self) -> Result<(), String> {
        self.file.name = self.room.name.clone();
        let plain = Zeroizing::new(pad(serde_json::to_vec(&self.room).map_err(|e| e.to_string())?));
        self.file.meta = b64(&seal(&self.key, &aad_for(META_AAD, &self.room.id), &plain));
        write_atomic(&self.dir.join("room.json"), &serde_json::to_vec_pretty(&self.file).map_err(|e| e.to_string())?)
    }

    /// Updates the room's name and channels (its id, hub and owner stay).
    pub fn put_room(&mut self, room: SavedRoom) -> Result<(), String> {
        let room = room.clean().ok_or("That room can't be saved.")?;
        let owner = if self.room.owner.is_empty() { room.owner.clone() } else { self.room.owner.clone() };
        // Who was last seen when is kept, whatever the room says.
        let mut seen = self.room.seen.clone();
        merge_seen(&mut seen, &room.seen);
        let room = SavedRoom { id: self.room.id.clone(), hub: self.room.hub.clone(), owner, seen, ..room };
        if room == self.room {
            return Ok(());
        }
        self.room = room;
        self.write()
    }

    /// Who was last seen when, merged in (latest wins) and kept if it changed.
    pub fn put_seen(&mut self, seen: &[Seen]) -> Result<bool, String> {
        if !merge_seen(&mut self.room.seen, seen) {
            return Ok(false);
        }
        self.write().map(|_| true)
    }

    fn log_file(&self) -> PathBuf {
        self.dir.join("log.bin")
    }

    fn log_key(&self) -> Zeroizing<[u8; 32]> {
        subkey(&self.key, "log", &self.room.id)
    }

    /// The room's history, read back from its log.
    pub fn load(&self) -> History {
        let mut h = History { owner: self.room.owner.clone(), ..Default::default() };
        let Ok(bytes) = std::fs::read(self.log_file()) else { return h };
        let k = self.log_key();
        let aad = aad_for(LOG_AAD, &self.room.id);
        let mut at = 0;
        let mut recs = Vec::new();
        while at + 4 <= bytes.len() {
            let n = u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
            let Some(sealed) = bytes.get(at + 4..at + 4 + n) else { break };
            // A piece that doesn't open (cut short by a crash, or changed):
            // stop there; the next compaction writes only what opened.
            let Some(plain) = open(&k, &aad, sealed) else {
                h.damaged = true;
                break;
            };
            if let Ok(r) = serde_json::from_slice::<Rec>(&plain) {
                recs.push(r);
            }
            at += 4 + n;
        }
        if at < bytes.len() {
            h.damaged = true;
        }
        // Everything on disk was checked when it came in (and is sealed).
        h.apply_all(recs);
        h.dirty = 0;
        h
    }

    /// Adds records to the log.
    pub fn append(&self, recs: &[Rec]) -> Result<(), String> {
        if recs.is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("Couldn't save the history: {e}"))?;
        let bytes = self.frames(recs)?;
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.log_file()).map_err(|e| format!("Couldn't save the history: {e}"))?;
        f.write_all(&bytes).map_err(|e| format!("Couldn't save the history: {e}"))
    }

    /// Writes the log again with only what it holds now (after edits,
    /// deletes, expiry or damage).
    pub fn compact(&self, h: &mut History) -> Result<(), String> {
        let bytes = self.frames(&h.records())?;
        write_atomic(&self.log_file(), &bytes)?;
        h.dirty = 0;
        h.damaged = false;
        Ok(())
    }

    fn frames(&self, recs: &[Rec]) -> Result<Vec<u8>, String> {
        let k = self.log_key();
        let aad = aad_for(LOG_AAD, &self.room.id);
        let mut out = Vec::new();
        for r in recs {
            let plain = Zeroizing::new(pad(serde_json::to_vec(r).map_err(|e| e.to_string())?));
            let sealed = seal(&k, &aad, &plain);
            out.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
            out.extend_from_slice(&sealed);
        }
        Ok(out)
    }
}

/// Pads JSON with spaces (which JSON ignores) to a multiple of [`PAD`].
fn pad(mut v: Vec<u8>) -> Vec<u8> {
    let n = v.len().div_ceil(PAD).max(1) * PAD;
    v.resize(n, b' ');
    v
}

// ----------------------------------------------------------------- identity

/// Our signing key for one saved hub: in `hubs/<id>/sign.private.json`,
/// next to TailCat's own key for it (and deleted with it). Its public half
/// goes in the hub's address book.
pub struct Identity {
    key: SigningKey,
}

impl Identity {
    /// Ours for the hub whose folder is `dir`, made the first time.
    pub fn load_or_make(dir: &Path) -> Result<Identity, String> {
        let path = dir.join("sign.private.json");
        if let Some(sk) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| v["secret"].as_str().and_then(unb64))
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        {
            let sk = Zeroizing::new(sk);
            return Ok(Identity { key: SigningKey::from_bytes(&sk) });
        }
        if !dir.is_dir() {
            return Err("That hub isn't saved.".into());
        }
        let key = SigningKey::generate(&mut OsRng);
        let secret = Zeroizing::new(b64(key.as_bytes()));
        write_atomic(&path, json!({ "secret": *secret, "public": b64(key.verifying_key().as_bytes()) }).to_string().as_bytes())?;
        Ok(Identity { key })
    }

    #[cfg(test)]
    pub fn new_random() -> Identity {
        Identity { key: SigningKey::generate(&mut OsRng) }
    }

    /// The public half (base64), as it goes in the address book.
    pub fn public(&self) -> String {
        b64(self.key.verifying_key().as_bytes())
    }

    pub fn sign(&self, bytes: &[u8]) -> String {
        b64(&self.key.sign(bytes).to_bytes())
    }
}

/// Checks a signature (base64) by a public key (base64).
pub fn verify(key: &str, bytes: &[u8], sig: &str) -> bool {
    let (Some(k), Some(s)) = (unb64(key), unb64(sig)) else { return false };
    let (Ok(k), Ok(s)) = (<[u8; 32]>::try_from(k.as_slice()), <[u8; 64]>::try_from(s.as_slice())) else { return false };
    let Ok(vk) = VerifyingKey::from_bytes(&k) else { return false };
    vk.verify_strict(bytes, &Signature::from_bytes(&s)).is_ok()
}

/// What a member signs to show, inside one room and pair key, that the hub
/// key in the address book is theirs (see `voip::hist`).
pub fn hello_bytes(room: &str, safety: &str, key: &str) -> Vec<u8> {
    canon(b"portside-history-hello-v1", &[room, safety, key])
}

fn canon(domain: &[u8], parts: &[&str]) -> Vec<u8> {
    let mut b = domain.to_vec();
    for p in parts {
        b.extend_from_slice(&(p.len() as u32).to_be_bytes());
        b.extend_from_slice(p.as_bytes());
    }
    b
}

// ------------------------------------------------------------------ records

/// One saved change to a room's history: a message ("m"), an edit ("e"), a
/// pin or unpin ("p"), or a delete ("d"). Signed by `a`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Rec {
    pub k: String,
    /// The message's permanent id.
    pub u: String,
    /// Its text channel's permanent id ("m" only).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub c: String,
    /// When (milliseconds since 1970): sent, edited, pinned or deleted.
    pub t: u64,
    /// Who signed it (base64 public key).
    pub a: String,
    /// Their name when they sent it ("m").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub n: String,
    /// The text ("m", "e").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x: String,
    /// A file it had, by kind only: "photo", "video" or "file" ("m").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub f: String,
    /// The message it replies to, and the quote shown ("m").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub r: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ra: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rt: String,
    /// Pinned or not ("p").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub p: bool,
    /// A guest's message ("m", 0.21.1 on): someone in the room who isn't in
    /// the hub (so has no key of their own) wrote it, and `a` is the hub
    /// member who kept it, as they saw it. Its id comes from the message
    /// itself, so everyone who kept it keeps the same one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub g: bool,
    /// The signature over all of the above and the room's id.
    pub s: String,
}

/// A guest's message's permanent id: the same for everyone who saw it in
/// the room (from the room's own number and time for it, and what it said).
pub fn guest_uid(room: &str, chan: &str, id: u64, ts: u64, name: &str, text: &str) -> String {
    let (id, ts) = (id.to_string(), ts.to_string());
    let h = Sha256::digest(canon(b"portside-guest-msg-v1", &[room, chan, &id, &ts, name, text]));
    h[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// The kind of file a message had, from its (real) name.
pub fn file_kind(name: &str) -> &'static str {
    if crate::voip::server::is_image(name) {
        "photo"
    } else if crate::voip::server::is_video(name) {
        "video"
    } else {
        "file"
    }
}

/// What a saved file shows as.
pub fn stand_in(kind: &str) -> &'static str {
    match kind {
        "photo" => "Old photo no longer available",
        "video" => "Old video no longer available",
        _ => "Old file no longer available",
    }
}

impl Rec {
    fn bytes(&self, room: &str) -> Vec<u8> {
        let t = self.t.to_string();
        let p = if self.p { "1" } else { "0" };
        let mut parts = vec![room, &self.k, &self.u, &self.c, &t, &self.a, &self.n, &self.x, &self.f, &self.r, &self.ra, &self.rt, p];
        // Only guests' messages say so (every other record signs as before).
        if self.g {
            parts.push("g");
        }
        canon(b"portside-history-rec-v1", &parts)
    }

    /// Signs it as `me`, for `room`.
    pub fn signed(mut self, room: &str, me: &Identity) -> Rec {
        self.a = me.public();
        self.s = me.sign(&self.bytes(room));
        self
    }

    /// True if it's well formed and its signature is `a`'s, for `room`.
    pub fn verify(&self, room: &str) -> bool {
        self.well_formed() && verify(&self.a, &self.bytes(room), &self.s)
    }

    fn well_formed(&self) -> bool {
        let short = |s: &str, max: usize| s.chars().count() <= max && !s.chars().any(|c| c.is_control() && c != '\n');
        let kind_ok = match self.k.as_str() {
            "m" => is_uid(&self.c) && (!self.g || self.r.is_empty()) && ["", "photo", "video", "file"].contains(&self.f.as_str()) && (self.r.is_empty() || is_uid(&self.r)),
            "e" => self.c.is_empty() && self.f.is_empty() && self.r.is_empty(),
            "p" | "d" => self.c.is_empty() && self.x.is_empty() && self.f.is_empty() && self.r.is_empty(),
            _ => false,
        };
        kind_ok
            && is_uid(&self.u)
            && self.t > 0
            && self.a.len() == 44
            && self.s.len() == 88
            && short(&self.n, MAX_NAME)
            && short(&self.x, MAX_TEXT)
            && short(&self.ra, MAX_NAME)
            && short(&self.rt, MAX_QUOTE)
            && (self.k == "p" || !self.p)
            && (self.k == "m" || !self.g)
    }

    /// Which day it falls on, for comparing copies.
    fn day(&self) -> u64 {
        self.t / 86_400_000
    }

    /// Its fingerprint, for comparing copies (two records are the same only
    /// if their signatures are).
    fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.s.as_bytes()).into()
    }

    fn order(&self) -> u8 {
        match self.k.as_str() {
            "m" => 0,
            "e" => 1,
            "p" => 2,
            _ => 3,
        }
    }
}

/// Newest wins; a tie goes to the larger signature, so every copy picks the same.
fn newer(a: &Rec, b: &Rec) -> bool {
    (a.t, &a.s) > (b.t, &b.s)
}

#[derive(Clone, Debug)]
struct Msg {
    m: Rec,
    e: Option<Rec>,
    p: Option<Rec>,
}

/// A saved room's history in memory, as merged from every copy.
#[derive(Default, Debug)]
pub struct History {
    msgs: HashMap<String, Msg>,
    dels: HashMap<String, Rec>,
    /// Edits and pins for messages not here yet (from another day's records).
    orphans: Vec<Rec>,
    /// The room's owner (they can delete anyone's message).
    pub owner: String,
    /// Records added or superseded since the log was last written whole.
    pub dirty: usize,
    /// Part of the log wouldn't open: write it again from what did.
    pub damaged: bool,
}

const MAX_ORPHANS: usize = 2000;

impl History {
    pub fn len(&self) -> usize {
        self.msgs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.msgs.is_empty()
    }

    /// Applies records (already checked: signed, by someone in the address
    /// book), messages first. Returns the ones that changed anything, to add
    /// to the log.
    pub fn apply_all(&mut self, mut recs: Vec<Rec>) -> Vec<Rec> {
        recs.sort_by_key(|r| (r.order(), r.t));
        let mut out = Vec::new();
        for r in recs {
            if self.apply(r.clone()) {
                out.push(r);
            }
        }
        out
    }

    /// Applies one record. True if it changed anything.
    pub fn apply(&mut self, r: Rec) -> bool {
        match r.k.as_str() {
            "m" => {
                if let Some(old) = self.msgs.get_mut(&r.u) {
                    // A guest's message kept by two people: every copy keeps
                    // the same one of the two (the smaller signature).
                    if r.g && old.m.g && r.c == old.m.c && r.x == old.m.x && r.s < old.m.s {
                        old.m = r;
                        self.dirty += 1;
                        return true;
                    }
                    return false;
                }
                if let Some(d) = self.dels.get(&r.u) {
                    // Deleted already, by someone allowed to: it stays gone.
                    // (A guest's message, by anyone who kept it.)
                    if d.a == r.a || r.g || (!self.owner.is_empty() && d.a == self.owner) {
                        self.orphans.retain(|o| o.u != r.u);
                        return false;
                    }
                    // A delete by someone who wasn't allowed to: dropped.
                    self.dels.remove(&r.u);
                    self.dirty += 1;
                }
                let u = r.u.clone();
                self.msgs.insert(u.clone(), Msg { m: r, e: None, p: None });
                // Edits and pins that came first.
                let waiting: Vec<Rec> = {
                    let (w, rest): (Vec<Rec>, Vec<Rec>) = std::mem::take(&mut self.orphans).into_iter().partition(|o| o.u == u);
                    self.orphans = rest;
                    w
                };
                for o in waiting {
                    self.apply(o);
                }
                self.trim();
                true
            }
            "e" | "p" => {
                let Some(msg) = self.msgs.get_mut(&r.u) else {
                    // (Kept even if a delete came: it may turn out not to be the author's.)
                    if self.orphans.len() < MAX_ORPHANS && !self.orphans.contains(&r) {
                        self.orphans.push(r);
                    }
                    return false;
                };
                // Only the author edits; anyone in the hub can pin.
                if r.k == "e" && r.a != msg.m.a {
                    return false;
                }
                let slot = if r.k == "e" { &mut msg.e } else { &mut msg.p };
                if slot.as_ref().is_some_and(|old| !newer(&r, old)) {
                    return false;
                }
                if slot.is_some() {
                    self.dirty += 1;
                }
                *slot = Some(r);
                true
            }
            "d" => {
                if let Some(msg) = self.msgs.get(&r.u) {
                    if r.a != msg.m.a && !msg.m.g && (self.owner.is_empty() || r.a != self.owner) {
                        return false;
                    }
                    self.msgs.remove(&r.u);
                    self.dirty += 1;
                }
                match self.dels.get(&r.u) {
                    Some(old) if !newer(&r, old) => false,
                    _ => {
                        self.dels.insert(r.u.clone(), r);
                        true
                    }
                }
            }
            _ => false,
        }
    }

    /// Forgets a message without a signed delete (the room said it was
    /// deleted, by someone not keeping history). Another copy may bring it back.
    pub fn forget(&mut self, uid: &str) -> bool {
        let gone = self.msgs.remove(uid).is_some();
        if gone {
            self.dirty += 1;
        }
        gone
    }

    /// Keeps the newest [`MAX_MESSAGES`].
    fn trim(&mut self) {
        if self.msgs.len() <= MAX_MESSAGES {
            return;
        }
        let mut times: Vec<(u64, String)> = self.msgs.values().map(|m| (m.m.t, m.m.u.clone())).collect();
        times.sort();
        for (_, u) in times.iter().take(self.msgs.len() - MAX_MESSAGES) {
            self.msgs.remove(u);
            self.dirty += 1;
        }
    }

    /// Drops everything older than `cutoff` (ms). True if anything went.
    pub fn purge(&mut self, cutoff: u64) -> bool {
        let before = (self.msgs.len(), self.dels.len(), self.orphans.len());
        self.msgs.retain(|_, m| m.m.t >= cutoff);
        self.dels.retain(|_, d| d.t >= cutoff);
        self.orphans.retain(|o| o.t >= cutoff);
        let after = (self.msgs.len(), self.dels.len(), self.orphans.len());
        if after != before {
            self.dirty += 1;
        }
        after != before
    }

    /// Everything it holds, as records.
    pub fn records(&self) -> Vec<Rec> {
        let mut out: Vec<Rec> = Vec::with_capacity(self.msgs.len() + self.dels.len());
        for m in self.msgs.values() {
            out.push(m.m.clone());
            out.extend(m.e.iter().cloned());
            out.extend(m.p.iter().cloned());
        }
        out.extend(self.dels.values().cloned());
        out.sort_by(|a, b| (a.order(), a.t, &a.s).cmp(&(b.order(), b.t, &b.s)));
        out
    }

    /// A fingerprint of each day's records: two copies with the same
    /// fingerprint for a day hold the same records for it.
    pub fn days(&self) -> BTreeMap<u64, String> {
        let mut by_day: BTreeMap<u64, Vec<[u8; 32]>> = BTreeMap::new();
        for r in self.records() {
            by_day.entry(r.day()).or_default().push(r.hash());
        }
        by_day
            .into_iter()
            .map(|(d, mut hs)| {
                hs.sort();
                let mut h = Sha256::new();
                for x in hs {
                    h.update(x);
                }
                (d, h.finalize()[..16].iter().map(|b| format!("{b:02x}")).collect())
            })
            .collect()
    }

    /// The records of the days whose fingerprints differ from `theirs`
    /// (including days they don't have).
    pub fn differing(&self, theirs: &BTreeMap<u64, String>) -> Vec<Rec> {
        let mine = self.days();
        let days: BTreeSet<u64> = mine.iter().filter(|(d, h)| theirs.get(d) != Some(h)).map(|(d, _)| *d).collect();
        self.records().into_iter().filter(|r| days.contains(&r.day())).collect()
    }

    /// The permanent ids it holds (and the ones deleted), so the room's
    /// copy of a message isn't shown twice.
    pub fn has(&self, uid: &str) -> bool {
        self.msgs.contains_key(uid) || self.dels.contains_key(uid)
    }

    /// One text channel's saved messages, oldest first, as the page shows them.
    pub fn view(&self, chan: &str, limit: usize) -> Vec<Value> {
        let mut list: Vec<&Msg> = self.msgs.values().filter(|m| m.m.c == chan).collect();
        list.sort_by(|a, b| (a.m.t, &a.m.u).cmp(&(b.m.t, &b.m.u)));
        let skip = list.len().saturating_sub(limit);
        list.into_iter()
            .skip(skip)
            .map(|m| {
                let text = m.e.as_ref().map_or(&m.m.x, |e| &e.x);
                let mut v = json!({
                    "hist": true, "uid": m.m.u, "ts": m.m.t / 1000, "name": m.m.n, "author": if m.m.g { format!("guest:{}", m.m.n) } else { m.m.a.clone() },
                    "guest": m.m.g,
                    "text": text, "edited": m.e.is_some(),
                    "pinned": m.p.as_ref().is_some_and(|p| p.p),
                });
                if !m.m.f.is_empty() {
                    v["gone"] = json!(m.m.f);
                    v["goneText"] = json!(stand_in(&m.m.f));
                }
                if !m.m.r.is_empty() {
                    v["replyUid"] = json!(m.m.r);
                    v["replyAuthor"] = json!(m.m.ra);
                    v["replyText"] = json!(m.m.rt);
                }
                v
            })
            .collect()
    }

    /// True if it holds message `uid` and a guest wrote it.
    pub fn is_guests(&self, uid: &str) -> bool {
        self.msgs.get(uid).is_some_and(|m| m.m.g)
    }

    /// A message it holds: its author and channel.
    pub fn author_of(&self, uid: &str) -> Option<&str> {
        self.msgs.get(uid).map(|m| m.m.a.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kc-roomhist-{name}-{}", new_uid()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// AES-256-GCM as the library does it, against the published test
    /// vector (NIST's GCM spec, test case 16: a 256-bit key, 96-bit IV,
    /// associated data), so we know it's the real AES-256-GCM.
    #[test]
    fn aes_256_gcm_matches_the_nist_vector() {
        let key: [u8; 32] = hex("feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308").try_into().unwrap();
        let iv = hex("cafebabefacedbaddecaf888");
        let pt = hex("d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39");
        let aad = hex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let want_ct = hex("522dc1f099567d07f47f37a32a84427d643a8cdcbfe5c0c97598a2bd2555d1aa8cb08e48590dbb3da7b08b1056828838c5f61e6393ba7a0abcc9f662");
        let want_tag = hex("76fc6ece0f4e1768cddf8853bb2d551b");
        let c = Aes256Gcm::new((&key).into());
        let out = c.encrypt(Nonce::from_slice(&iv), Payload { msg: &pt, aad: &aad }).unwrap();
        assert_eq!(&out[..pt.len()], &want_ct[..]);
        assert_eq!(&out[pt.len()..], &want_tag[..]);
        // And our wrapper opens exactly that.
        let mut sealed = iv.clone();
        sealed.extend_from_slice(&out);
        assert_eq!(open(&key, &aad, &sealed).unwrap().as_slice(), &pt[..]);
    }

    /// Argon2id as the library does it, against RFC 9106's test vector
    /// (section 5.3: Argon2id with a secret and associated data). Our own
    /// call uses neither, so the plain form is checked against the reference
    /// output too.
    #[test]
    fn argon2id_matches_the_rfc_9106_vector() {
        let secret = [3u8; 8];
        let params_ad = argon2::ParamsBuilder::new().m_cost(32).t_cost(3).p_cost(4).output_len(32).data(argon2::AssociatedData::new(&[4u8; 12]).unwrap()).build().unwrap();
        let a_ad = argon2::Argon2::new_with_secret(&secret, argon2::Algorithm::Argon2id, argon2::Version::V0x13, params_ad).unwrap();
        let mut out = [0u8; 32];
        a_ad.hash_password_into(&[1u8; 32], &[2u8; 16], &mut out).unwrap();
        assert_eq!(out.to_vec(), hex("0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659"));
        // Our wrapper is plain Argon2id v1.3 with a 32-byte output.
        let ours = password_key("password", b"somesaltsomesalt", 32, 3, 4).unwrap();
        let mut theirs = [0u8; 32];
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, argon2::Params::new(32, 3, 4, Some(32)).unwrap())
            .hash_password_into(b"password", b"somesaltsomesalt", &mut theirs)
            .unwrap();
        assert_eq!(*ours, theirs);
    }

    /// Ed25519 as the library does it, against RFC 8032's test 1 (empty message).
    #[test]
    fn ed25519_matches_the_rfc_8032_vector() {
        let sk: [u8; 32] = hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").try_into().unwrap();
        let key = SigningKey::from_bytes(&sk);
        assert_eq!(key.verifying_key().as_bytes().to_vec(), hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"));
        let sig = key.sign(b"");
        assert_eq!(
            sig.to_bytes().to_vec(),
            hex("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b")
        );
        let id = Identity { key };
        assert!(verify(&id.public(), b"hi", &id.sign(b"hi")));
        assert!(!verify(&id.public(), b"ho", &id.sign(b"hi")));
    }

    fn room_id() -> String {
        "0123456789abcdef0123456789abcdef".into()
    }

    fn hub_id() -> String {
        "fedcba9876543210fedcba9876543210".into()
    }

    fn saved_room(owner: &str) -> SavedRoom {
        SavedRoom {
            id: room_id(),
            hub: hub_id(),
            name: "Kit's room".into(),
            owner: owner.into(),
            chans: vec![Chan { uid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), name: "general".into(), topic: String::new(), ttl: 0 }],
            voice: vec!["General".into()],
            seen: Vec::new(),
        }
    }

    fn msg(me: &Identity, u: &str, t: u64, text: &str) -> Rec {
        Rec { k: "m".into(), u: u.into(), c: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), t, n: "Kit".into(), x: text.into(), ..Default::default() }
            .signed(&room_id(), me)
    }

    fn uid(n: u8) -> String {
        format!("{n:02x}").repeat(16)
    }

    /// Everything written to disk is sealed: no message text, channel name
    /// or person's name can be found in any file (only the room's id, hub
    /// and name are in the clear, so it can be listed), and the password
    /// unlocks it again while a wrong one doesn't.
    #[test]
    fn nothing_readable_is_ever_written_to_disk() {
        let root = tmp("plain");
        let s = Store::at(root.clone());
        let me = Identity::new_random();
        assert!(s.create(saved_room(&me.public()), "").is_err(), "empty");
        assert!(Store::at(tmp("weak")).create(saved_room(""), "abc").is_ok(), "weak is allowed");
        let o = s.create(saved_room(&me.public()), "correct horse battery").unwrap();
        let secret_text = "the treasure is under the oak tree";
        let recs = vec![msg(&me, &uid(1), 1_000_000, secret_text), msg(&me, &uid(2), 1_000_500, "second message")];
        o.append(&recs).unwrap();
        let mut h = o.load();
        assert_eq!(h.len(), 2);
        o.compact(&mut h).unwrap();
        drop(o);

        fn walk(d: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                if e.path().is_dir() {
                    walk(&e.path(), out);
                } else {
                    out.push(e.path());
                }
            }
        }
        let mut files = Vec::new();
        walk(&root, &mut files);
        assert_eq!(files.len(), 2, "room.json and a log: {files:?}");
        for f in &files {
            let bytes = std::fs::read(f).unwrap();
            for needle in ["treasure", "oak tree", "second message", "general", "Kit\"", "General", &me.public()] {
                assert!(!bytes.windows(needle.len()).any(|w| w == needle.as_bytes()), "{needle:?} is readable in {f:?}");
            }
        }
        // Each record is padded: the log's size is a whole number of padded pieces.
        let log = files.iter().find(|f| f.ends_with("log.bin")).unwrap();
        let len = std::fs::read(log).unwrap().len();
        assert_eq!((len - 2 * (4 + NONCE + TAG)) % PAD, 0);

        assert_eq!(s.list(), vec![Stub { id: room_id(), hub: hub_id(), name: "Kit's room".into() }]);
        assert_eq!(s.unlock(&room_id(), "wrong password").unwrap_err(), "That's not this room's password.");
        let o = s.unlock(&room_id(), "correct horse battery").unwrap();
        assert_eq!(o.room(), &saved_room(&me.public()));
        assert_eq!(o.load().view("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 10)[0]["text"], secret_text);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A changed byte anywhere makes a piece refuse to open; the rest of
    /// the log before it still reads, and the room's history is marked for
    /// writing again.
    #[test]
    fn tampering_is_caught() {
        let root = tmp("tamper");
        let s = Store::at(root.clone());
        let me = Identity::new_random();
        let o = s.create(saved_room(&me.public()), "correct horse battery").unwrap();
        o.append(&[msg(&me, &uid(1), 1_000_000, "one"), msg(&me, &uid(2), 2_000_000, "two")]).unwrap();
        let log = root.join("rooms").join(room_id()).join("log.bin");
        let mut bytes = std::fs::read(&log).unwrap();
        let first = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        let second = 4 + first + 4 + 20;
        bytes[second] ^= 1;
        std::fs::write(&log, &bytes).unwrap();
        let h = o.load();
        assert_eq!(h.len(), 1);
        assert!(h.damaged);
        // The room file: changed details, or a changed key, don't open.
        let rf = root.join("rooms").join(room_id()).join("room.json");
        let orig: Value = serde_json::from_slice(&std::fs::read(&rf).unwrap()).unwrap();
        for field in ["key", "meta"] {
            let mut j = orig.clone();
            let mut k = unb64(j[field].as_str().unwrap()).unwrap();
            k[20] ^= 1;
            j[field] = json!(b64(&k));
            std::fs::write(&rf, j.to_string()).unwrap();
            assert!(s.unlock(&room_id(), "correct horse battery").is_err(), "{field}");
        }
        // A file asking for cheap Argon2id is refused.
        let mut j = orig.clone();
        j["m"] = json!(8);
        std::fs::write(&rf, j.to_string()).unwrap();
        assert_eq!(s.unlock(&room_id(), "correct horse battery").unwrap_err(), "This room's saved copy is damaged.");
        // Moving one room's file to another room's folder doesn't open either.
        let mut j = orig.clone();
        j["id"] = json!(uid(7));
        let other = root.join("rooms").join(uid(7));
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("room.json"), j.to_string()).unwrap();
        assert!(s.unlock(&uid(7), "correct horse battery").is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Forgot a room's password: a new one deletes the old copy and starts
    /// fresh; other rooms aren't touched.
    #[test]
    fn forgetting_a_password_deletes_that_rooms_copy() {
        let root = tmp("forgot");
        let s = Store::at(root.clone());
        let me = Identity::new_random();
        let o = s.create(saved_room(""), "correct horse battery").unwrap();
        o.append(&[msg(&me, &uid(1), 5, "x")]).unwrap();
        let other = SavedRoom { id: uid(8), ..saved_room("") };
        s.create(other.clone(), "the other password").unwrap();
        assert!(s.exists(&room_id()));
        let o = s.create(saved_room(""), "a brand new password").unwrap();
        assert!(o.load().is_empty());
        assert!(s.unlock(&room_id(), "correct horse battery").is_err());
        assert!(s.unlock(&room_id(), "a brand new password").is_ok());
        assert_eq!(s.unlock(&uid(8), "the other password").unwrap().room(), &other);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Copies merge to the same history whatever order records come in: a
    /// message once, the author's newest edit, the newest pin, and a delete
    /// that an old copy can't undo.
    #[test]
    fn copies_merge_the_same_in_any_order() {
        let (kit, bo, owner) = (Identity::new_random(), Identity::new_random(), Identity::new_random());
        let room = room_id();
        let m1 = msg(&kit, &uid(1), 1_000, "hello");
        let m2 = msg(&bo, &uid(2), 2_000, "hi kit");
        let m3 = msg(&bo, &uid(3), 3_000, "oops");
        let e1 = Rec { k: "e".into(), u: uid(1), t: 5_000, x: "hello!".into(), ..Default::default() }.signed(&room, &kit);
        let e1_old = Rec { k: "e".into(), u: uid(1), t: 4_000, x: "hello?".into(), ..Default::default() }.signed(&room, &kit);
        let e1_forged = Rec { k: "e".into(), u: uid(1), t: 9_000, x: "I'm Kit, really".into(), ..Default::default() }.signed(&room, &bo);
        let p2 = Rec { k: "p".into(), u: uid(2), t: 6_000, p: true, ..Default::default() }.signed(&room, &kit);
        let d3 = Rec { k: "d".into(), u: uid(3), t: 7_000, ..Default::default() }.signed(&room, &bo);
        let d2_forged = Rec { k: "d".into(), u: uid(2), t: 8_000, ..Default::default() }.signed(&room, &kit);
        let d1_owner = Rec { k: "d".into(), u: uid(1), t: 10_000, ..Default::default() }.signed(&room, &owner);
        for r in [&m1, &m2, &m3, &e1, &e1_old, &e1_forged, &p2, &d3, &d2_forged, &d1_owner] {
            assert!(r.verify(&room), "{r:?}");
            assert!(!r.verify("ffffffffffffffffffffffffffffffff"), "bound to its room");
        }
        let all = vec![m1.clone(), m2.clone(), m3.clone(), e1.clone(), e1_old.clone(), e1_forged.clone(), p2.clone(), d3.clone(), d2_forged.clone()];
        let mut a = History { owner: owner.public(), ..Default::default() };
        a.apply_all(all.clone());
        // One at a time, backwards (edits and deletes before their messages).
        let mut b = History { owner: owner.public(), ..Default::default() };
        for r in all.iter().rev() {
            b.apply(r.clone());
        }
        let kinds = |h: &History| h.records().iter().map(|r| format!("{}{}", r.k, &r.u[..2])).collect::<Vec<_>>();
        assert_eq!(kinds(&a), kinds(&b));
        assert_eq!(a.records(), b.records());
        assert_eq!(a.days(), b.days());
        let view = a.view(&m1.c, 100);
        assert_eq!(view.len(), 2, "m3 deleted by its author; m2's forged delete ignored");
        assert_eq!(view[0]["text"], "hello!", "the author's newest edit, not a forgery");
        assert_eq!(view[1]["pinned"], true);
        // An old copy that still has m3 can't bring it back.
        assert!(!a.apply(m3.clone()));
        // The room's owner can delete anyone's message.
        assert!(a.apply(d1_owner.clone()));
        assert_eq!(a.view(&m1.c, 100).len(), 1);
        assert!(!a.apply(m1.clone()));

        // Comparing copies: only the days that differ travel.
        let mut c = History { owner: owner.public(), ..Default::default() };
        c.apply(m1.clone());
        let need = a.differing(&c.days());
        assert!(need.contains(&d1_owner));
        let changed = c.apply_all(need);
        assert!(!changed.is_empty());
        assert_eq!(c.view(&m1.c, 100), a.view(&m1.c, 100));
        assert!(a.differing(&c.days()).is_empty() || a.days() == c.days());
    }

    #[test]
    fn retention_drops_old_records_and_records_are_checked() {
        let kit = Identity::new_random();
        let mut h = History::default();
        h.apply(msg(&kit, &uid(1), 1_000, "old"));
        h.apply(msg(&kit, &uid(2), 90_000_000, "new"));
        assert!(h.purge(50_000_000));
        assert_eq!(h.len(), 1);
        assert!(!h.purge(50_000_000));

        let room = room_id();
        let good = msg(&kit, &uid(3), 1_000, "fine");
        let mut changed = good.clone();
        changed.x = "changed".into();
        assert!(!changed.verify(&room), "a changed text breaks the signature");
        let mut long = Rec { k: "m".into(), u: uid(4), c: uid(9), t: 5, x: "x".repeat(MAX_TEXT + 1), ..Default::default() };
        long = long.signed(&room, &kit);
        assert!(!long.verify(&room), "too long");
        let mut bad_kind = good.clone();
        bad_kind.f = "exe".into();
        assert!(!bad_kind.verify(&room));
        assert_eq!(stand_in(file_kind("cat.PNG")), "Old photo no longer available");
        assert_eq!(stand_in(file_kind("clip.mp4")), "Old video no longer available");
        assert_eq!(stand_in(file_kind("notes.txt")), "Old file no longer available");
    }

    #[test]
    fn a_guests_message_kept_by_two_people_is_one_message_on_every_copy() {
        let room = room_id();
        let chan = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let u = guest_uid(&room, chan, 7, 1_700_000_000, "Aiden", "hi");
        assert_eq!(u, guest_uid(&room, chan, 7, 1_700_000_000, "Aiden", "hi"));
        assert!(is_uid(&u) && u != guest_uid(&room, chan, 8, 1_700_000_000, "Aiden", "hi"));
        let (ann, bo) = (Identity::new_random(), Identity::new_random());
        let rec = |me: &Identity| Rec { k: "m".into(), u: u.clone(), c: chan.into(), t: 1_700_000_000_000, n: "Aiden".into(), x: "hi".into(), g: true, ..Default::default() }.signed(&room, me);
        let (a, b) = (rec(&ann), rec(&bo));
        assert!(a.verify(&room) && b.verify(&room));
        // Not a guest's any more if someone flips the mark: the signature breaks.
        assert!(!Rec { g: false, ..a.clone() }.verify(&room));
        let mut h1 = History::default();
        h1.apply_all(vec![a.clone(), b.clone()]);
        let mut h2 = History::default();
        h2.apply_all(vec![b.clone(), a.clone()]);
        assert_eq!(h1.len(), 1);
        assert_eq!(h1.days(), h2.days(), "both copies keep the same one");
        // Either of them can delete it (the guest deleted it in the room).
        let del = Rec { k: "d".into(), u: u.clone(), t: 1_700_000_100_000, ..Default::default() }.signed(&room, &bo);
        h1.apply(del);
        assert!(h1.is_empty());
    }

    #[test]
    fn last_seen_merges_latest_wins_and_survives_new_details() {
        let (a, b) = (Identity::new_random().public(), Identity::new_random().public());
        let mut ours = vec![Seen { k: a.clone(), at: 100 }];
        assert!(merge_seen(&mut ours, &[Seen { k: a.clone(), at: 50 }, Seen { k: b.clone(), at: 70 }, Seen { k: "junk".into(), at: 1 }]));
        assert_eq!(ours, vec![Seen { k: a.clone(), at: 100 }, Seen { k: b.clone(), at: 70 }]);
        assert!(!merge_seen(&mut ours, &[Seen { k: b.clone(), at: 60 }]), "an older time changes nothing");
        // Kept sealed with the room, and not lost when the room's details
        // (which don't carry it) are put again.
        let root = tmp("seen");
        let s = Store::at(root.clone());
        let mut o = s.create(saved_room(&a), "correct horse battery").unwrap();
        assert!(o.put_seen(&ours).unwrap());
        o.put_room(SavedRoom { name: "Renamed".into(), ..saved_room(&a) }).unwrap();
        drop(o);
        let o = s.unlock(&room_id(), "correct horse battery").unwrap();
        assert_eq!((o.room().name.as_str(), o.room().seen.len()), ("Renamed", 2));
        let file = std::fs::read_to_string(root.join("rooms").join(room_id()).join("room.json")).unwrap();
        assert!(!file.contains(&b), "who was here is sealed");
    }

    #[test]
    fn saved_rooms_and_hubs() {
        let root = tmp("rooms");
        let s = Store::at(root.clone());
        let owner = Identity::new_random();
        let mut r = saved_room(&owner.public());
        let mut o = s.create(r.clone(), "correct horse battery").unwrap();
        // Updating keeps its id, hub and owner.
        r.name = "Renamed".into();
        r.owner = Identity::new_random().public();
        r.hub = uid(5);
        o.put_room(r.clone()).unwrap();
        assert_eq!(o.room().name, "Renamed");
        assert_eq!(o.room().owner, owner.public());
        assert_eq!(o.room().hub, hub_id());
        assert_eq!(s.list()[0].name, "Renamed");
        o.append(&[msg(&Identity::new_random(), &uid(1), 5, "x")]).unwrap();
        // A bad room isn't saved, and bad ids reach no folder.
        assert!(s.create(SavedRoom { id: "../x".into(), ..r.clone() }, "correct horse battery").is_err());
        assert!(!s.exists("../x"));
        // Leftovers (0.20.7's files, a folder cut short) are cleared.
        std::fs::write(root.join("vault.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("rooms").join(uid(3))).unwrap();
        assert_eq!(s.sweep(&[hub_id()]), 0);
        assert!(!root.join("vault.json").exists());
        assert!(!root.join("rooms").join(uid(3)).exists());
        assert!(s.exists(&room_id()));
        // Its hub went: the room and its history go too.
        assert_eq!(s.sweep(&[]), 1);
        assert!(s.list().is_empty());
        assert!(!root.join("rooms").join(room_id()).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn identities_are_kept_with_the_hub() {
        let dir = tmp("ident");
        assert!(Identity::load_or_make(&dir).is_err(), "only for a saved hub");
        std::fs::create_dir_all(&dir).unwrap();
        let a = Identity::load_or_make(&dir).unwrap();
        let b = Identity::load_or_make(&dir).unwrap();
        assert_eq!(a.public(), b.public());
        assert!(is_key(&a.public()));
        let h = hello_bytes(&room_id(), "12345 67890", &a.public());
        assert!(verify(&a.public(), &h, &a.sign(&h)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
