//! Sharing files: hosting a share.

use crate::*;

impl App {
    pub(crate) fn start_share(&mut self) {
        if self.share.st == St::Starting || self.share.st == St::Live {
            return;
        }
        if self.share.lib.lock().unwrap().is_empty() {
            self.share.st = St::Error;
            self.share.error = "Add some files or a folder first.".into();
            return;
        }
        self.share.error.clear();
        self.share.log = Log::default();
        self.share.link = Link::default();
        self.share.peers.clear();
        self.share.sending.clear();
        self.share.completed.clear();
        self.share.sent = 0;
        let server = match Server::start(
            self.share.lib.clone(),
            self.share.rev.clone(),
            self.proxy.clone(),
        ) {
            Ok(s) => s,
            Err(e) => return self.fail_share(e),
        };
        let args = vec!["serve".into(), "--key=new".into(), server.port.to_string()];
        self.share.log.push(format!("Portside: file server on 127.0.0.1:{}, starting TailCat", server.port));
        match tailcat::spawn(Role::ShareHost, &args, &self.proxy) {
            Ok(p) => {
                self.share.proc = Some(p);
                self.share.server = Some(server);
                self.share.st = St::Starting;
                self.set_status("Starting TailCat…", "busy");
            }
            Err(e) => self.fail_share(e),
        }
    }

    pub(crate) fn fail_share(&mut self, e: String) {
        self.share.st = St::Error;
        self.share.error = e.clone();
        self.set_status(e, "bad");
    }

    pub(crate) fn stop_share(&mut self) {
        self.share.st = St::Off;
        let proc = self.share.proc.take();
        let server = self.share.server.take();
        self.share.addr = None;
        self.share.sending.clear();
        self.share.peers.clear();
        pack::clear_zip_cache();
        if let Some(s) = server {
            s.begin_stop();
            std::thread::spawn(move || {
                if proc.is_some() {
                    std::thread::sleep(Duration::from_millis(400));
                }
                drop(s);
                drop(proc);
            });
        }
    }

    /// Recomputes lightweight ShareHost summary fields (count, total size, packs,
    /// and capped UI file list) without issuing per-file `stat()` syscalls.
    pub(crate) fn refresh_share_cache(&mut self) {
        let rev = self.share.rev.load(Ordering::Relaxed);
        let lib = self.share.lib.lock().unwrap();
        let total_files = lib.len();
        let total_size: u64 = lib.iter().map(|f| f.size).fold(0u64, u64::saturating_add);
        let packs = share::detect_packs_from_slice(&lib);
        let visible_files: Vec<share::Shared> = lib.iter().take(SHARE_UI_LIST_LIMIT).cloned().collect();
        drop(lib);
        self.share.cached_rev = rev;
        self.share.cached_total_files = total_files;
        self.share.cached_total_size = total_size;
        self.share.cached_packs = packs;
        self.share.cached_visible_files = visible_files;
    }

    /// Scans `paths` (including huge folders like Unreal projects) on a background
    /// thread so the UI never freezes.
    pub(crate) fn spawn_add_paths(&mut self, paths: Vec<PathBuf>, notify_drop: bool, status_prefix: String) {
        if paths.is_empty() {
            return;
        }
        self.share.scanning += 1;
        let lib = self.share.lib.clone();
        let stop = self.share.scan_stop.clone();
        let proxy = self.proxy.clone();
        self.set_status(format!("{status_prefix}…"), "busy");
        std::thread::spawn(move || {
            let count = share::add_paths_cancellable(&lib, &paths, &stop);
            let cancelled = stop.load(Ordering::Relaxed);
            let _ = proxy.send_event(UserEvent::SharePathsAdded { count, notify_drop, cancelled });
        });
    }

    pub(crate) fn on_share_paths_added(&mut self, count: usize, cancelled: bool) {
        self.share.scanning = self.share.scanning.saturating_sub(1);
        if !cancelled && count > 0 {
            self.share.rev.fetch_add(1, Ordering::Relaxed);
        }
        self.refresh_share_cache();
        if !cancelled {
            if self.share.scanning > 0 {
                self.set_status(
                    format!("Added {count} file{} (still scanning…)", plural(count)),
                    "busy",
                );
            } else {
                self.set_status(format!("Added {count} file{} to share", plural(count)), "ok");
            }
        }
    }

