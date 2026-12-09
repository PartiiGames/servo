// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! mDNS names for ICE host candidates (Partii, webrtc-mdns, 2026-12-08), as Chrome does.
//!
//! A page must never see the player's LAN IP (Partii has kids on the platform). So a host candidate
//! goes to script as `<random uuid>.local`, never as its address: [`register`] makes a fresh name per
//! peer connection and address, and this process answers mDNS queries (RFC 6762, 224.0.0.251:5353)
//! for its own names while they're registered (dropping the [`Name`] unregisters it). The other side
//! of a LAN connection resolves the name with an mDNS query and connects directly, so two devices
//! on one network still talk without a relay.
//!
//! [`resolve`] is the other direction: a remote candidate with a `.local` name (Chrome's, Safari's
//! or ours) becomes an address for ICE. Names this process registered resolve in process.
//!
//! One responder per process: a UDP socket on 0.0.0.0:5353 shared with the system's responder
//! (SO_REUSEADDR, and SO_REUSEPORT on Unix, as Chrome binds it), joined to 224.0.0.251 on the
//! interface of each registered address. IPv4 only (the host candidates are IPv4: webrtc.rs). When
//! it can't start (5353 not bindable, no multicast), [`register`] returns None and the caller
//! publishes no host candidate at all (fail closed: webrtc.rs). PARTII_WEBRTC_MDNS=0 makes it
//! unavailable (the fail-closed path's test).
//!
//! No new crate: the DNS messages (one question or one A record each way) are written and read here.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use log::{debug, warn};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
/// TTL of our answers (RFC 6762 recommends 120 s for records with a host name).
const TTL: u32 = 120;
const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_ANY: u16 = 255;
const CLASS_IN: u16 = 1;

struct Mdns {
    sock: UdpSocket,
    /// Our names (lowercase, with ".local") and their addresses.
    names: Mutex<HashMap<String, IpAddr>>,
    /// Lookups waiting for an answer, by name.
    waiters: Mutex<HashMap<String, Vec<(u64, Sender<IpAddr>)>>>,
    /// Answers seen, by name: the address and when it expires.
    cache: Mutex<HashMap<String, (IpAddr, Instant)>>,
    /// Interfaces (by address) the group is joined on.
    joined: Mutex<HashSet<Ipv4Addr>>,
    /// Serializes "set the multicast interface, then send" on the shared socket.
    send_lock: Mutex<()>,
}

fn disabled() -> bool {
    std::env::var("PARTII_WEBRTC_MDNS").is_ok_and(|v| matches!(v.as_str(), "0" | "off" | "false"))
}

fn state() -> Option<&'static Mdns> {
    static S: OnceLock<Option<&'static Mdns>> = OnceLock::new();
    *S.get_or_init(|| {
        if disabled() {
            warn!("webrtc mdns: off (PARTII_WEBRTC_MDNS=0): no host candidates are published");
            return None;
        }
        match start() {
            Ok(m) => Some(m),
            Err(e) => {
                warn!("webrtc mdns: no responder ({e}): no host candidates are published");
                None
            },
        }
    })
}

fn start() -> std::io::Result<&'static Mdns> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    s.set_multicast_loop_v4(true)?;
    s.set_multicast_ttl_v4(255)?;
    let sock: UdpSocket = s.into();
    // The default interface's membership; each registered address's interface is joined too.
    let mut joined = HashSet::new();
    match sock.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED) {
        Ok(()) => {
            joined.insert(Ipv4Addr::UNSPECIFIED);
        },
        Err(e) => debug!("webrtc mdns: join on the default interface: {e}"),
    }
    let reader = sock.try_clone()?;
    let m: &'static Mdns = Box::leak(Box::new(Mdns {
        sock,
        names: Mutex::new(HashMap::new()),
        waiters: Mutex::new(HashMap::new()),
        cache: Mutex::new(HashMap::new()),
        joined: Mutex::new(joined),
        send_lock: Mutex::new(()),
    }));
    thread::Builder::new()
        .name("PartiiMdns".to_owned())
        .spawn(move || m.read_loop(reader))?;
    Ok(m)
}

/// A registered name: answered while this lives.
#[derive(Debug)]
pub struct Name {
    name: String,
}

impl Name {
    pub fn as_str(&self) -> &str {
        &self.name
    }
}

impl Drop for Name {
    fn drop(&mut self) {
        if let Some(m) = state() {
            m.names.lock().unwrap().remove(&self.name);
        }
    }
}

