//! Platform and backend boundary: the identity provider interface and a development matchmaker.
//!
//! The game server knows nothing about accounts, stores or platforms; it only recognizes the join
//! ticket signed by the matchmaker. Steam, Google Play and Apple each live in this layer as an
//! `IdentityProvider`.
//!
//! STATUS: guest accounts, friends and rooms (`accounts`, `social`), a development identity
//! provider (`DevIdentity`), an in-process matchmaker and an encrypted lobby that exposes it over
//! the network (`lobby`) are implemented. Steam/Google/Apple providers and a Nakama
//! bridge are not written; they cannot be verified without the respective SDKs and accounts.

pub mod accounts;
pub mod cluster;
pub mod lobby;
pub mod remote;
pub mod social;

use sim_core::{Game, SessionConfig};
use sim_math::Rng;
use sim_net::host::{spawn_match, spawn_match_on, MatchHandle, MatchLimits, MatchReport};
use sim_quic::{Identity, QuicServer};
use sim_net::{Auth, JoinTicket, NetServer, ServerConfig, TicketBytes, UdpTransport};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::marker::PhantomData;
use std::net::{IpAddr, SocketAddr};

/// Identity of a player account in the backend (platform-independent).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlayerId(pub u64);

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum IdentityError {
    Malformed,
    Rejected,
}

/// Verifies a platform's (Steam, Google Play, Apple) identity proof and maps it to a player account.
/// Verification always happens on the server; the client's claims are not trusted.
pub trait IdentityProvider {
    fn name(&self) -> &'static str;
    fn verify(&self, credential: &[u8]) -> Result<PlayerId, IdentityError>;
}

/// Development provider: accepts a credential of the form `dev:<number>` as is.
/// Provides no security whatsoever; must not be present in production builds.
pub struct DevIdentity;

impl IdentityProvider for DevIdentity {
    fn name(&self) -> &'static str {
        "dev"
    }

    fn verify(&self, credential: &[u8]) -> Result<PlayerId, IdentityError> {
        let text = std::str::from_utf8(credential).map_err(|_| IdentityError::Malformed)?;
        let id = text.strip_prefix("dev:").ok_or(IdentityError::Malformed)?;
        id.parse().map(PlayerId).map_err(|_| IdentityError::Malformed)
    }
}

/// Provider that accepts no external identity proof: the lobby can only be entered with a guest
/// account (see `social`). The default for production servers.
pub struct NoIdentity;

impl IdentityProvider for NoIdentity {
    fn name(&self) -> &'static str {
        "none"
    }

    fn verify(&self, _credential: &[u8]) -> Result<PlayerId, IdentityError> {
        Err(IdentityError::Rejected)
    }
}

/// Matchmaking pool. For fairness, players are by default only matched with others using the
/// same input kind.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputKind {
    Touch,
    Gamepad,
    KeyboardMouse,
}

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The match a player is to join.
#[derive(Copy, Clone, Debug)]
pub struct Assignment {
    pub match_id: u64,
    pub addr: SocketAddr,
    pub slot: u8,
    pub ticket: TicketBytes,
}

#[derive(Copy, Clone, Debug)]
pub struct MatchmakerConfig {
    pub players_per_match: u8,
    /// Interface the match servers listen on.
    pub bind_ip: IpAddr,
    /// Address advertised to clients (differs from `bind_ip` behind NAT or a load balancer).
    pub public_ip: IpAddr,
    /// UDP port range for matches (inclusive). `None`: the operating system picks a random
    /// port. Used to open only a narrow range in the firewall.
    pub match_ports: Option<(u16, u16)>,
    pub ticket_lifetime_secs: u64,
    pub checksum_interval: u32,
    pub client_timeout_ms: u64,
    pub limits: MatchLimits,
}

/// In-process matchmaker and match allocator. A development stand-in for a production backend
/// (e.g. Nakama plus a fleet manager); its interface carries the same responsibilities:
/// queue, pool, open a match, issue tickets.
pub struct Matchmaker<G: Game> {
    config: MatchmakerConfig,
    key: [u8; 32],
    rng: Rng,
    queues: BTreeMap<InputKind, VecDeque<PlayerId>>,
    /// Queue entry time (unix seconds); only used for flexible filling via `with_fill`.
    queued_at: BTreeMap<PlayerId, u64>,
    /// If at least this many players have waited `fill_wait_secs`, a match opens before the queue fills.
    min_players: u8,
    fill_wait_secs: u64,
    assignments: BTreeMap<PlayerId, Assignment>,
    /// Latest clock seen (unix seconds); tickets handed out again are re-signed from it.
    now_unix: u64,
    running: Vec<(u64, MatchHandle)>,
    next_match_id: u64,
    /// If set, matches are opened over encrypted QUIC with this identity; otherwise plain UDP (tests only).
    identity: Option<Identity>,
    /// Match hosts on other machines (see `cluster`); `None`: every match runs in this process.
    cluster: Option<cluster::ClusterServer>,
    /// With a cluster: whether matches may still open in this process when no host has room.
    local_fallback: bool,
    /// Matches sent to a host and not confirmed yet: their players get tickets once the host answers.
    pending: BTreeMap<u64, Pending>,
    /// Matches confirmed running on a host.
    remote: BTreeSet<u64>,
    /// Reports from hosts waiting for the next `reap`.
    finished: Vec<(u64, MatchReport)>,
    _game: PhantomData<G>,
}

