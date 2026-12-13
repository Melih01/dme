//! The lobby's social layer: guest-account sessions, friends and rooms.
//!
//! Uses the same encrypted connection and packet prefix (`MAGIC`) as the lobby. Flow:
//!
//! 1. The client sends `HELLO` with the 32-byte secret key stored on its device; the account is
//!    created if it does not exist. The lobby binds the connection (QUIC connection ID) to the
//!    account and replies with `PROFILE`.
//!    `HELLO` may also carry the name the player chose: a new account is only created with that name; if the
//!    name is taken or invalid, no account is created (`REJECT_NAME_TAKEN` / `REJECT_NAME_INVALID`)
//!    and the player retries with another name. The name is ignored for an existing account.
//! 4. The player can delete their account (`OP_DELETE_ACCOUNT`): the account, its friendships and requests
//!    are deleted and the session closes with `REJECT_DELETED`. A player with an active penalty cannot delete.
//! 2. The client sends a `PING` once per second containing digests of the state packets it holds.
//!    The lobby rebuilds every state packet (profile, room, friends, requests, room list) and
//!    sends only those whose digest changed. If the room's match has started, `ASSIGNED` is sent as well.
//! 3. Commands (`CMD`) carry a sequence number and are repeated until answered; the lobby applies each number
//!    once and reports the result in `PROFILE` (`ack`, `result`).
//!
//! State lives in the lobby's memory; only accounts, friendships and pending friend requests
//! are persistent (`accounts::AccountStore`: a PostgreSQL backend in production, see `remote`). Rooms and
//! match invites are lost when the lobby restarts.
//!
//! If the account store cannot answer a command immediately (`Outcome::Pending`, waiting for a reply
//! from the backend), the lobby does not acknowledge it; the client repeats the command and gets
//! the result once the reply arrives.
//! The same applies to `HELLO`: the lobby stays silent until the reply arrives, and the client repeats.
//!
//! A banned player (`Block::Banned`) cannot enter the lobby (`REJECT_BANNED`) and any existing session is closed;
//! a player with a matchmaking penalty (`Block::Matchmaking`) can enter but cannot start a match (`RESULT_BANNED`).
//!
//! Match invites: a player invites online friends (`INVITE`); an invite is valid for `INVITE_MS`.
//! If the inviter is not in a room, a private "party" room (at most
//! `MAX_ROOM_PLAYERS` players) is created for them. Whoever accepts (`INVITE_ACCEPT`) joins the inviter's room.
//! Once no invites are pending in the party room (all accepted, declined or expired) and the room has at least
//! two players, the match starts automatically; with a single invite, that is the moment of
//! acceptance. The owner can also press "start" without waiting. The assignment goes to everyone via `ASSIGNED`.
//!
//! ```text
//! client → lobby   HELLO   flag(1: 1 = create if missing) key(32) [name]   (name: new account's name)
//!                  PING    digests(7 × 4)   (older clients send 5 or 6 digests; the SEARCH
//!                                           packet only goes to clients that send 7 digests)
//!                  CMD     seq(4) op(1) ...
//! lobby → client   PROFILE ack(4) result(1) id(8) name
//!                  ROOM    room(4) [owner(8) max(1) open(1) playing(1) name member_count(1) {id(8) name}*]
//!                  FRIENDS count(1) {id(8) status(1) room(4) name}*
//!                  REQUESTS incoming(1) {id(8) name}* outgoing(1) {id(8) name}*
//!                  ROOMS   count(1) {room(4) members(1) max(1) name owner_name}*
//!                  INVITES incoming(1) {id(8) name}* outgoing(1) {id(8)}*
//!                  SEARCH  count(1) {id(8) relation(1) name}*   results of the last player search;
//!                          relation: 0 none, 1 friend, 2 request sent, 3 request received
//! name = length(1) UTF-8 bytes
//! ```

use crate::accounts::{self, AccountStore, Block, Login, Outcome};
use crate::lobby::{
    decode_assignment, encode_assignment, MAGIC, REJECTED, REJECT_BANNED, REJECT_CREDENTIAL, REJECT_DELETED,
    REJECT_NAME_INVALID, REJECT_NAME_TAKEN,
};
use crate::{Assignment, Matchmaker, PlayerId};
use sim_core::Game;
use sim_math::Rng;
use sim_net::{NetServer, Transport, UdpTransport};
use sim_quic::{QuicClient, QuicServer};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};

pub(crate) const HELLO: u8 = 3;
pub(crate) const CMD: u8 = 4;
pub(crate) const PING: u8 = 5;
const PROFILE: u8 = 10;
const ROOM: u8 = 11;
const FRIENDS: u8 = 12;
const REQUESTS: u8 = 13;
const ROOMS: u8 = 14;
const INVITES: u8 = 15;
const SEARCH: u8 = 16;
/// Number of state packets (profile, room, friends, requests, room list, invites, search).
const SLOTS: usize = 7;
/// Minimum number of digests sent by older clients.
const MIN_SLOTS: usize = 5;
const ASSIGNED: u8 = 2;

/// Request from a connection without a session; the client should send `HELLO` again.
pub const REJECT_NO_SESSION: u8 = 3;

const OP_SET_NAME: u8 = 1;
const OP_FRIEND_ADD: u8 = 2;
const OP_FRIEND_ACCEPT: u8 = 3;
const OP_FRIEND_REMOVE: u8 = 4;
const OP_ROOM_CREATE: u8 = 5;
const OP_ROOM_JOIN: u8 = 6;
const OP_ROOM_LEAVE: u8 = 7;
const OP_ROOM_START: u8 = 8;
const OP_INVITE: u8 = 9;
const OP_INVITE_ACCEPT: u8 = 10;
const OP_INVITE_DECLINE: u8 = 11;
/// Friend request by player name (the server resolves the ID).
const OP_FRIEND_ADD_NAME: u8 = 12;
/// Player search (by name, including similar names); results arrive in the `SEARCH` packet. An empty query
/// clears the results.
const OP_FRIEND_SEARCH: u8 = 13;
/// Deletes the account; on success the reply is `REJECTED` + `REJECT_DELETED` (the session closes).
const OP_DELETE_ACCOUNT: u8 = 14;

/// Relation to a player in the search results.
pub const RELATION_NONE: u8 = 0;
pub const RELATION_FRIEND: u8 = 1;
pub const RELATION_OUTGOING: u8 = 2;
pub const RELATION_INCOMING: u8 = 3;

/// Results of room operations (account results are `accounts::Outcome` values).
pub const RESULT_ROOM_NOT_FOUND: u8 = 20;
pub const RESULT_ROOM_FULL: u8 = 21;
pub const RESULT_ROOM_PLAYING: u8 = 22;
pub const RESULT_NOT_OWNER: u8 = 23;
pub const RESULT_NOT_IN_ROOM: u8 = 24;
pub const RESULT_SERVER_BUSY: u8 = 25;
pub const RESULT_BAD_REQUEST: u8 = 26;
/// Someone in the room is in another match or in the quick-match queue.
pub const RESULT_PLAYER_BUSY: u8 = 27;
/// The invited friend is offline.
pub const RESULT_FRIEND_OFFLINE: u8 = 28;
/// The invited player is not a friend.
pub const RESULT_NOT_FRIENDS: u8 = 29;
/// No invite, or it has expired.
pub const RESULT_INVITE_EXPIRED: u8 = 30;
/// Invite sent.
pub const RESULT_INVITE_SENT: u8 = 31;
/// Someone in the room (or the player themselves) is banned or has a matchmaking penalty: no match can start.
pub const RESULT_BANNED: u8 = 32;

/// Friend status.
pub const FRIEND_OFFLINE: u8 = 0;
pub const FRIEND_ONLINE: u8 = 1;
pub const FRIEND_IN_ROOM: u8 = 2;
pub const FRIEND_PLAYING: u8 = 3;

