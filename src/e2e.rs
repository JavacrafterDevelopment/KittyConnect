//! End-to-end encryption check.
//!
//! Two KittyConnects in one process, a host and a friend, connect to each
//! other through real tunnels: the official TailCat for the Hub, File Share,
//! Port Forward (and a Minecraft LAN world) and Mounts, and the VOIP helper
//! for a room (voice, video and its sound over UDP, chat and attachments over
//! TCP) and a game API session. Everything goes through the
//! app's own code for each tab, the same calls the page's buttons make, and
//! carries random markers. `tools/encryption-check/run.sh` captures every
//! packet on the machine meanwhile, and checks that no marker (and no code)
//! ever crossed the network anywhere but between KittyConnect and its own
//! TailCat on this PC.
//!
//! Linux only, and only when that script runs it (it's ignored otherwise):
//! it needs TailCat programs built for Linux, a display (Xvfb) for the event
//! loop, and root for the capture.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Sender as Tx};
use std::sync::Arc;

use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::unix::EventLoopBuilderExtUnix;

use super::*;

struct Apps {
    host: App,
    friend: App,
    /// What the friend's room handed the page (video frames).
    friend_page: Vec<Value>,
}

type Cmd = Box<dyn FnOnce(&mut Apps) + Send>;

/// Rooms and hubs tell their events apart by generation; the two apps' start
/// far apart.
const HOST_GEN: u64 = 1_000;
const FRIEND_GEN: u64 = 1_000_000;

/// Each event goes to the app it's for, as main()'s loop would hand it.
fn route(a: &mut Apps, ev: UserEvent) {
    match ev {
        // Each app takes only its own processes' lines (either can host
        // a hub): the host's app first, then the friend's.
        UserEvent::Tc(role, id, ev) => {
            if role == Role::HubScan {
                return;
            }
            let line = match &ev {
                TcEvent::Line(l) => Some(l.clone()),
                TcEvent::Exited => None,
            };
            if !a.host.on_tailcat(role, id, ev) {
                a.friend.on_tailcat(role, id, line.map_or(TcEvent::Exited, TcEvent::Line));
            }
        }
        UserEvent::Share(e) => {
            a.host.on_share(e);
        }
        UserEvent::Recv(e) => {
            a.friend.on_recv(e);
        }
        UserEvent::Tick => {
            a.host.on_tick();
            a.friend.on_tick();
        }
        UserEvent::Voip(gen, e) => {
            if gen >= FRIEND_GEN {
                if let Some(v) = a.friend.voip.on_event(gen, e) {
                    if v["type"] == "video" {
                        a.friend_page.push(v);
                    }
                }
            } else {
                a.host.voip.on_event(gen, e);
            }
        }
        UserEvent::Hub(gen, e) => {
            let app = if gen >= FRIEND_GEN { &mut a.friend } else { &mut a.host };
            match e {
                // As main()'s loop does: game messages go to the game API.
                hub::HubEvent::App(msg) => app.api.deliver(&msg),
                e => {
                    app.hub.on_event(gen, e);
                }
            }
        }
        UserEvent::HubKey(tag, saved, r, open_after) => {
            let app = if tag == a.friend.hub.tag { &mut a.friend } else { &mut a.host };
            app.on_hub_key(saved, r, open_after);
        }
        UserEvent::HubScan(tag, id, no, e, r) => {
            let app = if tag == a.friend.hub.tag { &mut a.friend } else { &mut a.host };
            app.on_hub_scan(&id, no, e, r);
        }
        UserEvent::RoomKey(tag, id, port, r) => {
            let app = if tag == a.friend.hub.tag { &mut a.friend } else { &mut a.host };
            app.hub.on_room_key(&id, port, r);
        }
        UserEvent::Ping(t, r) => {
            a.friend.on_ping(t, r);
        }
        UserEvent::Heard { share, heard } => {
            a.host.on_heard(share, heard);
        }
        UserEvent::Lan(k, r) => {
            a.friend.on_lan(k, r);
        }
        UserEvent::Probed(f) => {
            a.host.on_probed(f);
        }
        UserEvent::MountInfo(k, r) => {
            a.friend.on_mount_info(k, r);
        }
        UserEvent::MountDone(k, r) => {
            a.friend.on_mount_done(k, r);
        }
        UserEvent::MountList(k, p, r) => {
            a.friend.on_mount_list(k, p, r);
        }
        UserEvent::MountXfer(k, i, x) => {
            a.friend.on_mount_xfer(k, i, x);
        }
        _ => {}
    }
}

/// The script's handle on the apps, which live on the event loop's thread.
#[derive(Clone)]
struct Drive {
    tx: Tx<Cmd>,
    proxy: EventLoopProxy<UserEvent>,
}

impl Drive {
    /// Runs `f` on the apps and returns what it returns.
    fn on<T: Send + 'static>(&self, f: impl FnOnce(&mut Apps) -> T + Send + 'static) -> T {
        let (rtx, rrx) = channel();
        self.tx
            .send(Box::new(move |a: &mut Apps| {
                let _ = rtx.send(f(a));
            }))
            .expect("event loop gone");
        // Wakes the loop; it runs queued commands after every event.
        let _ = self.proxy.send_event(UserEvent::WebdavLimit(None));
        rrx.recv_timeout(Duration::from_secs(60)).expect("event loop stuck")
    }

    /// Waits until `cond` holds, or fails saying what didn't happen.
    fn wait(&self, what: &str, secs: u64, cond: impl Fn(&mut Apps) -> bool + Send + Sync + 'static) -> Result<(), String> {
        let cond = Arc::new(cond);
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            let c = cond.clone();
            if self.on(move |a| c(a)) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(format!("timed out waiting for {what}"))
    }
}

/// A game using an app's game API, the way a real one would: a plain
/// connection to 127.0.0.1.
struct Game {
    w: TcpStream,
    r: std::io::BufReader<TcpStream>,
    next: u64,
    events: Vec<Value>,
}

