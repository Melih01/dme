//! Matchmaking lobby: network access to the `Matchmaker`.
//!
//! Flow: the client connects to the lobby and sends its input kind along with a credential; the
//! lobby verifies the credential with the `IdentityProvider`, queues the player and, once the
//! pool fills, returns the match address, slot and a signed join ticket. The client then
//! connects to the match server with that ticket.
//!
//! The protocol runs over unreliable datagrams and tolerates repetition: the client resends its
//! join request at regular intervals until assigned, and the lobby answers every request with
//! the current state. A client that stops resending soon drops out of the queue.
//!
//! The lobby must run over an encrypted transport (QUIC): credentials and tickets authorize
//! their bearer. `LobbyServer::quic` serves the lobby and the matches with the same server
//! identity, so the client pins a single certificate.
//!
//! Packets (first byte `MAGIC`):
//!
//! ```text
//! client → lobby   JOIN     kind(1)  credential(≤ MAX_CREDENTIAL)
//!                  CANCEL
//! lobby → client   QUEUED   waiting(2)
//!                  ASSIGNED match(8) slot(1) port(2) ip_len(1) ip(4|16) ticket(TICKET_LEN)
//!                  REJECTED reason(1)
//! ```
//!
//! Banned or matchmaking-sanctioned players are not queued (`REJECT_BANNED`).

use crate::accounts::{AccountStore, Accounts, Block};
use crate::social::{GuestLogin, Social, SocialStats};
use crate::{Assignment, IdentityProvider, InputKind, Matchmaker, MatchmakerConfig, PlayerId};
use sim_core::Game;
use sim_net::host::MatchReport;
use sim_net::{NetServer, TicketBytes, Transport, UdpTransport, TICKET_LEN};
use sim_quic::{Identity, QuicClient, QuicServer};
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub(crate) const MAGIC: u8 = b'L';
const JOIN: u8 = 1;
const CANCEL: u8 = 2;
const QUEUED: u8 = 1;
const ASSIGNED: u8 = 2;
pub(crate) const REJECTED: u8 = 3;

/// Maximum credential size in bytes.
pub const MAX_CREDENTIAL: usize = 512;
/// The credential could not be verified.
pub const REJECT_CREDENTIAL: u8 = 1;
/// The lobby is full; retry later.
pub const REJECT_BUSY: u8 = 2;
/// The player is banned (or, for quick match, matchmaking-sanctioned). `3` is the social
/// layer's `REJECT_NO_SESSION` code.
pub const REJECT_BANNED: u8 = 4;
/// The name requested for a new account is taken (social layer `HELLO`); no account was created.
pub const REJECT_NAME_TAKEN: u8 = 5;
/// The name requested for a new account is invalid (1-20 bytes); no account was created.
pub const REJECT_NAME_INVALID: u8 = 6;
/// The account was deleted; the session is closed.
pub const REJECT_DELETED: u8 = 7;

/// Interval at which the client resends its join request.
const RESEND_MS: u64 = 500;
/// A player that sends no request for this long drops out of the queue.
const STALE_MS: u64 = 5000;
/// Maximum packets processed per `update` call (flood protection).
const MAX_PACKETS_PER_UPDATE: usize = 4096;

fn kind_to_byte(kind: InputKind) -> u8 {
    match kind {
        InputKind::Touch => 0,
        InputKind::Gamepad => 1,
        InputKind::KeyboardMouse => 2,
    }
}

fn kind_from_byte(b: u8) -> Option<InputKind> {
    match b {
        0 => Some(InputKind::Touch),
        1 => Some(InputKind::Gamepad),
        2 => Some(InputKind::KeyboardMouse),
        _ => None,
    }
}