/// Room size limits.
pub const MIN_ROOM_PLAYERS: u8 = 1;
pub const MAX_ROOM_PLAYERS: u8 = 4;
/// Maximum number of rooms shown in the room list.
const LIST_ROOMS: usize = 15;
/// A session that receives no packets for this long is closed (the client pings once per second).
const SESSION_TIMEOUT_MS: u64 = 15_000;
/// A player whose session timed out keeps their room seat this long, so a backgrounded browser
/// tab (which stops sending) or a brief outage does not dissolve the room; logging in again in
/// time puts them back in it.
const ROOM_GRACE_MS: u64 = 60_000;
const MAX_SESSIONS: usize = 10_000;
const MAX_ROOMS: usize = 2_000;
/// How long a match invite stays valid.
pub const INVITE_MS: u64 = 30_000;
/// Maximum number of pending incoming invites a player can have at once.
const MAX_INVITES: usize = 5;

const PING_MS: u64 = 1_000;
const HELLO_RESEND_MS: u64 = 500;
const CMD_RESEND_MS: u64 = 300;
/// If no packet arrives from the lobby for this long, the client reopens the session.
const CLIENT_SILENCE_MS: u64 = 6_000;

fn fnv(data: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in data {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    // Names are limited by `accounts::MAX_NAME`; still, they are truncated to fit in one byte.
    let mut end = name.len().min(255);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    out.push(end as u8);
    out.extend_from_slice(&name.as_bytes()[..end]);
}

/// Reader for untrusted input.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn name(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
    }
    fn end(&self) -> bool {
        self.0.is_empty()
    }
}

struct Session {
    player: u64,
    last_ms: u64,
    last_seq: u32,
    last_result: u8,
    /// Number of state packets the client knows (the digest count in its last PING).
    slots: usize,
    /// Results of the last player search (ID, name).
    search: Vec<(u64, String)>,
}

struct Room {
    name: String,
    owner: u64,
    max: u8,
    public: bool,
    members: Vec<u64>,
    /// ID of the match being played.
    playing: Option<u64>,
    created_ms: u64,
    /// Room created through an invite: the match starts automatically once no invites are pending.
    party: bool,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SocialStats {
    pub sessions: usize,
    pub rooms: usize,
    pub accounts: usize,
    pub hellos_rejected: u64,
    pub hellos_banned: u64,
    pub commands: u64,
    pub room_matches: u64,
}

/// Where an online player is, for the operator's view of the lobby ([`crate::lobby::LobbyServer::online_players`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OnlineState {
    /// Signed in, not in a room, queue or match.
    Menu,
    /// In a room that is not playing.
    Room,
    /// Waiting in the quick-match queue.
    Queue,
    /// Playing a match.
    Match,
}

impl OnlineState {
    pub fn as_str(self) -> &'static str {
        match self {
            OnlineState::Menu => "menu",
            OnlineState::Room => "room",
            OnlineState::Queue => "queue",
            OnlineState::Match => "match",
        }
    }
}

/// A player who is signed in to the lobby or in its queue or matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnlinePlayer {
    pub id: u64,
    pub name: String,
    pub state: OnlineState,
}

/// The lobby's social state: sessions, accounts, rooms.
pub(crate) struct Social<A> {
    accounts: Box<dyn AccountStore>,
    sessions: HashMap<A, Session>,
    /// The player's current session (a player can have one session; a new one drops the old one).
    online: HashMap<u64, A>,
    rooms: BTreeMap<u32, Room>,
    room_of: HashMap<u64, u32>,
    /// Room members whose session timed out: player → time of the timeout (see `ROOM_GRACE_MS`).
    away: HashMap<u64, u64>,
    /// Pending match invites: (inviter, invitee) → expiry time.
    invites: BTreeMap<(u64, u64), u64>,
    /// Party rooms whose pending invites decreased: check whether their match can start.
    party_checks: Vec<u32>,
    rng: Rng,
    stats: SocialStats,
}

/// Result of a guest login in quick match.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum GuestLogin {
    /// The credential is not a guest key (goes to the identity provider).
    NotGuest,
    Player(PlayerId),
    Rejected,
    Banned,
    Pending,
}

impl<A: Copy + Eq + std::hash::Hash> Social<A> {
    pub(crate) fn new(accounts: Box<dyn AccountStore>, seed: u64) -> Self {
        Social {
            accounts,
            sessions: HashMap::new(),
            online: HashMap::new(),
            rooms: BTreeMap::new(),
            room_of: HashMap::new(),
            away: HashMap::new(),
            invites: BTreeMap::new(),
            party_checks: Vec::new(),
            rng: Rng::new(seed, 23),
            stats: SocialStats::default(),
        }
    }

    pub(crate) fn stats(&self) -> SocialStats {
        SocialStats {
            sessions: self.sessions.len(),
            rooms: self.rooms.len(),
            accounts: self.accounts.len(),
            ..self.stats
        }
    }

    /// Account for a guest credential (`guest` + 32-byte key); used by quick match.
    pub(crate) fn guest_login(&mut self, credential: &[u8], now_unix: u64) -> GuestLogin {
        let Some(secret) = credential.strip_prefix(b"guest").and_then(|s| <[u8; 32]>::try_from(s).ok()) else {
            return GuestLogin::NotGuest;
        };
        match self.accounts.login(&secret, true, None, &mut self.rng, now_unix) {
            Login::Player(id) => GuestLogin::Player(PlayerId(id)),
            Login::NotFound | Login::NameTaken | Login::InvalidName => GuestLogin::Rejected,
            Login::Banned => GuestLogin::Banned,
            Login::Pending => GuestLogin::Pending,
        }
    }

    /// The player's penalty (the quick-match queue checks this too).
    pub(crate) fn block(&self, player: PlayerId) -> Block {
        self.accounts.block(player.0)
    }

