//! Manages KittyConnect's live hub swarm runtime:
//! - Single `SwarmServer` + `Role::SwarmHost` TailCat tunnel while in a hub.
//! - On-demand `Role::SwarmPeer` forward tunnel pool to other hub members.
//! - Automatic seeding resume on hub rejoin from `<data_dir>/downloads/.swarm/index.json`.
//! - Lazy background hashing of `ShareHost` files & VOIP room attachments.
//! - Multi-peer VOIP room downloads saved into `data/downloads/rooms/<room>/` for saved rooms.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::swarm::{
    self, Announcement, Manifest, OriginSource, PeerEndpoint, PeerKind, PeerList, SeedRecord,
    SwarmIndex, SwarmRegistry, SwarmServer, MAX_SWARM_PEERS,
};
use crate::*;

pub(crate) struct PeerTunnel {
    pub(crate) proc: Proc,
    pub(crate) local_port: u16,
    pub(crate) link: Link,
    pub(crate) last_used: Instant,
}

pub(crate) struct ActiveRecvSwarm {
    pub(crate) swarm_id: Option<String>,
    pub(crate) peers: PeerList,
}

pub(crate) struct ActiveVoipSwarm {
    pub(crate) swarm_id: String,
    pub(crate) peers: PeerList,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) peers_count: usize,
    pub(crate) direct_peers: usize,
}

pub(crate) struct SwarmMgr {
    pub(crate) registry: Arc<SwarmRegistry>,
    pub(crate) server: Option<SwarmServer>,
    pub(crate) host_proc: Option<Proc>,
    pub(crate) host_code: Option<String>,
    pub(crate) host_link: Link,
    pub(crate) peer_tunnels: HashMap<String, PeerTunnel>,
    pub(crate) recv_swarms: HashMap<u64, ActiveRecvSwarm>,
    pub(crate) voip_swarms: HashMap<u32, ActiveVoipSwarm>,
    pub(crate) share_hashes: HashMap<PathBuf, (u64, u128, String)>,
    pub(crate) hashing: HashSet<PathBuf>,
    pub(crate) last_hub_id: Option<String>,
}

impl Default for SwarmMgr {
    fn default() -> SwarmMgr {
        let index = SwarmIndex::load(portable::swarm_dir());
        SwarmMgr {
            registry: SwarmRegistry::new(index),
            server: None,
            host_proc: None,
            host_code: None,
            host_link: Link::default(),
            peer_tunnels: HashMap::new(),
            recv_swarms: HashMap::new(),
            voip_swarms: HashMap::new(),
            share_hashes: HashMap::new(),
            hashing: HashSet::new(),
            last_hub_id: None,
        }
    }
}

impl SwarmMgr {
    pub(crate) fn stop_all_network(&mut self) {
        self.host_proc = None;
        self.server = None;
        self.host_code = None;
        self.host_link = Link::default();
        self.peer_tunnels.clear();
        self.registry.clear_origins();
        for v in self.voip_swarms.values() {
            v.cancel.store(true, Ordering::Relaxed);
        }
        self.voip_swarms.clear();
    }

    fn ensure_server(&mut self, proxy: &EventLoopProxy<UserEvent>) {
        if self.server.is_some() && self.host_proc.is_some() {
            return;
        }
        let srv = match SwarmServer::start(self.registry.clone()) {
            Ok(s) => s,
            Err(_) => return,
        };
        let args = vec!["serve".into(), "--key=new".into(), srv.port.to_string()];
        match tailcat::spawn(Role::SwarmHost, &args, proxy) {
            Ok(p) => {
                self.server = Some(srv);
                self.host_proc = Some(p);
                self.host_code = None;
                self.host_link = Link::default();
            }
            Err(_) => {
                drop(srv);
            }
        }
    }

    fn ensure_peer_tunnel(&mut self, peer_code: &str, proxy: &EventLoopProxy<UserEvent>) -> Option<(u16, bool)> {
        if let Some(t) = self.peer_tunnels.get_mut(peer_code) {
            t.last_used = Instant::now();
            return Some((t.local_port, t.link.path() == "direct"));
        }
        let c = code::parse(peer_code).ok().filter(|c| c.kind == Kind::File)?;
        let remote_port = *c.ports.first()?;
        let local_port = free_port().ok()?;
        let args = vec!["forward".into(), c.addr.clone(), format!("{local_port}:{remote_port}")];
        let proc = tailcat::spawn(Role::SwarmPeer, &args, proxy).ok()?;
        self.peer_tunnels.insert(
            peer_code.to_string(),
            PeerTunnel {
                proc,
                local_port,
                link: Link::default(),
                last_used: Instant::now(),
            },
        );
        Some((local_port, false))
    }