pub(crate) fn encode_assignment(a: &Assignment) -> Vec<u8> {
    let mut out = vec![MAGIC, ASSIGNED];
    out.extend_from_slice(&a.match_id.to_le_bytes());
    out.push(a.slot);
    out.extend_from_slice(&a.addr.port().to_le_bytes());
    match a.addr.ip() {
        IpAddr::V4(ip) => {
            out.push(4);
            out.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            out.push(16);
            out.extend_from_slice(&ip.octets());
        }
    }
    out.extend_from_slice(&a.ticket);
    out
}

/// Decodes the body of an `ASSIGNED` packet (everything after the first two bytes). The input is untrusted.
pub(crate) fn decode_assignment(body: &[u8]) -> Option<Assignment> {
    let match_id = u64::from_le_bytes(body.get(..8)?.try_into().ok()?);
    let slot = *body.get(8)?;
    let port = u16::from_le_bytes(body.get(9..11)?.try_into().ok()?);
    let ip_len = *body.get(11)? as usize;
    let ip_bytes = body.get(12..12 + ip_len)?;
    let ip = match ip_len {
        4 => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(ip_bytes).ok()?)),
        16 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(ip_bytes).ok()?)),
        _ => return None,
    };
    let rest = &body[12 + ip_len..];
    if rest.len() != TICKET_LEN {
        return None;
    }
    let ticket: TicketBytes = rest.try_into().ok()?;
    Some(Assignment { match_id, addr: SocketAddr::new(ip, port), slot, ticket })
}

/// Derives the ticket signing key from the server identity's private key: it is secret and
/// stays the same across restarts as long as the identity is kept.
pub fn ticket_key(identity: &Identity) -> [u8; 32] {
    blake3::derive_key("sim platform lobby ticket key v1", &identity.key)
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct LobbyStats {
    pub joins: u64,
    pub rejected_credentials: u64,
    pub rejected_busy: u64,
    pub rejected_banned: u64,
    pub packets_bad: u64,
    pub expired: u64,
    pub matches_opened: u64,
}

struct Waiting<A> {
    from: A,
    player: PlayerId,
    last_ms: u64,
}

/// Server side of the lobby: authenticates, manages the queue, opens matches and hands out
/// tickets; also hosts the social layer (guest accounts, friends, rooms; see `social`).
pub struct LobbyServer<G: Game, T: Transport> {
    transport: T,
    provider: Box<dyn IdentityProvider + Send>,
    matchmaker: Matchmaker<G>,
    waiting: Vec<Waiting<T::Addr>>,
    max_waiting: usize,
    stats: LobbyStats,
    social: Social<T::Addr>,
    now_unix: u64,
}

impl<G: Game> LobbyServer<G, QuicServer>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    /// Opens the lobby on `bind` over encrypted QUIC; matches are also served over QUIC with
    /// the same identity. `seed` generates the match seeds.
    pub fn quic(
        bind: SocketAddr,
        identity: &Identity,
        provider: Box<dyn IdentityProvider + Send>,
        config: MatchmakerConfig,
        seed: u64,
    ) -> Result<Self, sim_quic::Error> {
        let transport = QuicServer::bind_with(bind, identity)?;
        let matchmaker = Matchmaker::new(config, ticket_key(identity), seed).with_quic(identity.clone());
        Ok(LobbyServer::new(transport, provider, matchmaker))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.transport.local_addr()
    }
}

