//! Share codes: one line of text that carries everything a peer needs.
//!
//!   kitty:file:<port>:<tailcat address>   file sharing
//!   kitty:game.<id>:<port>:<address>      a one-click game server (Port Forward)
//!   kitty:mount:<port>:<address>          a shared folder (Mounts)
//!   kitty:hub:<port>:<address>            a hub (Hub)
//!   <tailcat address>                     ports (the port numbers are told separately)
//!   kitty:port:<ports>:<address>          TCP ports, with their numbers in the code
//!   kitty:port.udp:<ports>:<address>      the same for UDP ports
//!   kitty:port.both:<ports>:<address>     the same for ports open for both
//!
//! Plain ASCII, no spaces, so it survives a Discord message. Discord turns
//! `_x_` into italics, which is why "Copy for Discord" wraps the code in
//! backticks, and why parsing strips backticks and backslash escapes.

use crate::tailcat::is_addr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Port,
    Voip,
    /// A one-click game server: a port with a known game behind it.
    Game,
    /// A shared folder, opened as a drive.
    Mount,
    /// A hub: a group of friends who can invite each other in the app.
    Hub,
    /// A bare `tc…` address with no KittyConnect wrapper.
    Bare,
}

/// What a forwarded port carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Proto {
    #[default]
    Tcp,
    Udp,
    Both,
}

impl Proto {
    pub fn tcp(self) -> bool {
        self != Proto::Udp
    }

    pub fn udp(self) -> bool {
        self != Proto::Tcp
    }

    /// Everything `other` needs is open here.
    pub fn covers(self, other: Proto) -> bool {
        (self.tcp() || !other.tcp()) && (self.udp() || !other.udp())
    }

    pub fn overlaps(self, other: Proto) -> bool {
        (self.tcp() && other.tcp()) || (self.udp() && other.udp())
    }

    /// As the page, the port check and TailCat's arguments write it.
    pub fn name(self) -> &'static str {
        match self {
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
            Proto::Both => "both",
        }
    }

    pub fn parse(s: &str) -> Option<Proto> {
        [Proto::Tcp, Proto::Udp, Proto::Both].into_iter().find(|p| p.name() == s)
    }

    /// As people read it.
    pub fn label(self) -> &'static str {
        match self {
            Proto::Tcp => "TCP",
            Proto::Udp => "UDP",
            Proto::Both => "TCP + UDP",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code {
    pub kind: Kind,
    pub ports: Vec<u16>,
    pub addr: String,
    /// For [`Kind::Game`]: which game ("minecraft").
    pub game: Option<String>,
    /// For [`Kind::Port`]: what the ports carry (TCP for every other kind).
    pub proto: Proto,
}

pub fn file(port: u16, addr: &str) -> String {
    format!("kitty:file:{port}:{addr}")
}

pub fn voip(port: u16, addr: &str) -> String {
    format!("kitty:voip:{port}:{addr}")
}

/// Ports with their numbers in the code. TCP ones read as they always have,
/// so older versions still take them.
pub fn port(ports: &[u16], proto: Proto, addr: &str) -> String {
    let list = ports.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");
    match proto {
        Proto::Tcp => format!("kitty:port:{list}:{addr}"),
        p => format!("kitty:port.{}:{list}:{addr}", p.name()),
    }
}

pub fn mount(port: u16, addr: &str) -> String {
    format!("kitty:mount:{port}:{addr}")
}

pub fn hub(port: u16, addr: &str) -> String {
    format!("kitty:hub:{port}:{addr}")
}

pub fn game(id: &str, port: u16, addr: &str) -> String {
    format!("kitty:game.{id}:{port}:{addr}")
}

/// The code written out again from what was parsed, with nothing around it.
/// None for a bare address (it has no ports to write).
pub fn canonical(c: &Code) -> Option<String> {
    let first = *c.ports.first()?;
    Some(match c.kind {
        Kind::File => file(first, &c.addr),
        Kind::Voip => voip(first, &c.addr),
        Kind::Mount => mount(first, &c.addr),
        Kind::Hub => hub(first, &c.addr),
        Kind::Game => game(c.game.as_deref()?, first, &c.addr),
        Kind::Port => port(&c.ports, c.proto, &c.addr),
        Kind::Bare => return None,
    })
}

/// A game id is short lowercase letters and digits.
pub fn is_game_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 24 && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

pub fn parse(input: &str) -> Result<Code, String> {
    let cleaned: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '`' && *c != '\\' && *c != '*' && *c != '|')
        .collect();
    if cleaned.is_empty() {
        return Err("Paste a code first.".into());
    }

    let Some(start) = cleaned.find("kitty:") else {
        // A bare TailCat address still works; the caller supplies the ports.
        if let Some(addr) = cleaned.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')).find(|t| is_addr(t)) {
            return Ok(Code { kind: Kind::Bare, ports: vec![], addr: addr.to_string(), game: None, proto: Proto::Tcp });
        }
        return Err("That doesn't look like a Portside code. It should start with kitty:".into());
    };

    let mut parts = cleaned[start + "kitty:".len()..].splitn(3, ':');
    let mut game = None;
    let mut proto = Proto::Tcp;
    let kind = match parts.next() {
        Some("file") => Kind::File,
        Some("port") => Kind::Port,
        Some("port.udp") => {
            proto = Proto::Udp;
            Kind::Port
        }
        Some("port.both") => {
            proto = Proto::Both;
            Kind::Port
        }
        Some("voip") => Kind::Voip,
        Some("mount") => Kind::Mount,
        Some("hub") => Kind::Hub,
        Some(g) if g.strip_prefix("game.").is_some_and(is_game_id) => {
            game = g.strip_prefix("game.").map(str::to_string);
            Kind::Game
        }
        _ => return Err("Unknown code type. Expected kitty:file:… or kitty:voip:…".into()),
    };
    let ports = parts
        .next()
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("Bad port number in code: {s}")))
        .collect::<Result<Vec<_>, _>>()?;
    let addr: String = parts
        .next()
        .unwrap_or_default()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if ports.is_empty() {
        return Err("The code has no port in it. Ask for the code again.".into());
    }
    if !is_addr(&addr) {
        return Err("The code is cut off. Ask your friend to copy it again.".into());
    }
    Ok(Code { kind, ports, addr, game, proto })
}

