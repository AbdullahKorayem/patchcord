//! Finding the other PC. Every second each PC says "I'm here" on all its connections.
//!
//! IPv6 link-local addresses exist on every Windows network card without any setup, so
//! this works on a bare cable even when the IPv4 settings of the two PCs don't match.
use crate::{
    engine::Inner,
    log,
    platform::{self, LinkKind},
    PORT,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashSet,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket},
    sync::{atomic::Ordering, Arc},
    thread,
    time::{Duration, Instant},
};

const MAGIC: &[u8; 5] = b"PCRD2";
const GROUP: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0x7063, 0x6f72);
const HELLO: u8 = 0;
const REPLY: u8 = 1;
const BYE: u8 = 2;
const CALL_ME: u8 = 3;

#[derive(Clone, Debug)]
pub struct Route {
    pub ip: IpAddr,
    pub scope: u32,
    pub port: u16,
    pub kind: LinkKind,
    pub speed: u64,
    pub seen: Instant,
}

impl Route {
    pub fn addr(&self) -> SocketAddr {
        match self.ip {
            IpAddr::V4(a) => SocketAddrV4::new(a, self.port).into(),
            IpAddr::V6(a) => SocketAddrV6::new(a, self.port, 0, self.scope).into(),
        }
    }
}

pub struct Discovery {
    v4: Option<UdpSocket>,
    v6: Option<UdpSocket>,
}

/// Only PCs on the same network may talk to us, never the internet.
pub fn is_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_link_local() || a.is_loopback(),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(m) => is_local(IpAddr::V4(m)),
            None => a.is_loopback() || (a.segments()[0] & 0xffc0) == 0xfe80 || (a.segments()[0] & 0xfe00) == 0xfc00,
        },
    }
}

fn socket(v6: bool) -> io::Result<UdpSocket> {
    let s = Socket::new(if v6 { Domain::IPV6 } else { Domain::IPV4 }, Type::DGRAM, Some(Protocol::UDP))?;
    if v6 {
        s.set_only_v6(true)?;
        s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())?;
    } else {
        s.set_broadcast(true)?;
        s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    }
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(s.into())
}

impl Discovery {
    pub fn open() -> io::Result<Discovery> {
        let v6 = socket(true);
        let v4 = socket(false);
        if let (Err(e), Err(_)) = (&v4, &v6) {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
        Ok(Discovery { v4: v4.ok(), v6: v6.ok() })
    }

    fn to(&self, msg: &[u8], ip: IpAddr, scope: u32) {
        let _ = match ip {
            IpAddr::V4(a) => self.v4.as_ref().map(|s| s.send_to(msg, (a, PORT))),
            IpAddr::V6(a) => self.v6.as_ref().map(|s| s.send_to(msg, SocketAddrV6::new(a, PORT, 0, scope))),
        };
    }

    /// Asks a PC we can't connect to (its firewall may be closed) to connect to us instead.
    pub fn call_me(&self, me: &Inner, r: &Route, token: &[u8; 16]) {
        self.to(&packet(me, CALL_ME, token), r.ip, r.scope);
    }

    pub fn say_goodbye(&self, me: &Inner) {
        self.announce(me, BYE);
    }

    fn announce(&self, me: &Inner, kind: u8) {
        let msg = packet(me, kind, &[]);
        for l in platform::links().iter().filter(|l| l.up) {
            for (ip, prefix) in &l.v4 {
                if *prefix < 31 && *prefix > 0 {
                    let all = u32::from(*ip) | (u32::MAX >> prefix);
                    self.to(&msg, IpAddr::V4(all.into()), 0);
                }
            }
            self.to(&msg, IpAddr::V6(GROUP), l.index);
        }
        // Straight to the PCs we already know. This also keeps the way back open when
        // only one of the two firewalls lets us in.
        let known: Vec<Route> = me.state.lock().unwrap().peers.values().flat_map(|p| p.routes.clone()).collect();
        for r in known {
            self.to(&msg, r.ip, r.scope);
        }
    }
}

fn packet(me: &Inner, kind: u8, extra: &[u8]) -> Vec<u8> {
    let name: String = me.config.lock().unwrap().name.chars().take(60).collect();
    let mut m = MAGIC.to_vec();
    m.push(kind);
    m.extend(me.tcp_port.to_be_bytes());
    m.extend(me.public);
    m.push(name.len() as u8);
    m.extend(name.as_bytes());
    m.extend(extra);
    m
}

struct Packet<'a> {
    kind: u8,
    port: u16,
    key: [u8; 32],
    name: String,
    extra: &'a [u8],
}

fn parse(m: &[u8]) -> Option<Packet<'_>> {
    let m = m.strip_prefix(MAGIC.as_slice())?;
    let (&kind, m) = m.split_first()?;
    let (port, m) = m.split_first_chunk::<2>()?;
    let (key, m) = m.split_first_chunk::<32>()?;
    let (&n, m) = m.split_first()?;
    if m.len() < n as usize {
        return None;
    }
    let (name, extra) = m.split_at(n as usize);
    let name = clean(std::str::from_utf8(name).ok()?);
    Some(Packet { kind, port: u16::from_be_bytes(*port), key: *key, name, extra })
}

