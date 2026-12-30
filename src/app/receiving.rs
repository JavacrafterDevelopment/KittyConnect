//! Receiving files from someone else's share.

use crate::*;

impl App {
    pub(crate) fn start_recv(&mut self, input: &str) {
        self.stop_recv();
        self.recv.error.clear();
        self.recv.log = Log::default();
        self.recv.link = Link::default();
        self.recv.host_name = None;
        self.recv.proto_v = 1;
        self.recv.rev = 0;
        self.recv.refreshing = false;
        self.recv.reconnecting = false;
        self.recv.idle_ping_fails = 0;
        self.recv.last_auto_retry = None;
        self.recv.completed_ids.clear();
        self.recv.saved.clear();
        self.recv.from_hub = None;
        self.recv.host_stopped_logged = false;
        let c = match code::parse(input) {
            Ok(c) if c.kind == Kind::File => c,
            Ok(c) if c.kind == Kind::Port => return self.fail_recv("That's a port code. Paste it in the Port Forward tab.".into()),
            Ok(c) if c.kind == Kind::Game => {
                return self.fail_recv("That's a game server code. Paste it in Port Forward, under Game servers.".into())
            }
            Ok(c) if c.kind == Kind::Mount => return self.fail_recv("That's a mount code. Paste it in the Mounts tab.".into()),
            Ok(c) if c.kind == Kind::Voip => return self.fail_recv("That's a room code. Paste it in the VOIP tab.".into()),
            Ok(c) if c.kind == Kind::Hub => return self.fail_recv(HUB_CODE_HERE.into()),
            Ok(_) => return self.fail_recv("That's a port code. Paste it in the Port Forward tab, or ask for the file code (it starts with kitty:file:).".into()),
            Err(e) => return self.fail_recv(e),
        };
        let local = match free_port() {
            Ok(p) => p,
            Err(e) => return self.fail_recv(e),
        };
        let args: Vec<String> = vec!["forward".into(), c.addr.clone(), format!("{local}:{}", c.ports[0])];
        self.recv.log.push(format!("Portside: tunnelling 127.0.0.1:{local} to the sharer"));
        match tailcat::spawn(Role::RecvForward, &args, &self.proxy) {
            Ok(p) => {
                let cancel = Arc::new(AtomicBool::new(false));
                let peer = peers::new_id();
                self.recv.proc = Some(p);
                self.recv.port = local;
                self.recv.args = args;
                self.recv.peer = peer;
                self.recv.addr = c.addr.clone();
                self.recv.cancel = cancel.clone();
                self.recv.jobs = Some(share::DownloadQueue::start(local, peer, cancel.clone(), self.proxy.clone()));
                self.recv.st = St::Starting;
                share::fetch_list(local, cancel, self.proxy.clone());
                self.set_status("Connecting through TailCat… the first connection can take a few seconds", "busy");
            }
            Err(e) => self.fail_recv(e),
        }
    }

    pub(crate) fn fail_recv(&mut self, e: String) {
        self.stop_recv();
        self.recv.st = St::Error;
        self.recv.error = e.clone();
        self.set_status(e, "bad");
    }

    pub(crate) fn stop_recv(&mut self) {
        self.recv.cancel.store(true, Ordering::Relaxed);
        if let Some(q) = self.recv.jobs.take() {
            q.stop();
        }
        self.recv.proc = None;
        self.recv.st = St::Off;
        self.recv.refreshing = false;
        self.recv.reconnecting = false;
        self.recv.idle_ping_fails = 0;
        self.recv.from_hub = None;
        self.recv.host_stopped_logged = false;
        self.recv.files.clear();
        self.recv.states.clear();
        self.swarm.recv_swarms.clear();
    }

    pub(crate) fn queue(&mut self, ids: &[u64]) {
        let Some(jobs) = &self.recv.jobs else { return };
        let hub_swarm_id = (self.hub.has_swarm() && crate::swarm::swarm_enabled())
            .then(|| self.hub.hub_id().to_string())
            .filter(|s| !s.is_empty());
        let from_hub = hub_swarm_id.as_deref().is_some_and(|hid| {
            self.recv.from_hub.as_deref() == Some(hid)
                || self.hub.file_offer_member_for_addr(&self.recv.addr).is_some()
        });
        let known_hub_swarms = if hub_swarm_id.is_some() && !from_hub {
            self.hub.other_member_swarm_ids()
        } else {
            HashSet::new()
        };
        let mut n = 0;
        for id in ids {
            let busy = self.recv.states.get(id).is_some_and(|s| matches!(s.st, "queued" | "downloading" | "retrying" | "checking"));
            if busy {
                continue;
            }
            if let Some(file) = self.recv.files.iter().find(|f| f.id == *id).cloned() {
                let total = file.size;
                let swarm_ctx = if let Some(ref hid) = hub_swarm_id {
                    let peers: crate::swarm::PeerList = Arc::new(Mutex::new(Vec::new()));
                    self.swarm.recv_swarms.insert(
                        *id,
                        crate::app::swarm_mgr::ActiveRecvSwarm { swarm_id: None, peers: peers.clone() },
                    );
                    Some(share::SwarmJobCtx {
                        hub_id: hid.clone(),
                        registry: self.swarm.registry.clone(),
                        peers,
                        from_hub,
                        known_hub_swarms: known_hub_swarms.clone(),
                    })
                } else {
                    None
                };
                if jobs.enqueue(share::Job { file, dest: self.recv.inbox.clone(), proto_v: self.recv.proto_v, swarm_ctx }) {
                    self.recv.states.insert(
                        *id,
                        FileState {
                            st: "queued",
                            done: 0,
                            total,
                            speed: Speed::new(0),
                            conns: 0,
                            peers: 0,
                            direct_peers: 0,
                            swarm_id: None,
                            eta: None,
                            path: None,
                            error: String::new(),
                        },
                    );
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.set_status(format!("Downloading {n} file{}…", plural(n)), "busy");
        }
    }

    pub(crate) fn cancel_recv_file(&mut self, id: u64) {
        self.swarm.recv_swarms.remove(&id);
        if let Some(jobs) = &self.recv.jobs {
            jobs.cancel_file(id);
        }
    }
}
