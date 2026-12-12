//! Match hosts on other machines: the lobby hands matches to a fleet of match servers.
//!
//! In a single-machine deployment the lobby opens every match as a thread of its own process. With
//! a cluster the lobby (one machine, next to the accounts database) only does matchmaking, and
//! matches run on any number of **match hosts**:
//!
//! 1. **Registration.** A match host connects to the lobby's control port over TCP
//!    (`ClusterClient`), so the lobby needs no list of hosts: starting a host is enough to add it.
//!    It announces its name, public address, UDP port range, capacity and the matches it is still
//!    running (after a lobby restart).
//! 2. **Authentication.** Both sides hold the game's server identity (`srv.key.der`); it has to be
//!    on every match host anyway because clients pin a single certificate. A cluster key is derived
//!    from it ([`cluster_key`]); the lobby proves knowledge of it on a fresh challenge, and every
//!    frame after the handshake carries a keyed MAC over a per-connection session key and a sequence
//!    number. A machine without the key cannot register or inject commands, and recorded frames
//!    cannot be replayed. Frames are not encrypted: they carry match numbers, ports, load figures
//!    and finished results (which are signed anyway); seeds and session secrets are generated on the
//!    match host and never cross the link. Still, keep the control port closed to everyone except
//!    the match hosts (firewall, private network or WireGuard).
//! 3. **Heartbeat.** Every [`HEARTBEAT_MS`] the host reports its open matches, capacity, CPU load
//!    and whether it is draining. A host not heard from for [`HOST_TIMEOUT_MS`] is dropped: it gets
//!    no new matches and the lobby releases the players of its matches.
//! 4. **Placement.** The matchmaker picks the least loaded host that is not draining and has room
//!    ([`ClusterServer::pick_host`]) and sends `OPEN`. The host opens the match on a free port of its
//!    range and answers `OPENED` with the port; only then do the players get their tickets, pointing
//!    at that host. The host verifies the tickets itself (the ticket key is derived from the same
//!    identity, see `lobby::ticket_key`).
//! 5. **Results.** When a match ends the host sends its report (result and replay) back; the lobby
//!    stores and forwards it exactly like a local match. Reports of matches that end while the lobby
//!    is unreachable are kept and sent after reconnecting, so restarting the lobby loses no results
//!    and does not stop running matches.
//! 6. **Draining.** A draining host takes no new matches; once its matches have ended it can be
//!    stopped or updated without dropping anybody.

use sim_core::{Game, SessionConfig};
use sim_math::Rng;
use sim_net::host::{spawn_match, spawn_match_on, MatchHandle, MatchLimits, MatchReport};
use sim_net::server::ServerStats;
use sim_net::{Auth, MatchResult, NetServer, ServerConfig, UdpTransport};
use sim_quic::{Identity, QuicServer};
use std::marker::PhantomData;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// How often a match host reports its load.
pub const HEARTBEAT_MS: u64 = 2000;
/// A host not heard from for this long is considered gone.
pub const HOST_TIMEOUT_MS: u64 = 10_000;
/// A match the host has not confirmed within this time is abandoned (players queue again).
pub const OPEN_TIMEOUT_MS: u64 = 5000;
/// The handshake must complete within this time.
const HANDSHAKE_TIMEOUT_MS: u64 = 5000;
/// Largest frame accepted (a long match's replay fits easily).
const MAX_FRAME: usize = 64 << 20;
const MAC_LEN: usize = 32;
const MAGIC: &[u8; 6] = b"DMEC/1";

// Frame kinds.
const HELLO: u8 = 1;
const CHALLENGE: u8 = 2;
const REGISTER: u8 = 3;
const HEARTBEAT: u8 = 4;
const OPEN: u8 = 5;
const OPENED: u8 = 6;
const FAILED: u8 = 7;
const FINISHED: u8 = 8;
/// Lobby's answer to a heartbeat, so a host notices a dead lobby.
const ALIVE: u8 = 9;

/// Key that authenticates lobby and match hosts to each other, derived from the server identity's
/// private key (the same secret every machine of one game already holds).
pub fn cluster_key(identity_key: &[u8]) -> [u8; 32] {
    blake3::derive_key("sim platform cluster key v1", identity_key)
}

/// A match the lobby asks a host to open. Seed and session secrets are chosen by the host.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct OpenRequest {
    pub match_id: u64,
    pub players: u8,
    pub checksum_interval: u32,
    pub timeout_ms: u64,
    pub max_seconds: u64,
    pub empty_timeout_ms: u64,
    pub start_timeout_ms: u64,
}

/// What a match host announces when it registers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostInfo {
    pub name: String,
    /// Address players connect to; unspecified = the address the host connected from.
    pub public_ip: IpAddr,
    pub first_port: u16,
    pub last_port: u16,
    /// Most matches the host accepts at once.
    pub capacity: u16,
}

/// Load figures from the latest heartbeat.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct HostLoad {
    pub running: u16,
    /// Process CPU use in tenths of a percent of one core (0 if unknown).
    pub cpu_permille: u32,
    pub draining: bool,
}

