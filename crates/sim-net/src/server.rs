//! Authoritative server driver: manages connections, finalizes ticks on time, broadcasts
//! confirmed inputs and state hashes, and transfers state to clients that request it.

use crate::proto::{
    frames_per_packet, ClientMsg, ServerMsg, Welcome, CHUNK_SIZE, REJECT_AUTH, REJECT_CONTENT, REJECT_FULL,
};
use crate::auth::{Auth, JoinTicket, TicketBytes, TicketError};
use crate::limit::{AddrLimiter, Bucket, RateLimit};
use crate::transport::Transport;
use crate::auth::MatchResult;
use sim_core::{Game, SessionConfig, Sim};
use sim_math::Rng;
use sim_rollback::ServerSession;
use std::sync::Arc;

#[derive(Copy, Clone, Debug)]
pub struct ServerConfig {
    pub session: SessionConfig,
    pub checksum_interval: u32,
    /// A client that sends no packets for this long is considered disconnected.
    pub timeout_ms: u64,
    /// Seed for connection tokens. In production it must come from an unpredictable source.
    pub token_seed: u64,
    /// If set, only clients carrying a valid join ticket are accepted, and the slot is read
    /// from the ticket. If `None`, anyone can take an empty slot (development only).
    pub auth: Option<Auth>,
}

struct SnapshotSend {
    id: u32,
    tick: u32,
    bytes: Arc<Vec<u8>>,
    /// Chunks not yet sent or requested again.
    queue: Vec<u16>,
    started_ms: u64,
}

/// Packet rate limits. A normal client sends ~60 input packets per second; the limits are a
/// few times that, so only floods and misbehaving clients are affected.
#[derive(Copy, Clone, Debug)]
pub struct NetLimits {
    /// All packets from a connected client.
    pub peer: RateLimit,
    /// Connection attempts from a single unknown address.
    pub hello_per_addr: RateLimit,
    /// Total across all unknown addresses (against floods that rotate addresses).
    pub hello_global: RateLimit,
}

impl Default for NetLimits {
    fn default() -> Self {
        NetLimits {
            peer: RateLimit { per_second: 240.0, burst: 240.0 },
            hello_per_addr: RateLimit { per_second: 4.0, burst: 8.0 },
            hello_global: RateLimit { per_second: 200.0, burst: 400.0 },
        }
    }
}

/// A desync report (`ClientMsg::Desync`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DesyncReport {
    pub slot: u8,
    pub tick: u32,
    pub local: u64,
    pub server: u64,
}