/// "25565, 8080" → [25565, 8080], no duplicates, in the order given.
pub fn parse_ports(s: &str) -> Result<Vec<u16>, String> {
    let mut out = Vec::new();
    for tok in s.split(|c: char| c == ',' || c == ' ' || c == ';').filter(|t| !t.is_empty()) {
        let p = tok
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("\"{tok}\" isn't a port. Use numbers from 1 to 65535."))?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() {
        return Err("Enter at least one port, like 25565.".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    const A: &str = "tcomFwWCCcjS5nKNqAod034nWoJZW0LZqDhhC8U_dKdnDRYQ8uNGFpGQEu";

    #[test]
    fn round_trips() {
        let c = parse(&file(41234, A)).unwrap();
        assert_eq!(c, Code { kind: Kind::File, ports: vec![41234], addr: A.into(), game: None, proto: Proto::Tcp });
        let c = parse(&voip(50001, A)).unwrap();
        assert_eq!(c, Code { kind: Kind::Voip, ports: vec![50001], addr: A.into(), game: None, proto: Proto::Tcp });
        let c = parse(&game("minecraft", 25565, A)).unwrap();
        assert_eq!(c, Code { kind: Kind::Game, ports: vec![25565], addr: A.into(), game: Some("minecraft".into()), proto: Proto::Tcp });
        assert!(parse(&format!("kitty:game.Mine Craft:25565:{A}")).is_err());
        let c = parse(&format!("`{}`", mount(50123, A))).unwrap();
        assert_eq!(c, Code { kind: Kind::Mount, ports: vec![50123], addr: A.into(), game: None, proto: Proto::Tcp });
        let c = parse(&hub(50124, A)).unwrap();
        assert_eq!(c, Code { kind: Kind::Hub, ports: vec![50124], addr: A.into(), game: None, proto: Proto::Tcp });
        // kitty:port codes (Copy code with "Include port numbers") carry the
        // ports, backticks and all.
        let c = parse(&format!("kitty:port:25565,8080:{A}")).unwrap();
        assert_eq!(c.ports, vec![25565, 8080]);
        let c = parse(&format!("`kitty:port:25565:{}`", A.replace('_', "\\_"))).unwrap();
        assert_eq!((c.kind, c.ports, c.addr.as_str()), (Kind::Port, vec![25565], A));
    }

    #[test]
    fn port_codes_say_tcp_udp_or_both() {
        assert_eq!(port(&[7777], Proto::Tcp, A), format!("kitty:port:7777:{A}"), "older versions still take TCP codes");
        for proto in [Proto::Tcp, Proto::Udp, Proto::Both] {
            let text = port(&[7777, 7778], proto, A);
            let c = parse(&format!("`{text}`")).unwrap();
            assert_eq!((c.kind, c.proto, c.ports.as_slice(), c.addr.as_str()), (Kind::Port, proto, &[7777, 7778][..], A));
            assert_eq!(canonical(&c).unwrap(), text);
            assert_eq!(Proto::parse(proto.name()), Some(proto));
        }
        assert!(parse(&format!("kitty:port.sctp:7777:{A}")).is_err());
        assert!(Proto::Both.covers(Proto::Udp) && !Proto::Udp.covers(Proto::Both) && !Proto::Tcp.covers(Proto::Udp));
        assert!(Proto::Both.overlaps(Proto::Udp) && !Proto::Tcp.overlaps(Proto::Udp));
    }

    #[test]
    fn canonical_codes_carry_nothing_else() {
        let c = parse(&format!("hey `{}` (also rm -rf)", game("minecraft", 25565, A))).unwrap();
        assert_eq!(canonical(&c).unwrap(), game("minecraft", 25565, A));
        let c = parse(&format!("kitty:port:25565,8080:{A}!!")).unwrap();
        assert_eq!(canonical(&c).unwrap(), format!("kitty:port:25565,8080:{A}"));
        assert_eq!(canonical(&parse(A).unwrap()), None);
    }

    #[test]
    fn survives_discord() {
        let escaped = format!("hey use this `{}`", file(5000, A).replace('_', "\\_"));
        assert_eq!(parse(&escaped).unwrap().addr, A);
        let wrapped = format!("kitty:port:25565:{}\n{}", &A[..20], &A[20..]);
        assert_eq!(parse(&wrapped).unwrap().addr, A);
    }

    #[test]
    fn bare_address() {
        assert_eq!(parse(A).unwrap().kind, Kind::Bare);
        // Pasted back out of Discord: backticks and escaped underscores.
        let c = parse(&format!("`{}`", A.replace('_', "\\_"))).unwrap();
        assert_eq!((c.kind, c.addr.as_str()), (Kind::Bare, A));
    }

    #[test]
    fn ports_list() {
        assert_eq!(parse_ports("25565, 8080 25565").unwrap(), vec![25565, 8080]);
        assert!(parse_ports("0").is_err());
        assert!(parse_ports("abc").is_err());
    }
}
