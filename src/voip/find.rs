//! Finding whoever has a saved room open: a moment's look ("peek") at each
//! person's fixed room address in the room's hub, all at once. Each answer
//! comes to the app the moment it arrives, so the first open copy found is
//! joined straight away while the other looks finish (or are stopped).

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::code::{self, Kind};
use crate::hub::{RoomAddr, Stop};
use crate::tailcat::{self, Role};
use crate::UserEvent;

use super::{server, wire};

/// How long one look waits for an answer (TailCat finds the PC first).
pub const PEEK_WAIT: Duration = Duration::from_secs(15);
/// Looks running at once.
const AT_ONCE: usize = 16;
/// The host of a saved room went away: whoever's next in line opens their
/// copy at once; everyone else looks for it, and only opens their own if
/// nobody has one open by now.
pub const FOLLOW_WAIT: Duration = Duration::from_secs(25);

/// While we host a saved room: when we next look for another open copy of
/// it (soon at first, then every minute).
pub fn look_after(n: u32) -> Duration {
    Duration::from_secs(match n {
        0 => 8,
        1 => 20,
        2 => 40,
        _ => 60,
    })
}

/// A copy of a saved room, open right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peeked {
    pub room: String,
    pub hub: String,
    pub host: String,
    pub members: u64,
}

/// An open copy of a saved room found while opening or scanning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub code: String,
    pub host: String,
    pub members: Option<u64>,
    pub from_hub: bool,
}

/// Why we're looking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Open was pressed: show every open copy as found; open ours only when
    /// all checks finish with none found.
    Open,
    /// The room we were in closed (its host left): find where it went.
    Follow,
    /// We host it: is another copy open too? Not shown.
    Watch,
}

/// A search for a saved room's open copies, under way.
pub struct Finding {
    pub room: crate::roomhist::SavedRoom,
    pub why: Why,
    pub no: u64,
    pub started: Instant,
    /// How long until our own copy opens if nobody answers (None: never).
    pub wait: Option<Duration>,
    pub total: usize,
    pub checked: usize,
    pub left: usize,
    pub hits: Vec<Hit>,
    pub stop: Arc<Stop>,
    /// Our copy, unlocked, while we look (it goes with us into the room).
    pub opened: Option<crate::roomhist::Opened>,
    /// The voice channel to go back into once we're in (after the room we
    /// were in closed).
    pub voice: Option<String>,
    /// When the last round of looks finished (an Open that found copies
    /// looks again now and then, so one that has closed since goes away).
    pub done: Option<Instant>,
}

/// An Open that found open copies: how often it looks again while it waits
/// for Join.
pub const RECHECK: Duration = Duration::from_secs(30);

impl Drop for Finding {
    fn drop(&mut self) {
        self.stop.stop();
    }
}

/// Looks at each address and reports each answer as `UserEvent::RoomPeek`.
pub fn look(targets: Vec<RoomAddr>, no: u64, stop: Arc<Stop>, proxy: &EventLoopProxy<UserEvent>) {
    let proxy = proxy.clone();
    std::thread::spawn(move || {
        for chunk in targets.chunks(AT_ONCE) {
            if stop.is_stopped() {
                return;
            }
            let looks: Vec<_> = chunk
                .iter()
                .cloned()
                .map(|a| {
                    let (p, stop) = (proxy.clone(), stop.clone());
                    std::thread::spawn(move || {
                        let r = peek_one(&a.code, &stop, &p);
                        let _ = p.send_event(UserEvent::RoomPeek(no, a, r));
                    })
                })
                .collect();
            for l in looks {
                let _ = l.join();
            }
        }
    });
}