struct Peer<A> {
    addr: A,
    /// Player id from the ticket (0 in a ticketless development match).
    player_id: u64,
    bucket: Bucket,
    token: u64,
    connected: bool,
    /// The next confirmed tick the client needs.
    ack: u32,
    /// Frames up to this tick have been sent at least once.
    sent_until: u32,
    /// When `ack` last advanced; if it stalls for too long, loss is assumed.
    ack_progress_ms: u64,
    last_seen_ms: u64,
    echo_ms: u32,
    snapshot: Option<SnapshotSend>,
    /// Last private view sent and when (referee games only).
    private_sent: Vec<u8>,
    private_ms: u64,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerStats {
    pub packets_in: u64,
    pub packets_bad: u64,
    pub inputs_accepted: u64,
    /// Inputs received for ticks already simulated. Most are already-processed redundant
    /// copies; for truly missed inputs see `ServerSession::missed_inputs`.
    pub inputs_stale: u64,
    pub snapshots_sent: u32,
    pub timeouts: u32,
    pub reconnects: u32,
    /// Connection attempts rejected due to an invalid ticket.
    pub auth_rejected: u32,
    /// Packets dropped by the rate limiter.
    pub rate_limited: u64,
    /// Packets exceeding the size limit (`MAX_PACKET`) (also counted in `packets_bad`).
    pub oversized: u64,
    /// Inputs sanitized because they broke the rules.
    pub inputs_invalid: u64,
    /// Desyncs reported by clients.
    pub desync_reports: u32,
}

pub struct NetServer<G: Game, T: Transport> {
    transport: T,
    config: ServerConfig,
    session: ServerSession<G>,
    peers: Vec<Option<Peer<T::Addr>>>,
    started: bool,
    next_tick_ms: f64,
    tick_ms: f64,
    rng: Rng,
    next_snapshot_id: u32,
    /// Encoded initial state: state transfers are delta-encoded against it.
    baseline: Vec<u8>,
    last_send_ms: u64,
    wall_clock_unix: u64,
    stats: ServerStats,
    limits: NetLimits,
    hello_addrs: AddrLimiter<T::Addr>,
    hello_global: Bucket,
    desyncs: Vec<DesyncReport>,
}

const MAX_TICKS_PER_UPDATE: u32 = 8;
const CHUNKS_PER_UPDATE: usize = 24;
const SNAPSHOT_LIFETIME_MS: u64 = 15_000;
const HEARTBEAT_MS: u64 = 50;
/// After its first send, each frame is repeated in this many consecutive packets.
const FRAME_REDUNDANCY: u32 = 2;
/// If the ack does not advance for this long, unacknowledged frames are resent from the start.
const RESEND_AFTER_MS: u64 = 120;
/// An unchanged private view is repeated this often (it is sent unreliably).
const PRIVATE_REPEAT_MS: u64 = 400;

impl<G: Game, T: Transport> NetServer<G, T> {
    pub fn new(transport: T, config: ServerConfig) -> Self {
        let players = config.session.players as usize;
        let mut session = ServerSession::new(config.session, config.checksum_interval);
        for p in 0..players {
            session.set_connected(p, false);
        }
        let baseline = session.sim().encode();
        NetServer {
            transport,
            config,
            session,
            baseline,
            peers: (0..players).map(|_| None).collect(),
            started: false,
            next_tick_ms: 0.0,
            tick_ms: 1000.0 / G::TICK_HZ as f64,
            rng: Rng::new(config.token_seed, 3),
            next_snapshot_id: 1,
            last_send_ms: 0,
            wall_clock_unix: 0,
            stats: ServerStats::default(),
            limits: NetLimits::default(),
            hello_addrs: AddrLimiter::new(NetLimits::default().hello_per_addr, 1024),
            hello_global: Bucket::new(NetLimits::default().hello_global, 0),
            desyncs: Vec::new(),
        }
    }

    /// Overrides the default rate limits.
    pub fn with_limits(mut self, limits: NetLimits) -> Self {
        self.limits = limits;
        self.hello_addrs = AddrLimiter::new(limits.hello_per_addr, 1024);
        self.hello_global = Bucket::new(limits.hello_global, 0);
        self
    }

    /// Most recent desyncs reported by clients (up to 64).
    pub fn desync_reports(&self) -> &[DesyncReport] {
        &self.desyncs
    }

    /// Match result read from the server's own simulation (if the game has ended or
    /// `ServerSession::finish_time_up` was called). Use `MatchResult::to_json` to sign it.
    pub fn match_result(&self, match_id: u64) -> Option<MatchResult> {
        let scores = self.session.outcome()?;
        let players = scores
            .iter()
            .enumerate()
            .map(|(slot, score)| (self.peers.get(slot).and_then(|p| p.as_ref()).map_or(0, |p| p.player_id), *score))
            .collect();
        Some(MatchResult { match_id, tick: self.session.tick(), final_hash: self.session.sim().hash(), players })
    }

