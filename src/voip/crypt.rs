//! End-to-end encryption inside a room, so the host's PC passes everything
//! along without being able to read or hear it.
//!
//! Every connection in a room is already a WireGuard tunnel (TailCat, with its
//! hybrid post-quantum handshake), but the room is a star: each member's
//! tunnel ends at the host's Portside, which reads a message to see who it's
//! for. This layer goes inside those tunnels, between the members themselves:
//!
//! - **Identity**: each member makes a fresh X25519 key and a fresh ML-KEM-768
//!   key when they join (in memory only, gone when they leave) and sends the
//!   public halves in their hello. The room passes them on.
//! - **Pair keys** (hybrid, post-quantum): for each two members, the one with
//!   the lower id encapsulates a secret to the other's ML-KEM key and sends the
//!   ciphertext through the room. Both then mix the X25519 shared secret and
//!   the ML-KEM shared secret with HKDF-SHA256 into a key only the two of them
//!   have. Breaking it takes breaking both X25519 and ML-KEM-768.
//! - **Sender keys**: each member picks a random key for what they send to the
//!   whole room (chat, attachments, screen share picture and sound) and one
//!   for their voice in the voice channel they're in, and hands each to the
//!   members who should have it, sealed with the pair key (so keys only ever
//!   travel encrypted, and only between members). A new room key is made
//!   whenever someone leaves; a new voice key whenever the people in your
//!   voice channel change (someone joins, leaves, or you move), so nobody can
//!   hear what was said before they came or after they left.
//! - **DMs** are sealed with the pair key itself.
//! - **Safety codes**: the room passes the public keys along, so a host
//!   running a changed app could swap in its own. Two people can rule that out
//!   by comparing the code each sees for the other: it's a hash of both their
//!   public keys, and it only matches if nobody is in the middle.
//!
//! What the host still sees: who is in the room, names, channel names, who is
//! in which voice channel and when they're talking (packet timing and sizes),
//! reactions and pins, and that a message or file exists (and its size and
//! whether it's a photo or video). Not what anyone says, writes, shows or sends.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Mutex;

use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, XChaCha20Poly1305};
use hkdf::Hkdf;
use ml_kem::kem::{Decapsulate, Encapsulate};
use ml_kem::{EncodedSizeUser, KemCore, MlKem768};
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

type Ek = <MlKem768 as KemCore>::EncapsulationKey;
type Dk = <MlKem768 as KemCore>::DecapsulationKey;

/// What a sender key is for.
pub const ROOM: u8 = 1;
pub const VOICE: u8 = 2;

/// Bytes in an X25519 public key, an ML-KEM-768 encapsulation key and its ciphertext.
pub const X_LEN: usize = 32;
pub const EK_LEN: usize = 1184;
pub const CT_LEN: usize = 1088;
/// Added to whatever a sender key seals: epoch (4), counter (8), tag (16).
pub const OVERHEAD: usize = 4 + 8 + 16;
/// Room keys a member keeps of their own (to hand newcomers, so they can read
/// the chat from before they came, as before) and of each other member's.
const ROOM_KEEP: usize = 16;
const VOICE_KEEP: usize = 4;
/// Attachments are sealed in blocks of this much.
pub const BLOCK: usize = 64 * 1024;
const TAG: usize = 16;
/// One whole block, sealed.
pub const SEALED_BLOCK: u64 = (BLOCK + TAG) as u64;

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn unb64(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

/// True if `s` is base64 of exactly `len` bytes (for the room's checks).
pub fn is_b64_of(s: &str, len: usize) -> bool {
    s.len() == len.div_ceil(3) * 4 && unb64(s).is_some_and(|b| b.len() == len)
}

/// True if `s` is base64 at most `max` characters long (for the room's checks).
pub fn is_b64(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
}

fn random32() -> [u8; 32] {
    let mut k = [0u8; 32];
    OsRng.fill_bytes(&mut k);
    k
}

struct SenderKey {
    epoch: u32,
    key: [u8; 32],
    ctr: u64,
}

impl SenderKey {
    fn new(epoch: u32) -> SenderKey {
        SenderKey { epoch, key: random32(), ctr: 0 }
    }
}

struct Peer {
    x: [u8; 32],
    ek: Vec<u8>,
    pair: Option<[u8; 32]>,
    /// Keys to hand them once the pair key is there.
    waiting: Vec<(u8, u32, [u8; 32])>,
}

struct State {
    me: u16,
    peers: BTreeMap<u16, Peer>,
    room: SenderKey,
    /// Our older room keys, newest last.
    room_old: VecDeque<(u32, [u8; 32])>,
    /// Who has our current room key.
    room_set: BTreeSet<u16>,
    voice: SenderKey,
    /// Who has our current voice key, and the channel it's for.
    voice_set: BTreeSet<u16>,
    voice_chan: Option<u16>,
    next_epoch: u32,
    /// Other members' keys: by (member, ROOM or VOICE), newest last.
    recv: HashMap<(u16, u8), VecDeque<(u32, [u8; 32])>>,
}

/// One member's end-to-end state for one room. Lives in memory only.
pub struct Crypt {
    x: StaticSecret,
    x_pub: [u8; 32],
    dk: Dk,
    ek: Vec<u8>,
    st: Mutex<State>,
}

impl Default for Crypt {
    fn default() -> Self {
        Crypt::new()
    }
}

/// Hash of someone's public keys: what the safety code is made of.
fn fingerprint(x: &[u8], ek: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"portside-e2e-identity-v1");
    h.update(x);
    h.update(ek);
    h.finalize().into()
}