/// A fresh random name for `ip` (`<uuid v4>.local`: from nothing about the address or the machine),
/// answered until the [`Name`] is dropped. None when there's no responder or the address is not
/// IPv4: the caller must then publish no host candidate for it.
pub fn register(ip: IpAddr) -> Option<Name> {
    let IpAddr::V4(v4) = ip else {
        return None;
    };
    let m = state()?;
    // The group on this address's interface (loopback included: a second process on this
    // machine asks over the loopback copy of the multicast).
    {
        let mut j = m.joined.lock().unwrap();
        if !j.contains(&v4) {
            match m.sock.join_multicast_v4(&GROUP, &v4) {
                Ok(()) => {
                    j.insert(v4);
                },
                // Already a member through the default interface: fine.
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    j.insert(v4);
                },
                Err(e) => {
                    debug!("webrtc mdns: join on {v4}: {e}");
                    if j.is_empty() {
                        return None;
                    }
                },
            }
        }
    }
    let name = format!("{}.local", uuid::Uuid::new_v4());
    m.names.lock().unwrap().insert(name.clone(), ip);
    Some(Name { name })
}

/// Is `host` an mDNS name (one label under `.local`)?
pub fn is_mdns_name(host: &str) -> bool {
    let h = host.trim_end_matches('.');
    let Some(label) = h
        .len()
        .checked_sub(6)
        .filter(|&n| n > 0 && h.is_char_boundary(n) && h[n..].eq_ignore_ascii_case(".local"))
        .map(|n| &h[..n])
    else {
        return false;
    };
    label.len() <= 63 &&
        !label.contains('.') &&
        label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The address of a `.local` name: ours (in process), a cached answer, or an mDNS query (sent
/// again after 250 ms and 1 s) answered within `timeout`. Blocking: call it off the peer thread.
pub fn resolve(host: &str, timeout: Duration) -> Option<IpAddr> {
    if !is_mdns_name(host) {
        return None;
    }
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    let m = state()?;
    if let Some(ip) = m.names.lock().unwrap().get(&name) {
        return Some(*ip);
    }
    if let Some((ip, until)) = m.cache.lock().unwrap().get(&name) &&
        *until > Instant::now()
    {
        return Some(*ip);
    }
    static NEXT_WAITER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let me = NEXT_WAITER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    m.waiters
        .lock()
        .unwrap()
        .entry(name.clone())
        .or_default()
        .push((me, tx));
    let start = Instant::now();
    let deadline = start + timeout;
    let query = query_message(&name);
    // Sent at once, again after 250 ms and at 1 s (multicast is lossy).
    let sends = [0u64, 250, 1000].map(Duration::from_millis);
    let mut sent = 0;
    let found = loop {
        let now = Instant::now();
        if now >= deadline {
            break None;
        }
        while sent < sends.len() && now >= start + sends[sent] {
            m.send_multicast(&query);
            sent += 1;
        }
        let until = sends.get(sent).map_or(deadline, |d| (start + *d).min(deadline));
        match rx.recv_timeout(until.saturating_duration_since(now).max(Duration::from_millis(1))) {
            Ok(ip) => break Some(ip),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    };
    // Our waiter goes (a late answer still fills the cache).
    let mut w = m.waiters.lock().unwrap();
    if let Some(v) = w.get_mut(&name) {
        v.retain(|(id, _)| *id != me);
        if v.is_empty() {
            w.remove(&name);
        }
    }
    drop(w);
    if found.is_none() {
        debug!("webrtc mdns: {name} not answered in {timeout:?}");
    }
    found
}

impl Mdns {
    /// Send to 224.0.0.251:5353 on every joined interface (the default one once).
    fn send_multicast(&self, msg: &[u8]) {
        let _g = self.send_lock.lock().unwrap();
        let ifaces: Vec<Ipv4Addr> = self.joined.lock().unwrap().iter().copied().collect();
        let to = SocketAddrV4::new(GROUP, PORT);
        for i in ifaces {
            if let Err(e) = socket2::SockRef::from(&self.sock).set_multicast_if_v4(&i) {
                debug!("webrtc mdns: multicast interface {i}: {e}");
                continue;
            }
            if let Err(e) = self.sock.send_to(msg, to) {
                debug!("webrtc mdns: send on {i}: {e}");
            }
        }
    }

    fn read_loop(&self, sock: UdpSocket) {
        let mut buf = vec![0u8; 9000];
        loop {
            let (n, from) = match sock.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) => {
                    debug!("webrtc mdns: recv: {e}");
                    thread::sleep(Duration::from_millis(50));
                    continue;
                },
            };
            let Some(msg) = parse(&buf[..n]) else {
                continue;
            };
            if msg.response {
                self.on_answers(&msg.answers);
            } else {
                self.on_query(&msg, &buf[..n], from);
            }
        }
    }

    fn on_answers(&self, answers: &[(String, IpAddr, u32)]) {
        for (name, ip, ttl) in answers {
            // A goodbye (TTL 0) removes; anything else is kept (at most TTL, capped at 2 min).
            let mut cache = self.cache.lock().unwrap();
            if *ttl == 0 {
                cache.remove(name);
                continue;
            }
            let ttl = Duration::from_secs(u64::from((*ttl).min(TTL)));
            cache.insert(name.clone(), (*ip, Instant::now() + ttl));
            drop(cache);
            if let Some(v) = self.waiters.lock().unwrap().remove(name) {
                for (_, s) in v {
                    let _ = s.send(*ip);
                }
            }
        }
    }

    fn on_query(&self, msg: &Message, raw: &[u8], from: SocketAddr) {
        for q in &msg.questions {
            if !matches!(q.qtype, TYPE_A | TYPE_ANY) {
                continue;
            }
            let Some(IpAddr::V4(ip)) = self.names.lock().unwrap().get(&q.name).copied() else {
                continue;
            };
            // A legacy unicast query (source port not 5353, RFC 6762 6.7): a unicast answer that
            // echoes the id and the question. Otherwise a multicast answer, from the name's interface.
            if from.port() != PORT {
                let r = answer_message(msg.id, Some(raw), &q.name, ip, 10);
                let _ = self.sock.send_to(&r, from);
                continue;
            }
            let r = answer_message(0, None, &q.name, ip, TTL);
            let _g = self.send_lock.lock().unwrap();
            let iface = if self.joined.lock().unwrap().contains(&ip) {
                ip
            } else {
                Ipv4Addr::UNSPECIFIED
            };
            let _ = socket2::SockRef::from(&self.sock).set_multicast_if_v4(&iface);
            let _ = self.sock.send_to(&r, SocketAddrV4::new(GROUP, PORT));
            // A QU question (top bit of the class) also gets a direct answer.
            if q.unicast_response {
                let _ = self.sock.send_to(&r, from);
            }
        }
    }
}

// ---------- DNS messages ----------

struct Question {
    name: String,
    qtype: u16,
    unicast_response: bool,
}

struct Message {
    id: u16,
    response: bool,
    questions: Vec<Question>,
    /// A records in the answer and additional sections: name, address, TTL.
    answers: Vec<(String, IpAddr, u32)>,
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        let l = &label.as_bytes()[..label.len().min(63)];
        out.push(l.len() as u8);
        out.extend_from_slice(l);
    }
    out.push(0);
}

