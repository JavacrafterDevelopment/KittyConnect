//! Saved rooms, as the page drives them: making a saved room in one of our
//! hubs with a password, keeping the saved room we're in on this PC
//! (unlocking our copy, or a new password that replaces a forgotten one),
//! and opening a saved room again.

use crate::*;

/// What to do once a saved room's password has been checked (Argon2id runs
/// on its own thread).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistThen {
    /// It's the room we're in: start keeping it.
    Here,
    /// Open it: join whoever has it open in its hub, or host it.
    Open,
}

impl App {
    /// Runs Argon2id (about a second, on purpose) on its own thread, then
    /// hands the room over to [`App::on_hist`].
    fn hist_run(&mut self, busy: &'static str, then: HistThen, job: impl FnOnce(&roomhist::Store) -> Result<roomhist::Opened, String> + Send + 'static) {
        if !self.voip.hist.busy.is_empty() {
            return;
        }
        self.voip.hist.busy = busy;
        self.voip.hist.error.clear();
        let store = self.voip.hist.store.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let r = job(&store);
            let _ = proxy.send_event(UserEvent::Hist(r, then));
        });
    }

    fn check_password(&mut self, password: &str) -> bool {
        if password.chars().count() < roomhist::MIN_PASSWORD {
            self.voip.hist.error = format!("Use at least {} characters.", roomhist::MIN_PASSWORD);
            return false;
        }
        true
    }

    /// Makes a new saved room in one of our saved hubs, kept on this PC with
    /// `password`, and opens it.
    pub(crate) fn host_new_saved(&mut self, room: &str, hub: &str, password: String) {
        self.voip.hist.set_hubs(self.hub.hist_hubs());
        if !self.check_password(&password) {
            return;
        }
        let saved = match self.voip.hist.new_room(hub, if room.is_empty() { "Hangout" } else { room }) {
            Ok(r) => r,
            Err(e) => return self.voip.hist.error = e,
        };
        let password = zeroize::Zeroizing::new(password);
        self.hist_run("create", HistThen::Open, move |s| s.create(saved, &password));
    }

    /// Unlocks our copy of the saved room we're in.
    pub(crate) fn hist_unlock(&mut self, password: String) {
        let Some(id) = self.voip.hist.room().map(|r| r.id.clone()) else { return };
        let password = zeroize::Zeroizing::new(password);
        self.hist_run("unlock", HistThen::Here, move |s| s.unlock(&id, &password));
    }

    /// Keeps the saved room we're in on this PC with a new password. Any
    /// copy already here (its password forgotten) is deleted; the people in
    /// the room send theirs.
    pub(crate) fn hist_create(&mut self, password: String) {
        if !self.check_password(&password) {
            return;
        }
        let Some(room) = self.voip.hist.details() else { return };
        let password = zeroize::Zeroizing::new(password);
        self.hist_run("create", HistThen::Here, move |s| s.create(room, &password));
    }

    /// Opens a saved room on this PC: with its password, or (`fresh`, the
    /// password forgotten) with a new one, its old copy deleted.
    pub(crate) fn hist_open(&mut self, id: &str, password: String, fresh: bool) {
        self.voip.hist.set_hubs(self.hub.hist_hubs());
        let Some(stub) = self.voip.hist.stub(id).cloned() else {
            self.voip.hist.error = "That room isn't saved on this PC any more.".into();
            return;
        };
        let password = zeroize::Zeroizing::new(password);
        if fresh {
            if !self.check_password(&password) {
                return;
            }
            // Its details went with the old copy: the room fills them in
            // again (and who owns it) when someone who has it opens it.
            let room = roomhist::SavedRoom { id: stub.id, hub: stub.hub, name: stub.name, owner: String::new(), chans: Vec::new(), voice: Vec::new() };
            self.hist_run("create", HistThen::Open, move |s| s.create(room, &password));
        } else {
            let id = id.to_string();
            self.hist_run("unlock", HistThen::Open, move |s| s.unlock(&id, &password));
        }
    }

    pub(crate) fn on_hist(&mut self, r: Result<roomhist::Opened, String>, then: HistThen) {
        let o = match r {
            Ok(o) => o,
            Err(e) => {
                self.voip.hist.busy = "";
                self.voip.hist.error = e;
                return;
            }
        };
        if then == HistThen::Open {
            let room = o.room().clone();
            if !self.open_saved(&room) {
                self.voip.hist.busy = "";
                self.voip.hist.refresh_list();
                return;
            }
        }
        self.voip.hist.on_opened(o);
    }

    /// Opens a saved room: joins whoever has it open in its hub, or opens
    /// it on this PC. Returns true if a room is starting.
    fn open_saved(&mut self, room: &roomhist::SavedRoom) -> bool {
        if self.voip.saved_room().is_some_and(|(r, _)| r == room.id) {
            return true;
        }
        if self.voip.is_on() {
            self.voip.leave();
        }
        let open = if self.hub.is_live() && self.hub.hub_id() == room.hub { self.hub.room_offers(&room.id) } else { Vec::new() };
        match open.first() {
            Some((_, code)) => {
                self.voip.join(code, &self.name, &self.proxy);
                self.set_status("Joining the room through TailCat…", "busy");
            }
            None => {
                self.voip.host_saved(room, &self.name, &self.proxy);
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
        // Our copy stays unlocked across the move.
        let opened = self.voip.hist.take_opened();
        self.voip.leave();
        self.voip.join(&code, &self.name, &self.proxy);
        if let Some(o) = opened {
            self.voip.hist.on_opened(o);
        }
        self.set_status("Someone else opened this saved room at the same moment: joining theirs.", "busy");
        true
    }
}