    /// Handles a social packet; replies are sent via `send`.
    // The lobby's context (clocks, matchmaker, sender) is passed piecemeal: there is a single caller.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle<G: Game>(
        &mut self,
        from: A,
        kind: u8,
        body: &[u8],
        now_ms: u64,
        now_unix: u64,
        matchmaker: &mut Matchmaker<G>,
        send: &mut dyn FnMut(A, &[u8]),
    ) -> bool
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        for id in std::mem::take(&mut self.party_checks) {
            self.party_settled(id);
        }
        match kind {
            HELLO => {
                let mut r = Reader(body);
                let (Some(flags), Some(secret)) = (r.u8(), r.take(32)) else { return false };
                // Optional: the new account's name.
                let name = if r.end() { None } else { r.name() };
                if !r.end() {
                    return false;
                }
                let secret: [u8; 32] = secret.try_into().unwrap();
                if !self.sessions.contains_key(&from) && self.sessions.len() >= MAX_SESSIONS {
                    send(from, &[MAGIC, REJECTED, crate::lobby::REJECT_BUSY]);
                    return true;
                }
                let player = match self.accounts.login(&secret, flags & 1 != 0, name.as_deref(), &mut self.rng, now_unix) {
                    Login::Player(id) if self.accounts.block(id) == Block::Banned => {
                        self.stats.hellos_banned += 1;
                        send(from, &[MAGIC, REJECTED, REJECT_BANNED]);
                        return true;
                    }
                    Login::Player(id) => id,
                    Login::Banned => {
                        self.stats.hellos_banned += 1;
                        send(from, &[MAGIC, REJECTED, REJECT_BANNED]);
                        return true;
                    }
                    // Waiting for a reply from the backend: the client repeats HELLO.
                    Login::Pending => return true,
                    Login::NotFound => {
                        self.stats.hellos_rejected += 1;
                        send(from, &[MAGIC, REJECTED, REJECT_CREDENTIAL]);
                        return true;
                    }
                    Login::NameTaken => {
                        send(from, &[MAGIC, REJECTED, REJECT_NAME_TAKEN]);
                        return true;
                    }
                    Login::InvalidName => {
                        send(from, &[MAGIC, REJECTED, REJECT_NAME_INVALID]);
                        return true;
                    }
                };
                // A HELLO repeated on the same connection keeps the session (and command sequence).
                let same = self.sessions.get(&from).is_some_and(|s| s.player == player);
                if !same {
                    if let Some(old) = self.online.insert(player, from) {
                        if old != from {
                            self.sessions.remove(&old);
                        }
                    }
                    self.sessions.insert(from, Session { player, last_ms: now_ms, last_seq: 0, last_result: 0, slots: SLOTS - 1, search: Vec::new() });
                }
                self.sessions.get_mut(&from).unwrap().last_ms = now_ms;
                self.send_state(from, &[0; SLOTS], matchmaker, send);
                true
            }
            PING => {
                let mut r = Reader(body);
                // Older clients send fewer digests; a missing digest counts as 0 (the packet is sent every
                // time), and packets the client does not know at all (search) are not sent to it.
                let mut known = [0u32; SLOTS];
                let mut count = SLOTS;
                for (i, k) in known.iter_mut().enumerate() {
                    match r.u32() {
                        Some(v) => *k = v,
                        None if i >= MIN_SLOTS => {
                            count = i;
                            break;
                        }
                        None => return false,
                    }
                }
                if !r.end() {
                    return false;
                }
                let Some(session) = self.sessions.get_mut(&from) else {
                    send(from, &[MAGIC, REJECTED, REJECT_NO_SESSION]);
                    return true;
                };
                session.last_ms = now_ms;
                session.slots = count;
                self.send_state(from, &known, matchmaker, send);
                true
            }
            CMD => {
                let mut r = Reader(body);
                let (Some(seq), Some(op)) = (r.u32(), r.u8()) else { return false };
                let Some(session) = self.sessions.get_mut(&from) else {
                    send(from, &[MAGIC, REJECTED, REJECT_NO_SESSION]);
                    return true;
                };
                session.last_ms = now_ms;
                if seq > session.last_seq {
                    let player = session.player;
                    let result = self.command(player, op, &mut r, now_ms, now_unix, matchmaker);
                    if op == OP_DELETE_ACCOUNT && result == Outcome::Ok as u8 {
                        // Account deleted: the session closes and the client forgets its key.
                        self.sessions.remove(&from);
                        self.stats.commands += 1;
                        send(from, &[MAGIC, REJECTED, REJECT_DELETED]);
                        return true;
                    }
                    // A command awaiting a reply is not acknowledged; when the client repeats it, it is asked again.
                    if result != Outcome::Pending as u8 {
                        let session = self.sessions.get_mut(&from).unwrap();
                        session.last_seq = seq;
                        session.last_result = result;
                        self.stats.commands += 1;
                    }
                }
                // A command can change any list: all state is sent immediately.
                self.send_state(from, &[0; SLOTS], matchmaker, send);
                true
            }
            _ => false,
        }
    }

    fn command<G: Game>(
        &mut self,
        player: u64,
        op: u8,
        r: &mut Reader,
        now_ms: u64,
        now_unix: u64,
        matchmaker: &mut Matchmaker<G>,
    ) -> u8
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        let bad = RESULT_BAD_REQUEST;
        match op {
            OP_SET_NAME => match r.name() {
                Some(name) if r.end() => self.accounts.set_name(player, &name) as u8,
                _ => bad,
            },
            OP_FRIEND_ADD_NAME => match r.name() {
                Some(name) if r.end() => self.accounts.request_friend_by_name(player, &name) as u8,
                _ => bad,
            },
            OP_DELETE_ACCOUNT => {
                if !r.end() {
                    return bad;
                }
                let outcome = self.accounts.delete_account(player);
                if outcome == Outcome::Ok {
                    self.leave(player);
                    self.online.remove(&player);
                    self.invites.retain(|(a, b), _| *a != player && *b != player);
                }
                outcome as u8
            }
            OP_FRIEND_SEARCH => {
                let Some(query) = r.name().filter(|_| r.end()) else { return bad };
                let found = if query.trim().is_empty() { Ok(Vec::new()) } else { self.accounts.search(player, &query) };
                match found {
                    Ok(list) => {
                        if let Some(session) = self.online.get(&player).and_then(|a| self.sessions.get_mut(a)) {
                            session.search = list;
                        }
                        Outcome::Ok as u8
                    }
                    Err(outcome) => outcome as u8,
                }
            }
            OP_FRIEND_ADD | OP_FRIEND_ACCEPT | OP_FRIEND_REMOVE => {
                let Some(other) = r.u64().filter(|_| r.end()) else { return bad };
                let outcome = match op {
                    OP_FRIEND_ADD => self.accounts.request_friend(player, other),
                    OP_FRIEND_ACCEPT => self.accounts.accept(player, other),
                    _ => self.accounts.remove(player, other),
                };
                if op == OP_FRIEND_REMOVE {
                    self.invites.remove(&(player, other));
                    self.invites.remove(&(other, player));
                }
                outcome as u8
            }
            OP_INVITE => {
                let Some(friend) = r.u64().filter(|_| r.end()) else { return bad };
                if !self.accounts.are_friends(player, friend) {
                    return RESULT_NOT_FRIENDS;
                }
                if !self.online.contains_key(&friend) {
                    return RESULT_FRIEND_OFFLINE;
                }
                if self.busy(player, matchmaker) || self.busy(friend, matchmaker) {
                    return RESULT_PLAYER_BUSY;
                }
                // If the other side already invited us, the invite counts as accepted.
                if self.invites.get(&(friend, player)).is_some_and(|t| *t > now_ms) {
                    return self.accept_invite(friend, player, matchmaker);
                }
                if self.invites.contains_key(&(player, friend)) {
                    return RESULT_INVITE_SENT;
                }
                let waiting = self.invites.keys().filter(|(_, to)| *to == friend).count();
                if waiting >= MAX_INVITES {
                    return Outcome::Full as u8;
                }
                if self.room_of.get(&friend).is_some() && self.room_of.get(&friend) == self.room_of.get(&player) {
                    return Outcome::Ok as u8;
                }
                // The inviter's room (a party room is created if none); pending invites also take up slots.
                let room_id = match self.room_of.get(&player) {
                    Some(id) => *id,
                    None => {
                        if self.rooms.len() >= MAX_ROOMS {
                            return RESULT_SERVER_BUSY;
                        }
                        let mut name = format!("{}'s party", self.accounts.name(player));
                        while name.len() > accounts::MAX_NAME {
                            name.pop();
                        }
                        let id = self.new_room_id();
                        let room = Room {
                            name,
                            owner: player,
                            max: MAX_ROOM_PLAYERS,
                            public: false,
                            members: vec![player],
                            playing: None,
                            created_ms: now_ms,
                            party: true,
                        };
                        self.rooms.insert(id, room);
                        self.room_of.insert(player, id);
                        id
                    }
                };
                let room = &self.rooms[&room_id];
                if room.members.len() + self.pending_for(room_id) >= room.max as usize {
                    return RESULT_ROOM_FULL;
                }
                self.invites.insert((player, friend), now_ms + INVITE_MS);
                RESULT_INVITE_SENT
            }
            OP_INVITE_ACCEPT => {
                let Some(from) = r.u64().filter(|_| r.end()) else { return bad };
                if self.invites.get(&(from, player)).is_none_or(|t| *t <= now_ms) {
                    return RESULT_INVITE_EXPIRED;
                }
                self.accept_invite(from, player, matchmaker)
            }
            OP_INVITE_DECLINE => {
                let Some(other) = r.u64().filter(|_| r.end()) else { return bad };
                // Declines an incoming invite or withdraws a sent one.
                let a = self.invites.remove(&(other, player)).is_some();
                let b = self.invites.remove(&(player, other)).is_some();
                for inviter in [other, player] {
                    if let Some(id) = self.room_of.get(&inviter) {
                        self.party_checks.push(*id);
                    }
                }
                if a || b {
                    Outcome::Ok as u8
                } else {
                    RESULT_INVITE_EXPIRED
                }
            }
            OP_ROOM_CREATE => {
                let (Some(max), Some(public), Some(name)) = (r.u8(), r.u8(), r.name()) else { return bad };
                if !r.end() || !(MIN_ROOM_PLAYERS..=MAX_ROOM_PLAYERS).contains(&max) || public > 1 {
                    return bad;
                }
                let name = if name.trim().is_empty() {
                    let owner = self.accounts.name(player).to_string();
                    let mut name = format!("{owner}'s room");
                    while name.len() > accounts::MAX_NAME {
                        name.pop();
                    }
                    name
                } else {
                    match accounts::clean_name(&name) {
                        Some(name) => name,
                        None => return Outcome::InvalidName as u8,
                    }
                };
                if self.rooms.len() >= MAX_ROOMS {
                    return RESULT_SERVER_BUSY;
                }
                self.leave(player);
                let id = self.new_room_id();
                let room = Room {
                    name,
                    owner: player,
                    max,
                    public: public == 1,
                    members: vec![player],
                    playing: None,
                    created_ms: now_ms,
                    party: false,
                };
                self.rooms.insert(id, room);
                self.room_of.insert(player, id);
                Outcome::Ok as u8
            }
            OP_ROOM_JOIN => {
                let Some(id) = r.u32().filter(|_| r.end()) else { return bad };
                if self.room_of.get(&player) == Some(&id) {
                    return Outcome::Ok as u8;
                }
                let Some(room) = self.rooms.get(&id) else { return RESULT_ROOM_NOT_FOUND };
                if room.playing.is_some() {
                    return RESULT_ROOM_PLAYING;
                }
                if room.members.len() >= room.max as usize {
                    return RESULT_ROOM_FULL;
                }
                self.leave(player);
                self.rooms.get_mut(&id).unwrap().members.push(player);
                self.room_of.insert(player, id);
                Outcome::Ok as u8
            }
            OP_ROOM_LEAVE => {
                if !r.end() {
                    return bad;
                }
                if self.leave(player) {
                    Outcome::Ok as u8
                } else {
                    RESULT_NOT_IN_ROOM
                }
            }
            OP_ROOM_START => {
                if !r.end() {
                    return bad;
                }
                let Some(id) = self.room_of.get(&player).copied() else { return RESULT_NOT_IN_ROOM };
                let room = &self.rooms[&id];
                if room.owner != player {
                    return RESULT_NOT_OWNER;
                }
                if room.playing.is_some() {
                    return Outcome::Ok as u8;
                }
                let players: Vec<PlayerId> = room.members.iter().map(|m| PlayerId(*m)).collect();
                if players.iter().any(|p| self.accounts.block(p.0) != Block::None) {
                    return RESULT_BANNED;
                }
                if players.iter().any(|p| matchmaker.is_busy(*p)) {
                    return RESULT_PLAYER_BUSY;
                }
                match matchmaker.open_match(&players, now_unix) {
                    Ok(match_id) => {
                        self.rooms.get_mut(&id).unwrap().playing = Some(match_id);
                        self.stats.room_matches += 1;
                        // The room's unanswered invites are dropped.
                        let members = self.rooms[&id].members.clone();
                        self.invites.retain(|(a, _), _| !members.contains(a));
                        Outcome::Ok as u8
                    }
                    Err(_) => RESULT_SERVER_BUSY,
                }
            }
            _ => bad,
        }
    }

    /// Is the player in a match, in a room whose match is running, or in the quick-match queue?
    fn busy<G: Game>(&self, player: u64, matchmaker: &Matchmaker<G>) -> bool
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        matchmaker.is_busy(PlayerId(player)) || self.room_of.get(&player).is_some_and(|r| self.rooms[r].playing.is_some())
    }

    fn new_room_id(&mut self) -> u32 {
        loop {
            let id = 100_000 + (self.rng.next_u64() % 900_000) as u32;
            if !self.rooms.contains_key(&id) {
                break id;
            }
        }
    }

    /// Number of pending invites sent by the room's members.
    fn pending_for(&self, room: u32) -> usize {
        self.invites.keys().filter(|(from, _)| self.room_of.get(from) == Some(&room)).count()
    }

    /// `to` accepts `from`'s invite: joins the inviter's room; the room owner starts the
    /// match. The caller checks that the invite is valid.
    fn accept_invite<G: Game>(&mut self, from: u64, to: u64, matchmaker: &mut Matchmaker<G>) -> u8
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        let Some(room_id) = self.room_of.get(&from).copied() else {
            self.invites.remove(&(from, to));
            return RESULT_INVITE_EXPIRED;
        };
        let room = &self.rooms[&room_id];
        if room.playing.is_some() {
            return RESULT_ROOM_PLAYING;
        }
        if room.members.len() >= room.max as usize {
            self.invites.remove(&(from, to));
            return RESULT_ROOM_FULL;
        }
        if self.busy(to, matchmaker) {
            return RESULT_PLAYER_BUSY;
        }
        // All of the acceptor's incoming invites and the ones they sent are dropped (they are in this room now).
        self.invites.retain(|(a, b), _| *a != to && *b != to);
        if self.room_of.get(&to) != Some(&room_id) {
            self.leave(to);
            self.rooms.get_mut(&room_id).unwrap().members.push(to);
            self.room_of.insert(to, room_id);
        }
        Outcome::Ok as u8
    }

    /// Disbands the party room if no invites are pending and nobody besides the inviter joined.
    /// The room owner always starts the match ("Start match"); a party room never opens on its own.
    fn party_settled(&mut self, room_id: u32) {
        let Some(room) = self.rooms.get(&room_id) else { return };
        if room.party && room.playing.is_none() && self.pending_for(room_id) == 0 && room.members.len() < 2 {
            let owner = room.owner;
            self.leave(owner);
        }
    }

    /// Removes the player from their room; if the owner leaves, ownership passes to the next
    /// member, and an empty room is deleted.
    fn leave(&mut self, player: u64) -> bool {
        self.away.remove(&player);
        let Some(id) = self.room_of.remove(&player) else { return false };
        self.invites.retain(|(a, _), _| *a != player);
        let room = self.rooms.get_mut(&id).unwrap();
        room.members.retain(|m| *m != player);
        if room.members.is_empty() {
            self.rooms.remove(&id);
        } else if room.owner == player {
            room.owner = room.members[0];
        }
        true
    }

    /// Rooms of finished matches are reopened.
    pub(crate) fn match_finished(&mut self, match_id: u64) {
        for room in self.rooms.values_mut() {
            if room.playing == Some(match_id) {
                room.playing = None;
            }
        }
    }

    /// Closes sessions of timed-out and banned players; updates the account store
    /// (file: writes changes; backend: applies replies and the penalty list).
    pub(crate) fn update(&mut self, now_ms: u64) -> std::io::Result<()> {
        let accounts = &self.accounts;
        let expired: Vec<A> = self
            .sessions
            .iter()
            .filter(|(_, s)| now_ms.saturating_sub(s.last_ms) >= SESSION_TIMEOUT_MS || accounts.block(s.player) == Block::Banned)
            .map(|(a, _)| *a)
            .collect();
        for addr in expired {
            let session = self.sessions.remove(&addr).unwrap();
            if self.online.get(&session.player) == Some(&addr) {
                self.online.remove(&session.player);
                // A player in a match does not drop out of their room: the lobby connection may
                // have dropped during the match.
                let playing = self.room_of.get(&session.player).is_some_and(|r| self.rooms[r].playing.is_some());
                if self.accounts.block(session.player) == Block::Banned {
                    self.leave(session.player);
                } else if !playing && self.room_of.contains_key(&session.player) {
                    self.away.insert(session.player, now_ms);
                }
            }
        }
        // Players who came back keep their seat; the others leave once the grace period is over.
        let mut gone = Vec::new();
        let online = &self.online;
        self.away.retain(|player, since| {
            if online.contains_key(player) {
                return false;
            }
            let over = now_ms.saturating_sub(*since) >= ROOM_GRACE_MS;
            if over {
                gone.push(*player);
            }
            !over
        });
        for player in gone {
            // A room whose match started meanwhile keeps its members, as above.
            let playing = self.room_of.get(&player).is_some_and(|r| self.rooms[r].playing.is_some());
            if !playing {
                self.leave(player);
            }
        }
        let online = &self.online;
        let mut dropped = Vec::new();
        self.invites.retain(|(a, b), t| {
            let keep = *t > now_ms && online.contains_key(a) && online.contains_key(b);
            if !keep {
                dropped.push(*a);
            }
            keep
        });
        for a in dropped {
            if let Some(id) = self.room_of.get(&a) {
                self.party_checks.push(*id);
            }
        }
        let online: Vec<u64> = self.online.keys().copied().collect();
        self.accounts.update(now_ms, &online)
    }

    pub(crate) fn save(&mut self) -> std::io::Result<()> {
        self.accounts.save()
    }

    /// Everyone signed in (social session) plus everyone queued or in a match, sorted by name.
    pub(crate) fn online_players<G: Game>(&self, matchmaker: &Matchmaker<G>) -> Vec<OnlinePlayer>
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        let busy: BTreeMap<u64, bool> = matchmaker.busy_players().into_iter().map(|(p, m)| (p.0, m)).collect();
        let mut ids: Vec<u64> = self.online.keys().copied().chain(busy.keys().copied()).collect();
        ids.sort_unstable();
        ids.dedup();
        let mut out: Vec<OnlinePlayer> = ids
            .into_iter()
            .map(|id| {
                let state = match (self.room_of.get(&id), busy.get(&id)) {
                    (Some(room), _) if self.rooms[room].playing.is_some() => OnlineState::Match,
                    (_, Some(true)) => OnlineState::Match,
                    (_, Some(false)) => OnlineState::Queue,
                    (Some(_), None) => OnlineState::Room,
                    (None, None) => OnlineState::Menu,
                };
                OnlinePlayer { id, name: self.accounts.name(id).to_string(), state }
            })
            .collect();
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        out
    }

    fn friend_status<G: Game>(&self, id: u64, matchmaker: &Matchmaker<G>) -> (u8, u32)
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        if !self.online.contains_key(&id) {
            return (FRIEND_OFFLINE, 0);
        }
        match self.room_of.get(&id) {
            Some(room) if self.rooms[room].playing.is_some() => (FRIEND_PLAYING, *room),
            Some(room) => (FRIEND_IN_ROOM, *room),
            None if matchmaker.assignment(PlayerId(id)).is_some() => (FRIEND_PLAYING, 0),
            None => (FRIEND_ONLINE, 0),
        }
    }

    /// Builds the state packets and sends the ones the client lacks (those whose `known` digest differs).
    fn send_state<G: Game>(&self, to: A, known: &[u32; SLOTS], matchmaker: &Matchmaker<G>, send: &mut dyn FnMut(A, &[u8]))
    where
        NetServer<G, UdpTransport>: Send,
        NetServer<G, QuicServer>: Send,
    {
        let Some(session) = self.sessions.get(&to) else { return };
        let me = session.player;

        let mut profile = vec![MAGIC, PROFILE];
        profile.extend_from_slice(&session.last_seq.to_le_bytes());
        profile.push(session.last_result);
        profile.extend_from_slice(&me.to_le_bytes());
        put_name(&mut profile, self.accounts.name(me));

        let mut room = vec![MAGIC, ROOM];
        match self.room_of.get(&me).map(|id| (*id, &self.rooms[id])) {
            None => room.extend_from_slice(&0u32.to_le_bytes()),
            Some((id, r)) => {
                room.extend_from_slice(&id.to_le_bytes());
                room.extend_from_slice(&r.owner.to_le_bytes());
                room.extend_from_slice(&[r.max, r.public as u8, r.playing.is_some() as u8]);
                put_name(&mut room, &r.name);
                room.push(r.members.len() as u8);
                for m in &r.members {
                    room.extend_from_slice(&m.to_le_bytes());
                    put_name(&mut room, self.accounts.name(*m));
                }
            }
        }

        let mut friends = vec![MAGIC, FRIENDS, 0];
        let mut list: Vec<(u8, u64)> = Vec::new();
        for f in self.accounts.friends(me) {
            list.push((self.friend_status(f, matchmaker).0, f));
        }
        // Online friends first.
        list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, f) in list.iter().take(accounts::MAX_FRIENDS) {
            let (status, room_id) = self.friend_status(*f, matchmaker);
            friends.extend_from_slice(&f.to_le_bytes());
            friends.push(status);
            friends.extend_from_slice(&room_id.to_le_bytes());
            put_name(&mut friends, self.accounts.name(*f));
            friends[2] += 1;
        }

        let mut requests = vec![MAGIC, REQUESTS];
        for ids in [self.accounts.incoming(me), self.accounts.outgoing(me)] {
            let ids: Vec<u64> = ids.into_iter().take(accounts::MAX_INCOMING).collect();
            requests.push(ids.len() as u8);
            for id in ids {
                requests.extend_from_slice(&id.to_le_bytes());
                put_name(&mut requests, self.accounts.name(id));
            }
        }

        let mut rooms = vec![MAGIC, ROOMS, 0];
        let mut open: Vec<(&u32, &Room)> = self
            .rooms
            .iter()
            .filter(|(_, r)| r.public && r.playing.is_none() && r.members.len() < r.max as usize)
            .collect();
        open.sort_by(|a, b| b.1.created_ms.cmp(&a.1.created_ms).then(a.0.cmp(b.0)));
        for (id, r) in open.into_iter().take(LIST_ROOMS) {
            rooms.extend_from_slice(&id.to_le_bytes());
            rooms.extend_from_slice(&[r.members.len() as u8, r.max]);
            put_name(&mut rooms, &r.name);
            put_name(&mut rooms, self.accounts.name(r.owner));
            rooms[2] += 1;
        }

        let mut invites = vec![MAGIC, INVITES, 0];
        for ((from, _), _) in self.invites.iter().filter(|((_, b), _)| *b == me).take(MAX_INVITES) {
            invites.extend_from_slice(&from.to_le_bytes());
            put_name(&mut invites, self.accounts.name(*from));
            invites[2] += 1;
        }
        let at = invites.len();
        invites.push(0);
        for ((_, to), _) in self.invites.iter().filter(|((a, _), _)| *a == me).take(accounts::MAX_FRIENDS) {
            invites.extend_from_slice(&to.to_le_bytes());
            invites[at] += 1;
        }

        let mut search = vec![MAGIC, SEARCH, 0];
        let (incoming, outgoing) = (self.accounts.incoming(me), self.accounts.outgoing(me));
        for (id, name) in session.search.iter().take(accounts::SEARCH_RESULTS) {
            let relation = if self.accounts.are_friends(me, *id) {
                RELATION_FRIEND
            } else if outgoing.contains(id) {
                RELATION_OUTGOING
            } else if incoming.contains(id) {
                RELATION_INCOMING
            } else {
                RELATION_NONE
            };
            search.extend_from_slice(&id.to_le_bytes());
            search.push(relation);
            put_name(&mut search, name);
            search[2] += 1;
        }

        let packets = [profile, room, friends, requests, rooms, invites, search];
        for (i, packet) in packets.iter().enumerate().take(session.slots) {
            if fnv(packet) != known[i] {
                send(to, packet);
            }
        }
        // If the room's match has started, the assignment is sent too.
        if let Some(a) = matchmaker.assignment(PlayerId(me)) {
            if self.room_of.get(&me).is_some_and(|r| self.rooms[r].playing == Some(a.match_id)) {
                send(to, &encode_assignment(&a));
            }
        }
    }
}