impl Game {
    /// Connects to the API at `port` as a game, and has its app allow it.
    fn allowed(d: &Drive, port: u16, host: bool) -> Result<Game, String> {
        let s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("game API: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(90))).ok();
        let mut g = Game { w: s.try_clone().map_err(|e| e.to_string())?, r: std::io::BufReader::new(s), next: 1, events: Vec::new() };
        if g.line()?["op"] != "portside" {
            return Err("the game API didn't greet".into());
        }
        g.send(json!({ "op": "hello", "v": 1, "app": { "id": "e2e.game", "name": "E2E Game" } }));
        if g.line()?["op"] != "asking" {
            return Err("the game API didn't ask".into());
        }
        d.on(move |a| {
            let app = if host { &mut a.host } else { &mut a.friend };
            let conn = app.api.json()["prompt"]["conn"].as_u64().unwrap_or(0);
            app.api.allow(conn);
            app.api_push();
        });
        loop {
            let v = g.line()?;
            if v["op"] == "ready" {
                return Ok(g);
            }
        }
    }
    fn send(&mut self, v: Value) {
        let _ = std::io::Write::write_all(&mut self.w, format!("{v}\n").as_bytes());
    }
    fn line(&mut self) -> Result<Value, String> {
        let mut l = String::new();
        match std::io::BufRead::read_line(&mut self.r, &mut l) {
            Ok(n) if n > 0 => serde_json::from_str(&l).map_err(|e| e.to_string()),
            _ => Err("the game API closed the connection".into()),
        }
    }
    /// A request, and its reply's data (events meanwhile are kept).
    fn ask(&mut self, mut req: Value) -> Result<Value, String> {
        let id = self.next;
        self.next += 1;
        req["id"] = json!(id);
        let cmd = req["cmd"].clone();
        self.send(req);
        loop {
            let v = self.line()?;
            if v["id"] == id {
                return if v["ok"] == true { Ok(v["data"].clone()) } else { Err(format!("{cmd}: {}", v["error"])) };
            }
            self.events.push(v);
        }
    }
    /// The next event called `name`.
    fn event(&mut self, name: &str, secs: u64) -> Result<Value, String> {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(i) = self.events.iter().position(|e| e["evt"] == name) {
                return Ok(self.events.remove(i)["data"].clone());
            }
            if Instant::now() > until {
                return Err(format!("no {name} event"));
            }
            let v = self.line()?;
            self.events.push(v);
        }
    }
}

/// A random marker: easy to find in a capture, impossible to come by otherwise.
fn mark(tag: &str) -> String {
    format!("KCMARK{tag}{}", &peers::secret()[..16])
}