impl<G: Game, T: Transport> LobbyServer<G, T>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
    T::Addr: Hash,
{
    pub fn new(transport: T, provider: Box<dyn IdentityProvider + Send>, matchmaker: Matchmaker<G>) -> Self {
        LobbyServer {
            transport,
            provider,
            matchmaker,
            waiting: Vec::new(),
            max_waiting: 10_000,
            stats: LobbyStats::default(),
            social: Social::new(Box::new(Accounts::in_memory()), 1),
            now_unix: 0,
        }
    }

    /// Sets the account store (default: in memory, not persistent; in production
    /// `remote::RemoteAccounts`). `seed` generates account and room ids and must come from an
    /// unpredictable source.
    pub fn with_accounts(self, accounts: impl AccountStore + 'static, seed: u64) -> Self {
        self.with_account_store(Box::new(accounts), seed)
    }

    /// `with_accounts` for when the store type is chosen at runtime.
    pub fn with_account_store(mut self, accounts: Box<dyn AccountStore>, seed: u64) -> Self {
        self.social = Social::new(accounts, seed);
        self
    }

    pub fn stats(&self) -> LobbyStats {
        self.stats
    }

    pub fn social_stats(&self) -> SocialStats {
        self.social.stats()
    }

    /// Who is online right now and where (menu, room, queue, match), sorted by name. For the
    /// operator (the status server's `/online`); never sent to players.
    pub fn online_players(&self) -> Vec<crate::social::OnlinePlayer> {
        self.social.online_players(&self.matchmaker)
    }

    /// Writes account changes to disk immediately (called on shutdown).
    pub fn save(&mut self) -> std::io::Result<()> {
        self.social.save()
    }

    /// Flexible fill for quick match (see `Matchmaker::with_fill`).
    pub fn with_fill(mut self, min_players: u8, wait_secs: u64) -> Self {
        self.matchmaker.set_fill(min_players, wait_secs);
        self
    }

    pub fn matchmaker(&self) -> &Matchmaker<G> {
        &self.matchmaker
    }

    /// Places matches on match hosts on other machines (see `cluster` and `Matchmaker::with_cluster`).
    pub fn with_cluster(mut self, cluster: crate::cluster::ClusterServer, local_fallback: bool) -> Self {
        self.matchmaker = self.matchmaker.with_cluster(cluster, local_fallback);
        self
    }

    /// Number of players waiting in the queue (not yet assigned).
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Processes incoming requests, opens matches from full pools and returns the reports of
    /// finished matches. `now_ms` is a monotonic clock; `now_unix` is used for ticket expiry.
    pub fn update(&mut self, now_ms: u64, now_unix: u64) -> std::io::Result<Vec<(u64, MatchReport)>> {
        self.now_unix = now_unix;
        self.matchmaker.set_time(now_unix);
        for _ in 0..MAX_PACKETS_PER_UPDATE {
            let Some((from, data)) = self.transport.recv() else { break };
            self.handle(from, &data, now_ms);
        }

        // Players that stopped resending, or were sanctioned in the meantime, drop out of the queue.
        let (matchmaker, stats, social) = (&mut self.matchmaker, &mut self.stats, &self.social);
        self.waiting.retain(|w| {
            let alive = now_ms.saturating_sub(w.last_ms) < STALE_MS && social.block(w.player) == Block::None;
            if !alive && matchmaker.cancel(w.player) {
                stats.expired += 1;
            }
            alive
        });

        self.stats.matches_opened += self.matchmaker.update(now_unix)? as u64;
        // Assigned players leave the waiting list; they receive the assignment on their next request.
        let matchmaker = &self.matchmaker;
        self.waiting.retain(|w| matchmaker.assignment(w.player).is_none());
        let reports = self.matchmaker.reap();
        for (id, _) in &reports {
            self.social.match_finished(*id);
        }
        self.social.update(now_ms)?;
        Ok(reports)
    }

    fn handle(&mut self, from: T::Addr, data: &[u8], now_ms: u64) {
        match data {
            [MAGIC, JOIN, kind, credential @ ..] if credential.len() <= MAX_CREDENTIAL => {
                let Some(kind) = kind_from_byte(*kind) else {
                    self.stats.packets_bad += 1;
                    return;
                };
                // A guest secret (`guest` + 32 bytes) goes to the social layer's accounts; anything else to the provider.
                let verified = match self.social.guest_login(credential, self.now_unix) {
                    GuestLogin::Player(player) => Ok(player),
                    GuestLogin::NotGuest => self.provider.verify(credential).map_err(|_| REJECT_CREDENTIAL),
                    GuestLogin::Rejected => Err(REJECT_CREDENTIAL),
                    GuestLogin::Banned => Err(REJECT_BANNED),
                    // Waiting for the backend: the client will resend the request.
                    GuestLogin::Pending => return,
                };
                let verified = verified.and_then(|p| if self.social.block(p) == Block::None { Ok(p) } else { Err(REJECT_BANNED) });
                let player = match verified {
                    Ok(player) => player,
                    Err(reason) => {
                        if reason == REJECT_BANNED {
                            self.stats.rejected_banned += 1;
                        } else {
                            self.stats.rejected_credentials += 1;
                        }
                        self.transport.send(from, &[MAGIC, REJECTED, reason]);
                        return;
                    }
                };
                if let Some(assignment) = self.matchmaker.assignment(player) {
                    self.transport.send(from, &encode_assignment(&assignment));
                    return;
                }
                match self.waiting.iter_mut().find(|w| w.player == player) {
                    Some(w) => {
                        // The same player may arrive from a new connection (reconnect).
                        w.from = from;
                        w.last_ms = now_ms;
                    }
                    None => {
                        if self.waiting.len() >= self.max_waiting {
                            self.stats.rejected_busy += 1;
                            self.transport.send(from, &[MAGIC, REJECTED, REJECT_BUSY]);
                            return;
                        }
                        self.matchmaker.enqueue(player, kind);
                        self.waiting.push(Waiting { from, player, last_ms: now_ms });
                        self.stats.joins += 1;
                    }
                }
                let ahead = (self.matchmaker.queued(kind).min(u16::MAX as usize) as u16).to_le_bytes();
                self.transport.send(from, &[MAGIC, QUEUED, ahead[0], ahead[1]]);
            }
            [MAGIC, CANCEL] => {
                if let Some(i) = self.waiting.iter().position(|w| w.from == from) {
                    let w = self.waiting.swap_remove(i);
                    self.matchmaker.cancel(w.player);
                }
            }
            [MAGIC, kind, body @ ..] => {
                let transport = &mut self.transport;
                let handled = self.social.handle(
                    from,
                    *kind,
                    body,
                    now_ms,
                    self.now_unix,
                    &mut self.matchmaker,
                    &mut |to, data| transport.send(to, data),
                );
                if !handled {
                    self.stats.packets_bad += 1;
                }
            }
            _ => self.stats.packets_bad += 1,
        }
    }

    /// Stops all matches.
    pub fn shutdown(&mut self) -> Vec<(u64, MatchReport)> {
        self.waiting.clear();
        let _ = self.social.save();
        self.matchmaker.shutdown()
    }
}