/// One registered host, as the status page shows it.
#[derive(Clone, Debug)]
pub struct HostStatus {
    pub id: u64,
    pub info: HostInfo,
    pub load: HostLoad,
    /// Matches the lobby placed there that are still running.
    pub matches: usize,
    pub last_heard_ms: u64,
}

/// What happened in the cluster since the last poll (lobby side).
#[derive(Debug)]
pub enum ClusterEvent {
    Opened { match_id: u64, addr: SocketAddr },
    Failed { match_id: u64 },
    Finished { match_id: u64, report: Box<MatchReport> },
    /// The host went away; these matches (placed or still opening there) are lost.
    Lost { match_ids: Vec<u64> },
}

// ---------------------------------------------------------------------------------------------
// Encoding

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u128(&mut self, v: u128) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
        self
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn u128(&mut self) -> Option<u128> {
        Some(u128::from_le_bytes(self.take(16)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
    fn end(&self) -> bool {
        self.0.is_empty()
    }
}

fn encode_open(r: &OpenRequest) -> Vec<u8> {
    let mut w = Writer::default();
    w.u64(r.match_id)
        .u8(r.players)
        .u32(r.checksum_interval)
        .u64(r.timeout_ms)
        .u64(r.max_seconds)
        .u64(r.empty_timeout_ms)
        .u64(r.start_timeout_ms);
    w.0
}

fn decode_open(body: &[u8]) -> Option<OpenRequest> {
    let mut r = Reader(body);
    let open = OpenRequest {
        match_id: r.u64()?,
        players: r.u8()?,
        checksum_interval: r.u32()?,
        timeout_ms: r.u64()?,
        max_seconds: r.u64()?,
        empty_timeout_ms: r.u64()?,
        start_timeout_ms: r.u64()?,
    };
    r.end().then_some(open)
}

fn encode_ip(w: &mut Writer, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            w.u8(4);
            w.0.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            w.u8(6);
            w.0.extend_from_slice(&v6.octets());
        }
    }
}

fn decode_ip(r: &mut Reader) -> Option<IpAddr> {
    match r.u8()? {
        4 => Some(IpAddr::from(<[u8; 4]>::try_from(r.take(4)?).ok()?)),
        6 => Some(IpAddr::from(<[u8; 16]>::try_from(r.take(16)?).ok()?)),
        _ => None,
    }
}

fn encode_register(info: &HostInfo, running: &[u64]) -> Vec<u8> {
    let mut w = Writer::default();
    w.bytes(info.name.as_bytes());
    encode_ip(&mut w, info.public_ip);
    w.u16(info.first_port).u16(info.last_port).u16(info.capacity).u32(running.len() as u32);
    for id in running {
        w.u64(*id);
    }
    w.0
}

fn decode_register(body: &[u8]) -> Option<(HostInfo, Vec<u64>)> {
    let mut r = Reader(body);
    let name = r.string()?;
    if name.len() > 64 {
        return None;
    }
    let public_ip = decode_ip(&mut r)?;
    let info = HostInfo { name, public_ip, first_port: r.u16()?, last_port: r.u16()?, capacity: r.u16()? };
    let n = r.u32()? as usize;
    if n > 65_536 {
        return None;
    }
    let running = (0..n).map(|_| r.u64()).collect::<Option<Vec<_>>>()?;
    r.end().then_some((info, running))
}

fn encode_load(load: &HostLoad) -> Vec<u8> {
    let mut w = Writer::default();
    w.u16(load.running).u32(load.cpu_permille).u8(load.draining as u8);
    w.0
}

fn decode_load(body: &[u8]) -> Option<HostLoad> {
    let mut r = Reader(body);
    let load = HostLoad { running: r.u16()?, cpu_permille: r.u32()?, draining: r.u8()? != 0 };
    r.end().then_some(load)
}

/// Encodes a finished match's report (everything the lobby logs, stores and forwards).
pub fn encode_report(match_id: u64, r: &MatchReport) -> Vec<u8> {
    let mut w = Writer::default();
    let s = &r.stats;
    w.u64(match_id).u32(r.ticks).u128(r.final_hash).u64(r.missed_inputs);
    w.u64(s.packets_in)
        .u64(s.packets_bad)
        .u64(s.inputs_accepted)
        .u64(s.inputs_stale)
        .u32(s.snapshots_sent)
        .u32(s.timeouts)
        .u32(s.reconnects)
        .u32(s.auth_rejected)
        .u64(s.rate_limited)
        .u64(s.oversized)
        .u64(s.inputs_invalid)
        .u32(s.desync_reports);
    w.bytes(&r.replay).u64(r.tick_p99_us).u64(r.tick_max_us);
    match &r.result {
        Some(res) => {
            w.u8(1).u64(res.match_id).u32(res.tick).u128(res.final_hash).u32(res.players.len() as u32);
            for (id, score) in &res.players {
                w.u64(*id).u64(*score as u64);
            }
        }
        None => {
            w.u8(0);
        }
    }
    match &r.result_json {
        Some(json) => w.u8(1).bytes(json.as_bytes()),
        None => w.u8(0),
    };
    w.0
}