/// One QM question for `name`, type A, class IN.
fn query_message(name: &str) -> Vec<u8> {
    let mut m = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    put_name(&mut m, name);
    m.extend_from_slice(&TYPE_A.to_be_bytes());
    m.extend_from_slice(&CLASS_IN.to_be_bytes());
    m
}

/// An authoritative answer with one A record (class IN, cache-flush set unless a legacy unicast
/// answer, which also echoes the query's question section).
fn answer_message(id: u16, query: Option<&[u8]>, name: &str, ip: Ipv4Addr, ttl: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(64);
    m.extend_from_slice(&id.to_be_bytes());
    m.extend_from_slice(&0x8400u16.to_be_bytes());
    let qd = u16::from(query.is_some());
    m.extend_from_slice(&qd.to_be_bytes());
    m.extend_from_slice(&1u16.to_be_bytes());
    m.extend_from_slice(&[0, 0, 0, 0]);
    if query.is_some() {
        put_name(&mut m, name);
        m.extend_from_slice(&TYPE_A.to_be_bytes());
        m.extend_from_slice(&CLASS_IN.to_be_bytes());
    }
    put_name(&mut m, name);
    m.extend_from_slice(&TYPE_A.to_be_bytes());
    let class = if query.is_some() { CLASS_IN } else { CLASS_IN | 0x8000 };
    m.extend_from_slice(&class.to_be_bytes());
    m.extend_from_slice(&ttl.to_be_bytes());
    m.extend_from_slice(&4u16.to_be_bytes());
    m.extend_from_slice(&ip.octets());
    m
}

/// A name at `pos` (with compression pointers); the position after it.
fn read_name(b: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = vec![];
    let mut end = None;
    let mut hops = 0;
    loop {
        let len = *b.get(pos)? as usize;
        if len == 0 {
            end.get_or_insert(pos + 1);
            break;
        }
        if len & 0xC0 == 0xC0 {
            let p = ((len & 0x3F) << 8) | *b.get(pos + 1)? as usize;
            end.get_or_insert(pos + 2);
            hops += 1;
            if hops > 16 || p >= b.len() {
                return None;
            }
            pos = p;
            continue;
        }
        if len > 63 {
            return None;
        }
        let l = b.get(pos + 1..pos + 1 + len)?;
        labels.push(String::from_utf8_lossy(l).to_ascii_lowercase());
        pos += 1 + len;
        if labels.len() > 32 {
            return None;
        }
    }
    Some((labels.join("."), end?))
}