#[derive(Copy, Clone, Debug)]
pub enum LobbyStatus {
    /// No reply from the lobby yet.
    Connecting,
    /// Queued; `waiting` is the number of players waiting in the same pool (including this one).
    Queued { waiting: u16 },
    Assigned(Assignment),
    /// One of the `REJECT_*` reasons.
    Rejected(u8),
}

/// Client side of the lobby.
pub struct LobbyClient<T: Transport> {
    transport: T,
    server: T::Addr,
    join: Vec<u8>,
    last_send_ms: Option<u64>,
    status: LobbyStatus,
    /// Address used when the lobby leaves the match address unspecified (0.0.0.0 / ::): the lobby's own address.
    fallback_ip: Option<IpAddr>,
}

impl LobbyClient<QuicClient> {
    /// Connects to the lobby over encrypted QUIC, accepting only a server that presents
    /// `certificate`. The match server presents the same certificate.
    pub fn quic(
        lobby: SocketAddr,
        certificate: &[u8],
        credential: &[u8],
        kind: InputKind,
    ) -> Result<Self, sim_quic::Error> {
        let transport = QuicClient::connect(lobby, certificate)?;
        let mut client = LobbyClient::new(transport, sim_quic::Server, credential, kind)?;
        client.fallback_ip = Some(lobby.ip());
        Ok(client)
    }
}