/// A friend or a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Friend {
    pub id: u64,
    pub name: String,
    /// One of the `FRIEND_*` values (0 for requests).
    pub status: u8,
    /// The friend's room (0: none).
    pub room: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomMember {
    pub id: u64,
    pub name: String,
}

/// The room the client is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomView {
    pub id: u32,
    pub name: String,
    pub owner: u64,
    pub max: u8,
    pub public: bool,
    pub playing: bool,
    pub members: Vec<RoomMember>,
}

/// A room in the room list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomSummary {
    pub id: u32,
    pub name: String,
    pub owner_name: String,
    pub members: u8,
    pub max: u8,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SocialStatus {
    Connecting,
    Ready,
    /// One of the `REJECT_*` reasons.
    Rejected(u8),
}

/// Client side of the social layer. Call `poll` regularly (e.g. every frame).
pub struct SocialClient<T: Transport> {
    transport: T,
    server: T::Addr,
    secret: [u8; 32],
    create: bool,
    /// Name for a new account (sent with `HELLO`; ignored for an existing account).
    signup_name: Option<String>,
    status: SocialStatus,
    hashes: [u32; SLOTS],
    last_send_ms: Option<u64>,
    last_recv_ms: u64,
    /// Commands awaiting a reply (sequence, packet); only the first is sent.
    pending: VecDeque<(u32, Vec<u8>)>,
    next_seq: u32,
    last_cmd_ms: Option<u64>,
    /// The last answered command and its result.
    pub result: (u32, u8),
    pub id: u64,
    pub name: String,
    pub room: Option<RoomView>,
    pub friends: Vec<Friend>,
    pub incoming: Vec<Friend>,
    pub outgoing: Vec<Friend>,
    pub rooms: Vec<RoomSummary>,
    /// Incoming match invites (inviting friends; `status` and `room` are 0).
    pub invites: Vec<Friend>,
    /// Friends who were invited and whose reply is pending.
    pub invited: Vec<u64>,
    /// Results of the last player search (`status` is the relation: `RELATION_*`; `room` is 0).
    pub search: Vec<Friend>,
    /// Assignment for the room's match (filled in with the lobby's address if the lobby does not
    /// specify the match address).
    pub assignment: Option<Assignment>,
    fallback_ip: Option<IpAddr>,
}

