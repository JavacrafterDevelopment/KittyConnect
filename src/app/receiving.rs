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
        self.recv.packs.clear();
        self.recv.active_pack_syncs.clear();
        self.recv.pack_gen = self.recv.pack_gen.wrapping_add(1);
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
        self.recv.packs.clear();
        self.recv.active_pack_syncs.clear();
        self.recv.pack_gen = self.recv.pack_gen.wrapping_add(1);
        self.swarm.recv_swarms.clear();
    }

    pub(crate) fn queue(&mut self, ids: &[u64]) {
        self.queue_with_opts(ids, None, false, &HashMap::new());
    }

    /// Pack-aware single-file download: if `id` belongs to a versioned pack whose
    /// folder is already known, updates it in place inside that pack folder instead
    /// of creating a duplicate copy in `self.recv.inbox`.
    pub(crate) fn queue_file_smart(&mut self, id: u64) {
        let mut target_override: Option<(PathBuf, PathBuf)> = None;
        for (root, p) in &self.recv.packs {
            let entry_rel = p
                .manifest
                .as_ref()
                .and_then(|m| m.entries.iter().find(|e| e.id == id).map(|e| e.rel.clone()))
                .or_else(|| {
                    let pref = format!("{root}/");
                    self.recv
                        .files
                        .iter()
                        .find(|f| f.id == id)
                        .and_then(|f| f.name.strip_prefix(&pref).map(|r| r.to_string()))
                });
            if let Some(rel) = entry_rel {
                let dir = p
                    .diff
                    .as_ref()
                    .map(|d| d.target_dir.clone())
                    .or_else(|| p.custom_dir.clone())
                    .or_else(|| {
                        pack::find_installed_pack(
                            &portable::swarm_dir(),
                            p.summary.id.as_deref(),
                            p.summary.name.as_deref(),
                            root,
                        )
                        .filter(|rec| rec.dir.is_dir())
                        .map(|rec| rec.dir)
                    });
                if let (Some(dir), Some(safe_rel)) = (dir, share::safe_relative(&rel)) {
                    target_override = Some((dir, safe_rel));
                    break;
                }
            }
        }
        if let Some((dir, safe_rel)) = target_override {
            let mut rel_overrides = HashMap::new();
            rel_overrides.insert(id, safe_rel);
            self.queue_with_opts(&[id], Some(&dir), true, &rel_overrides);
        } else {
            self.queue(&[id]);
        }
    }

    /// Pack-aware "Download all" / "Update" handler: syncs every versioned pack
    /// in place (honoring each pack's removal checkbox state from the UI, defaulting
    /// safely to `false` if unspecified) and only queues non-pack loose files into
    /// `self.recv.inbox`.
    pub(crate) fn queue_all_smart(&mut self, delete_removed_by_root: &HashMap<String, bool>) {
        if self.recv.packs.is_empty() {
            let all: Vec<u64> = self.recv.files.iter().map(|f| f.id).collect();
            let new: Vec<u64> = all.iter().copied().filter(|id| !self.recv.completed_ids.contains(id)).collect();
            let ids = if new.is_empty() { all } else { new };
            self.queue(&ids);
            return;
        }

        let mut pack_file_ids: HashSet<u64> = HashSet::new();
        let mut pack_prefixes: Vec<String> = Vec::new();
        let mut roots_to_sync: Vec<(String, bool)> = Vec::new();
        let mut any_waiting_check = false;
        let mut all_up_to_date = true;

        for (root, p) in &mut self.recv.packs {
            pack_prefixes.push(format!("{root}/"));
            if let Some(m) = &p.manifest {
                for e in &m.entries {
                    pack_file_ids.insert(e.id);
                }
            }
            let del = delete_removed_by_root.get(root).copied().unwrap_or(false);
            if p.checking {
                p.auto_sync_after_check = Some(del);
                any_waiting_check = true;
                all_up_to_date = false;
            } else if let Some(d) = &p.diff {
                if d.status != "up_to_date" && d.status != "older" {
                    roots_to_sync.push((root.clone(), del));
                    all_up_to_date = false;
                }
            }
        }

        for (root, del) in roots_to_sync {
            self.start_pack_sync(&root, del);
        }
        if any_waiting_check {
            self.set_status("Checking existing files before updating…", "busy");
        }

        // Queue any loose files that don't belong to any versioned pack.
        let loose: Vec<u64> = self
            .recv
            .files
            .iter()
            .filter(|f| {
                !pack_file_ids.contains(&f.id)
                    && !pack_prefixes.iter().any(|pref| f.name.starts_with(pref))
                    && !self.recv.completed_ids.contains(&f.id)
            })
            .map(|f| f.id)
            .collect();
        if !loose.is_empty() {
            self.queue(&loose);
        } else if all_up_to_date && !any_waiting_check {
            self.set_status("Already up to date.", "ok");
        }
    }

    fn queue_with_opts(
        &mut self,
        ids: &[u64],
        dest_override: Option<&PathBuf>,
        overwrite: bool,
        rel_overrides: &HashMap<u64, PathBuf>,
    ) -> usize {
        let Some(jobs) = &self.recv.jobs else { return 0 };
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
        let dest_dir = dest_override.cloned().unwrap_or_else(|| self.recv.inbox.clone());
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
                        origin_name: self.recv.host_name.clone(),
                    })
                } else {
                    None
                };
                let job = share::Job {
                    file,
                    dest: dest_dir.clone(),
                    proto_v: self.recv.proto_v,
                    swarm_ctx,
                    overwrite,
                    dest_rel_override: rel_overrides.get(id).cloned(),
                };
                if jobs.enqueue(job) {
                    self.recv.states.insert(
                        *id,
                        FileState {
                            st: "queued",
                            done: 0,
                            total,
                            reused_bytes: 0,
                            speed: Speed::new(0),
                            conns: 0,
                            peers: 0,
                            direct_peers: 0,
                            from_peers: Vec::new(),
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
        if n > 0 && !overwrite {
            self.set_status(format!("Downloading {n} file{}…", plural(n)), "busy");
        }
        n
    }

    pub(crate) fn cancel_recv_file(&mut self, id: u64) {
        self.swarm.recv_swarms.remove(&id);
        if let Some(jobs) = &self.recv.jobs {
            jobs.cancel_file(id);
        }
    }

    // --------------------------------------------------- version.kittyconnect

    /// Updates the receiver's known packs after a `"list"` reply and kicks off
    /// background per-file SHA-256 diffing for each pack.
    pub(crate) fn on_recv_packs_list(&mut self, packs: Vec<pack::PackSummary>) {
        let keep_roots: HashSet<String> = packs.iter().map(|p| p.root.clone()).collect();
        self.recv.packs.retain(|r, _| keep_roots.contains(r));
        let mut to_check = Vec::new();
        for p in packs {
            let root = p.root.clone();
            let entry = self.recv.packs.entry(root.clone()).or_insert_with(|| RecvPackState {
                summary: p.clone(),
                checking: true,
                error: String::new(),
                manifest: None,
                diff: None,
                custom_dir: None,
                unpacking_local: false,
                auto_sync_after_check: None,
            });
            entry.summary = p;
            entry.error.clear();
            to_check.push(root);
        }
        for root in to_check {
            self.refresh_pack_diff(&root);
        }
    }

    pub(crate) fn refresh_pack_diff(&mut self, root: &str) {
        if self.recv.st != St::Live {
            return;
        }
        let custom_dir = {
            let Some(p) = self.recv.packs.get_mut(root) else { return };
            p.checking = true;
            p.error.clear();
            p.custom_dir.clone()
        };
        let port = self.recv.port;
        let cancel = self.recv.cancel.clone();
        let inbox = self.recv.inbox.clone();
        let swarm_dir = portable::swarm_dir();
        let proxy = self.proxy.clone();
        let gen = self.recv.pack_gen;
        let root_owned = root.to_string();
        std::thread::spawn(move || {
            let res = share::fetch_pack_manifest(port, &root_owned, &cancel);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let diff = res
                .as_ref()
                .ok()
                .map(|m| pack::compute_pack_diff(m, &inbox, custom_dir.as_deref(), &swarm_dir, &cancel));
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let _ = proxy.send_event(UserEvent::PackDiffReady {
                gen,
                root: root_owned,
                manifest: res,
                diff,
            });
        });
    }

    pub(crate) fn on_pack_diff_ready(
        &mut self,
        gen: u64,
        root: String,
        manifest: Result<pack::PackManifest, String>,
        diff: Option<pack::PackDiff>,
    ) -> bool {
        if gen != self.recv.pack_gen || self.recv.st != St::Live {
            return false;
        }
        let missing_dir = diff.as_ref().and_then(|d| d.missing_prev_dir.clone());
        let found_existing = diff.as_ref().is_some_and(|d| d.local_version.is_some());
        let auto_sync_del;
        {
            let Some(p) = self.recv.packs.get_mut(&root) else { return false };
            p.checking = false;
            auto_sync_del = p.auto_sync_after_check.take();
            match manifest {
                Ok(m) => {
                    p.manifest = Some(m);
                    p.diff = diff;
                    p.error.clear();
                }
                Err(e) => {
                    p.error = e;
                }
            }
        }
        if found_existing {
            // compute_pack_diff may have just auto-discovered an existing pack on disk;
            // refresh hub seeding so it starts seeding automatically.
            self.invalidate_pack_seed_cache(None);
            self.swarm_tick();
        }
        // If this pack was previously tracked at a folder that moved, silently run a
        // fast zero-UAC Tier 1 local check once so nearby moves/renames recover automatically.
        if let Some(prev) = missing_dir {
            let key = prev.to_string_lossy().to_ascii_lowercase();
            if self.auto_quick_scanned_missing.insert(key) && !self.pack_scanning {
                self.start_pack_scan(false, false, Some(root.clone()));
            }
        } else if let Some(del) = auto_sync_del {
            self.start_pack_sync(&root, del);
        }
        true
    }

    pub(crate) fn pick_pack_dir(&mut self, root: &str, window: &Window) {
        let Some(summary) = self.recv.packs.get(root).map(|p| p.summary.clone()) else { return };
        let title_name = summary.name.as_deref().unwrap_or(root);
        if let Some(dir) = rfd::FileDialog::new()
            .set_title(format!("Choose folder for {title_name}"))
            .set_parent(window)
            .pick_folder()
        {
            if let Some(p) = self.recv.packs.get_mut(root) {
                p.custom_dir = Some(dir.clone());
            }
            // Persist this folder immediately so future updates & auto-seeding know where it lives.
            let local_spec = pack::read_version_file(&dir);
            let ver = local_spec
                .as_ref()
                .map(|s| s.version.clone())
                .unwrap_or_else(|| "0".into());
            let id = summary.id.clone().or_else(|| local_spec.as_ref().and_then(|s| s.id.clone()));
            let name = summary.name.clone().or_else(|| local_spec.as_ref().and_then(|s| s.name.clone()));
            let (saved, prev_dir) = pack::save_installed_pack(
                &portable::swarm_dir(),
                root,
                id,
                name,
                dir.clone(),
                ver,
                Vec::new(),
            );
            if let Some(old_dir) = prev_dir {
                self.swarm.registry.index().relocate_pack(&saved.key, &old_dir, &saved.dir);
            }
            self.invalidate_pack_seed_cache(Some(&saved.key));
            self.swarm_tick();
            self.refresh_pack_diff(root);
            self.set_status(format!("Saved folder for {title_name}: {}", dir.display()), "ok");
        }
    }

    /// Manual fallback: lets the user pick a `version.kittyconnect` file directly
    /// so KittyConnect learns where that pack lives for updates and automatic hub seeding.
    pub(crate) fn locate_pack_version_file(&mut self, for_root: Option<&str>, window: &Window) {
        let title = match for_root {
            Some(r) => format!("Locate version.kittyconnect for {r}"),
            None => "Locate a version.kittyconnect file".to_string(),
        };
        let Some(file) = rfd::FileDialog::new()
            .set_title(&title)
            .add_filter("KittyConnect version file", &["kittyconnect"])
            .set_parent(window)
            .pick_file()
        else {
            return;
        };

        match pack::register_located_version_file(&portable::swarm_dir(), &file) {
            Ok((saved, prev_dir)) => {
                let mut relocated_seeds = 0usize;
                if let Some(old_dir) = prev_dir {
                    relocated_seeds = self
                        .swarm
                        .registry
                        .index()
                        .relocate_pack(&saved.key, &old_dir, &saved.dir);
                }
                self.invalidate_pack_seed_cache(Some(&saved.key));
                self.swarm_tick();

                // If we were locating for a specific incoming pack card (or any active card matches),
                // bind/refresh its diff right away.
                if let Some(root) = for_root {
                    if let Some(p) = self.recv.packs.get_mut(root) {
                        p.custom_dir = Some(saved.dir.clone());
                    }
                    self.refresh_pack_diff(root);
                } else {
                    let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
                    for r in roots {
                        self.refresh_pack_diff(&r);
                    }
                }

                let label = saved.display_name().to_string();
                let suffix = if relocated_seeds > 0 {
                    format!(" (rebound {relocated_seeds} seeded file{})", plural(relocated_seeds))
                } else if self.hub.has_swarm() && swarm::swarm_enabled() && saved.auto_seed {
                    " — auto-seeding to hub".to_string()
                } else {
                    String::new()
                };
                self.set_status(
                    format!("Tracked {label} (v{}) at {}{suffix}.", saved.version, saved.dir.display()),
                    "ok",
                );
            }
            Err(e) => {
                self.set_status(e, "bad");
            }
        }
    }

    /// Runs a background scan for `version.kittyconnect` files:
    /// - `full = false`: fast zero-UAC Tier 1 local check (inbox, missing-pack siblings, common folders).
    /// - `full = true`: full-PC scan (Windows NTFS MFT via hidden helper / macOS Spotlight / pruned walk).
    pub(crate) fn start_pack_scan(&mut self, full: bool, allow_uac: bool, for_root: Option<String>) {
        if self.pack_scanning {
            return;
        }
        self.pack_scanning = true;
        if full {
            self.pack_scan_note = "Scanning drives for version.kittyconnect files…".into();
            self.set_status("Scanning PC for version.kittyconnect files…", "busy");
        }
        let inbox = self.recv.inbox.clone();
        let missing_dirs: Vec<PathBuf> = pack::load_installed_packs(&portable::swarm_dir())
            .into_iter()
            .filter(|p| !p.dir.is_dir())
            .map(|p| p.dir)
            .collect();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let stop = AtomicBool::new(false);
            let output = if full {
                pack_scan::full_pc_scan(allow_uac, &stop)
            } else {
                let paths = pack_scan::quick_local_scan(&inbox, &missing_dirs, &stop);
                pack_scan::ScanOutput {
                    paths,
                    method: "quick".into(),
                    fell_back_from_uac: false,
                }
            };
            let _ = proxy.send_event(UserEvent::PackScanDone { output, full, for_root });
        });
    }

    pub(crate) fn on_pack_scan_done(
        &mut self,
        output: pack_scan::ScanOutput,
        full: bool,
        for_root: Option<String>,
    ) -> bool {
        self.pack_scanning = false;
        let merged = pack::register_scanned_version_files(&portable::swarm_dir(), &output.paths);

        for (k, alts) in merged.alternates {
            self.pack_alternates.insert(k, alts);
        }

        let mut any_changed = !merged.discovered.is_empty() || !merged.relocated.is_empty();
        for (pack_rec, old_dir) in &merged.relocated {
            self.swarm
                .registry
                .index()
                .relocate_pack(&pack_rec.key, old_dir, &pack_rec.dir);
            self.invalidate_pack_seed_cache(Some(&pack_rec.key));
        }
        for pack_rec in &merged.discovered {
            self.invalidate_pack_seed_cache(Some(&pack_rec.key));
        }
        if any_changed {
            self.swarm_tick();
            // Clear custom_dir on matching incoming packs so compute_pack_diff binds to the newly found location.
            if let Some(ref root) = for_root {
                if let Some(p) = self.recv.packs.get_mut(root) {
                    p.custom_dir = None;
                }
                self.refresh_pack_diff(root);
            } else {
                let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
                for r in roots {
                    self.refresh_pack_diff(&r);
                }
            }
        }

        if full {
            let method_label = match output.method.as_str() {
                "ntfs" => "NTFS scan",
                "spotlight" => "Spotlight",
                _ if output.fell_back_from_uac => "folder scan (UAC skipped)",
                _ => "folder scan",
            };
            let n_new = merged.discovered.len();
            let n_reloc = merged.relocated.len();
            let total = n_new + n_reloc + merged.confirmed;
            let msg = if n_reloc > 0 && n_new > 0 {
                format!("Found {total} pack{} via {method_label} ({n_new} new, {n_reloc} relocated).", plural(total))
            } else if n_reloc > 0 {
                format!("Relocated {n_reloc} moved pack{} via {method_label}.", plural(n_reloc))
            } else if n_new > 0 {
                format!("Found {n_new} new pack{} via {method_label}.", plural(n_new))
            } else if merged.confirmed > 0 {
                format!("Checked via {method_label}: all {} tracked pack{} up to date.", merged.confirmed, plural(merged.confirmed))
            } else {
                format!("No version.kittyconnect files found ({method_label}). Use Locate manually… if it's on another drive.")
            };
            self.pack_scan_note = msg.clone();
            self.set_status(msg, if total > 0 { "ok" } else { "idle" });
            any_changed = true;
        } else if !merged.relocated.is_empty() {
            let n = merged.relocated.len();
            let msg = format!("Automatically found {n} moved pack{}.", plural(n));
            self.pack_scan_note = msg.clone();
            self.set_status(msg, "ok");
        }

        any_changed
    }

    pub(crate) fn toggle_tracked_pack_seed(&mut self, key: &str, auto_seed: bool) {
        if let Some(p) = pack::set_pack_auto_seed(&portable::swarm_dir(), key, auto_seed) {
            self.swarm.registry.index().set_pack_paused(&p.key, !auto_seed);
            if auto_seed {
                self.invalidate_pack_seed_cache(Some(&p.key));
            }
            self.swarm_tick();
            let label = p.display_name().to_string();
            self.set_status(
                if auto_seed {
                    format!("Auto-seeding enabled for {label}.")
                } else {
                    format!("Paused hub seeding for {label}.")
                },
                "ok",
            );
        }
    }

    pub(crate) fn forget_tracked_pack(&mut self, key: &str) {
        if let Some(removed) = pack::remove_installed_pack(&portable::swarm_dir(), key) {
            self.pack_alternates.remove(&removed.key);
            self.swarm
                .registry
                .index()
                .remove_pack(&removed.key, Some(&removed.dir));
            self.invalidate_pack_seed_cache(Some(&removed.key));
            self.swarm_tick();
            let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
            for r in roots {
                self.refresh_pack_diff(&r);
            }
            self.set_status(
                format!("Stopped tracking {} (your files on disk were not touched).", removed.display_name()),
                "idle",
            );
        }
    }

    pub(crate) fn open_tracked_pack(&self, key: &str) {
        if let Some(p) = pack::load_installed_packs(&portable::swarm_dir())
            .into_iter()
            .find(|p| p.key == key)
        {
            if p.dir.is_dir() {
                open_in_shell(&p.dir);
            }
        }
    }

    pub(crate) fn switch_tracked_pack_dir(&mut self, key: &str, new_dir: PathBuf) {
        let Some(ver_file) = pack::find_version_file_in_dir(&new_dir) else {
            self.set_status(format!("No {} found in {}.", pack::VERSION_FILE, new_dir.display()), "bad");
            return;
        };
        if let Ok((saved, prev_dir)) = pack::register_located_version_file(&portable::swarm_dir(), &ver_file) {
            if let Some(old_dir) = prev_dir {
                self.swarm
                    .registry
                    .index()
                    .relocate_pack(&saved.key, &old_dir, &saved.dir);
                // Keep old_dir available as alternate if it still exists.
                if old_dir.is_dir() {
                    let entry = self.pack_alternates.entry(saved.key.clone()).or_default();
                    entry.retain(|d| d != &saved.dir);
                    if !entry.contains(&old_dir) {
                        entry.push(old_dir);
                    }
                }
            }
            self.pack_alternates.remove(key);
            self.invalidate_pack_seed_cache(Some(&saved.key));
            self.swarm_tick();
            let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
            for r in roots {
                self.refresh_pack_diff(&r);
            }
            self.set_status(
                format!("Switched {} to {}.", saved.display_name(), saved.dir.display()),
                "ok",
            );
        }
    }

    /// Lets the user pick a custom default Downloads folder (persisted in settings.json).
    pub(crate) fn pick_inbox_dir(&mut self, window: &Window) -> bool {
        let Some(dir) = rfd::FileDialog::new()
            .set_title("Choose Downloads folder")
            .set_directory(&self.recv.inbox)
            .set_parent(window)
            .pick_folder()
        else {
            return false;
        };
        self.recv.inbox = share::set_inbox(Some(dir));
        self.swarm.spawn_storage_scan();
        let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
        for r in roots {
            self.refresh_pack_diff(&r);
        }
        self.set_status(format!("Downloads folder set to {}.", self.recv.inbox.display()), "ok");
        true
    }

    /// Resets the Downloads folder back to KittyConnect's portable default `<data_dir>/downloads`.
    pub(crate) fn reset_inbox_dir(&mut self) -> bool {
        self.recv.inbox = share::set_inbox(None);
        self.swarm.spawn_storage_scan();
        let roots: Vec<String> = self.recv.packs.keys().cloned().collect();
        for r in roots {
            self.refresh_pack_diff(&r);
        }
        self.set_status(format!("Downloads folder reset to {}.", self.recv.inbox.display()), "ok");
        true
    }

    pub(crate) fn open_pack_dir(&self, root: &str) {
        let dir = self
            .recv
            .packs
            .get(root)
            .and_then(|p| p.diff.as_ref().map(|d| d.target_dir.clone()).or_else(|| p.custom_dir.clone()))
            .unwrap_or_else(|| {
                let safe = share::safe_relative(root).unwrap_or_else(|| PathBuf::from("Pack"));
                self.recv.inbox.join(safe)
            });
        let _ = std::fs::create_dir_all(&dir);
        open_in_shell(&dir);
    }

    /// Starts an incremental update or fresh download for a versioned pack.
    pub(crate) fn start_pack_sync(&mut self, root: &str, delete_removed: bool) {
        if self.recv.st != St::Live || self.recv.active_pack_syncs.contains_key(root) {
            return;
        }
        let unpack_plan = {
            let Some(p) = self.recv.packs.get_mut(root) else { return };
            if p.checking || p.unpacking_local {
                return;
            }
            let Some(diff) = &p.diff else { return };
            if let Some(ref zpath) = diff.local_zip {
                if !diff.local_zip_extract.is_empty() {
                    p.unpacking_local = true;
                    Some((zpath.clone(), diff.target_dir.clone(), diff.local_zip_extract.clone()))
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((zpath, target_dir, entries)) = unpack_plan {
            let n_local = entries.len();
            self.set_status(
                format!("Unpacking {n_local} unchanged file{} from local zip…", plural(n_local)),
                "busy",
            );
            let cancel = self.recv.cancel.clone();
            let proxy = self.proxy.clone();
            let gen = self.recv.pack_gen;
            let root_owned = root.to_string();
            std::thread::spawn(move || {
                let result = pack::extract_unchanged_from_local_zip(&zpath, &target_dir, &entries, &cancel);
                let _ = proxy.send_event(UserEvent::PackLocalUnpackDone {
                    gen,
                    root: root_owned,
                    delete_removed,
                    result,
                });
            });
            return;
        }

        self.queue_pack_sync(root, delete_removed);
    }

    pub(crate) fn on_pack_local_unpack_done(
        &mut self,
        gen: u64,
        root: String,
        delete_removed: bool,
        result: Result<usize, String>,
    ) -> bool {
        if gen != self.recv.pack_gen || self.recv.st != St::Live {
            return false;
        }
        if let Some(p) = self.recv.packs.get_mut(&root) {
            p.unpacking_local = false;
            if let Err(e) = result {
                p.error = e.clone();
                self.set_status(format!("{root}: {e}"), "bad");
                return true;
            }
        }
        self.queue_pack_sync(&root, delete_removed);
        true
    }

    fn queue_pack_sync(&mut self, root: &str, delete_removed: bool) {
        let Some(p) = self.recv.packs.get(root) else { return };
        let (Some(manifest), Some(diff)) = (&p.manifest, &p.diff) else { return };

        let target_dir = diff.target_dir.clone();
        let version = diff.remote_version.clone();
        let id_opt = diff.id.clone();
        let name_opt = diff.name.clone();
        let version_file_id = diff.version_file_id;
        let removed_rels = diff.removed_rels.clone();
        let all_remote_rels = diff.all_remote_rels.clone();

        // Queue all changed + new files first, and `version.kittyconnect` LAST so an
        // interrupted or failed update leaves the old version number on disk and resumes cleanly.
        let mut ordered_ids: Vec<u64> = Vec::new();
        let mut seen = HashSet::new();
        for &fid in diff.changed_ids.iter().chain(diff.new_ids.iter()) {
            if Some(fid) != version_file_id && seen.insert(fid) {
                ordered_ids.push(fid);
            }
        }
        if let Some(vid) = version_file_id {
            let need_ver = diff.changed_ids.contains(&vid)
                || diff.new_ids.contains(&vid)
                || diff.local_version.as_deref() != Some(version.as_str());
            if need_ver && seen.insert(vid) {
                ordered_ids.push(vid);
            }
        }

        if ordered_ids.is_empty() {
            let mut removed_n = 0usize;
            if delete_removed && !removed_rels.is_empty() {
                removed_n = pack::remove_pack_files(&target_dir, &removed_rels);
            }
            let (saved, prev_dir) = pack::save_installed_pack(
                &portable::swarm_dir(),
                root,
                id_opt,
                name_opt,
                target_dir,
                version.clone(),
                all_remote_rels,
            );
            if let Some(old_dir) = prev_dir {
                self.swarm.registry.index().relocate_pack(&saved.key, &old_dir, &saved.dir);
            }
            self.invalidate_pack_seed_cache(Some(&saved.key));
            self.swarm_tick();
            let msg = if removed_n > 0 {
                format!("{root} is up to date (v{version}) — removed {removed_n} old file{}.", plural(removed_n))
            } else {
                format!("{root} is already up to date (v{version}).")
            };
            self.set_status(msg, "ok");
            self.refresh_pack_diff(root);
            return;
        }

        let mut rel_overrides: HashMap<u64, PathBuf> = HashMap::new();
        for entry in &manifest.entries {
            if let Some(safe) = share::safe_relative(&entry.rel) {
                rel_overrides.insert(entry.id, safe);
            }
        }

        let queued = self.queue_with_opts(&ordered_ids, Some(&target_dir), true, &rel_overrides);
        if queued == 0 {
            return;
        }
        let remaining_ids: HashSet<u64> = ordered_ids.into_iter().collect();
        self.recv.active_pack_syncs.insert(
            root.to_string(),
            ActivePackSync {
                root: root.to_string(),
                version: version.clone(),
                id: id_opt,
                name: name_opt,
                target_dir,
                version_file_id,
                remaining_ids,
                had_error: false,
                delete_removed,
                removed_rels,
                all_remote_rels,
            },
        );
        self.set_status(
            format!("Updating {root} to v{version} ({queued} file{})…", plural(queued)),
            "busy",
        );
    }

    /// Tracks completion of individual files belonging to an active pack sync.
    pub(crate) fn on_pack_file_done(&mut self, id: u64, ok: bool) {
        let mut finished_roots: Vec<String> = Vec::new();
        let mut cancel_ver_ids: Vec<u64> = Vec::new();

        for (root, sync) in &mut self.recv.active_pack_syncs {
            if sync.remaining_ids.remove(&id) {
                if !ok {
                    sync.had_error = true;
                    // Don't overwrite version.kittyconnect if an earlier file failed or was cancelled!
                    if let Some(vid) = sync.version_file_id {
                        if sync.remaining_ids.contains(&vid) {
                            cancel_ver_ids.push(vid);
                        }
                    }
                }
                if sync.remaining_ids.is_empty() {
                    finished_roots.push(root.clone());
                }
            }
        }

        for vid in cancel_ver_ids {
            self.cancel_recv_file(vid);
        }

        for root in finished_roots {
            if let Some(sync) = self.recv.active_pack_syncs.remove(&root) {
                if !sync.had_error {
                    let removed_n = if sync.delete_removed && !sync.removed_rels.is_empty() {
                        pack::remove_pack_files(&sync.target_dir, &sync.removed_rels)
                    } else {
                        0
                    };
                    let (saved, prev_dir) = pack::save_installed_pack(
                        &portable::swarm_dir(),
                        &sync.root,
                        sync.id,
                        sync.name,
                        sync.target_dir,
                        sync.version.clone(),
                        sync.all_remote_rels,
                    );
                    if let Some(old_dir) = prev_dir {
                        self.swarm.registry.index().relocate_pack(&saved.key, &old_dir, &saved.dir);
                    }
                    // Ensure unchanged (skipped) files in this pack are also indexed for hub seeding!
                    self.invalidate_pack_seed_cache(Some(&saved.key));
                    self.swarm_tick();
                    if removed_n > 0 {
                        self.set_status(
                            format!("Updated {} to v{} (removed {removed_n} old file{}).", sync.root, sync.version, plural(removed_n)),
                            "ok",
                        );
                    } else {
                        self.set_status(format!("Updated {} to v{}.", sync.root, sync.version), "ok");
                    }
                }
                self.refresh_pack_diff(&root);
            }
        }
    }
}