/// Decodes [`encode_report`]; returns the match number and the report.
pub fn decode_report(body: &[u8]) -> Option<(u64, MatchReport)> {
    let mut r = Reader(body);
    let match_id = r.u64()?;
    let ticks = r.u32()?;
    let final_hash = r.u128()?;
    let missed_inputs = r.u64()?;
    let stats = ServerStats {
        packets_in: r.u64()?,
        packets_bad: r.u64()?,
        inputs_accepted: r.u64()?,
        inputs_stale: r.u64()?,
        snapshots_sent: r.u32()?,
        timeouts: r.u32()?,
        reconnects: r.u32()?,
        auth_rejected: r.u32()?,
        rate_limited: r.u64()?,
        oversized: r.u64()?,
        inputs_invalid: r.u64()?,
        desync_reports: r.u32()?,
    };
    let replay = r.bytes()?.to_vec();
    let tick_p99_us = r.u64()?;
    let tick_max_us = r.u64()?;
    let result = match r.u8()? {
        0 => None,
        1 => {
            let (id, tick, hash, n) = (r.u64()?, r.u32()?, r.u128()?, r.u32()? as usize);
            if n > 255 {
                return None;
            }
            let players = (0..n).map(|_| Some((r.u64()?, r.i64()?))).collect::<Option<Vec<_>>>()?;
            Some(MatchResult { match_id: id, tick, final_hash: hash, players })
        }
        _ => return None,
    };
    let result_json = match r.u8()? {
        0 => None,
        1 => Some(r.string()?),
        _ => return None,
    };
    r.end().then_some((
        match_id,
        MatchReport { ticks, final_hash, missed_inputs, stats, replay, tick_p99_us, tick_max_us, result, result_json },
    ))
}