impl SocialClient<QuicClient> {
    /// Connects to the lobby over encrypted QUIC. `secret` is the guest key stored on the device; the account
    /// is created if missing when `create` is set.
    pub fn quic(lobby: SocketAddr, certificate: &[u8], secret: [u8; 32], create: bool) -> Result<Self, sim_quic::Error> {
        let transport = QuicClient::connect(lobby, certificate)?;
        let mut client = SocialClient::new(transport, sim_quic::Server, secret, create);
        client.fallback_ip = Some(lobby.ip());
        Ok(client)
    }
}

impl<T: Transport> SocialClient<T> {
    pub fn new(transport: T, server: T::Addr, secret: [u8; 32], create: bool) -> Self {
        SocialClient {
            transport,
            server,
            secret,
            create,
            signup_name: None,
            status: SocialStatus::Connecting,
            hashes: [0; SLOTS],
            last_send_ms: None,
            last_recv_ms: 0,
            pending: VecDeque::new(),
            next_seq: 1,
            last_cmd_ms: None,
            result: (0, 0),
            id: 0,
            name: String::new(),
            room: None,
            friends: Vec::new(),
            incoming: Vec::new(),
            outgoing: Vec::new(),
            rooms: Vec::new(),
            invites: Vec::new(),
            invited: Vec::new(),
            search: Vec::new(),
            assignment: None,
            fallback_ip: None,
        }
    }

