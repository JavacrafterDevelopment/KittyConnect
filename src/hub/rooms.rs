//! Fixed room addresses for saved rooms: each person who saved a hub also
//! has their own TailCat key and local port for hosting that hub's saved
//! rooms, made once (the official `tailcat genkey`, like the hub's own), so
//! the room they host is always at the same address. It goes in the hub's
//! address book beside their hub code, so anyone opening a saved room can
//! look at everyone's address for whoever has it open, hub open or not.

use super::*;

/// After `tailcat genkey` fails, how long until we try again.
const RETRY_KEY: Duration = Duration::from_secs(60);

/// Someone's room address in a saved hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomAddr {
    pub name: String,
    pub code: String,
}

impl Hub {
    /// Every second: any saved hub of ours without a room address gets one
    /// (a key takes a few seconds, off the UI thread).
    pub fn ensure_room_keys(&mut self, proxy: &EventLoopProxy<UserEvent>) {
        if self.ensure_own_book_fields() && self.is_live() {
            self.share_address();
        }
        let now = Instant::now();
        let need: Vec<String> = self
            .saved
            .iter()
            .filter(|s| s.room_code.is_empty())
            .filter(|s| self.room_keys.get(&s.id).is_none_or(|t| t.is_some_and(|t| now.duration_since(t) > RETRY_KEY)))
            .map(|s| s.id.clone())
            .collect();
        for id in need {
            let (Ok(port), Some(key)) = (hubstore::pick_port(), self.store.room_key_path(&id)) else {
                self.room_keys.insert(id, Some(now));
                continue;
            };
            // None: being made now.
            self.room_keys.insert(id.clone(), None);
            let (proxy, tag) = (proxy.clone(), self.tag);
            std::thread::spawn(move || {
                let result = tailcat::genkey(&key);
                let _ = proxy.send_event(UserEvent::RoomKey(tag, id, port, result));
            });
        }
    }

    /// A saved hub's room key is made: keep its address, put it in our
    /// address book entry, and tell the hub if we're in it.
    pub fn on_room_key(&mut self, id: &str, port: u16, result: Result<String, String>) {
        let addr = result.ok().and_then(|a| tailcat::to_hybrid(&a));
        let sign = self.own_sign(id);
        let Some(s) = self.saved.iter_mut().find(|s| s.id == id) else {
            self.room_keys.remove(id);
            return;
        };
        let Some(addr) = addr else {
            self.room_keys.insert(id.to_string(), Some(Instant::now()));
            return;
        };
        self.room_keys.remove(id);
        s.room_port = port;
        s.room_code = code::voip(port, &addr);
        let (mine, room) = (s.code.clone(), s.room_code.clone());
        if let Some(e) = s.book.iter_mut().find(|e| e.code == mine) {
            e.room = room;
            if e.sign.is_empty() && !sign.is_empty() {
                e.sign = sign;
            }
            e.at = hubstore::now().max(e.at + 1);
        }
        let _ = self.store.store(s);
        if self.saved_id.as_deref() == Some(id) && self.is_live() {
            self.share_address();
        }
    }

    /// Our fixed room address in saved hub `hub`: the port, TailCat's key
    /// file and the code. None until it's made.
    pub fn my_room_addr(&self, hub: &str) -> Option<(u16, std::path::PathBuf, String)> {
        let s = self.saved.iter().find(|s| s.id == hub && !s.room_code.is_empty() && s.room_port != 0)?;
        let key = self.store.room_key_path(hub).filter(|k| k.is_file())?;
        Some((s.room_port, key, s.room_code.clone()))
    }

    /// Everyone else's room address in saved hub `hub` (from our copy of
    /// its address book, which open copies keep up to date).
    pub fn room_addrs(&self, hub: &str) -> Vec<RoomAddr> {
        let Some(s) = self.saved.iter().find(|s| s.id == hub) else { return Vec::new() };
        s.book
            .iter()
            .filter(|e| !e.room.is_empty() && e.room != s.room_code && e.code != s.code)
            .map(|e| RoomAddr { name: e.name.clone(), code: e.room.clone() })
            .collect()
    }
}