/// Report of a match that never ran or was lost with its host: frees its players, carries no result.
pub fn empty_report() -> MatchReport {
    MatchReport {
        ticks: 0,
        final_hash: 0,
        missed_inputs: 0,
        stats: ServerStats::default(),
        replay: Vec::new(),
        tick_p99_us: 0,
        tick_max_us: 0,
        result: None,
        result_json: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Framing: [u32 length][u8 kind][body][32-byte MAC]. Before the session key exists the MAC field is
// zero; afterwards it is blake3(session key, direction || sequence || kind || body).

fn nonce(salt: &[u8]) -> [u8; 32] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = blake3::Hasher::new();
    h.update(b"dme cluster nonce");
    h.update(salt);
    h.update(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    h.update(&nanos.to_le_bytes());
    *h.finalize().as_bytes()
}

fn lobby_proof(key: &[u8; 32], host_nonce: &[u8; 32], lobby_nonce: &[u8; 32]) -> [u8; 32] {
    let mut data = b"lobby".to_vec();
    data.extend_from_slice(host_nonce);
    data.extend_from_slice(lobby_nonce);
    *blake3::keyed_hash(key, &data).as_bytes()
}

fn session_key(key: &[u8; 32], host_nonce: &[u8; 32], lobby_nonce: &[u8; 32]) -> [u8; 32] {
    let mut material = key.to_vec();
    material.extend_from_slice(host_nonce);
    material.extend_from_slice(lobby_nonce);
    blake3::derive_key("sim platform cluster session v1", &material)
}

/// Direction bytes, so a frame cannot be reflected back to its sender.
const TO_LOBBY: u8 = 1;
const TO_HOST: u8 = 2;

/// One TCP connection with buffered, non-blocking frame I/O.
struct Conn {
    stream: TcpStream,
    rbuf: Vec<u8>,
    wbuf: Vec<u8>,
    session: Option<[u8; 32]>,
    send_dir: u8,
    seq_out: u64,
    seq_in: u64,
    closed: bool,
}

fn mac(session: &[u8; 32], dir: u8, seq: u64, kind: u8, body: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_keyed(session);
    h.update(&[dir]);
    h.update(&seq.to_le_bytes());
    h.update(&[kind]);
    h.update(body);
    *h.finalize().as_bytes()
}

impl Conn {
    fn new(stream: TcpStream, send_dir: u8) -> std::io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        Ok(Conn { stream, rbuf: Vec::new(), wbuf: Vec::new(), session: None, send_dir, seq_out: 0, seq_in: 0, closed: false })
    }

    fn send(&mut self, kind: u8, body: &[u8]) {
        let tag = match &self.session {
            Some(key) => {
                let t = mac(key, self.send_dir, self.seq_out, kind, body);
                self.seq_out += 1;
                t
            }
            None => [0; MAC_LEN],
        };
        self.wbuf.extend_from_slice(&((1 + body.len() + MAC_LEN) as u32).to_le_bytes());
        self.wbuf.push(kind);
        self.wbuf.extend_from_slice(body);
        self.wbuf.extend_from_slice(&tag);
    }

    /// Writes what the socket accepts and reads what is available; returns complete, verified frames.
    fn pump(&mut self) -> Vec<(u8, Vec<u8>)> {
        while !self.wbuf.is_empty() && !self.closed {
            match self.stream.write(&self.wbuf) {
                Ok(0) => self.closed = true,
                Ok(n) => {
                    self.wbuf.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => self.closed = true,
            }
        }
        let mut buf = [0u8; 64 * 1024];
        while !self.closed {
            match self.stream.read(&mut buf) {
                Ok(0) => self.closed = true,
                Ok(n) => self.rbuf.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => self.closed = true,
            }
        }
        let mut frames = Vec::new();
        while self.rbuf.len() >= 4 && !self.closed {
            let len = u32::from_le_bytes(self.rbuf[..4].try_into().unwrap()) as usize;
            if !(1 + MAC_LEN..=MAX_FRAME).contains(&len) {
                self.closed = true;
                break;
            }
            if self.rbuf.len() < 4 + len {
                break;
            }
            let frame: Vec<u8> = self.rbuf.drain(..4 + len).skip(4).collect();
            let kind = frame[0];
            let body = &frame[1..len - MAC_LEN];
            let tag = &frame[len - MAC_LEN..];
            if let Some(key) = &self.session {
                let recv_dir = if self.send_dir == TO_LOBBY { TO_HOST } else { TO_LOBBY };
                let expected = mac(key, recv_dir, self.seq_in, kind, body);
                // Compared in constant time through blake3's hash type.
                if blake3::Hash::from(expected) != blake3::Hash::from(<[u8; 32]>::try_from(tag).unwrap()) {
                    self.closed = true;
                    break;
                }
                self.seq_in += 1;
            }
            frames.push((kind, body.to_vec()));
            // The handshake switches keys after a frame; the caller processes frames one at a time
            // during the handshake, so stop here until it has installed the session key.
            if self.session.is_none() {
                break;
            }
        }
        frames
    }

    /// Frames that are already buffered (after the session key was installed mid-buffer).
    fn has_buffered(&self) -> bool {
        self.rbuf.len() >= 4
    }
}

// ---------------------------------------------------------------------------------------------
// Lobby side

enum HostState {
    /// Waiting for `HELLO`.
    Hello,
    /// Challenge sent, waiting for `REGISTER` under the session key.
    Register,
    Ready,
}

struct Host {
    id: u64,
    conn: Conn,
    peer: SocketAddr,
    state: HostState,
    since: Instant,
    last_heard: Instant,
    info: Option<HostInfo>,
    load: HostLoad,
    /// Open requests sent but not yet answered, with the time they were sent.
    opening: BTreeMap<u64, Instant>,
    /// Matches confirmed running there.
    matches: BTreeSet<u64>,
}

impl Host {
    fn free(&self) -> usize {
        let Some(info) = &self.info else { return 0 };
        let used = (self.load.running as usize).max(self.matches.len()) + self.opening.len();
        (info.capacity as usize).saturating_sub(used)
    }

    fn match_addr(&self, port: u16) -> SocketAddr {
        let ip = match &self.info {
            Some(info) if !info.public_ip.is_unspecified() => info.public_ip,
            _ => self.peer.ip(),
        };
        SocketAddr::new(ip, port)
    }
}

/// The lobby's end of the cluster: accepts match hosts, tracks their load and places matches.
pub struct ClusterServer {
    listener: TcpListener,
    key: [u8; 32],
    hosts: Vec<Host>,
    next_id: u64,
    events: Vec<ClusterEvent>,
}

impl ClusterServer {
    /// Listens for match hosts on `addr`. `key`: see [`cluster_key`].
    pub fn bind(addr: SocketAddr, key: [u8; 32]) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        Ok(ClusterServer { listener, key, hosts: Vec::new(), next_id: 1, events: Vec::new() })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("bound listener")
    }

    /// Accepts connections, processes frames and drops silent hosts. Returns what happened.
    pub fn poll(&mut self) -> Vec<ClusterEvent> {
        let now = Instant::now();
        while let Ok((stream, peer)) = self.listener.accept() {
            if self.hosts.len() >= 1024 {
                continue;
            }
            if let Ok(conn) = Conn::new(stream, TO_HOST) {
                let id = self.next_id;
                self.next_id += 1;
                self.hosts.push(Host {
                    id,
                    conn,
                    peer,
                    state: HostState::Hello,
                    since: now,
                    last_heard: now,
                    info: None,
                    load: HostLoad::default(),
                    opening: BTreeMap::new(),
                    matches: BTreeSet::new(),
                });
            }
        }
        let key = self.key;
        let mut i = 0;
        while i < self.hosts.len() {
            let host = &mut self.hosts[i];
            loop {
                let frames = host.conn.pump();
                if frames.is_empty() {
                    break;
                }
                for (kind, body) in frames {
                    host.last_heard = now;
                    Self::handle(&key, host, kind, &body, &mut self.events);
                }
                if !host.conn.has_buffered() {
                    break;
                }
            }
            // Requests the host never answered: the players queue again.
            let late: Vec<u64> = host
                .opening
                .iter()
                .filter(|(_, t)| now.duration_since(**t) >= Duration::from_millis(OPEN_TIMEOUT_MS))
                .map(|(id, _)| *id)
                .collect();
            for id in late {
                host.opening.remove(&id);
                self.events.push(ClusterEvent::Failed { match_id: id });
            }
            let silent = now.duration_since(host.last_heard) >= Duration::from_millis(HOST_TIMEOUT_MS);
            let stuck = !matches!(host.state, HostState::Ready)
                && now.duration_since(host.since) >= Duration::from_millis(HANDSHAKE_TIMEOUT_MS);
            if host.conn.closed || silent || stuck {
                let host = self.hosts.swap_remove(i);
                let mut lost: Vec<u64> = host.matches.iter().copied().collect();
                lost.extend(host.opening.keys().copied());
                if let Some(info) = &host.info {
                    println!("match host {} ({}) disconnected; {} matches lost", info.name, host.peer, lost.len());
                }
                if !lost.is_empty() {
                    self.events.push(ClusterEvent::Lost { match_ids: lost });
                }
                continue;
            }
            i += 1;
        }
        std::mem::take(&mut self.events)
    }

    fn handle(key: &[u8; 32], host: &mut Host, kind: u8, body: &[u8], events: &mut Vec<ClusterEvent>) {
        match (&host.state, kind) {
            (HostState::Hello, HELLO) => {
                let mut r = Reader(body);
                let ok = r.take(MAGIC.len()) == Some(MAGIC);
                let host_nonce: Option<[u8; 32]> = r.take(32).and_then(|n| n.try_into().ok());
                match (ok, host_nonce, r.end()) {
                    (true, Some(host_nonce), true) => {
                        let lobby_nonce = nonce(&host.id.to_le_bytes());
                        let mut reply = lobby_nonce.to_vec();
                        reply.extend_from_slice(&lobby_proof(key, &host_nonce, &lobby_nonce));
                        host.conn.send(CHALLENGE, &reply);
                        host.conn.session = Some(session_key(key, &host_nonce, &lobby_nonce));
                        host.state = HostState::Register;
                    }
                    _ => host.conn.closed = true,
                }
            }
            (HostState::Register, REGISTER) => match decode_register(body) {
                Some((info, running)) if info.first_port <= info.last_port => {
                    println!(
                        "match host {} registered from {}: ports {}-{}, capacity {}, running {}",
                        info.name,
                        host.peer,
                        info.first_port,
                        info.last_port,
                        info.capacity,
                        running.len()
                    );
                    host.matches.extend(running);
                    host.load.running = host.matches.len() as u16;
                    host.info = Some(info);
                    host.state = HostState::Ready;
                }
                _ => host.conn.closed = true,
            },
            (HostState::Ready, HEARTBEAT) => match decode_load(body) {
                Some(load) => {
                    host.load = load;
                    host.conn.send(ALIVE, &[]);
                }
                None => host.conn.closed = true,
            },
            (HostState::Ready, OPENED) if body.len() == 10 => {
                let match_id = u64::from_le_bytes(body[..8].try_into().unwrap());
                let port = u16::from_le_bytes(body[8..10].try_into().unwrap());
                if host.opening.remove(&match_id).is_some() {
                    host.matches.insert(match_id);
                    events.push(ClusterEvent::Opened { match_id, addr: host.match_addr(port) });
                }
            }
            (HostState::Ready, FAILED) if body.len() == 8 => {
                let match_id = u64::from_le_bytes(body.try_into().unwrap());
                if host.opening.remove(&match_id).is_some() {
                    events.push(ClusterEvent::Failed { match_id });
                }
            }
            (HostState::Ready, FINISHED) => match decode_report(body) {
                Some((match_id, report)) => {
                    host.matches.remove(&match_id);
                    host.opening.remove(&match_id);
                    events.push(ClusterEvent::Finished { match_id, report: Box::new(report) });
                }
                None => host.conn.closed = true,
            },
            _ => host.conn.closed = true,
        }
    }

    /// The host with the most free room that is registered and not draining; ties go to the one
    /// with less CPU load. `prefer`: a host with this public address wins if it has room.
    pub fn pick_host(&self, prefer: Option<IpAddr>) -> Option<u64> {
        let ready = self.hosts.iter().filter(|h| matches!(h.state, HostState::Ready) && !h.load.draining && h.free() > 0);
        if let Some(ip) = prefer {
            if let Some(h) = ready.clone().find(|h| h.match_addr(0).ip() == ip) {
                return Some(h.id);
            }
        }
        ready.max_by_key(|h| (h.free(), std::cmp::Reverse(h.load.cpu_permille), std::cmp::Reverse(h.id))).map(|h| h.id)
    }

    /// Asks host `host` to open a match. The answer arrives as an event from [`ClusterServer::poll`].
    pub fn open(&mut self, host: u64, request: &OpenRequest) -> bool {
        let Some(h) = self.hosts.iter_mut().find(|h| h.id == host && matches!(h.state, HostState::Ready)) else {
            return false;
        };
        h.conn.send(OPEN, &encode_open(request));
        h.opening.insert(request.match_id, Instant::now());
        // Sent right away rather than on the next poll: placement latency is the players' wait.
        let _ = h.conn.pump_write();
        true
    }

    /// Registered hosts (for the status page and the panel).
    pub fn hosts(&self) -> Vec<HostStatus> {
        let now = Instant::now();
        self.hosts
            .iter()
            .filter_map(|h| {
                Some(HostStatus {
                    id: h.id,
                    info: h.info.clone()?,
                    load: h.load,
                    matches: h.matches.len() + h.opening.len(),
                    last_heard_ms: now.duration_since(h.last_heard).as_millis() as u64,
                })
            })
            .collect()
    }

    /// The hosts as a JSON array (`name`, `ip`, `ports`, `capacity`, `running`, `cpu_pct`, `draining`,
    /// `last_heard_ms`).
    pub fn hosts_json(&self) -> String {
        let items: Vec<String> = self
            .hosts()
            .iter()
            .map(|h| {
                serde_json::json!({
                    "name": h.info.name,
                    "ip": h.info.public_ip.to_string(),
                    "ports": format!("{}-{}", h.info.first_port, h.info.last_port),
                    "capacity": h.info.capacity,
                    "running": h.load.running.max(h.matches as u16),
                    "cpu_pct": h.load.cpu_permille as f64 / 10.0,
                    "draining": h.load.draining,
                    "last_heard_ms": h.last_heard_ms,
                })
                .to_string()
            })
            .collect();
        format!("[{}]", items.join(","))
    }
}

impl Conn {
    fn pump_write(&mut self) -> std::io::Result<()> {
        while !self.wbuf.is_empty() {
            match self.stream.write(&self.wbuf) {
                Ok(0) => {
                    self.closed = true;
                    break;
                }
                Ok(n) => {
                    self.wbuf.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => {
                    self.closed = true;
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Match host side

enum ClientState {
    Disconnected { retry_at: Instant },
    /// `HELLO` sent with this nonce; waiting for the challenge.
    Hello { conn: Conn, nonce: [u8; 32], since: Instant },
    Ready { conn: Conn, last_heard: Instant, last_beat: Instant },
}

/// A match host's connection to the lobby: registers, reconnects with backoff, sends heartbeats and
/// reports, and hands out the lobby's open requests.
pub struct ClusterClient {
    lobby: String,
    key: [u8; 32],
    info: HostInfo,
    state: ClientState,
    backoff_ms: u64,
    /// Messages to deliver after (re)connecting, oldest first: finished reports are never dropped.
    outbox: VecDeque<(u8, Vec<u8>)>,
    load: HostLoad,
    running: BTreeSet<u64>,
}

impl ClusterClient {
    /// `lobby`: the lobby's control address (`host:port`, resolved on every connection attempt).
    pub fn new(lobby: &str, key: [u8; 32], info: HostInfo) -> Self {
        ClusterClient {
            lobby: lobby.to_string(),
            key,
            info,
            state: ClientState::Disconnected { retry_at: Instant::now() },
            backoff_ms: 500,
            outbox: VecDeque::new(),
            load: HostLoad::default(),
            running: BTreeSet::new(),
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self.state, ClientState::Ready { .. })
    }

    /// Updates the figures sent with the next heartbeat.
    pub fn set_load(&mut self, load: HostLoad) {
        let changed = load.draining != self.load.draining;
        self.load = load;
        if changed {
            // A drain takes effect at once, not at the next heartbeat.
            if let ClientState::Ready { conn, last_beat, .. } = &mut self.state {
                conn.send(HEARTBEAT, &encode_load(&self.load));
                *last_beat = Instant::now();
            }
        }
    }

    /// Reports that a requested match is open on `port`.
    pub fn opened(&mut self, match_id: u64, port: u16) {
        self.running.insert(match_id);
        let mut body = match_id.to_le_bytes().to_vec();
        body.extend_from_slice(&port.to_le_bytes());
        // Only meaningful to the connection that asked: not queued across reconnects.
        if let ClientState::Ready { conn, .. } = &mut self.state {
            conn.send(OPENED, &body);
            let _ = conn.pump_write();
        }
    }

    /// Reports that a requested match could not be opened.
    pub fn failed(&mut self, match_id: u64) {
        if let ClientState::Ready { conn, .. } = &mut self.state {
            conn.send(FAILED, &match_id.to_le_bytes());
        }
    }

    /// Reports a finished match; kept until a connection to the lobby takes it.
    pub fn finished(&mut self, match_id: u64, report: &MatchReport) {
        self.running.remove(&match_id);
        let body = encode_report(match_id, report);
        match &mut self.state {
            ClientState::Ready { conn, .. } => conn.send(FINISHED, &body),
            _ => self.outbox.push_back((FINISHED, body)),
        }
    }

    /// Drives the connection; returns the matches the lobby asked to open.
    pub fn poll(&mut self) -> Vec<OpenRequest> {
        let now = Instant::now();
        let mut opens = Vec::new();
        let state = std::mem::replace(&mut self.state, ClientState::Disconnected { retry_at: now });
        self.state = match state {
            ClientState::Disconnected { retry_at } if now >= retry_at => match self.connect() {
                Some(mut conn) => {
                    let nonce = nonce(self.info.name.as_bytes());
                    let mut hello = MAGIC.to_vec();
                    hello.extend_from_slice(&nonce);
                    conn.send(HELLO, &hello);
                    ClientState::Hello { conn, nonce, since: now }
                }
                None => self.retry(now),
            },
            ClientState::Disconnected { retry_at } => ClientState::Disconnected { retry_at },
            ClientState::Hello { mut conn, nonce, since } => {
                let frames = conn.pump();
                match frames.first() {
                    Some((CHALLENGE, body)) if body.len() == 64 => {
                        let lobby_nonce: [u8; 32] = body[..32].try_into().unwrap();
                        let proof: [u8; 32] = body[32..].try_into().unwrap();
                        if blake3::Hash::from(proof) != blake3::Hash::from(lobby_proof(&self.key, &nonce, &lobby_nonce)) {
                            eprintln!("lobby at {} failed authentication (different server identity?)", self.lobby);
                            self.retry(now)
                        } else {
                            conn.session = Some(session_key(&self.key, &nonce, &lobby_nonce));
                            let running: Vec<u64> = self.running.iter().copied().collect();
                            conn.send(REGISTER, &encode_register(&self.info, &running));
                            conn.send(HEARTBEAT, &encode_load(&self.load));
                            for (kind, body) in self.outbox.drain(..) {
                                conn.send(kind, &body);
                            }
                            self.backoff_ms = 500;
                            println!("registered with lobby at {}", self.lobby);
                            let mut ready = ClientState::Ready { conn, last_heard: now, last_beat: now };
                            opens.extend(self.pump_ready(&mut ready, now));
                            ready
                        }
                    }
                    Some(_) => self.retry(now),
                    None if conn.closed || now.duration_since(since) >= Duration::from_millis(HANDSHAKE_TIMEOUT_MS) => {
                        self.retry(now)
                    }
                    None => ClientState::Hello { conn, nonce, since },
                }
            }
            mut ready @ ClientState::Ready { .. } => {
                opens.extend(self.pump_ready(&mut ready, now));
                ready
            }
        };
        if let ClientState::Ready { conn, last_heard, .. } = &self.state {
            if conn.closed || now.duration_since(*last_heard) >= Duration::from_millis(HOST_TIMEOUT_MS) {
                println!("lost connection to lobby at {}; reconnecting", self.lobby);
                self.state = self.retry(now);
            }
        }
        opens
    }

    fn pump_ready(&mut self, state: &mut ClientState, now: Instant) -> Vec<OpenRequest> {
        let ClientState::Ready { conn, last_heard, last_beat } = state else { return Vec::new() };
        if now.duration_since(*last_beat) >= Duration::from_millis(HEARTBEAT_MS) {
            conn.send(HEARTBEAT, &encode_load(&self.load));
            *last_beat = now;
        }
        let mut opens = Vec::new();
        for (kind, body) in conn.pump() {
            *last_heard = now;
            match (kind, decode_open(&body)) {
                (OPEN, Some(open)) => opens.push(open),
                (ALIVE, _) if body.is_empty() => {}
                _ => conn.closed = true,
            }
        }
        opens
    }

    fn connect(&self) -> Option<Conn> {
        let addr = self.lobby.to_socket_addrs().ok()?.next()?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
        Conn::new(stream, TO_LOBBY).ok()
    }

    fn retry(&mut self, now: Instant) -> ClientState {
        let wait = self.backoff_ms;
        self.backoff_ms = (self.backoff_ms * 2).min(10_000);
        ClientState::Disconnected { retry_at: now + Duration::from_millis(wait) }
    }
}

// ---------------------------------------------------------------------------------------------
// Match host: runs the matches the lobby asks for.

/// A match server process's core: keeps the lobby connection and opens, runs and reports matches.
pub struct MatchHost<G: Game> {
    client: ClusterClient,
    ticket_key: [u8; 32],
    identity: Option<Identity>,
    bind_ip: IpAddr,
    ports: (u16, u16),
    capacity: u16,
    running: Vec<(u64, MatchHandle)>,
    rng: Rng,
    draining: bool,
    cpu_permille: u32,
    _game: PhantomData<G>,
}

impl<G: Game> MatchHost<G>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    /// `lobby`: the lobby's control address. `ticket_key`: verifies join tickets (in production
    /// `lobby::ticket_key(identity)`). `identity`: matches speak QUIC with it; `None` = plain UDP
    /// (tests only). `seed`: for match seeds and session secrets; must be unpredictable.
    pub fn new(
        lobby: &str,
        cluster_key: [u8; 32],
        ticket_key: [u8; 32],
        identity: Option<Identity>,
        info: HostInfo,
        bind_ip: IpAddr,
        seed: u64,
    ) -> Self {
        let (ports, capacity) = ((info.first_port, info.last_port), info.capacity);
        MatchHost {
            client: ClusterClient::new(lobby, cluster_key, info),
            ticket_key,
            identity,
            bind_ip,
            ports,
            capacity,
            running: Vec::new(),
            rng: Rng::new(seed, 23),
            draining: false,
            cpu_permille: 0,
            _game: PhantomData,
        }
    }

    /// A draining host takes no new matches; the running ones play to the end.
    pub fn set_draining(&mut self, draining: bool) {
        self.draining = draining;
        self.push_load();
    }

    pub fn draining(&self) -> bool {
        self.draining
    }

    /// Process CPU use, reported with the heartbeat (tenths of a percent of one core).
    pub fn set_cpu_permille(&mut self, cpu: u32) {
        self.cpu_permille = cpu;
        self.push_load();
    }

    pub fn running(&self) -> usize {
        self.running.len()
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    fn push_load(&mut self) {
        let load = HostLoad {
            running: self.running.len().min(u16::MAX as usize) as u16,
            cpu_permille: self.cpu_permille,
            draining: self.draining,
        };
        self.client.set_load(load);
    }

    /// Talks to the lobby, opens requested matches and reports finished ones. Returns the finished
    /// matches (for the local log).
    pub fn update(&mut self) -> Vec<(u64, MatchReport)> {
        for open in self.client.poll() {
            match self.open(&open) {
                Ok(port) => {
                    self.client.opened(open.match_id, port);
                }
                Err(e) => {
                    eprintln!("cannot open match {}: {e}", open.match_id);
                    self.client.failed(open.match_id);
                }
            }
        }
        let mut done = Vec::new();
        let mut i = 0;
        while i < self.running.len() {
            if self.running[i].1.is_finished() {
                let (id, handle) = self.running.swap_remove(i);
                let report = handle.wait();
                self.client.finished(id, &report);
                done.push((id, report));
            } else {
                i += 1;
            }
        }
        self.push_load();
        done
    }

    fn open(&mut self, open: &OpenRequest) -> std::io::Result<u16> {
        if self.draining {
            return Err(std::io::Error::other("draining"));
        }
        if self.running.len() >= self.capacity as usize {
            return Err(std::io::Error::other("at capacity"));
        }
        if open.players == 0 {
            return Err(std::io::Error::other("a match requires players"));
        }
        let server = ServerConfig {
            session: SessionConfig { seed: self.rng.next_u64(), players: open.players },
            checksum_interval: open.checksum_interval,
            timeout_ms: open.timeout_ms,
            token_seed: self.rng.next_u64(),
            auth: Some(Auth { key: self.ticket_key, match_id: open.match_id }),
        };
        let limits = MatchLimits {
            max_seconds: open.max_seconds,
            empty_timeout_ms: open.empty_timeout_ms,
            start_timeout_ms: open.start_timeout_ms,
        };
        for port in self.ports.0..=self.ports.1 {
            if self.running.iter().any(|(_, h)| h.addr().port() == port) {
                continue;
            }
            let bind = SocketAddr::new(self.bind_ip, port);
            let handle = match &self.identity {
                Some(identity) => match QuicServer::bind_with(bind, identity) {
                    Ok(transport) => {
                        let addr = transport.local_addr();
                        spawn_match_on::<G, _>(transport, addr, server, limits)
                    }
                    Err(_) => continue,
                },
                None => match spawn_match::<G>(bind, server, limits) {
                    Ok(h) => Ok(h),
                    Err(_) => continue,
                },
            }?;
            let port = handle.addr().port();
            self.running.push((open.match_id, handle));
            return Ok(port);
        }
        Err(std::io::Error::new(ErrorKind::AddrInUse, "no free port in range"))
    }

    /// Stops every match (process exit) and reports them; the reports reach the lobby only if the
    /// connection is up.
    pub fn shutdown(&mut self) -> Vec<(u64, MatchReport)> {
        let done: Vec<_> = self.running.drain(..).map(|(id, h)| (id, h.stop())).collect();
        for (id, report) in &done {
            self.client.finished(*id, report);
        }
        let _ = self.client.poll();
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_roundtrip() {
        let mut r = empty_report();
        r.ticks = 1234;
        r.final_hash = 0xdead_beef_u128 << 64;
        r.stats.desync_reports = 2;
        r.replay = vec![1, 2, 3];
        r.result = Some(MatchResult { match_id: 9, tick: 1200, final_hash: 5, players: vec![(7, -3), (8, 10)] });
        r.result_json = Some("{\"a\":1}".into());
        let bytes = encode_report(9, &r);
        let (id, back) = decode_report(&bytes).unwrap();
        assert_eq!(id, 9);
        assert_eq!(encode_report(9, &back), bytes);
        for cut in 0..bytes.len() {
            assert!(decode_report(&bytes[..cut]).is_none());
        }
    }

    #[test]
    fn register_and_open_roundtrip() {
        let info = HostInfo { name: "m1".into(), public_ip: "203.0.113.5".parse().unwrap(), first_port: 8000, last_port: 8099, capacity: 100 };
        let (back, running) = decode_register(&encode_register(&info, &[3, 4])).unwrap();
        assert_eq!(back, info);
        assert_eq!(running, vec![3, 4]);
        let open = OpenRequest { match_id: 1, players: 4, checksum_interval: 30, timeout_ms: 5000, max_seconds: 600, empty_timeout_ms: 10_000, start_timeout_ms: 60_000 };
        assert_eq!(decode_open(&encode_open(&open)), Some(open));
    }
}