    pub fn session(&self) -> &ServerSession<G> {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut ServerSession<G> {
        &mut self.session
    }

    /// Wall clock (Unix seconds) for checking ticket expiry. The driver never reads the clock
    /// itself; the hosting process reports it regularly.
    pub fn set_wall_clock(&mut self, unix_seconds: u64) {
        self.wall_clock_unix = unix_seconds;
    }

    pub fn stats(&self) -> ServerStats {
        let mut s = self.stats;
        s.inputs_invalid = self.session.invalid_inputs().iter().sum();
        s
    }

    pub fn started(&self) -> bool {
        self.started
    }

    pub fn connected_players(&self) -> usize {
        self.peers.iter().flatten().filter(|p| p.connected).count()
    }

    fn slot_of(&self, addr: T::Addr) -> Option<usize> {
        self.peers.iter().position(|p| p.as_ref().is_some_and(|p| p.addr == addr))
    }

    fn send(&mut self, to: T::Addr, msg: &ServerMsg<G::Input>) {
        self.transport.send(to, &msg.encode());
    }

    fn welcome(&mut self, slot: usize) {
        let peer = self.peers[slot].as_ref().unwrap();
        let msg = ServerMsg::Welcome(Welcome {
            slot: slot as u8,
            players: self.config.session.players,
            seed: self.config.session.seed,
            token: peer.token,
            tick_hz: G::TICK_HZ as u8,
            checksum_interval: self.config.checksum_interval as u16,
            server_tick: self.session.tick(),
        });
        let addr = peer.addr;
        self.send(addr, &msg);
    }

    /// Ticketed join: the slot comes from the ticket; a player returning with the same ticket gets their slot back.
    ///
    /// Expiry only limits the first join. A player who already holds the slot may come back with
    /// the same ticket after it expired (a client reconnects with the ticket it started with, e.g.
    /// after a network drop late in a long match); the signature, match and player still have to match.
    fn on_hello_with_ticket(&mut self, from: T::Addr, ticket: Option<TicketBytes>, auth: Auth, now_ms: u64) {
        let verified = ticket.and_then(|t| match JoinTicket::verify(&t, &auth, self.wall_clock_unix) {
            Ok(ticket) => Some(ticket),
            Err(TicketError::Expired) => JoinTicket::verify(&t, &auth, 0).ok().filter(|ticket| {
                self.peers
                    .get(ticket.slot as usize)
                    .and_then(|p| p.as_ref())
                    .is_some_and(|p| p.player_id == ticket.player_id)
            }),
            Err(_) => None,
        });
        let Some(ticket) = verified.filter(|t| (t.slot as usize) < self.peers.len()) else {
            self.stats.auth_rejected += 1;
            self.send(from, &ServerMsg::Reject { reason: REJECT_AUTH });
            return;
        };
        let slot = ticket.slot as usize;
        match self.peers[slot].as_mut() {
            Some(peer) => {
                if peer.addr != from || !peer.connected {
                    if peer.addr != from {
                        peer.snapshot = None;
                    }
                    peer.addr = from;
                    peer.connected = true;
                    self.session.set_connected(slot, true);
                    self.stats.reconnects += 1;
                }
                peer.last_seen_ms = now_ms;
            }
            None => {
                let token = self.rng.next_u64() | 1;
                self.peers[slot] = Some(Peer {
                    addr: from,
                    player_id: ticket.player_id,
                    bucket: Bucket::new(self.limits.peer, now_ms),
                    token,
                    connected: true,
                    ack: 0,
                    sent_until: 0,
                    ack_progress_ms: now_ms,
                    last_seen_ms: now_ms,
                    echo_ms: 0,
                    snapshot: None,
                    private_sent: Vec::new(),
                    private_ms: 0,
                });
                self.session.set_connected(slot, true);
            }
        }
        self.welcome(slot);
    }

    fn on_hello(
        &mut self,
        from: T::Addr,
        content_id: u64,
        token: u64,
        ticket: Option<TicketBytes>,
        now_ms: u64,
    ) {
        if content_id != Sim::<G>::content_id() {
            self.send(from, &ServerMsg::Reject { reason: REJECT_CONTENT });
            return;
        }
        if let Some(auth) = self.config.auth {
            self.on_hello_with_ticket(from, ticket, auth, now_ms);
            return;
        }
        // Repeated Hello from the same address (the Welcome may have been lost).
        if let Some(slot) = self.slot_of(from) {
            let peer = self.peers[slot].as_mut().unwrap();
            if !peer.connected {
                peer.connected = true;
                self.session.set_connected(slot, true);
                self.stats.reconnects += 1;
            }
            peer.last_seen_ms = now_ms;
            self.welcome(slot);
            return;
        }
        // Return via token: the player reconnects to their old slot from a new address.
        if token != 0 {
            let found = self.peers.iter().position(|p| p.as_ref().is_some_and(|p| p.token == token));
            if let Some(slot) = found {
                let peer = self.peers[slot].as_mut().unwrap();
                peer.addr = from;
                peer.connected = true;
                peer.last_seen_ms = now_ms;
                peer.snapshot = None;
                self.session.set_connected(slot, true);
                self.stats.reconnects += 1;
                self.welcome(slot);
                return;
            }
        }
        // New player: a slot that has never been used.
        let Some(slot) = self.peers.iter().position(|p| p.is_none()) else {
            self.send(from, &ServerMsg::Reject { reason: REJECT_FULL });
            return;
        };
        let token = self.rng.next_u64() | 1;
        self.peers[slot] = Some(Peer {
            addr: from,
            player_id: 0,
            bucket: Bucket::new(self.limits.peer, now_ms),
            token,
            connected: true,
            ack: 0,
            sent_until: 0,
            ack_progress_ms: now_ms,
            last_seen_ms: now_ms,
            echo_ms: 0,
            snapshot: None,
            private_sent: Vec::new(),
            private_ms: 0,
        });
        self.session.set_connected(slot, true);
        self.welcome(slot);
    }

    fn on_packet(&mut self, from: T::Addr, bytes: &[u8], now_ms: u64) {
        self.stats.packets_in += 1;
        if bytes.len() > crate::proto::MAX_PACKET {
            self.stats.oversized += 1;
            self.stats.packets_bad += 1;
            return;
        }
        // Rate limiting is applied before decoding, so a flood never even reaches the decoder. A
        // connected client has its own bucket; unknown addresses are limited per address and in total.
        let limit = self.limits.peer;
        let allowed = match self.slot_of(from) {
            Some(slot) => self.peers[slot].as_mut().unwrap().bucket.take(limit, now_ms),
            None => {
                self.hello_addrs.take(from, now_ms) && self.hello_global.take(self.limits.hello_global, now_ms)
            }
        };
        if !allowed {
            self.stats.rate_limited += 1;
            return;
        }
        let Ok(msg) = ClientMsg::<G::Input>::decode(bytes) else {
            self.stats.packets_bad += 1;
            return;
        };
        if let ClientMsg::Hello { content_id, token, ticket } = msg {
            self.on_hello(from, content_id, token, ticket, now_ms);
            return;
        }
        // All other messages are accepted only from a known address.
        let Some(slot) = self.slot_of(from) else {
            self.stats.packets_bad += 1;
            return;
        };
        let server_tick = self.session.tick();
        let peer = self.peers[slot].as_mut().unwrap();
        if !peer.connected {
            return;
        }
        peer.last_seen_ms = now_ms;
        match msg {
            ClientMsg::Hello { .. } => unreachable!(),
            ClientMsg::Input { ack, client_ms, first_tick, inputs } => {
                // The client cannot have received a tick the server has not produced yet.
                let acked = peer.ack.max(ack.min(server_tick));
                if acked > peer.ack {
                    peer.ack = acked;
                    peer.ack_progress_ms = now_ms;
                }
                peer.echo_ms = client_ms;
                // A client sending input is playing: even if the "transfer done" ack was lost, the
                // transfer is closed once the client has reached the transferred state's tick.
                if peer.snapshot.as_ref().is_some_and(|s| s.queue.is_empty() && ack >= s.tick) {
                    peer.snapshot = None;
                }
                for (k, input) in inputs.into_iter().enumerate() {
                    let Some(tick) = first_tick.checked_add(k as u32) else { break };
                    match self.session.submit(slot, tick, input) {
                        sim_rollback::Submit::Accepted => self.stats.inputs_accepted += 1,
                        sim_rollback::Submit::TooLate => self.stats.inputs_stale += 1,
                        _ => {}
                    }
                }
            }
            ClientMsg::SnapshotRequest => {
                // A request repeated within a short time continues the same transfer.
                let fresh = peer.snapshot.as_ref().is_none_or(|s| now_ms - s.started_ms > 1000);
                if fresh {
                    let (tick, raw) = self.session.encode_state();
                    let bytes = crate::proto::compress_state(&self.baseline, &raw);
                    let chunks = bytes.len().div_ceil(CHUNK_SIZE).max(1);
                    let id = self.next_snapshot_id;
                    self.next_snapshot_id += 1;
                    let peer = self.peers[slot].as_mut().unwrap();
                    peer.snapshot = Some(SnapshotSend {
                        id,
                        tick,
                        bytes: Arc::new(bytes),
                        queue: (0..chunks as u16).rev().collect(),
                        started_ms: now_ms,
                    });
                    peer.ack = tick;
                    peer.sent_until = tick;
                    peer.ack_progress_ms = now_ms;
                    self.stats.snapshots_sent += 1;
                }
            }
            ClientMsg::SnapshotAck { id, done, missing } => {
                if let Some(s) = peer.snapshot.as_mut().filter(|s| s.id == id) {
                    if done {
                        peer.snapshot = None;
                    } else if s.queue.is_empty() {
                        let chunks = s.bytes.len().div_ceil(CHUNK_SIZE).max(1) as u16;
                        s.queue = missing.into_iter().filter(|m| *m < chunks).rev().collect();
                    }
                }
            }
            ClientMsg::Desync { tick, local, server } => {
                self.stats.desync_reports += 1;
                if self.desyncs.len() >= 64 {
                    self.desyncs.remove(0);
                }
                self.desyncs.push(DesyncReport { slot: slot as u8, tick, local, server });
            }
            ClientMsg::Bye => {
                peer.connected = false;
                peer.snapshot = None;
                self.session.set_connected(slot, false);
            }
        }
    }

    fn send_snapshot_chunks(&mut self, slot: usize, now_ms: u64) {
        let peer = self.peers[slot].as_mut().unwrap();
        let Some(s) = peer.snapshot.as_mut() else { return };
        if now_ms - s.started_ms > SNAPSHOT_LIFETIME_MS {
            peer.snapshot = None;
            return;
        }
        let addr = peer.addr;
        let (id, tick, bytes) = (s.id, s.tick, s.bytes.clone());
        let n = s.queue.len().min(CHUNKS_PER_UPDATE);
        let batch: Vec<u16> = s.queue.drain(s.queue.len() - n..).rev().collect();
        for index in batch {
            let start = index as usize * CHUNK_SIZE;
            let end = (start + CHUNK_SIZE).min(bytes.len());
            let msg = ServerMsg::SnapshotChunk {
                id,
                tick,
                total_len: bytes.len() as u32,
                index,
                payload: bytes[start..end].to_vec(),
            };
            self.send(addr, &msg);
        }
    }

    fn send_frames(&mut self, slot: usize, now_ms: u64) {
        let server_tick = self.session.tick();
        let per_packet = frames_per_packet::<G::Input>(self.session.players()) as u32;
        let peer = self.peers[slot].as_mut().unwrap();
        let (addr, ack, echo_ms) = (peer.addr, peer.ack, peer.echo_ms);
        // Acks lag by a round trip; repeating every unacknowledged frame in each packet would
        // grow traffic in proportion to latency. Instead, each frame is sent
        // `FRAME_REDUNDANCY + 1` times; if the ack stalls for a while, loss is assumed and
        // frames are resent from the acknowledged point.
        let mut first = ack;
        if peer.sent_until > ack {
            if now_ms.saturating_sub(peer.ack_progress_ms) > RESEND_AFTER_MS {
                peer.ack_progress_ms = now_ms;
            } else {
                first = ack.max(peer.sent_until.saturating_sub(FRAME_REDUNDANCY));
            }
        }
        peer.sent_until = peer.sent_until.max(server_tick);
        // A client that is far behind gets several packets per update.
        for _ in 0..4 {
            let count = (server_tick - first).min(per_packet);
            let frames: Vec<Vec<G::Input>> =
                (first..first + count).map(|t| self.session.frame(t).unwrap().to_vec()).collect();
            let checksums: Vec<(u32, u64)> = self
                .session
                .checksums_from(first)
                .take_while(|(t, _)| *t <= first + count)
                .map(|(t, h)| (t, h as u64))
                .take(15)
                .collect();
            let msg = ServerMsg::Frames { server_tick, echo_ms, first_tick: first, frames, checksums };
            self.send(addr, &msg);
            first += count;
            if first >= server_tick {
                break;
            }
        }
    }

    /// Processes incoming packets, simulates ticks that are due, and broadcasts.
    pub fn update(&mut self, now_ms: u64) {
        while let Some((from, bytes)) = self.transport.recv() {
            self.on_packet(from, &bytes, now_ms);
        }

        // The match starts once all slots are filled.
        if !self.started && self.connected_players() == self.peers.len() {
            self.started = true;
            self.next_tick_ms = now_ms as f64;
        }

        // Timed-out clients.
        for slot in 0..self.peers.len() {
            let Some(peer) = self.peers[slot].as_mut() else { continue };
            if peer.connected && now_ms.saturating_sub(peer.last_seen_ms) > self.config.timeout_ms {
                peer.connected = false;
                peer.snapshot = None;
                self.session.set_connected(slot, false);
                self.stats.timeouts += 1;
            }
        }

        let mut advanced = false;
        if self.started {
            let mut budget = MAX_TICKS_PER_UPDATE;
            while now_ms as f64 >= self.next_tick_ms && budget > 0 {
                advanced = true;
                self.session.advance();
                self.next_tick_ms += self.tick_ms;
                budget -= 1;
            }
            // If the server stalled for a long time, it does not try to make up the lost time.
            if budget == 0 && now_ms as f64 > self.next_tick_ms + 250.0 {
                self.next_tick_ms = now_ms as f64;
            }
        }

        // Broadcasting is tied to the tick rate: if no new tick was produced, only an occasional
        // heartbeat packet is sent. How often the driver is updated does not affect traffic.
        if !advanced && now_ms.saturating_sub(self.last_send_ms) < HEARTBEAT_MS {
            return;
        }
        self.last_send_ms = now_ms;
        for slot in 0..self.peers.len() {
            let Some(peer) = self.peers[slot].as_ref() else { continue };
            if !peer.connected {
                continue;
            }
            if peer.snapshot.is_some() {
                self.send_snapshot_chunks(slot, now_ms);
            } else {
                // Empty frame packets are sent even before the match starts; this is how the
                // client knows the server is alive.
                self.send_frames(slot, now_ms);
                self.send_private(slot, now_ms);
            }
        }
    }

    /// Sends the referee's private view to one player when it changed, and repeats it now and
    /// then, since it travels unreliably. Nothing is sent for games without a referee.
    fn send_private(&mut self, slot: usize, now_ms: u64) {
        if !self.session.has_referee() {
            return;
        }
        let data = self.session.private_view(slot);
        let tick = self.session.tick();
        let peer = self.peers[slot].as_mut().unwrap();
        if data == peer.private_sent && now_ms.saturating_sub(peer.private_ms) < PRIVATE_REPEAT_MS {
            return;
        }
        peer.private_ms = now_ms;
        peer.private_sent = data.clone();
        let addr = peer.addr;
        self.send(addr, &ServerMsg::Private { tick, data });
    }
}