/// The pair key: X25519 and ML-KEM-768 secrets together (hybrid).
fn pair_key(x_shared: &[u8], kem_shared: &[u8], fp_encap: &[u8; 32], fp_decap: &[u8; 32], ct: &[u8]) -> [u8; 32] {
    let mut ikm = Vec::with_capacity(64);
    ikm.extend_from_slice(x_shared);
    ikm.extend_from_slice(kem_shared);
    let mut info = Vec::with_capacity(4 + 96);
    info.extend_from_slice(b"pair");
    info.extend_from_slice(fp_encap);
    info.extend_from_slice(fp_decap);
    info.extend_from_slice(&Sha256::digest(ct));
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(b"portside-e2e-v1"), &ikm).expand(&info, &mut out).expect("32 bytes is a valid length");
    out
}

/// Seals with a random nonce (XChaCha20-Poly1305): for pair keys and file keys' wrappers.
fn xseal(key: &[u8; 32], aad: &[u8], plain: &[u8]) -> Vec<u8> {
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let c = XChaCha20Poly1305::new(key.into());
    let ct = c.encrypt((&nonce).into(), Payload { msg: plain, aad }).unwrap_or_default();
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    out
}

fn xopen(key: &[u8; 32], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 24 + TAG {
        return None;
    }
    let c = XChaCha20Poly1305::new(key.into());
    c.decrypt(sealed[..24].into(), Payload { msg: &sealed[24..], aad }).ok()
}

fn nonce12(epoch: u32, ctr: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&epoch.to_be_bytes());
    n[4..].copy_from_slice(&ctr.to_be_bytes());
    n
}

fn key_aad(from: u16, to: u16) -> Vec<u8> {
    let mut a = b"portside-key".to_vec();
    a.extend_from_slice(&from.to_be_bytes());
    a.extend_from_slice(&to.to_be_bytes());
    a
}