/// Text from another PC that goes on screen: one line, no control or direction-changing characters.
pub fn clean(s: &str) -> String {
    let s: String = s
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c as u32, 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069))
        .take(120)
        .collect();
    if s.trim().is_empty() {
        "Unnamed".into()
    } else {
        s.trim().to_owned()
    }
}

fn on_packet(me: &Arc<Inner>, d: &Discovery, buf: &[u8], from: SocketAddr) {
    let Some(p) = parse(buf) else {
        // Same program, other version.
        if buf.len() > 40 && buf.starts_with(&MAGIC[..4]) && buf[4] != MAGIC[4] && is_local(from.ip()) {
            *me.other_version.lock().unwrap() = Some(Instant::now());
        }
        return;
    };
    if p.key == me.public || !is_local(from.ip()) {
        return;
    }
    let scope = if let SocketAddr::V6(a) = from { a.scope_id() } else { 0 };
    if p.kind == BYE {
        if let Some(gone) = me.state.lock().unwrap().peers.remove(&p.key) {
            log::write(format!("{} closed Patchcord", gone.name));
        }
        return;
    }
    let link = {
        let links = me.links.lock().unwrap();
        links
            .iter()
            .find(|l| match from.ip() {
                IpAddr::V6(_) => l.index == scope,
                IpAddr::V4(a) => l.v4.iter().any(|(ip, prefix)| {
                    let mask = u32::MAX.checked_shl(32 - *prefix as u32).unwrap_or(0);
                    u32::from(*ip) & mask == u32::from(a) & mask
                }),
            })
            .map(|l| (l.kind, l.speed))
            .unwrap_or((LinkKind::Other, 0))
    };
    let name = me.label(p.name);
    let route = Route { ip: from.ip(), scope, port: p.port, kind: link.0, speed: link.1, seen: Instant::now() };
    {
        let mut st = me.state.lock().unwrap();
        if st.peers.len() > 64 && !st.peers.contains_key(&p.key) {
            return;
        }
        if !st.peers.contains_key(&p.key) {
            log::write(format!("Found {} at {} ({:?}, {} Mbps)", name, route.ip, route.kind, route.speed / 1_000_000));
        }
        let peer = st.peers.entry(p.key).or_default();
        peer.name = name;
        peer.routes.retain(|r| (r.ip, r.scope) != (route.ip, route.scope));
        peer.routes.push(route.clone());
        // Cable first, then the fastest.
        peer.routes.sort_by_key(|r| std::cmp::Reverse((r.kind, r.speed, r.ip.is_ipv6())));
        peer.routes.truncate(8);
    }
    match p.kind {
        HELLO => d.to(&packet(me, REPLY, &[]), route.ip, route.scope),
        CALL_ME => {
            if let Ok(token) = <[u8; 16]>::try_from(p.extra) {
                let me = me.clone();
                thread::spawn(move || crate::receive::call_back(me, route, token));
            }
        }
        _ => {}
    }
}

pub fn start(me: Arc<Inner>) {
    for v6 in [false, true] {
        let me = me.clone();
        thread::spawn(move || {
            let d = &me.discovery;
            let Some(s) = (if v6 { &d.v6 } else { &d.v4 }) else { return };
            let mut buf = [0u8; 1500];
            while !me.quit.load(Ordering::Relaxed) {
                match s.recv_from(&mut buf) {
                    Ok((n, from)) => on_packet(&me, d, &buf[..n], from),
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                    // Windows reports "nobody listens there" from an earlier send here.
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
    }
    thread::spawn(move || {
        let mut joined: HashSet<u32> = HashSet::new();
        while !me.quit.load(Ordering::Relaxed) {
            let links = platform::links();
            let up: HashSet<u32> = links.iter().filter(|l| l.up).map(|l| l.index).collect();
            *me.links.lock().unwrap() = links;
            joined.retain(|i| up.contains(i));
            if let Some(s) = &me.discovery.v6 {
                for i in up {
                    if !joined.contains(&i) {
                        let _ = s.leave_multicast_v6(&GROUP, i);
                        if s.join_multicast_v6(&GROUP, i).is_ok() {
                            joined.insert(i);
                        }
                    }
                }
            }
            {
                let mut st = me.state.lock().unwrap();
                for p in st.peers.values_mut() {
                    p.routes.retain(|r| r.seen.elapsed() < Duration::from_secs(5));
                }
                st.peers.retain(|_, p| {
                    if p.routes.is_empty() {
                        log::write(format!("{} is no longer visible", p.name));
                    }
                    !p.routes.is_empty()
                });
            }
            me.forget_lost();
            me.discovery.announce(&me, HELLO);
            thread::sleep(Duration::from_secs(1));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_addresses() {
        for ok in ["192.168.50.1", "169.254.10.170", "10.0.0.1", "fe80::1", "fd00::1", "::ffff:192.168.1.1"] {
            assert!(is_local(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "2001:db8::1", "::ffff:8.8.8.8", "172.32.0.1"] {
            assert!(!is_local(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn junk_packets() {
        for m in [&b""[..], b"PCRD2", b"PCRD2\0\0\0", &[0xff; 200]] {
            assert!(parse(m).is_none());
        }
        let mut m = MAGIC.to_vec();
        m.extend([0; 35]);
        m.push(200); // says the name is longer than the packet
        m.extend(b"abc");
        assert!(parse(&m).is_none());
    }
}