fn u16_at(b: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]))
}

fn parse(b: &[u8]) -> Option<Message> {
    let id = u16_at(b, 0)?;
    let flags = u16_at(b, 2)?;
    let (qd, an, ns, ar) = (u16_at(b, 4)?, u16_at(b, 6)?, u16_at(b, 8)?, u16_at(b, 10)?);
    // Opcode must be a standard query; no truncated-message continuation handling (one name each).
    if (flags >> 11) & 0xF != 0 {
        return None;
    }
    let mut pos = 12;
    let mut questions = vec![];
    for _ in 0..qd {
        let (name, p) = read_name(b, pos)?;
        let qtype = u16_at(b, p)?;
        let qclass = u16_at(b, p + 2)?;
        pos = p + 4;
        questions.push(Question {
            name,
            qtype,
            unicast_response: qclass & 0x8000 != 0,
        });
    }
    let mut answers = vec![];
    for i in 0..(u32::from(an) + u32::from(ns) + u32::from(ar)) {
        let (name, p) = read_name(b, pos)?;
        let rtype = u16_at(b, p)?;
        let class = u16_at(b, p + 2)? & 0x7FFF;
        let ttl = u32::from_be_bytes(b.get(p + 4..p + 8)?.try_into().ok()?);
        let rdlen = u16_at(b, p + 8)? as usize;
        let rdata = b.get(p + 10..p + 10 + rdlen)?;
        pos = p + 10 + rdlen;
        // Authority records are a probe's, not answers.
        let in_authority = i >= u32::from(an) && i < u32::from(an) + u32::from(ns);
        if in_authority || class != CLASS_IN {
            continue;
        }
        if rtype == TYPE_A && rdlen == 4 {
            answers.push((name, IpAddr::V4(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3])), ttl));
        } else if rtype == TYPE_AAAA && rdlen == 16 {
            let o: [u8; 16] = rdata.try_into().ok()?;
            answers.push((name, IpAddr::V6(o.into()), ttl));
        }
    }
    Some(Message {
        id,
        response: flags & 0x8000 != 0,
        questions,
        answers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_mdns_name("0a1b2c3d-1111-4222-8333-444455556666.local"));
        assert!(is_mdns_name("Foo.LOCAL."));
        assert!(!is_mdns_name(".local"));
        assert!(!is_mdns_name("a.b.local"));
        assert!(!is_mdns_name("192.168.1.2"));
        assert!(!is_mdns_name("example.com"));
    }

    #[test]
    fn query_and_answer_round_trip() {
        let n = "0a1b2c3d-1111-4222-8333-444455556666.local";
        let q = parse(&query_message(n)).unwrap();
        assert!(!q.response);
        assert_eq!(q.questions.len(), 1);
        assert_eq!(q.questions[0].name, n);
        assert_eq!(q.questions[0].qtype, TYPE_A);
        let ip = Ipv4Addr::new(10, 1, 2, 3);
        let a = parse(&answer_message(0, None, n, ip, TTL)).unwrap();
        assert!(a.response);
        assert_eq!(a.answers, vec![(n.to_owned(), IpAddr::V4(ip), TTL)]);
        // The legacy unicast answer echoes id and question.
        let raw = query_message(n);
        let a = parse(&answer_message(0x1234, Some(&raw), n, ip, 10)).unwrap();
        assert_eq!(a.id, 0x1234);
        assert_eq!(a.questions.len(), 1);
        assert_eq!(a.answers[0].1, IpAddr::V4(ip));
    }

    #[test]
    fn compressed_names() {
        // Header (response, 1 answer), then "abc.local" at 12, and an answer whose name points at it.
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let mut rec = vec![];
        put_name(&mut rec, "abc.local");
        m.extend_from_slice(&rec);
        // That was laid out as an answer name directly; build a second message with a pointer.
        m.extend_from_slice(&[0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 9]);
        let a = parse(&m).unwrap();
        assert_eq!(a.answers, vec![("abc.local".into(), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)), 120)]);
        let mut p = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        p.extend_from_slice(&rec);
        p.extend_from_slice(&[0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 9]);
        p.extend_from_slice(&[0xC0, 12, 0, 1, 0x80, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 10]);
        let a = parse(&p).unwrap();
        assert_eq!(a.answers[1], ("abc.local".into(), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), 60));
        // A pointer loop fails instead of spinning.
        let l = [0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0xC0, 12];
        assert!(parse(&l).is_none());
    }
}