    pub fn status(&self) -> SocialStatus {
        self.status
    }

    /// Number of commands not yet answered.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    pub fn friend_code(&self) -> String {
        accounts::friend_code(self.id)
    }

    /// If the account does not exist it is created with this name; if the name is taken the state
    /// becomes `Rejected(REJECT_NAME_TAKEN)` (retry with another name via `set_signup_name`).
    pub fn set_signup_name(&mut self, name: &str) {
        let name = name.trim();
        self.signup_name = (!name.is_empty()).then(|| name.to_string());
        if matches!(self.status, SocialStatus::Rejected(REJECT_NAME_TAKEN | REJECT_NAME_INVALID)) {
            self.status = SocialStatus::Connecting;
            self.last_send_ms = None;
        }
    }

    /// Deletes the account (irreversible); on success the state becomes `Rejected(REJECT_DELETED)`.
    pub fn delete_account(&mut self) -> u32 {
        self.command(OP_DELETE_ACCOUNT, &[])
    }

    fn hello(&mut self, now_ms: u64) {
        let mut packet = vec![MAGIC, HELLO, self.create as u8];
        packet.extend_from_slice(&self.secret);
        if let Some(name) = &self.signup_name {
            put_name(&mut packet, name);
        }
        self.transport.send(self.server, &packet);
        self.last_send_ms = Some(now_ms);
    }

    pub fn poll(&mut self, now_ms: u64) -> SocialStatus {
        while let Some((_, data)) = self.transport.recv() {
            self.receive(&data, now_ms);
        }
        if let SocialStatus::Rejected(_) = self.status {
            return self.status;
        }
        if self.status == SocialStatus::Ready && now_ms.saturating_sub(self.last_recv_ms) >= CLIENT_SILENCE_MS {
            // The lobby went silent (it may have restarted or the connection dropped): the session is reopened.
            self.status = SocialStatus::Connecting;
            self.hashes = [0; SLOTS];
        }
        let due = |last: Option<u64>, every: u64| last.is_none_or(|t| now_ms.saturating_sub(t) >= every);
        match self.status {
            SocialStatus::Connecting if due(self.last_send_ms, HELLO_RESEND_MS) => self.hello(now_ms),
            SocialStatus::Ready => {
                if let Some((_, packet)) = self.pending.front() {
                    if due(self.last_cmd_ms, CMD_RESEND_MS) {
                        self.transport.send(self.server, packet);
                        self.last_cmd_ms = Some(now_ms);
                    }
                }
                if due(self.last_send_ms, PING_MS) {
                    let mut packet = vec![MAGIC, PING];
                    for h in self.hashes {
                        packet.extend_from_slice(&h.to_le_bytes());
                    }
                    self.transport.send(self.server, &packet);
                    self.last_send_ms = Some(now_ms);
                }
            }
            _ => {}
        }
        self.status
    }

    fn receive(&mut self, data: &[u8], now_ms: u64) {
        let [MAGIC, kind, body @ ..] = data else { return };
        let slot = match *kind {
            PROFILE => 0,
            ROOM => 1,
            FRIENDS => 2,
            REQUESTS => 3,
            ROOMS => 4,
            INVITES => 5,
            SEARCH => 6,
            ASSIGNED => {
                if let Some(mut a) = decode_assignment(body) {
                    if a.addr.ip().is_unspecified() {
                        if let Some(ip) = self.fallback_ip {
                            a.addr.set_ip(ip);
                        }
                    }
                    self.assignment = Some(a);
                }
                self.last_recv_ms = now_ms;
                return;
            }
            REJECTED => {
                match body {
                    [REJECT_NO_SESSION] => {
                        self.status = SocialStatus::Connecting;
                        self.hashes = [0; SLOTS];
                        self.last_send_ms = None;
                    }
                    [reason] => self.status = SocialStatus::Rejected(*reason),
                    _ => {}
                }
                return;
            }
            _ => return,
        };
        let mut r = Reader(body);
        let ok = match slot {
            0 => self.read_profile(&mut r),
            1 => self.read_room(&mut r),
            2 => self.read_friends(&mut r),
            3 => self.read_requests(&mut r),
            4 => self.read_rooms(&mut r),
            5 => self.read_invites(&mut r),
            _ => self.read_search(&mut r),
        };
        if ok.is_some() && r.end() {
            self.hashes[slot] = fnv(data);
            self.last_recv_ms = now_ms;
            if slot == 0 {
                self.status = SocialStatus::Ready;
            }
        }
    }

    fn read_profile(&mut self, r: &mut Reader) -> Option<()> {
        let (ack, result, id, name) = (r.u32()?, r.u8()?, r.u64()?, r.name()?);
        self.id = id;
        self.name = name;
        while self.pending.front().is_some_and(|(seq, _)| *seq <= ack) {
            let (seq, _) = self.pending.pop_front().unwrap();
            if seq == ack {
                self.result = (seq, result);
            }
            self.last_cmd_ms = None;
        }
        Some(())
    }

    fn read_room(&mut self, r: &mut Reader) -> Option<()> {
        let id = r.u32()?;
        if id == 0 {
            self.room = None;
            self.assignment = None;
            return Some(());
        }
        let owner = r.u64()?;
        let (max, public, playing) = (r.u8()?, r.u8()? == 1, r.u8()? == 1);
        let name = r.name()?;
        let n = r.u8()?;
        let mut members = Vec::new();
        for _ in 0..n {
            members.push(RoomMember { id: r.u64()?, name: r.name()? });
        }
        if !playing {
            self.assignment = None;
        }
        self.room = Some(RoomView { id, name, owner, max, public, playing, members });
        Some(())
    }

    fn read_friends(&mut self, r: &mut Reader) -> Option<()> {
        let n = r.u8()?;
        let mut friends = Vec::new();
        for _ in 0..n {
            let id = r.u64()?;
            let status = r.u8()?;
            let room = r.u32()?;
            friends.push(Friend { id, name: r.name()?, status, room });
        }
        self.friends = friends;
        Some(())
    }

    fn read_requests(&mut self, r: &mut Reader) -> Option<()> {
        let mut lists = [Vec::new(), Vec::new()];
        for list in &mut lists {
            for _ in 0..r.u8()? {
                list.push(Friend { id: r.u64()?, name: r.name()?, status: 0, room: 0 });
            }
        }
        let [incoming, outgoing] = lists;
        self.incoming = incoming;
        self.outgoing = outgoing;
        Some(())
    }

    fn read_search(&mut self, r: &mut Reader) -> Option<()> {
        let n = r.u8()?;
        let mut found = Vec::new();
        for _ in 0..n {
            let id = r.u64()?;
            let relation = r.u8()?;
            found.push(Friend { id, name: r.name()?, status: relation, room: 0 });
        }
        self.search = found;
        Some(())
    }

    fn read_rooms(&mut self, r: &mut Reader) -> Option<()> {
        let n = r.u8()?;
        let mut rooms = Vec::new();
        for _ in 0..n {
            let id = r.u32()?;
            let (members, max) = (r.u8()?, r.u8()?);
            rooms.push(RoomSummary { id, members, max, name: r.name()?, owner_name: r.name()? });
        }
        self.rooms = rooms;
        Some(())
    }

    fn read_invites(&mut self, r: &mut Reader) -> Option<()> {
        let mut invites = Vec::new();
        for _ in 0..r.u8()? {
            invites.push(Friend { id: r.u64()?, name: r.name()?, status: 0, room: 0 });
        }
        let mut invited = Vec::new();
        for _ in 0..r.u8()? {
            invited.push(r.u64()?);
        }
        self.invites = invites;
        self.invited = invited;
        Some(())
    }

    fn command(&mut self, op: u8, args: &[u8]) -> u32 {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut packet = vec![MAGIC, CMD];
        packet.extend_from_slice(&seq.to_le_bytes());
        packet.push(op);
        packet.extend_from_slice(args);
        self.pending.push_back((seq, packet));
        seq
    }

    fn named(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        put_name(&mut out, name);
        out
    }

    /// Commands return a sequence number; the result arrives in the `result` field as `(seq, result)`.
    pub fn set_name(&mut self, name: &str) -> u32 {
        self.command(OP_SET_NAME, &Self::named(name))
    }

    /// Sends a friend request by player name (the way players add each other). Returns `None` if the name is empty.
    pub fn add_friend_by_name(&mut self, name: &str) -> Option<u32> {
        let name = accounts::clean_name(name)?;
        Some(self.command(OP_FRIEND_ADD_NAME, &Self::named(&name)))
    }

    /// Searches for players (by name, including similar names); results arrive in the `search` field. An empty query
    /// clears the results. The query is truncated to `accounts::MAX_NAME` bytes.
    pub fn search_players(&mut self, query: &str) -> u32 {
        let mut q = query.trim();
        let mut end = q.len().min(accounts::MAX_NAME);
        while !q.is_char_boundary(end) {
            end -= 1;
        }
        q = &q[..end];
        self.command(OP_FRIEND_SEARCH, &Self::named(q))
    }

    /// Sends a friend request by ID (from a search result).
    pub fn add_friend_id(&mut self, id: u64) -> u32 {
        self.command(OP_FRIEND_ADD, &id.to_le_bytes())
    }

    /// Sends a request by friend code (adding via QR); `None` if the code cannot be decoded.
    pub fn add_friend(&mut self, code: &str) -> Option<u32> {
        let id = accounts::parse_friend_code(code)?;
        Some(self.command(OP_FRIEND_ADD, &id.to_le_bytes()))
    }

    pub fn accept_friend(&mut self, id: u64) -> u32 {
        self.command(OP_FRIEND_ACCEPT, &id.to_le_bytes())
    }

    /// Removes a friend, or declines / withdraws a request.
    pub fn remove_friend(&mut self, id: u64) -> u32 {
        self.command(OP_FRIEND_REMOVE, &id.to_le_bytes())
    }

    /// Creates a room (leaving the previous one). An empty name is derived from the owner's name.
    pub fn create_room(&mut self, name: &str, max: u8, public: bool) -> u32 {
        let mut args = vec![max, public as u8];
        args.extend(Self::named(name));
        self.command(OP_ROOM_CREATE, &args)
    }

    pub fn join_room(&mut self, id: u32) -> u32 {
        self.command(OP_ROOM_JOIN, &id.to_le_bytes())
    }

    pub fn leave_room(&mut self) -> u32 {
        self.command(OP_ROOM_LEAVE, &[])
    }

    /// Room owner only: starts the match with the players in the room.
    pub fn start_match(&mut self) -> u32 {
        self.command(OP_ROOM_START, &[])
    }

    /// Invites an online friend to a two-player match.
    pub fn invite(&mut self, friend: u64) -> u32 {
        self.command(OP_INVITE, &friend.to_le_bytes())
    }

    /// Accepts an invite: the match opens immediately and the assignment arrives in the `assignment` field.
    pub fn accept_invite(&mut self, from: u64) -> u32 {
        self.command(OP_INVITE_ACCEPT, &from.to_le_bytes())
    }

    /// Declines an incoming invite or withdraws a sent one.
    pub fn decline_invite(&mut self, other: u64) -> u32 {
        self.command(OP_INVITE_DECLINE, &other.to_le_bytes())
    }
}

