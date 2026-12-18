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
    /// Newly created saved room: host it straight away without scanning peers.
    Create,
    /// Open it: find whoever has it open in its hub, or host it if none.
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
        if password.is_empty() {
            self.voip.hist.error = "Type a password.".into();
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
        self.hist_run("create", HistThen::Create, move |s| s.create(saved, &password));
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
            let room = roomhist::SavedRoom { id: stub.id, hub: stub.hub, name: stub.name, ..Default::default() };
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
        if then == HistThen::Here {
            return self.voip.hist.on_opened(o);
        }
        self.voip.hist.busy = "";
        let (text, kind) = match then {
            HistThen::Create => self.voip.host_new_saved(o, &self.name, &self.proxy),
            HistThen::Open => {
                let offers = self.hub.room_offers(&o.room().hub, &o.room().id);
                self.voip.open_saved(o, offers, &self.name, &self.proxy)
            }
            HistThen::Here => unreachable!(),
        };
        if let Some(err) = self.voip.status_error() {
            self.set_status(err.to_string(), "bad");
            self.voip.hist.refresh_list();
        } else if !text.is_empty() {
            self.set_status(text, kind);
        }
    }

    /// A look at someone's room address answered (or didn't).
    pub(crate) fn on_room_peek(&mut self, no: u64, addr: hub::RoomAddr, r: Result<voip::find::Peeked, String>) {
        if let Some((text, kind)) = self.voip.on_peek(no, addr, r) {
            self.set_status(text, kind);
        }
    }

    pub(crate) fn hist_remove(&mut self, id: &str) {
        self.voip.cancel_find_for(id);
        if let Err(e) = self.voip.hist.remove(id) {
            self.voip.hist.error = e;
        }
    }

    /// Every second: our saved hubs (for history), room addresses for any
    /// that don't have one yet, and open copies offered in the active hub.
    pub(crate) fn hist_tick(&mut self) -> bool {
        self.hub.ensure_room_keys(&self.proxy);
        // Keys and people passed on by others in a saved room.
        for (hub, book, gone) in self.voip.hist.take_books() {
            self.hub.learn_book(&hub, &book, &gone);
        }
        self.voip.hist.set_hubs(self.hub.hist_hubs());
        if let Some(hub_id) = self.hub.active_hub_id().map(str::to_string) {
            if let Some((room_id, room_hub)) = self.voip.active_saved_room() {
                if room_hub == hub_id {
                    let offers = self.hub.room_offers(&hub_id, &room_id);
                    return self.voip.on_hub_room_offers(&hub_id, &offers);
                }
            }
        }
        false
    }
}
