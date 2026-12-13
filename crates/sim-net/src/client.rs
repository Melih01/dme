//! Client driver: connects, downloads state from the server when needed, predicts slightly
//! ahead of the server, sends its inputs redundantly, compares state hashes, and
//! resynchronizes on its own when it detects a desync.

use crate::proto::{ClientMsg, ServerMsg, Welcome, CHUNK_SIZE, MAX_INPUTS_PER_PACKET, MAX_MISSING_PER_ACK};
use crate::transport::Transport;
use sim_core::{Game, SessionConfig, Sim};
use sim_rollback::ClientSession;
use std::collections::BTreeMap;

/// Local input delay: how many ticks after sampling an input is applied.
///
/// The client's rollback depth is roughly "round-trip latency + margin". Scheduling input
/// `d` ticks ahead lets the simulation run `d` ticks less ahead of the server; rollback gets
/// `d` ticks shorter, at the cost of key presses feeling `d` ticks late.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InputDelay {
    Fixed(u32),
    /// Enough to keep rollback depth around `target_rollback`, at most `max` ticks.
    Adaptive { target_rollback: u32, max: u32 },
}

#[derive(Copy, Clone, Debug)]
pub struct ClientConfig {
    /// Maximum ticks that can be predicted without confirmation.
    pub max_prediction: usize,
    /// Number of most recent inputs repeated in every packet (against packet loss).
    pub input_redundancy: usize,
    /// Safety margin added on top of the measured latency to absorb jitter (ticks).
    pub margin_ticks: f64,
    /// Maximum ticks run per update with confirmed input only while behind the server.
    pub max_catchup_per_update: u32,
    pub max_predict_per_update: u32,
    /// Token from a previous session; 0 connects as a new player.
    pub token: u64,
    /// If no packet arrives from the server for this long, the connection is considered lost and the client reconnects.
    pub server_timeout_ms: u64,
    pub input_delay: InputDelay,
    /// Join ticket obtained from the matchmaking service (required if the server demands tickets).
    pub ticket: Option<crate::auth::TicketBytes>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            max_prediction: 60,
            input_redundancy: 12,
            margin_ticks: 2.0,
            max_catchup_per_update: 30,
            max_predict_per_update: 6,
            token: 0,
            server_timeout_ms: 3000,
            input_delay: InputDelay::Adaptive { target_rollback: 8, max: 5 },
            ticket: None,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClientState {
    Connecting,
    /// Downloading state from the server (late join, reconnect, resync).
    Syncing,
    Playing,
    Rejected(u8),
}

#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct NetStats {
    pub packets_in: u64,
    pub packets_bad: u64,
    /// Number of state hashes that matched the server's.
    pub checksums_ok: u32,
    /// Number of state hashes that did not match the server's.
    pub desyncs: u32,
    /// Completed state downloads.
    pub syncs: u32,
    /// Number of full reconnects caused by server silence.
    pub reconnects: u32,
    pub snapshot_bytes: u64,
    /// Number of updates that stalled because the prediction window was full.
    pub stalls: u32,
    pub rtt_ms: f32,
}

struct Sync {
    id: u32,
    tick: u32,
    total_len: usize,
    chunks: Vec<Option<Vec<u8>>>,
    received: usize,
    last_chunk_ms: u64,
    last_ack_ms: u64,
}

pub struct NetClient<G: Game, T: Transport> {
    transport: T,
    server: T::Addr,
    config: ClientConfig,
    state: ClientState,
    welcome: Option<Welcome>,
    token: u64,
    session: Option<ClientSession<G>>,
    sync: Option<Sync>,
    last_hello_ms: Option<u64>,
    last_request_ms: u64,
    /// Fractional estimate of the tick that input should currently be produced for.
    clock: Option<f64>,
    last_update_ms: Option<u64>,
    last_server_ms: Option<u64>,
    rtt_ms: Option<f32>,
    tick_ms: f64,
    server_sums: BTreeMap<u32, u64>,
    local_sums: BTreeMap<u32, u64>,
    /// Current input delay (ticks).
    delay: u32,
    last_delay_change_ms: u64,
    /// Local inputs sampled ahead of time for future ticks.
    scheduled: BTreeMap<u32, G::Input>,
    last_local: G::Input,
    /// Latest private view from the server: (tick, data).
    private: Option<(u32, Vec<u8>)>,
    stats: NetStats,
}