    pub(crate) fn on_tailcat(&mut self, role: Role, id: u64, ev: TcEvent) -> bool {
        match role {
            Role::SwarmHost if self.host_proc.as_ref().map(|p| p.id) == Some(id) => match ev {
                TcEvent::Line(line) => {
                    self.host_link.observe(&line);
                    if !tailcat::is_verbose(&line) {
                        if let (Some(addr), Some(srv)) = (tailcat::find_addr(&line), &self.server) {
                            self.host_code = Some(code::file(srv.port, &addr));
                            return true;
                        }
                    }
                    false
                }
                TcEvent::Exited => {
                    self.host_proc = None;
                    self.server = None;
                    self.host_code = None;
                    true
                }
            },
            Role::SwarmPeer => {
                let mut dead_key: Option<String> = None;
                for (k, t) in &mut self.peer_tunnels {
                    if t.proc.id == id {
                        match ev {
                            TcEvent::Line(line) => { t.link.observe(&line); }
                            TcEvent::Exited => dead_key = Some(k.clone()),
                        }
                        break;
                    }
                }
                if let Some(k) = dead_key {
                    self.peer_tunnels.remove(&k);
                }
                false
            }
            _ => false,
        }
    }
}

impl App {
    /// Called every tick (~1s) and whenever hub/swarm events arrive.
    pub(crate) fn swarm_tick(&mut self) -> bool {
        let hub_id = self.hub.has_swarm().then(|| self.hub.hub_id().to_string()).filter(|s| !s.is_empty());
        let enabled = swarm::swarm_enabled();

        if hub_id.is_none() || !enabled {
            let had_active = self.swarm.server.is_some()
                || self.swarm.host_proc.is_some()
                || !self.swarm.peer_tunnels.is_empty()
                || self.swarm.last_hub_id.is_some();
            self.swarm.registry.set_active_hub(None);
            self.swarm.stop_all_network();
            self.swarm.last_hub_id = None;
            self.hub.sync_swarm(None, Vec::new());
            return had_active;
        }

        let hub_id = hub_id.unwrap();
        let hub_changed = self.swarm.last_hub_id.as_deref() != Some(hub_id.as_str());
        if hub_changed {
            self.swarm.stop_all_network();
            self.swarm.registry.set_active_hub(Some(hub_id.clone()));
            self.swarm.last_hub_id = Some(hub_id.clone());
            // Validate persisted seed index on hub join/rejoin so deleted files are pruned immediately.
            self.swarm.registry.index().prune_invalid();
        }

        // Lazily hash live ShareHost files so they are advertised in the hub swarm.
        self.sync_share_origins(&hub_id);

        // Compute what we have to seed/share in this hub.
        let announcements: Vec<Announcement> = self.swarm.registry.announcements_for_hub(&hub_id);
        if !announcements.is_empty() {
            self.swarm.ensure_server(&self.proxy);
        }
        let code = self.swarm.host_code.clone();
        self.hub.sync_swarm(code.as_deref(), announcements);

        // Feed hub peers into all active File Share & VOIP swarm downloads!
        self.feed_swarm_peers();

        // Evict idle peer tunnels not needed for >35 seconds.
        let now = Instant::now();
        self.swarm.peer_tunnels.retain(|_, t| now.duration_since(t.last_used) < Duration::from_secs(35));

        hub_changed
    }