/// Escaped string for JSON text.
fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl<T: Transport> SocialClient<T> {
    /// JSON summary of the state, for user interfaces (Godot, the browser gateway):
    /// `{"state": 1 connecting | 2 ready | 3 rejected, "reject": REJECT_* (state 3), "id", "code",
    ///   "name", "result": [seq, code, "description"], "pending", "room": null | {"id", "name",
    ///   "owner", "max", "public", "playing", "members": [{"id", "name"}]}, "friends": [{"id",
    ///   "name", "status", "room"}], "incoming": [...], "outgoing": [...], "search": [...],
    ///   "rooms": [{"id", "name", "owner_name", "members", "max"}], "invites": [{"id", "name"}],
    ///   "invited": [id], "match": match id | 0}`.
    /// Ids are written as strings because they are large numbers.
    pub fn json(&self) -> String {
        let c = self;
        let (state, reject) = match c.status() {
            SocialStatus::Connecting => (1, 0),
            SocialStatus::Ready => (2, 0),
            SocialStatus::Rejected(reason) => (3, reason),
        };
        let mut o = String::with_capacity(1024);
        o.push_str(&format!("{{\"state\":{state},\"reject\":{reject},\"id\":\"{}\",\"code\":", c.id));
        json_str(&mut o, &c.friend_code());
        o.push_str(",\"name\":");
        json_str(&mut o, &c.name);
        o.push_str(&format!(",\"result\":[{},{},", c.result.0, c.result.1));
        json_str(&mut o, describe_result(c.result.1));
        o.push_str(&format!("],\"pending\":{},\"room\":", c.pending()));
        match &c.room {
            None => o.push_str("null"),
            Some(r) => {
                o.push_str(&format!("{{\"id\":{},\"name\":", r.id));
                json_str(&mut o, &r.name);
                o.push_str(&format!(
                    ",\"owner\":\"{}\",\"max\":{},\"public\":{},\"playing\":{},\"members\":[",
                    r.owner, r.max, r.public, r.playing
                ));
                for (i, m) in r.members.iter().enumerate() {
                    if i > 0 {
                        o.push(',');
                    }
                    o.push_str(&format!("{{\"id\":\"{}\",\"name\":", m.id));
                    json_str(&mut o, &m.name);
                    o.push('}');
                }
                o.push_str("]}");
            }
        }
        // "search": the last player search; `status` is the relationship (0 none, 1 friend, 2 request sent, 3 request received).
        for (key, list) in [("friends", &c.friends), ("incoming", &c.incoming), ("outgoing", &c.outgoing), ("search", &c.search)] {
            o.push_str(&format!(",\"{key}\":["));
            for (i, f) in list.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                o.push_str(&format!("{{\"id\":\"{}\",\"status\":{},\"room\":{},\"name\":", f.id, f.status, f.room));
                json_str(&mut o, &f.name);
                o.push('}');
            }
            o.push(']');
        }
        o.push_str(",\"rooms\":[");
        for (i, r) in c.rooms.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str(&format!("{{\"id\":{},\"members\":{},\"max\":{},\"name\":", r.id, r.members, r.max));
            json_str(&mut o, &r.name);
            o.push_str(",\"owner_name\":");
            json_str(&mut o, &r.owner_name);
            o.push('}');
        }
        o.push_str("],\"invites\":[");
        for (i, f) in c.invites.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str(&format!("{{\"id\":\"{}\",\"name\":", f.id));
            json_str(&mut o, &f.name);
            o.push('}');
        }
        o.push_str("],\"invited\":[");
        for (i, id) in c.invited.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str(&format!("\"{id}\""));
        }
        o.push_str(&format!("],\"match\":{}}}", c.assignment.map_or(0, |a| a.match_id)));
        o
    }

    /// Sends a command given as text; returns its sequence number (the result arrives in
    /// `json().result`) or -1 for an invalid request. Operations: `name <name>`,
    /// `add <player name>`, `add_code <friend code>` (via QR), `add_id <id>`, `search <query>`,
    /// `delete_account`, `accept <id>`, `remove <id>`, `create <max>|<1 public, 0 private>|<name>`,
    /// `join <room>`, `leave`, `start`, `invite <id>`, `invite_accept <id>`, `invite_decline <id>`.
    pub fn text_command(&mut self, op: &str, arg: &str) -> i64 {
        let c = self;
        let id = || arg.trim().parse::<u64>().ok();
        let seq = match op {
            "name" => Some(c.set_name(arg)),
            "add" => c.add_friend_by_name(arg),
            "add_code" => c.add_friend(arg),
            "add_id" => id().map(|id| c.add_friend_id(id)),
            "search" => Some(c.search_players(arg)),
            "delete_account" => Some(c.delete_account()),
            "accept" => id().map(|id| c.accept_friend(id)),
            "remove" => id().map(|id| c.remove_friend(id)),
            "create" => {
                let mut parts = arg.splitn(3, '|');
                let max = parts.next().and_then(|v| v.trim().parse::<u8>().ok());
                let public = parts.next().map(|v| v.trim() != "0");
                match (max, public) {
                    (Some(max), Some(public)) => Some(c.create_room(parts.next().unwrap_or(""), max, public)),
                    _ => None,
                }
            }
            "join" => arg.trim().parse::<u32>().ok().map(|id| c.join_room(id)),
            "leave" => Some(c.leave_room()),
            "start" => Some(c.start_match()),
            "invite" => id().map(|id| c.invite(id)),
            "invite_accept" => id().map(|id| c.accept_invite(id)),
            "invite_decline" => id().map(|id| c.decline_invite(id)),
            _ => None,
        };
        seq.map_or(-1, |s| s as i64)
    }
}