impl<G: Game, T: Transport> NetClient<G, T> {
    pub fn new(transport: T, server: T::Addr, config: ClientConfig) -> Self {
        NetClient {
            transport,
            server,
            config,
            state: ClientState::Connecting,
            welcome: None,
            token: config.token,
            session: None,
            sync: None,
            last_hello_ms: None,
            last_request_ms: 0,
            clock: None,
            last_update_ms: None,
            last_server_ms: None,
            rtt_ms: None,
            tick_ms: 1000.0 / G::TICK_HZ as f64,
            server_sums: BTreeMap::new(),
            local_sums: BTreeMap::new(),
            delay: match config.input_delay {
                InputDelay::Fixed(d) => d,
                InputDelay::Adaptive { .. } => 0,
            },
            last_delay_change_ms: 0,
            scheduled: BTreeMap::new(),
            last_local: G::Input::default(),
            private: None,
            stats: NetStats::default(),
        }
    }

    /// The latest private data the server's referee sent to this player (`Referee::private_view`)
    /// and the tick it describes; empty for games without a referee.
    pub fn private_view(&self) -> (u32, &[u8]) {
        match &self.private {
            Some((tick, data)) => (*tick, data),
            None => (0, &[]),
        }
    }

    /// The underlying transport (e.g. for QUIC path statistics).
    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn state(&self) -> ClientState {
        self.state
    }

    pub fn session(&self) -> Option<&ClientSession<G>> {
        self.session.as_ref()
    }

    /// For corrupting state in tests and for the presentation layer to enable correction capture.
    pub fn session_mut(&mut self) -> Option<&mut ClientSession<G>> {
        self.session.as_mut()
    }

    pub fn stats(&self) -> NetStats {
        NetStats { rtt_ms: self.rtt_ms.unwrap_or(0.0), ..self.stats }
    }

    /// Current input delay (ticks).
    pub fn input_delay(&self) -> u32 {
        self.delay
    }

    pub fn slot(&self) -> Option<u8> {
        self.welcome.as_ref().map(|w| w.slot)
    }

    /// Token to use when reconnecting.
    pub fn token(&self) -> u64 {
        self.token
    }

    /// Tells the server that this client is leaving.
    pub fn disconnect(&mut self) {
        self.send(&ClientMsg::Bye);
    }

    fn send(&mut self, msg: &ClientMsg<G::Input>) {
        self.transport.send(self.server, &msg.encode());
    }

    fn session_config(&self) -> Option<SessionConfig> {
        self.welcome.as_ref().map(|w| SessionConfig { seed: w.seed, players: w.players })
    }

    fn begin_sync(&mut self, now_ms: u64) {
        self.state = ClientState::Syncing;
        self.sync = None;
        self.clock = None;
        self.scheduled.clear();
        self.last_request_ms = now_ms;
        self.send(&ClientMsg::SnapshotRequest);
    }

    fn on_welcome(&mut self, w: Welcome, now_ms: u64) {
        if self.state != ClientState::Connecting {
            return;
        }
        if w.tick_hz as u32 != G::TICK_HZ || w.players == 0 || w.slot >= w.players {
            self.stats.packets_bad += 1;
            return;
        }
        self.token = w.token;
        let started = w.server_tick > 0;
        self.welcome = Some(w);
        if started {
            self.begin_sync(now_ms);
        } else {
            let w = self.welcome.as_ref().unwrap();
            let cfg = SessionConfig { seed: w.seed, players: w.players };
            self.session = Some(ClientSession::new(
                cfg,
                w.slot as usize,
                w.checksum_interval as u32,
                self.config.max_prediction,
            ));
            self.state = ClientState::Playing;
        }
    }

