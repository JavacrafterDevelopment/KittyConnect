//! Saved room history, as the page drives it: the history password (set,
//! unlock, lock, forgot), saving a room to a hub, opening a saved room from
//! its hub, and each hub's history setting.

use crate::*;

impl App {
    /// Sets the history password (`create`) or unlocks with it. Argon2id
    /// takes about a second on purpose, so it runs on its own thread.
    pub(crate) fn hist_unlock(&mut self, password: String, create: bool) {
        if !self.voip.hist.busy.is_empty() {
            return;
        }
        if create && password.chars().count() < roomhist::MIN_PASSWORD {
            self.voip.hist.error = format!("Use at least {} characters.", roomhist::MIN_PASSWORD);
            return;
        }
        self.voip.hist.busy = if create { "create" } else { "unlock" };
        self.voip.hist.error.clear();
        let vault = self.voip.hist.vault.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let password = zeroize::Zeroizing::new(password);
            let r = if create { vault.create(&password) } else { vault.unlock(&password) };
            let _ = proxy.send_event(UserEvent::Hist(r));
        });
    }

    pub(crate) fn on_hist(&mut self, r: Result<roomhist::Unlocked, String>) {
        match r {
            Ok(u) => {
                self.voip.hist.set_hubs(self.hub.hist_hubs());
                self.voip.hist.on_unlocked(u);
                self.voip.refresh_hist();
                self.voip.hist.notice = "Saved room history is unlocked.".into();
            }
            Err(e) => {
                self.voip.hist.busy = "";
                self.voip.hist.error = e;
            }
        }
    }

    /// Forgot password: deletes all saved history on this PC. It comes back
    /// from friends who kept it, the next time you're in the room with them.
    pub(crate) fn hist_forgot(&mut self) {
        match self.voip.hist.wipe() {
            Ok(()) => {
                self.voip.hist.error.clear();
                self.voip.hist.notice = "Deleted the saved history on this PC. Set a new password to start again.".into();
            }
            Err(e) => self.voip.hist.error = e,
        }
    }

    /// Saves the room we host to the saved hub we're in.
    pub(crate) fn hist_save(&mut self) {
        if !self.hub.is_live() || !self.hub.is_saved() {
            self.voip.hist.error = "Open or join a saved hub first: the room is saved to it.".into();
            return;
        }
        self.voip.hist.set_hubs(self.hub.hist_hubs());
        let hub = self.hub.hub_id().to_string();
        match self.voip.save_room(&hub) {
            Ok(()) => self.voip.hist.error.clear(),
            Err(e) => self.voip.hist.error = e,
        }
    }

    /// Opens a saved room: joins whoever has it open in its hub, or opens it
    /// on this PC. Returns true if a room is starting.
    pub(crate) fn hist_open(&mut self, id: &str) -> bool {
        let Some(room) = self.voip.hist.saved_room(id) else {
            self.voip.hist.error = "Unlock your saved history first.".into();
            return false;
        };
        if self.voip.saved_room().is_some_and(|(r, _)| r == id) {
            return true;
        }
        if self.voip.is_on() {
            self.voip.leave();
        }
        let open = if self.hub.is_live() && self.hub.hub_id() == room.hub { self.hub.room_offers(id) } else { Vec::new() };
        match open.first() {
            Some((_, code)) => {
                self.voip.join(code, &self.name, &self.proxy);
                self.set_status("Joining the room through TailCat…", "busy");
            }
            None => {
                self.voip.host_saved(&room, &self.name, &self.proxy);
                self.set_status("Opening the saved room…", "busy");
            }
        }
        if let Some(err) = self.voip.status_error() {
            self.set_status(err.to_string(), "bad");
            return false;
        }
        true
    }

    pub(crate) fn hist_remove(&mut self, id: &str) {
        if let Err(e) = self.voip.hist.remove(id) {
            self.voip.hist.error = e;
        }
    }

    pub(crate) fn hub_keep(&mut self, secs: u64) {
        match self.hub.set_keep(secs) {
            Ok(()) => self.voip.hist.set_hubs(self.hub.hist_hubs()),
            Err(e) => self.hub.error = e,
        }
    }

    /// Every second: our saved hubs (for history), and two copies of the
    /// same saved room opened at once joining up (the one who opened
    /// second, by hub member number, moves to the other).
    pub(crate) fn hist_tick(&mut self) -> bool {
        self.voip.hist.set_hubs(self.hub.hist_hubs());
        let (Some((room, hub)), true) = (self.voip.saved_room(), self.voip.is_hosting()) else { return false };
        if !self.hub.is_live() || self.hub.hub_id() != hub {
            return false;
        }
        let me = self.hub.my_id();
        let Some((_, code)) = self.hub.room_offers(&room).into_iter().find(|(from, _)| *from < me) else { return false };
        self.voip.leave();
        self.voip.join(&code, &self.name, &self.proxy);
        self.set_status("Someone else opened this saved room at the same moment: joining theirs.", "busy");
        true
    }
}