#[test]
#[ignore = "run by tools/encryption-check/run.sh"]
fn everything_between_two_kittyconnects_goes_through_the_tunnels() {
    let out = std::env::var("KC_E2E_OUT").expect("run by tools/encryption-check/run.sh");
    let mut el = EventLoopBuilder::<UserEvent>::with_user_event().with_any_thread(true).build();
    let proxy = el.create_proxy();
    let (tx, rx) = channel::<Cmd>();
    let mut apps = Apps { host: App::new(proxy.clone()), friend: App::new(proxy.clone()), friend_page: Vec::new() };
    let work = std::env::temp_dir().join(format!("kc-e2e-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&work);
    apps.friend.recv.inbox = work.join("inbox");
    // Two PCs in one: the friend's saved hubs go somewhere of their own.
    apps.host.hub = hub::Hub::with_store(hubstore::Store::at(work.join("host-hubs")));
    apps.friend.hub = hub::Hub::with_store(hubstore::Store::at(work.join("friend-hubs")));

    // The app's 1-second tick.
    let done = Arc::new(AtomicBool::new(false));
    let (d, p) = (done.clone(), proxy.clone());
    std::thread::spawn(move || {
        while !d.load(Ordering::Relaxed) && p.send_event(UserEvent::Tick).is_ok() {
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    // Each app's game API, on, with its events taken by that app (as
    // main()'s loop would).
    for host in [true, false] {
        let (t, p) = (Mutex::new(tx.clone()), Mutex::new(proxy.clone()));
        let emit: api::Emit = Arc::new(move |ev| {
            let cmd: Cmd = Box::new(move |a: &mut Apps| {
                let app = if host { &mut a.host } else { &mut a.friend };
                app.on_api(ev);
            });
            let _ = t.lock().unwrap().send(cmd);
            let _ = p.lock().unwrap().send_event(UserEvent::WebdavLimit(None));
        });
        let api = api::Api::new(api::Config { enabled: true, apps: Vec::new() }, emit);
        if host {
            apps.host.api = api;
        } else {
            apps.friend.api = api;
        }
    }

    let drive = Drive { tx, proxy: proxy.clone() };
    let (d, p, w) = (done.clone(), proxy.clone(), work.clone());
    let script = std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| script(&drive, &w)));
        d.store(true, Ordering::Relaxed);
        let _ = p.send_event(UserEvent::WebdavLimit(None));
        match r {
            Ok(r) => r,
            Err(_) => Err("the script panicked".into()),
        }
    });

    el.run_return(|event, _, flow| {
        *flow = ControlFlow::Wait;
        if let Event::UserEvent(ev) = event {
            route(&mut apps, ev);
        }
        while let Ok(cmd) = rx.try_recv() {
            cmd(&mut apps);
        }
        if done.load(Ordering::Relaxed) {
            *flow = ControlFlow::Exit;
        }
    });
    apps.host.shutdown();
    apps.friend.shutdown();
    let report = script.join().unwrap();
    let report = match report {
        Ok(r) => r,
        Err(e) => panic!("{e}"),
    };
    std::fs::write(&out, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!("{}", serde_json::to_string_pretty(&report["results"]).unwrap());
    let _ = std::fs::remove_dir_all(&work);
}

fn script(d: &Drive, work: &std::path::Path) -> Result<Value, String> {
    let mut markers = serde_json::Map::new();
    let mut m = |tag: &str| {
        let v = mark(tag);
        markers.insert(tag.to_string(), json!(v));
        v
    };
    let (host_name, friend_name) = (m("NameHost"), m("NameFriend"));
    let room = m("Room");
    let (chat_f, chat_h) = (m("ChatFriend"), m("ChatHost"));
    let (voice_f, voice_h) = (m("VoiceFriend"), m("VoiceHost"));
    let video = m("Video");
    let share_sound = m("ShareAudio");
    let world = m("World");
    let attach = m("Attach");
    let (share_name, share_body) = (m("ShareName"), m("ShareBody"));
    let port_data = m("Port");
    let (mount_name, mount_body) = (m("MountName"), m("MountBody"));
    let mut results = serde_json::Map::new();
    let mut codes = serde_json::Map::new();

    let (h, f) = (host_name.clone(), friend_name.clone());
    d.on(move |a| {
        a.host.set_name(&h);
        a.friend.set_name(&f);
        a.host.voip.test_gen_base(HOST_GEN);
        a.host.hub.test_gen_base(HOST_GEN);
        a.friend.voip.test_gen_base(FRIEND_GEN);
        a.friend.hub.test_gen_base(FRIEND_GEN);
    });

    // ---------------------------------------------------------------- hub
    d.on(|a| {
        let name = a.host.name.clone();
        a.host.hub.host_temporary("", &name, &a.host.proxy.clone());
    });
    d.wait("the hub to open", 60, |a| a.host.hub.json()["st"] == "live")?;
    let hub_code = d.on(|a| a.host.hub.json()["code"].as_str().unwrap_or_default().to_string());
    codes.insert("hub".into(), json!(hub_code));
    let hc = hub_code.clone();
    d.on(move |a| {
        let name = a.friend.name.clone();
        a.friend.hub.join(&hc, &name, &a.friend.proxy.clone());
    });
    d.wait("the friend to join the hub", 60, |a| {
        a.friend.hub.json()["st"] == "live" && a.host.hub.json()["members"].as_array().is_some_and(|m| m.len() == 2)
    })?;
    results.insert("hub".into(), json!("friend joined; both see 2 members"));

    // --------------------------------------------------------------- VOIP
    let r = room.clone();
    d.on(move |a| {
        let name = a.host.name.clone();
        a.host.voip.host(&r, &name, &a.host.proxy.clone());
    });
    d.wait("the room to open", 60, |a| {
        a.host.voip.json()["st"] == "live" && a.host.voip.json()["code"].is_string() && a.host.voip.test_media_addr().is_some()
    })?;
    let room_code = d.on(|a| a.host.voip.json()["code"].as_str().unwrap_or_default().to_string());
    codes.insert("room".into(), json!(room_code));
    if let Some(maddr) = d.on(|a| a.host.voip.test_media_addr()) {
        codes.insert("roomMedia".into(), json!(maddr));
    }

    // The room's code goes to the friend through the hub, and they join from the invite.
    let rc = room_code.clone();
    d.on(move |a| a.host.hub.invite(&rc, "Room", Vec::new()))?;
    let rc = room_code.clone();
    d.wait("the hub invite to arrive", 30, move |a| {
        a.friend.hub.json()["invites"].as_array().is_some_and(|l| l.iter().any(|i| i["code"] == rc.as_str()))
    })?;
    d.on(|a| {
        let id = a.friend.hub.json()["invites"][0]["id"].as_u64().unwrap_or(0);
        if let Some(acc) = a.friend.hub.accept(id) {
            a.friend.join_invite(&acc);
        }
    });
    d.wait("the friend to join the room", 90, |a| {
        a.friend.voip.json()["st"] == "live" && a.host.voip.json()["members"].as_array().is_some_and(|m| m.len() == 2)
    })?;
    d.wait("the friend's UDP media tunnel to register", 60, |a| {
        a.friend.voip.json()["media"] == "ok" && a.host.voip.json()["media"] == "ok"
    })?;
    results.insert("room_via_hub_invite".into(), json!("friend joined the room from the hub invite"));

    // Chat, both ways (over official TailCat TCP).
    let (cf, ch) = (chat_f.clone(), chat_h.clone());
    d.on(move |a| {
        a.friend.voip.chat(voip::client::Tgt::Channel(voip::server::TEXT_GENERAL), &cf, None);
        a.host.voip.chat(voip::client::Tgt::Channel(voip::server::TEXT_GENERAL), &ch, None);
    });
    let (cf, ch) = (chat_f.clone(), chat_h.clone());
    d.wait("chat both ways", 30, move |a| {
        let has = |v: Value, t: &str| v["chat"].as_array().is_some_and(|l| l.iter().any(|m| m["text"] == t));
        has(a.host.voip.json(), &cf) && has(a.friend.voip.json(), &ch)
    })?;
    results.insert("chat".into(), json!("delivered both ways"));

    // Voice: both join voice, then send packets the way the audio engine does.
    d.on(|a| {
        a.host.voip.test_send(json!({ "t": "voice", "on": true }));
        a.friend.voip.test_send(json!({ "t": "voice", "on": true }));
    });
    d.wait("the room to say both are in voice", 20, |a| {
        a.host.voip.json()["members"].as_array().is_some_and(|m| m.len() == 2 && m.iter().all(|x| x["voice"] == true))
    })?;
    std::thread::sleep(Duration::from_secs(2));
    for seq in 0..100u32 {
        let (vf, vh) = (voice_f.clone(), voice_h.clone());
        d.on(move |a| {
            a.friend.voip.test_voice(seq, vf.as_bytes());
            a.host.voip.test_voice(seq, vh.as_bytes());
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    results.insert("voice".into(), json!("100 packets each way over UDP (checked in the capture)"));

    // Screen share: the host goes live, the friend watches.
    d.on(|a| {
        a.host.voip.screen(Some(json!({ "w": 640, "h": 360, "fps": 30, "codec": "avc1.42E01F", "bitrate": 1_000_000 })));
        let host_id = a.host.voip.json()["me"].as_u64().unwrap_or(0) as u16;
        a.friend.voip.watch(host_id, true);
    });
    std::thread::sleep(Duration::from_secs(2));
    // A frame several pieces long, the marker all through it.
    let frame: Vec<u8> = video.as_bytes().iter().copied().cycle().take(6000).collect();
    for i in 0..30u64 {
        let fr = frame.clone();
        d.on(move |a| {
            a.host.voip.video(true, 0, i * 33_000, &fr);
        });
        std::thread::sleep(Duration::from_millis(100));
    }
    let vm = video.clone();
    d.wait("the friend to receive video", 30, move |a| {
        use base64::Engine as _;
        a.friend_page.iter().any(|v| {
            base64::engine::general_purpose::STANDARD
                .decode(v["data"].as_str().unwrap_or(""))
                .is_ok_and(|b| String::from_utf8_lossy(&b).contains(&vm))
        })
    })?;
    let frames = d.on(|a| a.friend_page.len());
    results.insert("video".into(), json!(format!("friend received {frames} frames over UDP")));

    // The share's sound, to the friend watching it.
    for seq in 0..50u32 {
        let ss = share_sound.clone();
        d.on(move |a| a.host.voip.test_share_audio(seq, ss.as_bytes()));
        std::thread::sleep(Duration::from_millis(20));
    }
    results.insert("share_audio".into(), json!("50 packets of the share's sound over UDP (checked in the capture)"));

    // An attachment in chat, from the friend (over official TailCat TCP).
    let attach_file = work.join(format!("{attach}.txt"));
    std::fs::write(&attach_file, attach.repeat(4000)).map_err(|e| e.to_string())?;
    let af = attach_file.clone();
    d.on(move |a| {
        let p = a.friend.proxy.clone();
        a.friend.voip.attach(vec![af], voip::client::Tgt::Channel(voip::server::TEXT_GENERAL), String::new(), None, &p);
    });
    let an = format!("{attach}.txt");
    d.wait("the attachment to reach the room", 60, move |a| {
        a.host.voip.json()["chat"].as_array().is_some_and(|l| l.iter().any(|m| m["file"]["name"] == an.as_str()))
    })?;
    results.insert("attachment".into(), json!("uploaded through the tunnel"));

    // ---------------------------------------------------------- file share
    let share_file = work.join(&share_name);
    let body = share_body.repeat(20_000);
    std::fs::write(&share_file, &body).map_err(|e| e.to_string())?;
    let sf = share_file.clone();
    d.on(move |a| {
        share::add_paths(&a.host.share.lib, &[sf]);
        a.host.start_share();
    });
    d.wait("the file share to open", 60, |a| a.host.share.st == St::Live && a.host.share.addr.is_some())?;
    let share_code = d.on(|a| code::file(a.host.share.server.as_ref().map(|s| s.port).unwrap_or(0), a.host.share.addr.as_deref().unwrap_or("")));
    codes.insert("share".into(), json!(share_code));
    let sc = share_code.clone();
    d.on(move |a| a.friend.start_recv(&sc));
    d.wait("the file list", 60, |a| !a.friend.recv.files.is_empty())?;
    d.on(|a| {
        let ids: Vec<u64> = a.friend.recv.files.iter().map(|f| f.id).collect();
        a.friend.queue(&ids);
    });
    d.wait("the download", 60, |a| !a.friend.recv.saved.is_empty())?;
    let got = d.on(|a| a.friend.recv.saved.first().map(|s| s.path.clone()));
    let got = got.ok_or("no downloaded file")?;
    if std::fs::read_to_string(&got).map_err(|e| e.to_string())? != body {
        return Err("the downloaded file differs".into());
    }
    results.insert("file_share".into(), json!(format!("{} bytes downloaded, identical", body.len())));

    // -------------------------------------------------------- port forward
    let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
    let echo_port = echo.local_addr().map_err(|e| e.to_string())?.port();
    std::thread::spawn(move || {
        for c in echo.incoming().flatten() {
            std::thread::spawn(move || {
                let mut c = c;
                let mut buf = [0u8; 4096];
                while let Ok(n) = std::io::Read::read(&mut c, &mut buf) {
                    if n == 0 || std::io::Write::write_all(&mut c, &buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    d.on(move |a| a.host.start_port_host(&echo_port.to_string(), Proto::Tcp, None));
    d.wait("the port to open", 60, move |a| a.host.hosts.iter().any(|h| h.ports == [echo_port] && h.addr.is_some()))?;
    let port_code =
        d.on(move |a| a.host.hosts.iter().find(|h| h.ports == [echo_port]).and_then(|h| h.addr.clone()).unwrap_or_default());
    codes.insert("port".into(), json!(port_code));
    let local = free_port()?;
    let pc = port_code.clone();
    d.on(move |a| a.friend.start_port_join(&pc, &echo_port.to_string(), &[local], Some(Proto::Tcp), false, JoinFrom::Manual));
    d.wait("the port join to pass its port check", 60, move |a| {
        a.friend.joins.iter().any(|j| j.maps == [(local, echo_port)] && j.st == St::Live)
    })?;
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, local)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let payload = port_data.repeat(500);
    std::io::Write::write_all(&mut s, payload.as_bytes()).map_err(|e| e.to_string())?;
    let mut back = vec![0u8; payload.len()];
    std::io::Read::read_exact(&mut s, &mut back).map_err(|e| e.to_string())?;
    if back != payload.as_bytes() {
        return Err("the port echo differs".into());
    }
    drop(s);
    results.insert("port_forward".into(), json!(format!("{} bytes echoed through the tunnel", payload.len())));

    // The 25566 case: a port that code didn't open.
    let wrong = if echo_port == 65535 { echo_port - 1 } else { echo_port + 1 };
    let wrong_local = free_port()?;
    let pc = port_code.clone();
    d.on(move |a| a.friend.start_port_join(&pc, &wrong.to_string(), &[wrong_local], Some(Proto::Tcp), false, JoinFrom::Manual));
    d.wait("the wrong port to be refused", 60, move |a| {
        a.friend.joins.iter().any(|j| j.maps == [(wrong_local, wrong)] && j.st == St::Error && j.error.contains("isn't open"))
    })?;
    let listening = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, wrong_local)), Duration::from_millis(500)).is_ok();
    if listening {
        return Err("something still listens for the wrong port".into());
    }
    results.insert("wrong_port".into(), json!(format!("port {wrong}: refused by the host's check, nothing left listening")));

    // ----------------------------------------------------------- UDP ports
    // A game that talks UDP: opened for UDP, then for both, joined from the
    // code with the port in it. The far side answers each packet in capitals.
    let game = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
    let game_port = game.local_addr().map_err(|e| e.to_string())?.port();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = game.recv_from(&mut buf) {
            let _ = game.send_to(&buf[..n].to_ascii_uppercase(), from);
        }
    });
    let mut udp_ok = Vec::new();
    for (proto, lan) in [(Proto::Udp, false), (Proto::Both, true)] {
        d.on(move |a| a.host.start_port_host(&game_port.to_string(), proto, None));
        d.wait("the UDP port to open", 60, move |a| a.host.hosts.iter().any(|h| h.proto == proto && h.ports == [game_port] && h.addr.is_some()))?;
        let addr = d.on(move |a| a.host.hosts.iter().find(|h| h.proto == proto && h.ports == [game_port]).and_then(|h| h.addr.clone()).unwrap_or_default());
        codes.insert(format!("port_{}", proto.name()), json!(addr));

        // Picked TCP for a UDP port: told what to pick, nothing left open.
        if proto == Proto::Udp {
            let bare = addr.clone();
            let near = free_port()?;
            d.on(move |a| a.friend.start_port_join(&bare, &game_port.to_string(), &[near], Some(Proto::Tcp), false, JoinFrom::Manual));
            d.wait("TCP to a UDP port to be refused", 60, |a| a.friend.joins.iter().any(|j| j.st == St::Error && j.error.contains("open for UDP, not TCP")))?;
        }

        let local = free_port_for(proto)?;
        let code = crate::code::port(&[game_port], proto, &addr);
        d.on(move |a| a.friend.start_port_join(&code, "", &[local], None, lan, JoinFrom::Manual));
        d.wait("the UDP join to pass its port check", 60, move |a| {
            a.friend.joins.iter().any(|j| j.maps == [(local, game_port)] && j.proto == proto && j.st == St::Live)
        })?;
        let c = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
        c.set_read_timeout(Some(Duration::from_millis(500))).ok();
        // As big as an Unreal packet gets (1024 bytes), all of it the marker.
        let sent: Vec<u8> = port_data.bytes().cycle().take(1024).collect();
        let mut buf = [0u8; 2048];
        let back = (0..60).find_map(|_| {
            c.send_to(&sent, (Ipv4Addr::LOCALHOST, local)).ok()?;
            c.recv(&mut buf).ok()
        });
        if back.map(|n| &buf[..n]) != Some(&sent.to_ascii_uppercase()[..]) {
            return Err(format!("no UDP answer through a {} port", proto.label()));
        }
        udp_ok.push(proto.label());
        d.on(move |a| {
            a.friend.joins.retain(|j| j.proto == Proto::Tcp);
            a.host.hosts.retain(|h| h.proto == Proto::Tcp);
        });
    }
    results.insert("port_forward_udp".into(), json!(format!("1024-byte packets there and back, open for {}", udp_ok.join(" and for "))));

    // ------------------------------------------------- Minecraft LAN world
    // The host opens a Minecraft port; "Minecraft" on the host announces a
    // LAN world on UDP 4445, from 127.0.0.1; the friend joins with the game
    // code, asks the host's beacon through the tunnel, and announces the
    // world to its own Minecraft on 127.0.0.1.
    let mc_port = free_port()?;
    d.on(move |a| a.host.start_port_host(&mc_port.to_string(), Proto::Tcp, Some("minecraft".into())));
    d.wait("the Minecraft port to open", 60, move |a| a.host.hosts.iter().any(|h| h.ports == [mc_port] && h.addr.is_some()))?;
    let mc_code = d.on(move |a| {
        a.host.hosts.iter().find(|h| h.ports == [mc_port]).and_then(|h| h.addr.clone()).map(|ad| code::game("minecraft", mc_port, &ad)).unwrap_or_default()
    });
    codes.insert("minecraft".into(), json!(mc_code.clone()));
    let announcing = Arc::new(AtomicBool::new(true));
    let (on, msg) = (announcing.clone(), lan::announcement(&world, mc_port));
    std::thread::spawn(move || {
        let Ok(u) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else { return };
        while on.load(Ordering::Relaxed) {
            let _ = u.send_to(msg.as_bytes(), (Ipv4Addr::LOCALHOST, lan::PORT));
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    d.on(move |a| a.friend.start_port_join(&mc_code, "", &[], None, false, JoinFrom::Game));
    let wm = world.clone();
    let shown = d.wait("the host's LAN world announced on the friend's PC", 90, move |a| {
        a.friend.adverts.iter().any(|(_, motd)| motd.contains(&wm))
    });
    announcing.store(false, Ordering::Relaxed);
    shown?;
    results.insert("minecraft_lan".into(), json!("the host's LAN world reached the friend's Minecraft (127.0.0.1:4445) through the tunnel"));

    // -------------------------------------------------------------- mounts
    let mount_dir = work.join(&mount_name);
    std::fs::create_dir_all(&mount_dir).map_err(|e| e.to_string())?;
    let mount_file = format!("{mount_body}.txt");
    let mbody = mount_body.repeat(5_000);
    std::fs::write(mount_dir.join(&mount_file), &mbody).map_err(|e| e.to_string())?;
    let md = mount_dir.clone();
    d.on(move |a| {
        a.host.mount_pick = Some(md);
        a.host.start_mount_host(false);
    });
    d.wait("the mount to open", 60, |a| a.host.hosts.iter().any(|h| h.mount.is_some() && h.addr.is_some()))?;
    let mount_code = d.on(|a| {
        a.host.hosts.iter().find(|h| h.mount.is_some()).map(|h| code::mount(h.ports[0], h.addr.as_deref().unwrap_or(""))).unwrap_or_default()
    });
    codes.insert("mount".into(), json!(mount_code));
    let mc = mount_code.clone();
    d.on(move |a| a.friend.start_port_join(&mc, "", &[], None, false, JoinFrom::Mount));
    d.wait("the mount join and its info", 60, |a| {
        a.friend.joins.iter().any(|j| j.st == St::Live && j.mount.as_ref().is_some_and(|m| m.info.is_some()))
    })?;
    let (mport, mname) = d.on(|a| {
        let j = a.friend.joins.iter().find(|j| j.mount.as_ref().is_some_and(|m| m.info.is_some())).unwrap();
        (j.maps[0].0, j.mount.as_ref().unwrap().info.as_ref().unwrap().name.clone())
    });
    let listed = mount::list(mport, "")?;
    if !listed.iter().any(|e| e.name == mount_file) {
        return Err("the mount's listing is missing the file".into());
    }
    let cancel = AtomicBool::new(false);
    let saved = mount::download(mport, &mname, &mount_file, &work.join("mount-dl"), &cancel, &mut |_, _| {})?;
    if std::fs::read_to_string(&saved).map_err(|e| e.to_string())? != mbody {
        return Err("the mount download differs".into());
    }
    results.insert("mount".into(), json!(format!("listed and downloaded {} bytes", mbody.len())));

    // ------------------------------------------------------------ game API
    // A game on each PC, through each app's game API (real connections to
    // 127.0.0.1): allowed, the host's game hosts a session (its own tunnel,
    // the VOIP helper's), the friend's game finds it in the hub and joins,
    // then UDP and TCP go through it, a game message goes the other way,
    // and an activity shows up in the hub.
    let (game_title, game_udp, game_tcp) = (m("GameTitle"), m("GameUdp"), m("GameTcp"));
    let (game_msg, game_act) = (m("GameMsg"), m("GameActivity"));
    let (hport, fport) = d.on(|a| (a.host.api.port().unwrap_or(0), a.friend.api.port().unwrap_or(0)));
    let mut hg = Game::allowed(d, hport, true)?;
    let mut fg = Game::allowed(d, fport, false)?;
    // The host's game server: UDP and TCP echo on 127.0.0.1.
    let (gu, gt) = loop {
        let u = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
        let p = u.local_addr().map_err(|e| e.to_string())?.port();
        if let Ok(t) = TcpListener::bind((Ipv4Addr::LOCALHOST, p)) {
            break (u, t);
        }
    };
    let game_port = gu.local_addr().map_err(|e| e.to_string())?.port();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = gu.recv_from(&mut buf) {
            let _ = gu.send_to(&buf[..n], from);
        }
    });
    std::thread::spawn(move || {
        for c in gt.incoming().flatten() {
            std::thread::spawn(move || {
                let mut c = c;
                let mut buf = [0u8; 4096];
                while let Ok(n) = std::io::Read::read(&mut c, &mut buf) {
                    if n == 0 || std::io::Write::write_all(&mut c, &buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    hg.ask(json!({ "cmd": "hostSession", "port": game_port, "title": game_title, "info": { "players": 1 } }))?;
    let session_addr = d.on(|a| a.host.api.announce().first().map(|s| s.4.clone()).unwrap_or_default());
    codes.insert("gameSession".into(), json!(session_addr));
    let mut session = None;
    for _ in 0..60 {
        let list = fg.ask(json!({ "cmd": "getSessions" }))?;
        if let Some(s) = list.as_array().and_then(|l| l.first()).cloned() {
            session = Some(s);
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let session = session.ok_or("the friend's game never saw the session")?;
    if session["title"] != game_title.as_str() {
        return Err(format!("the session came through as {session}"));
    }
    let joined = fg.ask(json!({ "cmd": "joinSession", "session": session["id"] }))?;
    let jport = joined["port"].as_u64().ok_or("no port from joinSession")? as u16;
    // UDP: sent until the tunnel's up and it comes back, then some more.
    let u = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| e.to_string())?;
    u.set_read_timeout(Some(Duration::from_millis(300))).ok();
    let until = Instant::now() + Duration::from_secs(60);
    let mut echoed = 0;
    let mut buf = [0u8; 2048];
    while echoed < 40 && Instant::now() < until {
        let _ = u.send_to(game_udp.as_bytes(), (Ipv4Addr::LOCALHOST, jport));
        if let Ok(n) = u.recv(&mut buf) {
            if &buf[..n] == game_udp.as_bytes() {
                echoed += 1;
            }
        }
    }
    if echoed < 40 {
        return Err(format!("only {echoed} game UDP packets came back through the session"));
    }
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, jport)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(20))).ok();
    let payload = game_tcp.repeat(300);
    std::io::Write::write_all(&mut s, payload.as_bytes()).map_err(|e| e.to_string())?;
    let mut back = vec![0u8; payload.len()];
    std::io::Read::read_exact(&mut s, &mut back).map_err(|e| e.to_string())?;
    if back != payload.as_bytes() {
        return Err("the game's TCP echo differs".into());
    }
    drop(s);
    fg.ask(json!({ "cmd": "sendMessage", "data": { "text": game_msg } }))?;
    let got = hg.event("message", 30)?;
    if got["data"]["text"] != game_msg.as_str() {
        return Err(format!("the game message came through as {got}"));
    }
    fg.ask(json!({ "cmd": "setActivity", "text": game_act }))?;
    let ga = game_act.clone();
    d.wait("the friend's activity in the hub", 30, move |a| {
        a.host.hub.json()["members"].as_array().is_some_and(|l| l.iter().any(|m| m["activity"]["text"] == ga.as_str()))
    })?;
    let path = d.on(|a| a.friend.api.joined.first().map(|j| j.link.path()).unwrap_or("none"));
    results.insert(
        "game_api".into(),
        json!(format!("session hosted and joined ({path}); {echoed} UDP echoes, {} TCP bytes echoed, a message and an activity", payload.len())),
    );
    drop((hg, fg));

    // ---------------------------------------------------- how each went
    let paths = d.on(|a| {
        json!({
            "hub": a.friend.hub.link.path(),
            "room": a.friend.voip.json()["link"]["path"],
            "file_share": a.friend.recv.link.path(),
            "joins": a.friend.joins.iter().filter(|j| j.st == St::Live).map(|j| j.link.path()).collect::<Vec<_>>(),
        })
    });
    results.insert("paths".into(), paths);

    // ---------------------------------------------------------- saved hub
    // Made with a real key (the official `tailcat genkey`), saved by the
    // friend too, then opened by the friend, found by the host's Scan, and
    // deleted for everyone.
    let hub_name = m("HubName");
    let hn = hub_name.clone();
    d.on(move |a| {
        let (name, p) = (a.host.name.clone(), a.host.proxy.clone());
        a.host.hub.create_saved(&hn, 3 * 24 * 3600, &name, &p);
    });
    d.wait("the saved hub's key and the hub to open", 90, |a| {
        let j = a.host.hub.json();
        j["st"] == "live" && j["kind"] == "saved" && a.host.hub.saved.len() == 1
    })?;
    let (id, saved_code, served_code) = d.on(|a| {
        let s = &a.host.hub.saved[0];
        (s.id.clone(), s.code.clone(), a.host.hub.json()["code"].as_str().unwrap_or_default().to_string())
    });
    if saved_code != served_code {
        return Err(format!("the saved key's code {saved_code} isn't the one served, {served_code}"));
    }
    codes.insert("savedHub".into(), json!(saved_code));
    let sc = saved_code.clone();
    d.on(move |a| {
        let (name, p) = (a.friend.name.clone(), a.friend.proxy.clone());
        a.friend.hub.join(&sc, &name, &p);
    });
    // Joining saves it, by itself.
    d.wait("the friend's copy saved by itself, and their code in the host's book", 90, |a| {
        a.friend.hub.saved.len() == 1 && a.host.hub.saved.first().is_some_and(|s| s.book.len() == 2)
    })?;
    let (friend_code, host_expires, friend_expires) =
        d.on(|a| (a.friend.hub.saved[0].code.clone(), a.host.hub.saved[0].expires, a.friend.hub.saved[0].expires));
    codes.insert("savedHubFriend".into(), json!(friend_code));
    if friend_expires > host_expires + 5 {
        return Err("the friend's copy outlives the hub".into());
    }
    // The ping shows next to the friend.
    d.wait("the friend's ping in the member list", 30, |a| {
        a.host.hub.json()["members"].as_array().is_some_and(|l| l.iter().any(|m| m["host"] == false && m["rtt"].is_u64()))
    })?;
    results.insert("saved_hub".into(), json!("made with a real key; the friend saved it by joining, with the same expiry; both codes in the book; ping shown"));

    // Someone new saved it while the host wasn't around: only the friend's copy knows them.
    // A real code (the official genkey) whose copy is never open: a look at
    // it keeps its TailCat running for the whole wait, nobody answering.
    let zed_addr = tailcat::genkey(&work.join("zed.key.json"))?;
    let zed = code::hub(21999, &tailcat::to_hybrid(&zed_addr).ok_or("genkey's address has no pre-shared key")?);
    let (i2, z) = (id.clone(), zed.clone());
    d.on(move |a| {
        let s = a.friend.hub.saved.iter_mut().find(|s| s.id == i2).unwrap();
        s.book.push(hubstore::Entry { name: "Zed".into(), code: z, at: hubstore::now(), v: hubstore::HUB_FORMAT, ..Default::default() });
        let s = s.clone();
        a.friend.hub.store.store(&s).unwrap();
    });

    // The host closes it: the friend takes over by themselves, and the
    // host's own scan, a moment later, finds them.
    d.on(|a| {
        a.host.hub.leave();
    });
    if let Err(e) = d.wait("the friend to take over", 60, |a| a.friend.hub.json()["mode"] == "host" && a.friend.hub.json()["st"] == "live") {
        let j = d.on(|a| {
            let j = a.friend.hub.json();
            json!({ "st": j["st"], "mode": j["mode"], "error": j["error"], "notice": j["notice"], "code": j["code"], "log": j["log"] })
        });
        return Err(format!("{e}: {j}"));
    }
    let (i2, fc, fname) = (id.clone(), friend_code.clone(), friend_name.clone());
    d.wait("the host's scan to find the friend's copy", 90, move |a| {
        a.host.hub.json()["saved"].as_array().is_some_and(|l| {
            l.iter().any(|s| {
                s["id"] == i2.as_str()
                    && s["scan"]["running"] == false
                    && s["scan"]["hits"].as_array().is_some_and(|h| h.iter().any(|x| x["code"] == fc.as_str() && x["host"] == fname.as_str()))
            })
        })
    })?;
    // The scan caught the host's book up from the friend's copy, and looked at Zed too.
    let (i2, z) = (id.clone(), zed.clone());
    let (knows_zed, learned, total) = d.on(move |a| {
        let s = a.host.hub.saved.iter().find(|s| s.id == i2).unwrap();
        let j = a.host.hub.json();
        let sc = j["saved"].as_array().unwrap().iter().find(|x| x["id"] == i2.as_str()).unwrap()["scan"].clone();
        (s.book.iter().any(|e| e.code == z && e.name == "Zed"), sc["learned"].as_u64().unwrap_or(0), sc["total"].as_u64().unwrap_or(0))
    });
    if !knows_zed || learned != 1 || total != 2 {
        return Err(format!("the scan didn't catch the book up: knows Zed {knows_zed}, learned {learned}, looked at {total}"));
    }
    let fc = friend_code.clone();
    d.on(move |a| {
        let (name, p) = (a.host.name.clone(), a.host.proxy.clone());
        a.host.hub.join(&fc, &name, &p);
    });
    d.wait("the host to join the friend's copy", 60, |a| {
        a.host.hub.json()["st"] == "live" && a.friend.hub.json()["members"].as_array().is_some_and(|m| m.len() == 2)
    })?;
    results.insert(
        "hand_over".into(),
        json!("the host closed it: the friend took over by themselves; the host's scan found them (and caught the book up, +Zed) and joined"),
    );

    // The friend's copy dies without a word: the host takes over by itself.
    d.on(|a| a.friend.hub.test_crash());
    d.wait("the host to take over after the friend vanished", 90, |a| {
        a.host.hub.json()["mode"] == "host" && a.host.hub.json()["st"] == "live"
    })?;
    let sc = saved_code.clone();
    d.on(move |a| {
        let (name, p) = (a.friend.name.clone(), a.friend.proxy.clone());
        a.friend.hub.join(&sc, &name, &p);
    });
    d.wait("the friend back in", 60, |a| {
        a.friend.hub.json()["st"] == "live" && a.host.hub.json()["members"].as_array().is_some_and(|m| m.len() == 2)
    })?;
    results.insert("take_over".into(), json!("the friend's copy vanished: the host took over by itself, and the friend came back to it"));

    // The host's PC restarts mid-session: TailCat dies first, so not a word
    // reaches the friend, who has to notice the silence and take over.
    let off = Instant::now();
    d.on(|a| a.host.hub.test_power_off());
    d.wait("the friend to take over after the host's PC went off", 75, |a| {
        a.friend.hub.json()["mode"] == "host" && a.friend.hub.json()["st"] == "live"
    })?;
    let took = off.elapsed().as_secs();
    // The host's app starts again (a new app, the same saved hubs on disk)
    // and scans: the friend has it open.
    let hubs = work.join("host-hubs");
    d.on(move |a| {
        a.host.hub = hub::Hub::with_store(hubstore::Store::at(hubs));
        a.host.hub.test_gen_base(HOST_GEN + 500_000);
    });
    let i2 = id.clone();
    let scanned = Instant::now();
    d.on(move |a| {
        let p = a.host.proxy.clone();
        a.host.hub.scan(&i2, false, &p);
    });
    // The friend shows the moment they're found, while the look at Zed
    // (nobody there) is still waiting.
    let (i2, fc, fname) = (id.clone(), friend_code.clone(), friend_name.clone());
    let tile = move |a: &mut Apps| a.host.hub.json()["saved"].as_array().and_then(|l| l.iter().find(|s| s["id"] == i2.as_str()).cloned()).unwrap_or_default();
    let t2 = tile.clone();
    d.wait("the restarted host's scan to show the friend's copy while it still looks at Zed", 30, move |a| {
        let s = t2(a);
        s["scan"]["running"] == true && s["scan"]["hits"].as_array().is_some_and(|h| h.iter().any(|x| x["code"] == fc.as_str() && x["host"] == fname.as_str()))
    })?;
    let shown = scanned.elapsed().as_secs();
    let i2 = id.clone();
    if d.on(move |a| a.host.hub.test_looks_running(&i2)) != 1 {
        return Err("the look at Zed isn't still going".into());
    }
    // Join, before the look at Zed is done: it stops at once.
    let fc = friend_code.clone();
    d.on(move |a| {
        let (name, p) = (a.host.name.clone(), a.host.proxy.clone());
        a.host.hub.join(&fc, &name, &p);
    });
    let (i2, t2) = (id.clone(), tile.clone());
    let (running, looks) = d.on(move |a| (t2(a)["scan"]["running"] == true, a.host.hub.test_looks_running(&i2)));
    if running || looks != 0 {
        return Err(format!("joining didn't stop the rest of the scan: running {running}, TailCats still looking {looks}"));
    }
    d.wait("the restarted host in the friend's copy", 60, |a| {
        a.host.hub.json()["st"] == "live" && a.friend.hub.json()["members"].as_array().is_some_and(|m| m.len() == 2)
    })?;
    results.insert(
        "restart".into(),
        json!(format!(
            "the host's PC went off without a word: the friend took over by themselves in {took} s; the host's app, started again, showed them {shown} s into its Scan (another look still going), and joining stopped that look at once"
        )),
    );

    // Open, when it's already online: offered at once, while the rest is
    // still looked at; Cancel stops it.
    let left = Instant::now();
    d.on(|a| {
        a.host.hub.leave();
    });
    // Leave gets through: the friend sees the host go at once, not when the
    // silence runs out.
    d.wait("the friend to see the host leave", 5, |a| a.friend.hub.json()["members"].as_array().is_some_and(|m| m.len() == 1))?;
    let gone = left.elapsed().as_millis();
    let i2 = id.clone();
    let opened = Instant::now();
    d.on(move |a| {
        let p = a.host.proxy.clone();
        a.host.hub.scan(&i2, true, &p);
    });
    let (fc, t2) = (friend_code.clone(), tile.clone());
    d.wait("Open to offer the friend's copy while it still looks at Zed", 30, move |a| {
        let j = a.host.hub.json();
        t2(a)["scan"]["running"] == true && j["prompt"]["hits"].as_array().is_some_and(|h| h.iter().any(|x| x["code"] == fc.as_str()))
    })?;
    let offered = opened.elapsed().as_secs();
    let i2 = id.clone();
    d.on(|a| a.host.hub.dismiss_prompt());
    let (i2, t2) = (i2.clone(), tile.clone());
    let (prompt, scan, looks, on) = d.on(move |a| (a.host.hub.json()["prompt"].clone(), t2(a)["scan"].clone(), a.host.hub.test_looks_running(&i2), a.host.hub.is_on()));
    if !prompt.is_null() || !scan.is_null() || looks != 0 || on {
        return Err(format!("Cancel didn't stop Open: prompt {prompt}, scan {scan}, TailCats still looking {looks}, a hub on {on}"));
    }
    results.insert(
        "open_finds".into(),
        json!(format!(
            "after Leave the friend saw the host go in {gone} ms; Open offered the friend's copy {offered} s in, with another look still going (no 'open my own'); Cancel stopped it"
        )),
    );

    // Opened twice at once (both press Open at the same moment, before
    // either can see the other): the two copies find each other and join up
    // by themselves, in whichever has the lower code (one person in each).
    let i2 = id.clone();
    d.on(move |a| a.host.open_saved_hub(&i2));
    let together = Instant::now();
    d.wait("the two open copies to join up", 90, |a| {
        let (h, f) = (a.host.hub.json(), a.friend.hub.json());
        let two = |j: &Value| j["mode"] == "host" && j["st"] == "live" && j["members"].as_array().is_some_and(|m| m.len() == 2);
        let joined = |j: &Value| j["mode"] == "join" && j["st"] == "live";
        (two(&h) && joined(&f)) || (two(&f) && joined(&h))
    })?;
    let (who, expected) = d.on(|a| {
        let host_code = a.host.hub.saved[0].code.clone();
        let friend_code = a.friend.hub.saved[0].code.clone();
        let stays = if a.host.hub.is_host() { "host" } else { "friend" };
        (stays, if host_code < friend_code { "host" } else { "friend" })
    });
    if who != expected {
        return Err(format!("the {who}'s copy stayed, but the lower code is the {expected}'s"));
    }
    results.insert(
        "join_up".into(),
        json!(format!("both opened it at once: they found each other and joined up in the {who}'s copy (the lower code) in {} s", together.elapsed().as_secs())),
    );

    // Delete for everyone: both copies go, keys and all.
    let i2 = id.clone();
    d.on(move |a| {
        a.host.hub.delete(&i2, true);
    });
    d.wait("the hub deleted for everyone", 30, |a| {
        a.host.hub.saved.is_empty() && a.friend.hub.saved.is_empty() && !a.friend.hub.is_on() && !a.host.hub.is_on()
    })?;
    let i2 = id.clone();
    let keys_left = d.on(move |a| {
        [&a.host.hub.store, &a.friend.hub.store].iter().any(|st| st.key_path(&i2).is_some_and(|k| k.exists()))
    });
    if keys_left {
        return Err("a saved hub's key is still on disk".into());
    }
    results.insert("delete_for_everyone".into(), json!("both copies and keys deleted"));

    Ok(json!({ "markers": markers, "codes": codes, "results": results }))
}