    fn sync_share_origins(&mut self, hub_id: &str) {
        if self.share.st != St::Live {
            return;
        }
        let files = self.share.lib.lock().unwrap().clone();
        let mut live_ids: HashSet<String> = HashSet::new();
        for f in files {
            let Ok(meta) = std::fs::metadata(&f.path) else { continue };
            let sz = meta.len();
            let mt = swarm::mtime_nanos(&meta);
            if let Some((csz, cmt, sid)) = self.swarm.share_hashes.get(&f.path) {
                if *csz == sz && *cmt == mt {
                    live_ids.insert(sid.clone());
                    continue;
                }
            }
            if !self.swarm.hashing.insert(f.path.clone()) {
                continue;
            }
            let path = f.path.clone();
            let name = f.name.clone();
            let hid = hub_id.to_string();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let stop = AtomicBool::new(false);
                let res = swarm::get_or_build_manifest(&path, &name, &stop).ok().map(|m| (m, sz, mt));
                let _ = proxy.send_event(UserEvent::SwarmOriginHashed { hub_id: hid, path, result: res });
            });
        }
        // Keep VOIP origins too; only drop stale ShareHost hashes not in live_ids if share is active.
        let _ = live_ids;
    }

    pub(crate) fn on_swarm_origin_hashed(&mut self, hub_id: String, path: PathBuf, result: Option<(Manifest, u64, u128)>) -> bool {
        self.swarm.hashing.remove(&path);
        let Some((manifest, size, mtime_nanos)) = result else { return false };
        if self.hub.hub_id() != hub_id {
            return false;
        }
        self.swarm.share_hashes.insert(path.clone(), (size, mtime_nanos, manifest.swarm_id.clone()));
        self.swarm.registry.register_origin(OriginSource {
            swarm_id: manifest.swarm_id.clone(),
            hub_id,
            name: manifest.name.clone(),
            size,
            chunk_size: manifest.chunk_size,
            path,
            mtime_nanos,
            manifest,
        });
        self.swarm_tick();
        true
    }

    /// Updates `PeerList`s of every active swarm download (File Share + VOIP)
    /// from the latest hub tracker peer list, opening `Role::SwarmPeer` tunnels lazily.
    pub(crate) fn feed_swarm_peers(&mut self) {
        let mut active_targets: Vec<(String, PeerList)> = Vec::new();
        for s in self.swarm.recv_swarms.values() {
            if let Some(sid) = &s.swarm_id {
                active_targets.push((sid.clone(), s.peers.clone()));
            }
        }
        for v in self.swarm.voip_swarms.values() {
            active_targets.push((v.swarm_id.clone(), v.peers.clone()));
        }

        let my_code = self.swarm.host_code.clone();
        let recv_origin_addr = self.recv.addr.clone();

        for (swarm_id, peer_list) in active_targets {
            let mut hub_peers = self.hub.swarm_peers_for(&swarm_id);
            // Exclude ourselves and (for File Share) duplicate of the already-connected origin tunnel.
            hub_peers.retain(|p| my_code.as_deref() != Some(p.code.as_str()));
            // Sort best candidates first: direct path, complete seeds, highest chunk count.
            hub_peers.sort_by(|a, b| {
                let da = a.path == "direct" || a.path == "host";
                let db = b.path == "direct" || b.path == "host";
                db.cmp(&da)
                    .then_with(|| b.complete.cmp(&a.complete))
                    .then_with(|| b.have.cmp(&a.have))
            });
            hub_peers.truncate(MAX_SWARM_PEERS);

            let mut resolved: Vec<PeerEndpoint> = Vec::new();
            for p in hub_peers {
                // Skip opening a second tunnel to the File Share host if we already have an "origin" peer for it.
                let is_recv_origin = !recv_origin_addr.is_empty()
                    && p.origin
                    && code::parse(&p.code).ok().is_some_and(|c| c.addr == recv_origin_addr);
                if is_recv_origin {
                    continue;
                }
                if let Some((local_port, tunnel_direct)) = self.swarm.ensure_peer_tunnel(&p.code, &self.proxy) {
                    let direct = tunnel_direct || p.path == "direct" || p.path == "host";
                    resolved.push(PeerEndpoint {
                        key: format!("hub:{}:{}", p.from, p.code),
                        port: local_port,
                        direct,
                        complete: p.complete,
                        kind: PeerKind::SwarmPeer,
                    });
                }
            }

            let mut list = peer_list.lock().unwrap();
            let origin = list.iter().find(|e| e.key == "origin").cloned();
            list.clear();
            if let Some(o) = origin {
                list.push(o);
            }
            list.extend(resolved);
        }
    }

    /// Starts a VOIP room download, saving into `data/downloads/rooms/<room>/`
    /// for saved rooms (or `data/downloads/` for temporary rooms), and using
    /// the hub swarm whenever a verified `swarm_id` + hub peers are available!
    pub(crate) fn start_voip_download(&mut self, aid: u32) {
        let dest_dir = self.voip_download_dest();
        let meta = self.voip.attachment_meta(aid);
        let room_id = self.voip.saved_room().map(|(r, _)| r).unwrap_or_default();

        // Check if we can pull this room attachment through the hub swarm!
        if let Some((name, size, Some(swarm_id))) = meta {
            if self.hub.has_swarm() && swarm::swarm_enabled() && swarm::is_swarm_id(&swarm_id) {
                let hub_id = self.hub.hub_id().to_string();
                let hub_peers = self.hub.swarm_peers_for(&swarm_id);
                let have_local = self.swarm.registry.index().find_valid_file(&swarm_id).is_some();
                if have_local || !hub_peers.is_empty() {
                    if self.swarm.voip_swarms.contains_key(&aid) {
                        return;
                    }
                    let peers: PeerList = Arc::new(Mutex::new(Vec::new()));
                    let cancel = Arc::new(AtomicBool::new(false));
                    self.swarm.voip_swarms.insert(
                        aid,
                        ActiveVoipSwarm {
                            swarm_id: swarm_id.clone(),
                            peers: peers.clone(),
                            cancel: cancel.clone(),
                            peers_count: hub_peers.len().max(1),
                            direct_peers: 0,
                        },
                    );
                    self.feed_swarm_peers();
                    self.voip.mark_swarm_downloading(aid, size);

                    let registry = self.swarm.registry.clone();
                    let proxy = self.proxy.clone();
                    let gen = self.voip.generation();
                    let rel = share::safe_relative(&name).unwrap_or_else(|| PathBuf::from("file"));
                    std::thread::spawn(move || {
                        // Load cached manifest or fetch from an available hub peer (verified against swarm_id).
                        let manifest = swarm::load_manifest_disk(registry.index().swarm_dir(), &swarm_id).or_else(|| {
                            let deadline = Instant::now() + Duration::from_secs(12);
                            while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
                                let eps = peers.lock().unwrap().clone();
                                for ep in eps {
                                    if let Ok(m) = swarm::fetch_manifest_from_peer(ep.port, &swarm_id) {
                                        swarm::save_manifest_disk(registry.index().swarm_dir(), &m);
                                        return Some(m);
                                    }
                                }
                                std::thread::sleep(Duration::from_millis(400));
                            }
                            None
                        });

                        let Some(manifest) = manifest else {
                            // No swarm peer could supply the manifest right now -> fall back to room stream!
                            let _ = proxy.send_event(UserEvent::VoipSwarmFallback { aid, dest: dest_dir });
                            return;
                        };

                        let sockets = Arc::new(Mutex::new(Vec::new()));
                        let wake = Arc::new((Mutex::new(()), Condvar::new()));
                        let out = swarm::download_swarm(
                            manifest,
                            &dest_dir,
                            &rel,
                            Some(&hub_id),
                            "room",
                            &room_id,
                            Some(registry),
                            peers,
                            share::conns_setting(),
                            &cancel,
                            &cancel,
                            &sockets,
                            &wake,
                            &|p| {
                                let _ = proxy.send_event(UserEvent::VoipSwarmProgress {
                                    aid,
                                    got: p.done,
                                    size: p.total,
                                    peers: p.peers,
                                    direct_peers: p.direct_peers,
                                });
                            },
                        );
                        let _ = proxy.send_event(UserEvent::VoipSwarmDone { aid, gen, result: out.result });
                    });
                    return;
                }
            }
        }

        // Standard VOIP room stream download (still saves into data/downloads or data/downloads/rooms/<room>/).
        self.voip.download(aid, dest_dir);
    }

    pub(crate) fn voip_download_dest(&self) -> PathBuf {
        if let Some((room_id, room_name)) = self.voip.saved_room_label() {
            portable::room_downloads_dir(&room_name, &room_id)
        } else {
            portable::downloads_dir()
        }
    }

    /// Indexes a finished VOIP room attachment into `SwarmIndex` in the background
    /// when in a live hub so subsequent room members can pull it via swarm too.
    pub(crate) fn index_voip_finished(&self, path: PathBuf, room_id: String) {
        if !self.hub.has_swarm() || !swarm::swarm_enabled() {
            return;
        }
        let hub_id = self.hub.hub_id().to_string();
        if hub_id.is_empty() {
            return;
        }
        let registry = self.swarm.registry.clone();
        std::thread::spawn(move || {
            let stop = AtomicBool::new(false);
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
            let Ok(meta) = std::fs::metadata(&path) else { return };
            let Ok(manifest) = swarm::get_or_build_manifest(&path, &name, &stop) else { return };
            swarm::save_manifest_disk(registry.index().swarm_dir(), &manifest);
            registry.index().upsert(SeedRecord {
                swarm_id: manifest.swarm_id,
                hub_id,
                name,
                size: meta.len(),
                chunk_size: manifest.chunk_size,
                path,
                mtime_nanos: swarm::mtime_nanos(&meta),
                source: "room".into(),
                room_id,
                paused: false,
                added_at: swarm::now_secs(),
            });
        });
    }

    /// Registers an attached VOIP channel file as an origin swarm seed (for non-DM channels in a live hub).
    pub(crate) fn prepare_voip_attach_swarm(&self, path: &Path, is_channel: bool) -> Option<String> {
        if !is_channel || !self.hub.has_swarm() || !swarm::swarm_enabled() {
            return None;
        }
        let hub_id = self.hub.hub_id().to_string();
        if hub_id.is_empty() {
            return None;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let meta = std::fs::metadata(path).ok()?;
        let stop = AtomicBool::new(false);
        let manifest = swarm::get_or_build_manifest(path, &name, &stop).ok()?;
        let sid = manifest.swarm_id.clone();
        self.swarm.registry.register_origin(OriginSource {
            swarm_id: sid.clone(),
            hub_id,
            name,
            size: meta.len(),
            chunk_size: manifest.chunk_size,
            path: path.to_path_buf(),
            mtime_nanos: swarm::mtime_nanos(&meta),
            manifest,
        });
        Some(sid)
    }

    /// Pause/resume or remove one seeded file from our persistent hub seed index.
    pub(crate) fn set_seed_paused(&mut self, swarm_id: &str, paused: bool) {
        let hub_id = self.hub.hub_id().to_string();
        if !hub_id.is_empty() {
            self.swarm.registry.index().set_paused(&hub_id, swarm_id, paused);
            self.swarm_tick();
        }
    }

    /// Clears leftover unfinished `.part` files not belonging to any active download.
    pub(crate) fn clear_unfinished_downloads(&mut self) -> usize {
        let active = self.swarm.registry.active_part_ids();
        swarm::clear_unfinished_parts(self.swarm.registry.index().swarm_dir(), &active)
    }

    /// Builds the UI snapshot for the Hub swarm / seeding panel.
    pub(crate) fn swarm_json(&self) -> Value {
        let hub_id = self.hub.has_swarm().then(|| self.hub.hub_id().to_string()).unwrap_or_default();
        let active = !hub_id.is_empty() && swarm::swarm_enabled();
        let global = self.swarm.registry.global_upload_stat();
        let mut seeds: Vec<Value> = Vec::new();

        if !hub_id.is_empty() {
            for rec in self.swarm.registry.index().for_hub(&hub_id) {
                let up = self.swarm.registry.upload_stat(&rec.swarm_id);
                let peer_count = self.hub.swarm_peers_for(&rec.swarm_id).len();
                seeds.push(json!({
                    "swarmId": rec.swarm_id,
                    "name": rec.name,
                    "size": rec.size,
                    "source": rec.source,
                    "paused": rec.paused,
                    "seeding": active && swarm::seed_after() && !rec.paused,
                    "uploadedBytes": up.uploaded_bytes,
                    "uploadBps": up.bps as u64,
                    "activePeers": up.active_peers,
                    "hubPeers": peer_count,
                }));
            }
        }

        let stats = swarm::storage_stats(&portable::downloads_dir(), &portable::swarm_dir());
        json!({
            "active": active,
            "enabled": swarm::swarm_enabled(),
            "seedAfter": swarm::seed_after(),
            "uploadBps": global.bps as u64,
            "uploadPeers": global.active_peers,
            "uploadedBytes": global.uploaded_bytes,
            "seeds": seeds,
            "storage": {
                "downloadsBytes": stats.downloads_bytes,
                "downloadsFiles": stats.downloads_files,
                "partialBytes": stats.partial_bytes,
                "partialFiles": stats.partial_files,
            },
        })
    }
}