impl<T: Transport> LobbyClient<T> {
    pub fn new(transport: T, server: T::Addr, credential: &[u8], kind: InputKind) -> Result<Self, sim_quic::Error> {
        if credential.len() > MAX_CREDENTIAL {
            return Err("credential too long".into());
        }
        let mut join = vec![MAGIC, JOIN, kind_to_byte(kind)];
        join.extend_from_slice(credential);
        Ok(LobbyClient { transport, server, join, last_send_ms: None, status: LobbyStatus::Connecting, fallback_ip: None })
    }

    pub fn status(&self) -> LobbyStatus {
        self.status
    }

    /// Call regularly (e.g. every frame); resends the request until assigned or rejected.
    pub fn poll(&mut self, now_ms: u64) -> LobbyStatus {
        while let Some((_, data)) = self.transport.recv() {
            if matches!(self.status, LobbyStatus::Assigned(_) | LobbyStatus::Rejected(_)) {
                continue;
            }
            match data.as_slice() {
                [MAGIC, QUEUED, a, b] => self.status = LobbyStatus::Queued { waiting: u16::from_le_bytes([*a, *b]) },
                [MAGIC, REJECTED, reason] => self.status = LobbyStatus::Rejected(*reason),
                [MAGIC, ASSIGNED, body @ ..] => {
                    if let Some(mut assignment) = decode_assignment(body) {
                        if assignment.addr.ip().is_unspecified() {
                            if let Some(ip) = self.fallback_ip {
                                assignment.addr.set_ip(ip);
                            }
                        }
                        self.status = LobbyStatus::Assigned(assignment);
                    }
                }
                _ => {}
            }
        }
        let waiting = matches!(self.status, LobbyStatus::Connecting | LobbyStatus::Queued { .. });
        if waiting && self.last_send_ms.is_none_or(|t| now_ms.saturating_sub(t) >= RESEND_MS) {
            self.last_send_ms = Some(now_ms);
            self.transport.send(self.server, &self.join);
        }
        self.status
    }

    /// Leaves the queue. Has no effect if an assignment has already been made.
    pub fn cancel(&mut self) {
        self.transport.send(self.server, &[MAGIC, CANCEL]);
        self.status = LobbyStatus::Connecting;
        self.last_send_ms = Some(u64::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignment_roundtrip_and_garbage() {
        for addr in ["203.0.113.7:47001", "[2001:db8::5]:9"] {
            let a = Assignment { match_id: 0x0102_0304_0506_0708, addr: addr.parse().unwrap(), slot: 3, ticket: [0xAB; TICKET_LEN] };
            let bytes = encode_assignment(&a);
            let b = decode_assignment(&bytes[2..]).unwrap();
            assert_eq!((b.match_id, b.addr, b.slot, b.ticket), (a.match_id, a.addr, a.slot, a.ticket));
            // Truncated or extended packets are rejected.
            for cut in 2..bytes.len() {
                assert!(decode_assignment(&bytes[2..cut]).is_none());
            }
            let mut long = bytes.clone();
            long.push(0);
            assert!(decode_assignment(&long[2..]).is_none());
        }
        // Invalid address family.
        let mut bad = encode_assignment(&Assignment {
            match_id: 1,
            addr: "1.2.3.4:5".parse().unwrap(),
            slot: 0,
            ticket: [0; TICKET_LEN],
        });
        bad[13] = 5;
        assert!(decode_assignment(&bad[2..]).is_none());
    }

    #[test]
    fn ticket_key_depends_on_identity_key() {
        let a = Identity { certificate: vec![1], key: vec![1, 2, 3] };
        let b = Identity { certificate: vec![1], key: vec![1, 2, 4] };
        assert_eq!(ticket_key(&a), ticket_key(&a));
        assert_ne!(ticket_key(&a), ticket_key(&b));
    }
}