/// One look: a TailCat to their room address for a moment, and a peek.
fn peek_one(code_text: &str, stop: &Stop, proxy: &EventLoopProxy<UserEvent>) -> Result<Peeked, String> {
    if stop.is_stopped() {
        return Err("stopped".into());
    }
    let c = code::parse(code_text).ok().filter(|c| c.kind == Kind::Voip).ok_or("not a room address")?;
    let local = crate::free_port()?;
    let args = vec!["forward".into(), c.addr.clone(), format!("{local}:{}", c.ports[0])];
    let Some(slot) = stop.hold(tailcat::spawn(Role::HubScan, &args, proxy)?) else { return Err("stopped".into()) };
    let r = peek_at(local, PEEK_WAIT, &stop.stopped);
    slot.lock().unwrap().take();
    r
}

/// Asks the room at local port `port` (a TailCat forward, or the room
/// itself) what it is, trying until `wait` is up.
pub fn peek_at(port: u16, wait: Duration, stopped: &AtomicBool) -> Result<Peeked, String> {
    let until = Instant::now() + wait;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let ask = wire::json(&json!({ "t": "peek", "v": server::PROTOCOL }));
    let v: Value = loop {
        let left = until.saturating_duration_since(Instant::now());
        let answer = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok().and_then(|mut stream| {
            stream.set_read_timeout(Some(left.max(Duration::from_secs(1)))).ok();
            stream.write_all(&ask).ok()?;
            let (kind, body) = wire::read(&mut stream).ok()?;
            (kind == wire::JSON).then(|| serde_json::from_slice::<Value>(&body).ok()).flatten()
        });
        match answer {
            Some(v) => break v,
            None if stopped.load(Ordering::Relaxed) => return Err("stopped".into()),
            None if until.saturating_duration_since(Instant::now()) > Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(500)),
            None => return Err("not open".into()),
        }
    };
    if v["t"] != "peeked" {
        return Err("not open".into());
    }
    let room = v["saved"]["id"].as_str().filter(|s| crate::roomhist::is_uid(s)).unwrap_or_default().to_string();
    let hub = v["saved"]["hub"].as_str().filter(|s| crate::hubstore::is_id(s)).unwrap_or_default().to_string();
    Ok(Peeked { room, hub, host: server::clean(v["host"].as_str().unwrap_or(""), 32), members: v["members"].as_u64().unwrap_or(0).min(256) })
}

/// Two copies of a saved room are open at once, ours (at `mine`) and
/// another (at `theirs`): does ours join theirs? The lower address stays,
/// whoever is in which: both sides ask it the same way round, so exactly
/// one moves, and the answer never flips as people come and go.
pub fn theirs_wins(mine: &str, theirs: &str) -> bool {
    theirs < mine
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_copy_moves_and_it_never_flips() {
        let (a, b) = ("kitty:voip:1:aaa", "kitty:voip:1:bbb");
        assert!(theirs_wins(b, a) && !theirs_wins(a, b));
        assert!(!theirs_wins(a, a), "our own address is never another copy");
    }

    #[test]
    fn a_room_answers_a_peek_with_only_what_it_is() {
        let mut saved = crate::roomhist::SavedRoom {
            id: crate::roomhist::new_uid(),
            hub: crate::hubstore::new_id(),
            name: "Hangout".into(),
            owner: String::new(),
            chans: Vec::new(),
            voice: Vec::new(),
            seen: Vec::new(),
        };
        let room = server::RoomServer::start_saved(&saved, None).unwrap();
        let p = peek_at(room.port, Duration::from_secs(5), &AtomicBool::new(false)).unwrap();
        assert_eq!((p.room.as_str(), p.hub.as_str(), p.members), (saved.id.as_str(), saved.hub.as_str(), 0));
        // A temporary room says it isn't a saved one.
        let temp = server::RoomServer::start("Temp").unwrap();
        let p = peek_at(temp.port, Duration::from_secs(5), &AtomicBool::new(false)).unwrap();
        assert!(p.room.is_empty() && p.hub.is_empty());
        // A fixed port is used when it's free.
        drop(room);
        let port = crate::free_port().unwrap();
        saved.name = "Again".into();
        let room = server::RoomServer::start_saved(&saved, Some(port)).unwrap();
        assert_eq!(room.port, port);
    }
}