impl Crypt {
    pub fn new() -> Crypt {
        let x = StaticSecret::random_from_rng(OsRng);
        let x_pub = PublicKey::from(&x).to_bytes();
        let (dk, ek) = MlKem768::generate(&mut OsRng);
        let ek = ek.as_bytes().to_vec();
        Crypt {
            x,
            x_pub,
            dk,
            ek,
            st: Mutex::new(State {
                me: 0,
                peers: BTreeMap::new(),
                room: SenderKey::new(1),
                room_old: VecDeque::new(),
                room_set: BTreeSet::new(),
                voice: SenderKey::new(2),
                voice_set: BTreeSet::new(),
                voice_chan: None,
                next_epoch: 3,
                recv: HashMap::new(),
            }),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Our public keys, for the hello.
    pub fn hello(&self) -> Value {
        json!({ "x": b64(&self.x_pub), "k": b64(&self.ek) })
    }

    fn my_fp(&self) -> [u8; 32] {
        fingerprint(&self.x_pub, &self.ek)
    }

    pub fn me(&self) -> u16 {
        self.st().me
    }

    /// The room said who we are and who else is here (their public keys).
    pub fn welcome(&self, me: u16, pubs: &Value) -> Vec<Value> {
        self.st().me = me;
        let mut out = Vec::new();
        for p in pubs.as_array().into_iter().flatten() {
            out.extend(self.add_peer(p));
        }
        out
    }

    /// Someone's public keys ({"id", "x", "k"}). Starts the pair key when ours
    /// is the lower id.
    pub fn add_peer(&self, p: &Value) -> Vec<Value> {
        let id = p["id"].as_u64().unwrap_or(0) as u16;
        let (Some(x), Some(ek)) = (p["x"].as_str().and_then(unb64), p["k"].as_str().and_then(unb64)) else { return Vec::new() };
        let (Ok(x), true) = (<[u8; 32]>::try_from(x.as_slice()), ek.len() == EK_LEN) else { return Vec::new() };
        let mut st = self.st();
        if id == 0 || id == st.me || st.peers.get(&id).is_some_and(|q| q.x == x && q.ek == ek) {
            return Vec::new();
        }
        st.peers.insert(id, Peer { x, ek: ek.clone(), pair: None, waiting: Vec::new() });
        if st.me == 0 || st.me > id {
            return Vec::new();
        }
        // Ours is the lower id: we encapsulate.
        let Ok(enc) = ml_kem::Encoded::<Ek>::try_from(ek.as_slice()) else { return Vec::new() };
        let Ok((ct, kem_shared)) = Ek::from_bytes(&enc).encapsulate(&mut OsRng) else { return Vec::new() };
        let x_shared = self.x.diffie_hellman(&PublicKey::from(x));
        let key = pair_key(x_shared.as_bytes(), kem_shared.as_slice(), &self.my_fp(), &fingerprint(&x, &ek), ct.as_slice());
        let me = st.me;
        let mut out = vec![json!({ "t": "e2e.pair", "to": id, "ct": b64(ct.as_slice()) })];
        let peer = st.peers.get_mut(&id).unwrap();
        peer.pair = Some(key);
        let waiting = std::mem::take(&mut peer.waiting);
        if !waiting.is_empty() {
            out.push(key_msg(me, id, &key, &waiting));
        }
        out
    }

    /// The other half of a pair key, from a member with a lower id.
    pub fn on_pair(&self, from: u16, ct: &str) -> Vec<Value> {
        let Some(ct) = unb64(ct).filter(|c| c.len() == CT_LEN) else { return Vec::new() };
        let mut st = self.st();
        let me = st.me;
        if from >= me {
            return Vec::new();
        }
        let Some(peer) = st.peers.get_mut(&from) else { return Vec::new() };
        let Ok(enc) = ml_kem::Ciphertext::<MlKem768>::try_from(ct.as_slice()) else { return Vec::new() };
        let Ok(kem_shared) = self.dk.decapsulate(&enc) else { return Vec::new() };
        let x_shared = self.x.diffie_hellman(&PublicKey::from(peer.x));
        let key = pair_key(x_shared.as_bytes(), kem_shared.as_slice(), &fingerprint(&peer.x, &peer.ek), &self.my_fp(), &ct);
        peer.pair = Some(key);
        let waiting = std::mem::take(&mut peer.waiting);
        if waiting.is_empty() {
            Vec::new()
        } else {
            vec![key_msg(me, from, &key, &waiting)]
        }
    }

    /// Sender keys from `from`, sealed with our pair key. True if any were new.
    pub fn on_key(&self, from: u16, blob: &str) -> bool {
        let mut st = self.st();
        let me = st.me;
        let Some(key) = st.peers.get(&from).and_then(|p| p.pair) else { return false };
        let Some(plain) = unb64(blob).and_then(|b| xopen(&key, &key_aad(from, me), &b)) else { return false };
        let mut new = false;
        for k in plain.chunks_exact(37) {
            let (scope, epoch) = (k[0], u32::from_be_bytes([k[1], k[2], k[3], k[4]]));
            if scope != ROOM && scope != VOICE {
                continue;
            }
            let Ok(sk) = <[u8; 32]>::try_from(&k[5..]) else { continue };
            let list = st.recv.entry((from, scope)).or_default();
            if list.iter().any(|(e, _)| *e == epoch) {
                continue;
            }
            list.push_back((epoch, sk));
            let keep = if scope == ROOM { ROOM_KEEP + 1 } else { VOICE_KEEP };
            while list.len() > keep {
                list.pop_front();
            }
            new = true;
        }
        new
    }

    /// The room's member list changed: forget who left, and hand out (or
    /// renew) our keys. Returns the messages to send.
    pub fn members(&self, list: &Value) -> Vec<Value> {
        let mut st = self.st();
        let me = st.me;
        if me == 0 {
            return Vec::new();
        }
        let members = list.as_array().cloned().unwrap_or_default();
        let id_of = |m: &Value| m["id"].as_u64().unwrap_or(0) as u16;
        let here: BTreeSet<u16> = members.iter().map(id_of).filter(|i| *i != me).collect();
        st.peers.retain(|id, _| here.contains(id));
        st.recv.retain(|(id, _), _| here.contains(id));
        // Only members whose public keys we have can be given keys.
        let known: BTreeSet<u16> = here.iter().copied().filter(|i| st.peers.contains_key(i)).collect();
        let mut give: BTreeMap<u16, Vec<(u8, u32, [u8; 32])>> = BTreeMap::new();

        // Room key: a new one when someone left; newcomers get ours (and the
        // ones before, for the chat from before they came).
        if st.room_set.iter().any(|i| !here.contains(i)) {
            let epoch = st.next_epoch;
            st.next_epoch += 1;
            let old = std::mem::replace(&mut st.room, SenderKey::new(epoch));
            st.room_old.push_back((old.epoch, old.key));
            while st.room_old.len() > ROOM_KEEP {
                st.room_old.pop_front();
            }
            for id in &known {
                give.entry(*id).or_default().push((ROOM, st.room.epoch, st.room.key));
            }
        } else {
            for id in known.iter().filter(|i| !st.room_set.contains(i)) {
                let g = give.entry(*id).or_default();
                g.extend(st.room_old.iter().map(|(e, k)| (ROOM, *e, *k)));
                g.push((ROOM, st.room.epoch, st.room.key));
            }
        }
        st.room_set = known.clone();

        // Voice key: whoever is in our voice channel with voice on.
        let mine = members.iter().find(|m| id_of(m) == me);
        let chan = mine.filter(|m| m["voice"] == true).and_then(|m| m["channel"].as_u64()).map(|c| c as u16);
        let vset: BTreeSet<u16> = match chan {
            Some(c) => members
                .iter()
                .filter(|m| m["voice"] == true && m["channel"].as_u64() == Some(c as u64))
                .map(id_of)
                .filter(|i| known.contains(i))
                .collect(),
            None => BTreeSet::new(),
        };
        if vset != st.voice_set || chan != st.voice_chan {
            let epoch = st.next_epoch;
            st.next_epoch += 1;
            st.voice = SenderKey::new(epoch);
            for id in &vset {
                give.entry(*id).or_default().push((VOICE, st.voice.epoch, st.voice.key));
            }
            st.voice_set = vset;
            st.voice_chan = chan;
        }

        let mut out = Vec::new();
        for (id, keys) in give {
            let Some(peer) = st.peers.get_mut(&id) else { continue };
            match peer.pair {
                Some(pk) => out.push(key_msg(me, id, &pk, &keys)),
                None => peer.waiting.extend(keys),
            }
        }
        out
    }

    /// Seals with our room or voice key: [epoch u32][counter u64][ciphertext].
    pub fn seal(&self, scope: u8, aad: &[u8], plain: &[u8]) -> Vec<u8> {
        let (epoch, ctr, key) = {
            let mut st = self.st();
            let k = if scope == VOICE { &mut st.voice } else { &mut st.room };
            k.ctr += 1;
            (k.epoch, k.ctr, k.key)
        };
        let c = ChaCha20Poly1305::new((&key).into());
        let n = nonce12(epoch, ctr);
        let ct = c.encrypt((&n).into(), Payload { msg: plain, aad }).unwrap_or_default();
        let mut out = Vec::with_capacity(OVERHEAD + plain.len());
        out.extend_from_slice(&n);
        out.extend_from_slice(&ct);
        out
    }

    /// Opens something `from` sealed with their room or voice key.
    pub fn open(&self, from: u16, scope: u8, aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < OVERHEAD {
            return None;
        }
        let epoch = u32::from_be_bytes([sealed[0], sealed[1], sealed[2], sealed[3]]);
        let key = {
            let st = self.st();
            if from == st.me && from != 0 {
                // Our own, as the room echoes it back.
                let own = if scope == VOICE { &st.voice } else { &st.room };
                if own.epoch == epoch {
                    Some(own.key)
                } else {
                    st.room_old.iter().find(|(e, _)| *e == epoch).map(|(_, k)| *k)
                }
            } else {
                st.recv.get(&(from, scope)).and_then(|l| l.iter().rev().find(|(e, _)| *e == epoch)).map(|(_, k)| *k)
            }
        }?;
        let c = ChaCha20Poly1305::new((&key).into());
        c.decrypt(sealed[..12].into(), Payload { msg: &sealed[12..], aad }).ok()
    }

    /// Seals text for the room (base64), with our room key.
    pub fn seal_text(&self, aad: &[u8], plain: &[u8]) -> String {
        b64(&self.seal(ROOM, aad, plain))
    }

    pub fn open_text(&self, from: u16, aad: &[u8], sealed: &str) -> Option<Vec<u8>> {
        self.open(from, ROOM, aad, &unb64(sealed)?)
    }

    /// Seals a DM to `peer` with our pair key (None until it's made).
    pub fn seal_dm(&self, peer: u16, aad: &[u8], plain: &[u8]) -> Option<String> {
        let key = self.st().peers.get(&peer).and_then(|p| p.pair)?;
        Some(b64(&xseal(&key, aad, plain)))
    }

    pub fn open_dm(&self, peer: u16, aad: &[u8], sealed: &str) -> Option<Vec<u8>> {
        let key = self.st().peers.get(&peer).and_then(|p| p.pair)?;
        xopen(&key, aad, &unb64(sealed)?)
    }

    /// True once we can write to `peer` (our pair key is made).
    pub fn paired(&self, peer: u16) -> bool {
        self.st().peers.get(&peer).is_some_and(|p| p.pair.is_some())
    }

    /// The safety code for us and `peer`: the same on both PCs only if the
    /// room passed on both our real public keys. 60 digits in 12 groups.
    pub fn safety(&self, peer: u16) -> Option<String> {
        let st = self.st();
        let p = st.peers.get(&peer)?;
        let (mut a, mut b) = (self.my_fp(), fingerprint(&p.x, &p.ek));
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        let mut h = Sha256::new();
        h.update(b"portside-e2e-safety-v1");
        h.update(a);
        h.update(b);
        let d = h.finalize();
        // Five digits from each 2.5 bytes' worth: 12 groups from 30 bytes.
        let groups: Vec<String> = d[..30]
            .chunks(5)
            .flat_map(|c| {
                let n = c.iter().fold(0u64, |acc, b| acc << 8 | *b as u64);
                [format!("{:05}", (n >> 20) % 100_000), format!("{:05}", (n & 0xFFFFF) % 100_000)]
            })
            .collect();
        Some(groups.join(" "))
    }
}

/// A key message to `to`: our keys sealed with our pair key.
fn key_msg(me: u16, to: u16, pair: &[u8; 32], keys: &[(u8, u32, [u8; 32])]) -> Value {
    let mut plain = Vec::with_capacity(keys.len() * 37);
    for (scope, epoch, key) in keys {
        plain.push(*scope);
        plain.extend_from_slice(&epoch.to_be_bytes());
        plain.extend_from_slice(key);
    }
    json!({ "t": "e2e.key", "to": to, "b": b64(&xseal(pair, &key_aad(me, to), &plain)) })
}

// ------------------------------------------------------------- attachments

/// A file's own key, which travels inside the (sealed) chat message.
pub fn file_key() -> [u8; 32] {
    random32()
}

pub fn key_b64(k: &[u8; 32]) -> String {
    b64(k)
}

pub fn key_from_b64(s: &str) -> Option<[u8; 32]> {
    unb64(s).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
}

/// How big a file of `plain` bytes is once sealed.
pub fn sealed_size(plain: u64) -> u64 {
    plain + TAG as u64 * plain.div_ceil(BLOCK as u64)
}

/// How big a file sealed into `sealed` bytes was.
pub fn plain_size(sealed: u64) -> u64 {
    let blocks = sealed.div_ceil((BLOCK + TAG) as u64);
    sealed.saturating_sub(blocks * TAG as u64)
}

/// One block of a file: block `idx`, the last one or not.
pub fn seal_block(key: &[u8; 32], idx: u64, last: bool, plain: &[u8]) -> Vec<u8> {
    let c = ChaCha20Poly1305::new(key.into());
    c.encrypt((&nonce12(0, idx)).into(), Payload { msg: plain, aad: &[last as u8] }).unwrap_or_default()
}

/// Opens a sealed file as its pieces arrive, in whatever sizes they come.
pub struct FileOpener {
    key: [u8; 32],
    idx: u64,
    buf: Vec<u8>,
    left: u64,
}

impl FileOpener {
    /// For a file sealed into `sealed` bytes.
    pub fn new(key: [u8; 32], sealed: u64) -> FileOpener {
        FileOpener { key, idx: 0, buf: Vec::new(), left: sealed }
    }

    /// For the rest of a file sealed into `sealed` bytes, from block `block`
    /// on (a download carrying on where it stopped). None if that's past the end.
    pub fn starting_at(key: [u8; 32], sealed: u64, block: u64) -> Option<FileOpener> {
        let skip = block.checked_mul(SEALED_BLOCK)?;
        (skip < sealed).then_some(FileOpener { key, idx: block, buf: Vec::new(), left: sealed - skip })
    }

    /// Takes the next piece; returns what it opened (None if it was tampered with).
    pub fn push(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        self.left = self.left.checked_sub(bytes.len() as u64)?;
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            let last = self.left == 0 && self.buf.len() <= BLOCK + TAG;
            if self.buf.len() < BLOCK + TAG && !(last && !self.buf.is_empty()) {
                break;
            }
            let n = if last { self.buf.len() } else { BLOCK + TAG };
            let block: Vec<u8> = self.buf.drain(..n).collect();
            let c = ChaCha20Poly1305::new((&self.key).into());
            let plain = c.decrypt((&nonce12(0, self.idx)).into(), Payload { msg: &block, aad: &[last as u8] }).ok()?;
            self.idx += 1;
            out.extend_from_slice(&plain);
            if last {
                break;
            }
        }
        Some(out)
    }

    /// True once all of it came and opened.
    pub fn done(&self) -> bool {
        self.left == 0 && self.buf.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pubs(c: &Crypt, id: u16) -> Value {
        let mut h = c.hello();
        h["id"] = json!(id);
        h
    }

    fn deliver(to: &Crypt, from: u16, msgs: Vec<Value>) -> Vec<Value> {
        let mut back = Vec::new();
        for m in msgs {
            assert_eq!(m["to"].as_u64(), Some(to.me() as u64));
            match m["t"].as_str().unwrap() {
                "e2e.pair" => back.extend(to.on_pair(from, m["ct"].as_str().unwrap())),
                "e2e.key" => {
                    to.on_key(from, m["b"].as_str().unwrap());
                }
                _ => unreachable!(),
            }
        }
        back
    }

    fn members(list: &[(u16, bool, u16)]) -> Value {
        json!(list.iter().map(|(id, voice, ch)| json!({ "id": id, "voice": voice, "channel": ch })).collect::<Vec<_>>())
    }

    /// Two members make a hybrid pair key, swap sender keys sealed with it,
    /// and can read each other; a third who left can't read what's next.
    #[test]
    fn members_swap_keys_and_rotate_when_someone_leaves() {
        let (a, b, c) = (Crypt::new(), Crypt::new(), Crypt::new());
        assert!(a.welcome(1, &json!([])).is_empty());
        let to_a = b.welcome(2, &json!([pubs(&a, 1)]));
        assert!(to_a.is_empty(), "the lower id encapsulates");
        let to_b = a.add_peer(&pubs(&b, 2));
        assert_eq!(to_b[0]["t"], "e2e.pair");
        assert!(deliver(&b, 1, to_b).is_empty());
        assert!(a.paired(2) && b.paired(1));
        assert_eq!(a.safety(2), b.safety(1), "the same code on both sides");
        assert_eq!(a.safety(2).unwrap().len(), 12 * 5 + 11);

        let list = members(&[(1, true, 1), (2, true, 1)]);
        let from_a = a.members(&list);
        let from_b = b.members(&list);
        deliver(&b, 1, from_a);
        deliver(&a, 2, from_b);
        let sealed = a.seal_text(b"chat", b"hello");
        assert_eq!(b.open_text(1, b"chat", &sealed).as_deref(), Some(&b"hello"[..]));
        assert!(b.open_text(1, b"other", &sealed).is_none(), "bound to where it was sent");
        assert_eq!(a.open_text(1, b"chat", &sealed).as_deref(), Some(&b"hello"[..]), "our own echo");
        let v = b.seal(VOICE, b"v", b"opus");
        assert_eq!(a.open(2, VOICE, b"v", &v).as_deref(), Some(&b"opus"[..]));

        // C joins: gets the room keys (old chat is readable), and a new voice key.
        c.welcome(3, &json!([pubs(&a, 1), pubs(&b, 2)]));
        deliver(&c, 1, a.add_peer(&pubs(&c, 3)));
        deliver(&c, 2, b.add_peer(&pubs(&c, 3)));
        let list = members(&[(1, true, 1), (2, true, 1), (3, true, 1)]);
        let to_c: Vec<Value> = a.members(&list);
        assert!(to_c.iter().any(|m| m["to"] == 2), "voice key renewed for B too");
        for m in to_c {
            if m["to"] == 3 {
                c.on_key(1, m["b"].as_str().unwrap());
            } else {
                b.on_key(1, m["b"].as_str().unwrap());
            }
        }
        assert_eq!(c.open_text(1, b"chat", &sealed).as_deref(), Some(&b"hello"[..]));
        assert!(c.open(2, VOICE, b"v", &v).is_none(), "C can't hear what B said before C came");

        // C leaves: A's next room key isn't given to C.
        let list = members(&[(1, true, 1), (2, true, 1)]);
        let out = a.members(&list);
        assert!(out.iter().all(|m| m["to"] == 2));
        deliver(&b, 1, out);
        let later = a.seal_text(b"chat", b"after C left");
        assert!(c.open_text(1, b"chat", &later).is_none());
        assert_eq!(b.open_text(1, b"chat", &later).as_deref(), Some(&b"after C left"[..]));
    }

    #[test]
    fn dms_use_the_pair_key() {
        let (a, b) = (Crypt::new(), Crypt::new());
        a.welcome(1, &json!([]));
        b.welcome(2, &json!([pubs(&a, 1)]));
        deliver(&b, 1, a.add_peer(&pubs(&b, 2)));
        let s = b.seal_dm(1, b"dm", b"psst").unwrap();
        assert_eq!(a.open_dm(2, b"dm", &s).as_deref(), Some(&b"psst"[..]));
        assert!(a.open_dm(2, b"dm2", &s).is_none());
    }

    /// A host that swaps in its own key for B: A's and B's codes differ.
    #[test]
    fn a_swapped_key_shows_in_the_safety_code() {
        let (a, b, mitm) = (Crypt::new(), Crypt::new(), Crypt::new());
        a.welcome(1, &json!([]));
        b.welcome(2, &json!([pubs(&mitm, 1)]));
        a.add_peer(&pubs(&mitm, 2));
        assert_ne!(a.safety(2), b.safety(1));
    }

    #[test]
    fn files_open_in_any_piece_sizes() {
        let key = file_key();
        let data: Vec<u8> = (0..(BLOCK * 2 + 1234)).map(|i| (i * 7) as u8).collect();
        let blocks: Vec<&[u8]> = data.chunks(BLOCK).collect();
        let mut sealed = Vec::new();
        for (i, b) in blocks.iter().enumerate() {
            sealed.extend(seal_block(&key, i as u64, i + 1 == blocks.len(), b));
        }
        assert_eq!(sealed.len() as u64, sealed_size(data.len() as u64));
        assert_eq!(plain_size(sealed.len() as u64), data.len() as u64);
        for piece in [1000usize, 32 * 1024, BLOCK + TAG, 7] {
            let mut o = FileOpener::new(key, sealed.len() as u64);
            let mut got = Vec::new();
            for p in sealed.chunks(piece) {
                got.extend(o.push(p).unwrap());
            }
            assert!(o.done());
            assert_eq!(got, data);
        }
        // Cut short: the last block can't pass as the last.
        let mut o = FileOpener::new(key, (BLOCK + TAG) as u64);
        assert!(o.push(&sealed[..BLOCK + TAG]).is_none());
        // Tampered with.
        let mut bad = sealed.clone();
        bad[10] ^= 1;
        assert!(FileOpener::new(key, bad.len() as u64).push(&bad).is_none());
    }
}