/// Player-facing (English) description of a result code.
pub fn describe_result(code: u8) -> &'static str {
    match code {
        0 => "done",
        1 => "not found",
        2 => "invalid name (1-20 bytes)",
        3 => "you cannot add yourself",
        4 => "you are already friends",
        5 => "limit reached",
        6 => "request sent",
        7 => "you are now friends",
        8 => "that name is taken",
        9 => "server unavailable, try again shortly",
        10 => "you cannot delete your account while a penalty is active",
        RESULT_ROOM_NOT_FOUND => "room not found",
        RESULT_ROOM_FULL => "room is full",
        RESULT_ROOM_PLAYING => "a match is in progress in this room",
        RESULT_NOT_OWNER => "only the host can start",
        RESULT_NOT_IN_ROOM => "you are not in a room",
        RESULT_SERVER_BUSY => "server is full, try again shortly",
        RESULT_PLAYER_BUSY => "someone in the room is in another match",
        RESULT_FRIEND_OFFLINE => "your friend is offline",
        RESULT_NOT_FRIENDS => "you can only invite friends",
        RESULT_INVITE_EXPIRED => "the invite has expired",
        RESULT_INVITE_SENT => "invite sent",
        RESULT_BANNED => "someone in the room is banned from matches",
        _ => "invalid request",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn social_with_room(members: &[u64]) -> Social<u32> {
        let mut s: Social<u32> = Social::new(Box::new(crate::accounts::Accounts::in_memory()), 1);
        for (i, p) in members.iter().enumerate() {
            let addr = i as u32 + 1;
            s.online.insert(*p, addr);
            s.sessions.insert(addr, Session { player: *p, last_ms: 0, last_seq: 0, last_result: 0, slots: SLOTS - 1, search: Vec::new() });
            s.room_of.insert(*p, 9);
        }
        let room = Room { name: "r".into(), owner: members[0], max: 4, public: false, members: members.to_vec(), playing: None, created_ms: 0, party: false };
        s.rooms.insert(9, room);
        s
    }

    #[test]
    fn timed_out_host_keeps_the_room_for_the_grace_period() {
        let mut s = social_with_room(&[7, 8]);
        // Player 8 keeps pinging; the host (7) goes silent (backgrounded tab).
        s.sessions.get_mut(&2).unwrap().last_ms = SESSION_TIMEOUT_MS;
        s.update(SESSION_TIMEOUT_MS).unwrap();
        assert!(!s.online.contains_key(&7));
        assert_eq!(s.rooms[&9].members, vec![7, 8]);
        assert_eq!(s.rooms[&9].owner, 7);
        // The host logs in again within the grace period: still in the room, still its owner.
        s.online.insert(7, 3);
        s.sessions.insert(3, Session { player: 7, last_ms: SESSION_TIMEOUT_MS + 30_000, last_seq: 0, last_result: 0, slots: SLOTS - 1, search: Vec::new() });
        s.sessions.get_mut(&2).unwrap().last_ms = SESSION_TIMEOUT_MS + 30_000;
        s.update(SESSION_TIMEOUT_MS + 30_000).unwrap();
        s.sessions.get_mut(&2).unwrap().last_ms = SESSION_TIMEOUT_MS + ROOM_GRACE_MS + 1;
        s.sessions.get_mut(&3).unwrap().last_ms = SESSION_TIMEOUT_MS + ROOM_GRACE_MS + 1;
        s.update(SESSION_TIMEOUT_MS + ROOM_GRACE_MS + 1).unwrap();
        assert_eq!(s.rooms[&9].members, vec![7, 8]);
        assert_eq!(s.rooms[&9].owner, 7);
        assert!(s.away.is_empty());
    }

    #[test]
    fn player_who_does_not_return_leaves_after_the_grace_period() {
        let mut s = social_with_room(&[7, 8]);
        s.sessions.get_mut(&2).unwrap().last_ms = SESSION_TIMEOUT_MS;
        s.update(SESSION_TIMEOUT_MS).unwrap();
        assert_eq!(s.rooms[&9].members, vec![7, 8]);
        let later = SESSION_TIMEOUT_MS + ROOM_GRACE_MS;
        s.sessions.get_mut(&2).unwrap().last_ms = later;
        s.update(later).unwrap();
        // Ownership passes to the member who stayed.
        assert_eq!(s.rooms[&9].members, vec![8]);
        assert_eq!(s.rooms[&9].owner, 8);
        assert!(!s.room_of.contains_key(&7));
        // A lone member who never returns: the room is deleted.
        let mut s = social_with_room(&[7]);
        s.update(SESSION_TIMEOUT_MS).unwrap();
        assert!(s.rooms.contains_key(&9));
        s.update(SESSION_TIMEOUT_MS + ROOM_GRACE_MS).unwrap();
        assert!(s.rooms.is_empty());
    }

    #[test]
    fn reader_rejects_truncated_input() {
        let mut r = Reader(&[3, b'a', b'b']);
        assert_eq!(r.name(), None);
        let mut out = Vec::new();
        put_name(&mut out, "日本語");
        assert_eq!(Reader(&out).name().as_deref(), Some("日本語"));
        // A very long name is truncated at the character limit.
        let long = "é".repeat(200);
        let mut out = Vec::new();
        put_name(&mut out, &long);
        assert!(out[0] as usize <= 255 && (out[0] as usize).is_multiple_of(2));
        assert!(Reader(&out).name().is_some());
    }
}