    /// Writes `version.kittyconnect` into `dir` and ensures the folder is shared.
    pub(crate) fn create_version_file_in_dir(
        &mut self,
        dir: PathBuf,
        version: String,
        id: Option<String>,
        name: Option<String>,
        ignore_raw: String,
    ) {
        let ver = version.trim().to_string();
        if ver.is_empty() {
            self.set_status("Enter a version number (for example 1.0).", "bad");
            return;
        }
        let folder_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty());
        let name = name
            .and_then(|s| pack::clean_name(&s))
            .or_else(|| folder_name.as_deref().and_then(pack::clean_name));
        let id = id
            .and_then(|s| pack::clean_id(&s))
            .or_else(|| name.as_deref().and_then(pack::slugify_id))
            .or_else(|| folder_name.as_deref().and_then(pack::slugify_id));
        let ignore: Vec<String> = ignore_raw
            .split([',', ';', '\n'])
            .map(|s| pack::normalize_rel(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        let spec = pack::VersionSpec { version: ver.clone(), id, name, ignore };
        match pack::write_version_file(&dir, &spec) {
            Ok(vpath) => {
                // Also register this folder locally so updates and seeding know about it immediately.
                let _ = pack::register_located_version_file(&portable::swarm_dir(), &vpath);
                // If files from this folder are already in `share.lib`, add version.kittyconnect
                // under the same root; otherwise scan the folder on a background thread.
                let existing_root = {
                    let lib = self.share.lib.lock().unwrap();
                    lib.iter().find_map(|s| {
                        if s.zip_entry.is_none() && s.path.starts_with(&dir) {
                            s.name.split_once('/').map(|(r, _)| r.to_string())
                        } else {
                            None
                        }
                    })
                };
                if let Some(root) = existing_root {
                    let mut lib = self.share.lib.lock().unwrap();
                    let has_ver = lib.iter().any(|s| s.zip_entry.is_none() && s.path == vpath);
                    if !has_ver {
                        let size = std::fs::metadata(&vpath).map(|m| m.len()).unwrap_or(0);
                        let next_id = lib.iter().map(|s| s.id).max().unwrap_or(0) + 1;
                        lib.push(share::Shared {
                            id: next_id,
                            name: format!("{root}/{}", pack::VERSION_FILE),
                            path: vpath,
                            zip_entry: None,
                            size,
                        });
                    }
                    drop(lib);
                    self.share.rev.fetch_add(1, Ordering::Relaxed);
                    self.refresh_share_cache();
                    self.set_status(format!("Saved {} (v{ver}).", pack::VERSION_FILE), "ok");
                } else {
                    self.spawn_add_paths(
                        vec![dir],
                        false,
                        format!("Saved {} (v{ver}) — scanning folder", pack::VERSION_FILE),
                    );
                }
            }
            Err(e) => self.set_status(format!("Couldn't save {}: {e}", pack::VERSION_FILE), "bad"),
        }
    }

    /// Updates `version.kittyconnect` inside an already-shared folder pack (preserving `id`, `name`, and `ignore`).
    pub(crate) fn bump_shared_pack(&mut self, root: &str, new_version: String) {
        let ver = new_version.trim().to_string();
        if ver.is_empty() {
            return;
        }
        if self.share.cached_rev != self.share.rev.load(Ordering::Relaxed) {
            self.refresh_share_cache();
        }
        let Some(p) = self.share.cached_packs.iter().find(|p| p.summary.root == root).cloned() else {
            self.set_status("That pack isn't in your shared list.", "bad");
            return;
        };
        let Some(dir) = p.folder_dir else {
            self.set_status("Can't edit version.kittyconnect inside a .zip — update the source folder or zip instead.", "bad");
            return;
        };
        let mut spec = pack::read_version_file(&dir).unwrap_or(pack::VersionSpec {
            version: ver.clone(),
            id: p.summary.id,
            name: p.summary.name,
            ignore: p.summary.ignore,
        });
        spec.version = ver.clone();
        match pack::write_version_file(&dir, &spec) {
            Ok(_) => {
                self.share.rev.fetch_add(1, Ordering::Relaxed);
                self.refresh_share_cache();
                self.set_status(format!("Updated {root} to v{ver}."), "ok");
            }
            Err(e) => self.set_status(format!("Couldn't update {}: {e}", pack::VERSION_FILE), "bad"),
        }
    }
}