    fn on_chunk(&mut self, id: u32, tick: u32, total_len: u32, index: u16, payload: Vec<u8>, now_ms: u64) {
        if self.state != ClientState::Syncing {
            return;
        }
        let total_len = total_len as usize;
        let count = total_len.div_ceil(CHUNK_SIZE).max(1);
        match &self.sync {
            Some(s) if s.id > id => return,
            Some(s) if s.id == id => {
                if s.total_len != total_len || s.tick != tick {
                    return;
                }
            }
            _ => {
                self.sync = Some(Sync {
                    id,
                    tick,
                    total_len,
                    chunks: vec![None; count],
                    received: 0,
                    last_chunk_ms: now_ms,
                    last_ack_ms: now_ms,
                });
            }
        }
        let s = self.sync.as_mut().unwrap();
        let i = index as usize;
        let expected = if i + 1 == count { total_len - i * CHUNK_SIZE } else { CHUNK_SIZE };
        if i >= count || payload.len() != expected {
            self.stats.packets_bad += 1;
            return;
        }
        s.last_chunk_ms = now_ms;
        if s.chunks[i].is_none() {
            s.chunks[i] = Some(payload);
            s.received += 1;
        }
        if s.received < count {
            return;
        }

        // Transfer complete: install the state.
        let s = self.sync.take().unwrap();
        let bytes: Vec<u8> = s.chunks.into_iter().flatten().flatten().collect();
        let cfg = self.session_config().expect("cannot sync before Welcome is received");
        // The server sends the state delta-encoded against the initial state; the same base is produced here.
        let base = Sim::<G>::new(cfg).encode();
        let decoded = crate::proto::decompress_state(&base, &bytes)
            .ok()
            .and_then(|raw| Sim::<G>::decode(cfg, &raw).ok());
        match decoded {
            Some(sim) if sim.tick() == s.tick => {
                let w = self.welcome.as_ref().unwrap();
                match self.session.as_mut() {
                    Some(session) => session.reset_to(sim),
                    None => {
                        self.session = Some(ClientSession::from_sim(
                            sim,
                            w.slot as usize,
                            w.checksum_interval as u32,
                            self.config.max_prediction,
                        ))
                    }
                }
                self.server_sums.clear();
                self.local_sums.clear();
                self.clock = None;
                self.state = ClientState::Playing;
                self.stats.syncs += 1;
                self.stats.snapshot_bytes += bytes.len() as u64;
                self.send(&ClientMsg::SnapshotAck { id: s.id, done: true, missing: Vec::new() });
            }
            _ => {
                // Corrupt or inconsistent state: request it again from scratch.
                self.stats.packets_bad += 1;
                self.begin_sync(now_ms);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_frames(
        &mut self,
        server_tick: u32,
        echo_ms: u32,
        first_tick: u32,
        frames: Vec<Vec<G::Input>>,
        checksums: Vec<(u32, u64)>,
        now_ms: u64,
    ) {
        if self.state != ClientState::Playing {
            return;
        }
        let Some(session) = self.session.as_mut() else { return };
        for (k, frame) in frames.iter().enumerate() {
            if let Some(tick) = first_tick.checked_add(k as u32) {
                session.add_confirmed(tick, frame);
            }
        }
        let floor = session.verified_tick();
        for (tick, hash) in checksums {
            if tick >= floor {
                self.server_sums.insert(tick, hash);
            }
        }

        if echo_ms != 0 {
            let sample = (now_ms as u32).wrapping_sub(echo_ms);
            if sample < 10_000 {
                let sample = sample as f32;
                self.rtt_ms = Some(match self.rtt_ms {
                    Some(r) => r * 0.9 + sample * 0.1,
                    None => sample,
                });
            }
        }

        // Input produced now reaches the server after one trip; by then the server will be
        // around `server_tick + rtt`. A jitter margin is added on top.
        if server_tick == 0 {
            return; // match has not started yet
        }
        let rtt_ticks = self.rtt_ms.unwrap_or(0.0) as f64 / self.tick_ms;
        // Since inputs are scheduled `delay` ticks ahead, the simulation can trail by that much.
        let target = server_tick as f64 + rtt_ticks + self.config.margin_ticks - self.delay as f64;
        self.clock = Some(match self.clock {
            None => target,
            Some(c) if (target - c).abs() > 30.0 => target,
            Some(c) => c + (target - c) * 0.1,
        });
    }

    fn on_packet(&mut self, bytes: &[u8], now_ms: u64) {
        self.stats.packets_in += 1;
        let players = self.welcome.as_ref().map_or(0, |w| w.players as usize);
        match ServerMsg::<G::Input>::decode(bytes, players) {
            Ok(ServerMsg::Welcome(w)) => self.on_welcome(w, now_ms),
            Ok(ServerMsg::Reject { reason }) => {
                if self.state == ClientState::Connecting {
                    self.state = ClientState::Rejected(reason);
                }
            }
            Ok(ServerMsg::Frames { server_tick, echo_ms, first_tick, frames, checksums }) => {
                self.on_frames(server_tick, echo_ms, first_tick, frames, checksums, now_ms)
            }
            Ok(ServerMsg::SnapshotChunk { id, tick, total_len, index, payload }) => {
                self.on_chunk(id, tick, total_len, index, payload, now_ms)
            }
            Ok(ServerMsg::Private { tick, data }) => {
                // Packets can be reordered: keep the newest.
                if self.private.as_ref().is_none_or(|(t, _)| tick >= *t) {
                    self.private = Some((tick, data));
                }
            }
            // A frames packet that arrives before Welcome (jitter can reorder) cannot be decoded
            // because the player count is unknown; it is not counted as bad, the server resends.
            Err(_) if self.welcome.is_none() => {}
            Err(_) => self.stats.packets_bad += 1,
        }
    }

    /// Compares local and server hashes; on a desync returns `(tick, local, server)`.
    fn compare_checksums(&mut self) -> Option<(u32, u64, u64)> {
        let session = self.session.as_mut().unwrap();
        for (tick, hash) in session.take_checksums() {
            self.local_sums.insert(tick, hash as u64);
        }
        let mut diverged = None;
        let ticks: Vec<u32> = self.local_sums.keys().copied().collect();
        for tick in ticks {
            if let Some(server) = self.server_sums.remove(&tick) {
                let local = self.local_sums.remove(&tick);
                if local == Some(server) {
                    self.stats.checksums_ok += 1;
                } else if diverged.is_none() {
                    diverged = Some((tick, local.unwrap_or(0), server));
                }
            }
        }
        // Don't let old entries that will never be matched pile up.
        let verified = session.verified_tick();
        while self.local_sums.len() > 64 {
            self.local_sums.pop_first();
        }
        self.server_sums.retain(|t, _| *t + 4096 > verified);
        diverged
    }

    /// In adaptive mode, adjusts the input delay to the measured latency, changing it by at most
    /// one tick per second.
    fn adapt_delay(&mut self, now_ms: u64) {
        let InputDelay::Adaptive { target_rollback, max } = self.config.input_delay else { return };
        let (Some(rtt), Some(clock)) = (self.rtt_ms, self.clock.as_mut()) else { return };
        if now_ms.saturating_sub(self.last_delay_change_ms) < 1000 {
            return;
        }
        // Expected rollback depth with no input delay.
        let depth = rtt as f64 / self.tick_ms + self.config.margin_ticks;
        let desired = (depth - target_rollback as f64).ceil().clamp(0.0, max as f64) as u32;
        if desired > self.delay {
            self.delay += 1;
            *clock -= 1.0;
        } else if desired < self.delay {
            self.delay -= 1;
            *clock += 1.0;
        } else {
            return;
        }
        self.last_delay_change_ms = now_ms;
    }

    fn play(&mut self, now_ms: u64, input: &mut dyn FnMut(u32) -> G::Input) {
        if let (Some(clock), Some(last)) = (self.clock.as_mut(), self.last_update_ms) {
            *clock += now_ms.saturating_sub(last) as f64 / self.tick_ms;
        }
        self.session.as_mut().unwrap().reconcile(self.config.max_catchup_per_update);

        if let Some((tick, local, server)) = self.compare_checksums() {
            self.stats.desyncs += 1;
            // Let the server know about the desync (logging and cheat/bug tracking); then request state.
            self.send(&ClientMsg::Desync { tick, local, server });
            self.begin_sync(now_ms);
            return;
        }

        self.adapt_delay(now_ms);

        let session = self.session.as_mut().unwrap();
        if let Some(clock) = self.clock {
            let target = clock.max(0.0) as u32;
            // Predicting while far behind the server is pointless; catch up with confirmed input first.
            let behind = target.saturating_sub(session.confirmed_end()) as usize;
            if behind <= self.config.max_prediction {
                let mut n = 0;
                while session.predicted_tick() < target && n < self.config.max_predict_per_update {
                    let tick = session.predicted_tick();
                    // Input sampled now is scheduled `delay` ticks later.
                    let planned = tick + self.delay;
                    self.scheduled.entry(planned).or_insert_with(|| {
                        // The server applies the same sanitization; prediction must use the same input.
                        let mut i = input(planned);
                        G::sanitize_input(&mut i);
                        i
                    });
                    // If nothing is scheduled for this tick (the delay just increased), repeat the last input.
                    let local = self.scheduled.get(&tick).copied().unwrap_or(self.last_local);
                    if session.predict(local).is_err() {
                        self.stats.stalls += 1;
                        break;
                    }
                    self.scheduled.remove(&tick);
                    self.last_local = local;
                    n += 1;
                }
            }
        }

        // Past inputs awaiting confirmation + future inputs scheduled in advance (contiguous).
        let mut pending: Vec<(u32, G::Input)> = session.unconfirmed_local().collect();
        let mut next = session.predicted_tick();
        self.scheduled.retain(|t, _| *t >= next);
        while let Some(i) = self.scheduled.get(&next) {
            pending.push((next, *i));
            next += 1;
        }
        let n = pending.len().min(self.config.input_redundancy).min(MAX_INPUTS_PER_PACKET);
        let tail = &pending[pending.len() - n..];
        let msg = ClientMsg::Input {
            ack: session.confirmed_end(),
            client_ms: (now_ms as u32).max(1),
            first_tick: tail.first().map_or(0, |t| t.0),
            inputs: tail.iter().map(|t| t.1).collect(),
        };
        self.send(&msg);
    }

    /// Processes incoming packets, advances the simulation, and sends input to the server.
    /// `input(tick)` produces the local player's input for that tick.
    pub fn update(&mut self, now_ms: u64, input: &mut dyn FnMut(u32) -> G::Input) {
        while let Some((from, bytes)) = self.transport.recv() {
            if from == self.server {
                self.last_server_ms = Some(now_ms);
                self.on_packet(&bytes, now_ms);
            }
        }

        // If the server has been silent for a long time (network outage, app backgrounded),
        // it may have dropped us: reconnect from scratch with the token.
        let silent = self
            .last_server_ms
            .is_some_and(|t| now_ms.saturating_sub(t) > self.config.server_timeout_ms);
        if silent && matches!(self.state, ClientState::Playing | ClientState::Syncing) {
            self.state = ClientState::Connecting;
            self.last_hello_ms = None;
            self.last_server_ms = Some(now_ms);
            self.sync = None;
            self.clock = None;
            self.stats.reconnects += 1;
        }

        match self.state {
            ClientState::Connecting => {
                if self.last_hello_ms.is_none_or(|t| now_ms.saturating_sub(t) >= 250) {
                    self.last_hello_ms = Some(now_ms);
                    self.send(&ClientMsg::Hello {
                        content_id: Sim::<G>::content_id(),
                        token: self.token,
                        ticket: self.config.ticket,
                    });
                }
            }
            ClientState::Syncing => match self.sync.as_mut() {
                None => {
                    if now_ms.saturating_sub(self.last_request_ms) >= 500 {
                        self.begin_sync(now_ms);
                    }
                }
                Some(s) => {
                    if now_ms.saturating_sub(s.last_chunk_ms) > 3000 {
                        self.begin_sync(now_ms);
                    } else if now_ms.saturating_sub(s.last_ack_ms) >= 100 {
                        s.last_ack_ms = now_ms;
                        let missing: Vec<u16> = s
                            .chunks
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.is_none())
                            .map(|(i, _)| i as u16)
                            .take(MAX_MISSING_PER_ACK)
                            .collect();
                        let msg = ClientMsg::SnapshotAck { id: s.id, done: false, missing };
                        self.send(&msg);
                    }
                }
            },
            ClientState::Playing => self.play(now_ms, input),
            ClientState::Rejected(_) => {}
        }
        self.last_update_ms = Some(now_ms);
    }
}
