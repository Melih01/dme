//! Transport abstraction and two implementations: a deterministic network simulator for
//! tests and plain UDP for development.

use sim_math::Rng;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Debug;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::rc::Rc;

/// Unreliable, unordered datagram transport. Anything that needs reliability (such as state
/// transfer) is handled at the protocol level.
pub trait Transport {
    type Addr: Copy + Eq + Debug;

    fn send(&mut self, to: Self::Addr, data: &[u8]);

    /// Returns a pending packet if there is one; never blocks.
    fn recv(&mut self) -> Option<(Self::Addr, Vec<u8>)>;
}

// ---------------------------------------------------------------------------
// Network simulator
// ---------------------------------------------------------------------------

/// Conditions of a one-way link.
#[derive(Copy, Clone, Debug)]
pub struct LinkConditions {
    pub latency_ms: u64,
    pub jitter_ms: u64,
    /// Loss probability, per mille.
    pub loss_permille: u32,
    /// Duplicate delivery probability, per mille.
    pub duplicate_permille: u32,
}

impl LinkConditions {
    pub const PERFECT: LinkConditions =
        LinkConditions { latency_ms: 0, jitter_ms: 0, loss_permille: 0, duplicate_permille: 0 };

    pub fn new(latency_ms: u64, jitter_ms: u64, loss_permille: u32) -> Self {
        LinkConditions { latency_ms, jitter_ms, loss_permille, duplicate_permille: 0 }
    }
}

struct Packet {
    at: u64,
    seq: u64,
    from: u32,
    to: u32,
    data: Vec<u8>,
}

struct Hub {
    now: u64,
    seq: u64,
    rng: Rng,
    queue: Vec<Packet>,
    /// Conditions applied to packets an endpoint sends and receives.
    conditions: HashMap<u32, LinkConditions>,
    /// Disconnected endpoints: packets they send and packets sent to them are dropped.
    cut: HashMap<u32, bool>,
    next_id: u32,
    pub sent_packets: u64,
    pub sent_bytes: u64,
    pub dropped: u64,
}

/// A seeded (reproducible) network running on virtual time.
#[derive(Clone)]
pub struct MemoryNet(Rc<RefCell<Hub>>);

pub struct MemEndpoint {
    hub: Rc<RefCell<Hub>>,
    id: u32,
}

impl MemoryNet {
    pub fn new(seed: u64) -> Self {
        MemoryNet(Rc::new(RefCell::new(Hub {
            now: 0,
            seq: 0,
            rng: Rng::new(seed, 11),
            queue: Vec::new(),
            conditions: HashMap::new(),
            cut: HashMap::new(),
            next_id: 1,
            sent_packets: 0,
            sent_bytes: 0,
            dropped: 0,
        })))
    }

    /// Opens a new endpoint. The conditions apply in both directions between this endpoint and its peer.
    pub fn endpoint(&self, conditions: LinkConditions) -> MemEndpoint {
        let mut h = self.0.borrow_mut();
        let id = h.next_id;
        h.next_id += 1;
        h.conditions.insert(id, conditions);
        MemEndpoint { hub: self.0.clone(), id }
    }

    pub fn set_time(&self, now_ms: u64) {
        self.0.borrow_mut().now = now_ms;
    }

    pub fn set_conditions(&self, endpoint: u32, conditions: LinkConditions) {
        self.0.borrow_mut().conditions.insert(endpoint, conditions);
    }

    /// Cuts or restores an endpoint's network connection.
    pub fn set_cut(&self, endpoint: u32, cut: bool) {
        self.0.borrow_mut().cut.insert(endpoint, cut);
    }

    /// `(packets sent, bytes sent, packets dropped)`.
    pub fn totals(&self) -> (u64, u64, u64) {
        let h = self.0.borrow();
        (h.sent_packets, h.sent_bytes, h.dropped)
    }
}