/// Players of a match that is being opened on a match host.
struct Pending {
    players: Vec<PlayerId>,
    /// Quick-match pool to put the players back into if the match cannot be opened (rooms: none).
    requeue: Option<InputKind>,
}

impl<G: Game> Matchmaker<G>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    /// `key`: signing key shared with the match servers; must come from an unpredictable source
    /// (the operating system's random number generator). `seed`: for match seeds.
    pub fn new(config: MatchmakerConfig, key: [u8; 32], seed: u64) -> Self {
        assert!(config.players_per_match > 0);
        Matchmaker {
            config,
            key,
            rng: Rng::new(seed, 17),
            queues: BTreeMap::new(),
            queued_at: BTreeMap::new(),
            min_players: config.players_per_match,
            fill_wait_secs: 0,
            assignments: BTreeMap::new(),
            now_unix: 0,
            running: Vec::new(),
            next_match_id: 1,
            identity: None,
            cluster: None,
            local_fallback: true,
            pending: BTreeMap::new(),
            remote: BTreeSet::new(),
            finished: Vec::new(),
            _game: PhantomData,
        }
    }

    /// Opens matches over encrypted QUIC. All matches present the same identity (certificate);
    /// the client pins a single certificate. Since the ticket authorizes its bearer, matches
    /// must always be opened this way in production.
    pub fn with_quic(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Places matches on the match hosts that register with `cluster`. With `local_fallback` a match
    /// opens in this process when no host has room (handy while migrating); without it players wait
    /// in the queue. Match numbers start from the current time, so a restarted lobby never reuses
    /// the number of a match that is still running on a host.
    pub fn with_cluster(mut self, cluster: cluster::ClusterServer, local_fallback: bool) -> Self {
        self.next_match_id = self.next_match_id.max(now_unix_secs() * 1000);
        self.cluster = Some(cluster);
        self.local_fallback = local_fallback;
        self
    }

    pub fn cluster(&self) -> Option<&cluster::ClusterServer> {
        self.cluster.as_ref()
    }

    /// Flexible filling: even if `players_per_match` players have not accumulated in the queue, if at least
    /// `min_players` are waiting and the first has waited `wait_secs` seconds, a match opens with those
    /// waiting (at most `players_per_match`). Default: full matches only.
    pub fn with_fill(mut self, min_players: u8, wait_secs: u64) -> Self {
        self.set_fill(min_players, wait_secs);
        self
    }

    pub fn set_fill(&mut self, min_players: u8, wait_secs: u64) {
        self.min_players = min_players.clamp(1, self.config.players_per_match);
        self.fill_wait_secs = wait_secs;
    }

    /// Queues the player. Returns `false` if already queued or assigned to a match.
    pub fn enqueue(&mut self, player: PlayerId, kind: InputKind) -> bool {
        if self.assignments.contains_key(&player) || self.queues.values().any(|q| q.contains(&player)) {
            return false;
        }
        self.queues.entry(kind).or_default().push_back(player);
        self.queued_at.insert(player, now_unix_secs());
        true
    }

    pub fn cancel(&mut self, player: PlayerId) -> bool {
        let mut removed = false;
        for q in self.queues.values_mut() {
            let before = q.len();
            q.retain(|p| *p != player);
            removed |= q.len() != before;
        }
        self.queued_at.remove(&player);
        removed
    }

    pub fn queued(&self, kind: InputKind) -> usize {
        self.queues.get(&kind).map_or(0, |q| q.len())
    }

    /// Open matches, local and on hosts (including those still being opened).
    pub fn running_matches(&self) -> usize {
        self.running.len() + self.remote.len() + self.pending.len()
    }

    /// Opens a match server on a single port.
    fn spawn_on(&self, port: u16, server: ServerConfig) -> std::io::Result<MatchHandle> {
        let bind = SocketAddr::new(self.config.bind_ip, port);
        match &self.identity {
            Some(identity) => {
                let transport = QuicServer::bind_with(bind, identity).map_err(std::io::Error::other)?;
                let addr = transport.local_addr();
                spawn_match_on::<G, _>(transport, addr, server, self.config.limits)
            }
            None => spawn_match::<G>(bind, server, self.config.limits),
        }
    }

    /// Opens a match server: on the first free port in the range if one is given, otherwise on a random port.
    fn spawn(&self, server: ServerConfig) -> std::io::Result<MatchHandle> {
        let Some((first, last)) = self.config.match_ports else {
            return self.spawn_on(0, server);
        };
        for port in first..=last {
            // Ports of running matches are skipped; a port held by another process fails to bind.
            if self.running.iter().any(|(_, h)| h.addr().port() == port) {
                continue;
            }
            if let Ok(handle) = self.spawn_on(port, server) {
                return Ok(handle);
            }
        }
        Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, format!("no free port in range {first}-{last}")))
    }

    /// Opens matches from full pools. Returns the number of matches opened.
    pub fn update(&mut self, now_unix: u64) -> std::io::Result<usize> {
        self.set_time(now_unix);
        self.poll_cluster();
        let max = self.config.players_per_match as usize;
        let min = self.min_players as usize;
        let mut opened = 0;
        let kinds: Vec<InputKind> = self.queues.keys().copied().collect();
        for kind in kinds {
            loop {
                let queue = &self.queues[&kind];
                let waited = queue
                    .front()
                    .and_then(|p| self.queued_at.get(p))
                    .is_some_and(|t| now_unix.saturating_sub(*t) >= self.fill_wait_secs);
                let n = if queue.len() >= max {
                    max
                } else if queue.len() >= min && waited {
                    queue.len()
                } else {
                    break;
                };
                let players: Vec<PlayerId> = queue.iter().take(n).copied().collect();
                // If the match cannot be opened (e.g. no ports left), the players stay queued.
                self.open_players(&players, now_unix, Some(kind))?;
                self.queues.get_mut(&kind).unwrap().drain(..n);
                for p in &players {
                    self.queued_at.remove(p);
                }
                opened += 1;
            }
        }
        Ok(opened)
    }

    /// Immediately opens a match with the given players (slots in this order) and issues each a ticket;
    /// ignores the queue. Used by rooms. Returns the match ID.
    /// With a cluster the players' assignments appear once the host confirms the match (within
    /// milliseconds); until then they count as busy.
    pub fn open_match(&mut self, players: &[PlayerId], now_unix: u64) -> std::io::Result<u64> {
        self.open_players(players, now_unix, None)
    }

    fn open_players(&mut self, players: &[PlayerId], now_unix: u64, requeue: Option<InputKind>) -> std::io::Result<u64> {
        self.set_time(now_unix);
        if players.is_empty() || players.len() > u8::MAX as usize {
            return Err(std::io::Error::other("a match requires 1-255 players"));
        }
        let match_id = self.next_match_id;
        if let Some(cluster) = &mut self.cluster {
            if let Some(host) = cluster.pick_host(None) {
                let request = cluster::OpenRequest {
                    match_id,
                    players: players.len() as u8,
                    checksum_interval: self.config.checksum_interval,
                    timeout_ms: self.config.client_timeout_ms,
                    max_seconds: self.config.limits.max_seconds,
                    empty_timeout_ms: self.config.limits.empty_timeout_ms,
                    start_timeout_ms: self.config.limits.start_timeout_ms,
                };
                if cluster.open(host, &request) {
                    self.next_match_id += 1;
                    self.pending.insert(match_id, Pending { players: players.to_vec(), requeue });
                    return Ok(match_id);
                }
            }
            if !self.local_fallback {
                return Err(std::io::Error::other("no match host has room"));
            }
        }
        let server = ServerConfig {
            session: SessionConfig { seed: self.rng.next_u64(), players: players.len() as u8 },
            checksum_interval: self.config.checksum_interval,
            timeout_ms: self.config.client_timeout_ms,
            token_seed: self.rng.next_u64(),
            auth: Some(Auth { key: self.key, match_id }),
        };
        let handle = self.spawn(server)?;
        self.next_match_id += 1;
        let addr = SocketAddr::new(self.config.public_ip, handle.addr().port());
        for (slot, player) in players.iter().enumerate() {
            let ticket = JoinTicket {
                match_id,
                slot: slot as u8,
                player_id: player.0,
                expires_unix: now_unix + self.config.ticket_lifetime_secs,
            };
            self.assignments
                .insert(*player, Assignment { match_id, addr, slot: slot as u8, ticket: ticket.sign(&self.key) });
        }
        self.running.push((match_id, handle));
        Ok(match_id)
    }

    /// Handles what the match hosts reported: confirmed matches hand out tickets, failed ones put
    /// their players back in the queue, finished and lost ones free their players.
    fn poll_cluster(&mut self) {
        let Some(cluster) = &mut self.cluster else { return };
        for event in cluster.poll() {
            match event {
                cluster::ClusterEvent::Opened { match_id, addr } => {
                    let Some(pending) = self.pending.remove(&match_id) else { continue };
                    for (slot, player) in pending.players.iter().enumerate() {
                        let ticket = JoinTicket {
                            match_id,
                            slot: slot as u8,
                            player_id: player.0,
                            expires_unix: self.now_unix + self.config.ticket_lifetime_secs,
                        };
                        self.assignments
                            .insert(*player, Assignment { match_id, addr, slot: slot as u8, ticket: ticket.sign(&self.key) });
                    }
                    self.remote.insert(match_id);
                }
                cluster::ClusterEvent::Failed { match_id } => self.abandon(match_id),
                cluster::ClusterEvent::Finished { match_id, report } => {
                    self.pending.remove(&match_id);
                    self.remote.remove(&match_id);
                    self.assignments.retain(|_, a| a.match_id != match_id);
                    // Also kept when the lobby does not know the match (it started before a lobby
                    // restart): its result still has to be stored.
                    self.finished.push((match_id, *report));
                }
                cluster::ClusterEvent::Lost { match_ids } => {
                    for match_id in match_ids {
                        if self.pending.contains_key(&match_id) {
                            self.abandon(match_id);
                        } else if self.remote.remove(&match_id) {
                            self.assignments.retain(|_, a| a.match_id != match_id);
                            self.finished.push((match_id, cluster::empty_report()));
                        }
                    }
                }
            }
        }
    }

    /// A match that could not be opened: quick-match players go back to the front of their queue,
    /// a room's match ends without a result (the room can start again).
    fn abandon(&mut self, match_id: u64) {
        let Some(pending) = self.pending.remove(&match_id) else { return };
        match pending.requeue {
            Some(kind) => {
                let queue = self.queues.entry(kind).or_default();
                for player in pending.players.iter().rev() {
                    queue.push_front(*player);
                    self.queued_at.insert(*player, 0);
                }
            }
            None => self.finished.push((match_id, cluster::empty_report())),
        }
    }

    /// Players in a match (assigned, or waiting for a match host to open theirs) and players in a
    /// queue, each with `true` when in a match. Sorted by player.
    pub fn busy_players(&self) -> Vec<(PlayerId, bool)> {
        let mut out: BTreeMap<PlayerId, bool> = BTreeMap::new();
        for q in self.queues.values() {
            for p in q {
                out.insert(*p, false);
            }
        }
        for p in self.pending.values().flat_map(|p| p.players.iter()).chain(self.assignments.keys()) {
            out.insert(*p, true);
        }
        out.into_iter().collect()
    }

    /// Is the player queued or in a match?
    pub fn is_busy(&self, player: PlayerId) -> bool {
        self.assignments.contains_key(&player)
            || self.queues.values().any(|q| q.contains(&player))
            || self.pending.values().any(|p| p.players.contains(&player))
    }

    /// Advances the clock used for tickets handed out again by [`Matchmaker::assignment`].
    pub fn set_time(&mut self, now_unix: u64) {
        self.now_unix = self.now_unix.max(now_unix);
    }

    /// The match the player is assigned to (if any). A reconnecting player gets the same match and
    /// slot again, with a ticket re-signed from the latest clock (see [`Matchmaker::set_time`]), so
    /// a player who returns after the original ticket expired can still rejoin.
    pub fn assignment(&self, player: PlayerId) -> Option<Assignment> {
        let mut a = *self.assignments.get(&player)?;
        let ticket = JoinTicket {
            match_id: a.match_id,
            slot: a.slot,
            player_id: player.0,
            expires_unix: self.now_unix + self.config.ticket_lifetime_secs,
        };
        a.ticket = ticket.sign(&self.key);
        Some(a)
    }

    /// Collects finished matches and lets their players queue again.
    pub fn reap(&mut self) -> Vec<(u64, MatchReport)> {
        let mut done = std::mem::take(&mut self.finished);
        let mut i = 0;
        while i < self.running.len() {
            if self.running[i].1.is_finished() {
                let (id, handle) = self.running.swap_remove(i);
                self.assignments.retain(|_, a| a.match_id != id);
                done.push((id, handle.wait()));
            } else {
                i += 1;
            }
        }
        done.sort_by_key(|d| d.0);
        done
    }

    /// Stops the matches running in this process. Matches on hosts keep running; their results
    /// reach the lobby once it is back.
    pub fn shutdown(&mut self) -> Vec<(u64, MatchReport)> {
        self.assignments.clear();
        self.pending.clear();
        self.remote.clear();
        let mut done: Vec<_> = self.running.drain(..).map(|(id, h)| (id, h.stop())).collect();
        done.sort_by_key(|d| d.0);
        done
    }
}