impl MemEndpoint {
    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Transport for MemEndpoint {
    type Addr = u32;

    fn send(&mut self, to: u32, data: &[u8]) {
        let mut h = self.hub.borrow_mut();
        h.sent_packets += 1;
        h.sent_bytes += data.len() as u64;
        if h.cut.get(&self.id).copied().unwrap_or(false) || h.cut.get(&to).copied().unwrap_or(false) {
            h.dropped += 1;
            return;
        }
        // The path is the sum of both endpoints' conditions (client link + server link).
        let a = h.conditions.get(&self.id).copied().unwrap_or(LinkConditions::PERFECT);
        let b = h.conditions.get(&to).copied().unwrap_or(LinkConditions::PERFECT);
        let loss = a.loss_permille + b.loss_permille;
        if h.rng.below(1000) < loss {
            h.dropped += 1;
            return;
        }
        let copies = if h.rng.below(1000) < a.duplicate_permille + b.duplicate_permille { 2 } else { 1 };
        for _ in 0..copies {
            let jitter = a.jitter_ms + b.jitter_ms;
            let delay = a.latency_ms + b.latency_ms + h.rng.below(jitter as u32 + 1) as u64;
            let (at, seq) = (h.now + delay, h.seq);
            h.seq += 1;
            h.queue.push(Packet { at, seq, from: self.id, to, data: data.to_vec() });
        }
    }

    fn recv(&mut self) -> Option<(u32, Vec<u8>)> {
        let mut h = self.hub.borrow_mut();
        let now = h.now;
        // The oldest packet that is due for delivery; ties are broken by send order.
        let best = h
            .queue
            .iter()
            .enumerate()
            .filter(|(_, p)| p.to == self.id && p.at <= now)
            .min_by_key(|(_, p)| (p.at, p.seq))
            .map(|(i, _)| i)?;
        let p = h.queue.swap_remove(best);
        Some((p.from, p.data))
    }
}

// ---------------------------------------------------------------------------
// UDP
// ---------------------------------------------------------------------------

/// Plain, unencrypted UDP. For development and local testing only.
pub struct UdpTransport {
    socket: UdpSocket,
    buf: Vec<u8>,
}

impl UdpTransport {
    pub fn bind(addr: impl ToSocketAddrs) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        Ok(UdpTransport { socket, buf: vec![0u8; 2048] })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

impl Transport for UdpTransport {
    type Addr = SocketAddr;

    fn send(&mut self, to: SocketAddr, data: &[u8]) {
        // A send error over UDP is equivalent to packet loss, which the protocol already tolerates.
        let _ = self.socket.send_to(data, to);
    }

    fn recv(&mut self) -> Option<(SocketAddr, Vec<u8>)> {
        loop {
            match self.socket.recv_from(&mut self.buf) {
                Ok((n, from)) => return Some((from, self.buf[..n].to_vec())),
                // Windows reports the ICMP reply as an error when the peer is closed; ignore it.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_and_order() {
        let net = MemoryNet::new(1);
        let mut a = net.endpoint(LinkConditions::new(30, 0, 0));
        let mut b = net.endpoint(LinkConditions::new(20, 0, 0));
        a.send(b.id(), b"one");
        a.send(b.id(), b"two");
        net.set_time(49);
        assert!(b.recv().is_none());
        net.set_time(50);
        assert_eq!(b.recv().unwrap(), (a.id(), b"one".to_vec()));
        assert_eq!(b.recv().unwrap().1, b"two".to_vec());
        assert!(b.recv().is_none());
        assert!(a.recv().is_none());
    }

    #[test]
    fn loss_cut_and_determinism() {
        let run = |seed| {
            let net = MemoryNet::new(seed);
            let mut a = net.endpoint(LinkConditions::new(5, 10, 300));
            let mut b = net.endpoint(LinkConditions::PERFECT);
            let mut got = Vec::new();
            for t in 0..500u64 {
                net.set_time(t);
                a.send(b.id(), &(t as u32).to_le_bytes());
                while let Some((_, d)) = b.recv() {
                    got.push(u32::from_le_bytes(d.try_into().unwrap()));
                }
            }
            got
        };
        let x = run(9);
        assert_eq!(x, run(9), "the same seed must give the same result");
        assert_ne!(x, run(10));
        assert!(x.len() > 250 && x.len() < 450, "loss rate far from expected: {}", x.len());
        assert!(x.windows(2).any(|w| w[0] > w[1]), "jitter never reordered packets");

        let net = MemoryNet::new(1);
        let mut a = net.endpoint(LinkConditions::PERFECT);
        let mut b = net.endpoint(LinkConditions::PERFECT);
        net.set_cut(b.id(), true);
        a.send(b.id(), b"x");
        b.send(a.id(), b"y");
        assert!(a.recv().is_none() && b.recv().is_none());
        net.set_cut(b.id(), false);
        a.send(b.id(), b"x");
        assert!(b.recv().is_some());
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn udp_loopback() {
        let mut a = UdpTransport::bind("127.0.0.1:0").unwrap();
        let mut b = UdpTransport::bind("127.0.0.1:0").unwrap();
        let to = b.local_addr().unwrap();
        a.send(to, b"ping");
        let mut got = None;
        for _ in 0..200 {
            if let Some(p) = b.recv() {
                got = Some(p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (from, data) = got.expect("UDP packet did not arrive");
        assert_eq!(data, b"ping");
        assert_eq!(from, a.local_addr().unwrap());
    }
}
