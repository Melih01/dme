//! End to end, over encrypted QUIC: guest signup → name → friend request and accept → create a room
//! → see it in the list, join the friend's room → owner starts → ticketed match → the room reopens
//! when the match ends. Reconnecting with the same key logs into the same account.

use sim_testkit::{bot_input, Arena};
use sim_platform::accounts::{Accounts, Outcome};
use sim_platform::lobby::{LobbyServer, REJECT_CREDENTIAL, REJECT_DELETED, REJECT_NAME_INVALID, REJECT_NAME_TAKEN};
use sim_platform::social::{
    SocialClient, SocialStatus, FRIEND_IN_ROOM, FRIEND_ONLINE, RESULT_INVITE_EXPIRED, RESULT_INVITE_SENT, RESULT_NOT_FRIENDS,
    RELATION_NONE, RELATION_OUTGOING, RESULT_NOT_OWNER, RESULT_PLAYER_BUSY, RESULT_ROOM_FULL, RESULT_ROOM_PLAYING,
};
use sim_platform::{DevIdentity, MatchmakerConfig};
use sim_net::host::MatchLimits;
use sim_net::{ClientConfig, ClientState, NetClient, NetStats, TicketBytes};
use sim_quic::{Identity, QuicClient};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Lobby = LobbyServer<Arena, sim_quic::QuicServer>;
type Client = SocialClient<QuicClient>;

fn config() -> MatchmakerConfig {
    MatchmakerConfig {
        players_per_match: 2,
        bind_ip: "127.0.0.1".parse().unwrap(),
        public_ip: "0.0.0.0".parse().unwrap(),
        match_ports: None,
        ticket_lifetime_secs: 60,
        checksum_interval: 30,
        client_timeout_ms: 3000,
        limits: MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 10_000 },
    }
}

struct Clock(Instant);

impl Clock {
    fn ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

/// Drives the lobby and the clients together until `done` is true (at most 8 s).
fn pump(lobby: &mut Lobby, clock: &Clock, clients: &mut [&mut Client], mut done: impl FnMut(&[&mut Client]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        lobby.update(clock.ms(), unix).unwrap();
        for c in clients.iter_mut() {
            c.poll(clock.ms());
        }
        if clients.iter().all(|c| c.pending() == 0) && done(clients) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn play(addr: SocketAddr, certificate: &[u8], ticket: TicketBytes, seed: u32, ms: u64) -> (ClientState, NetStats) {
    let transport = QuicClient::connect(addr, certificate).unwrap();
    let cfg = ClientConfig { ticket: Some(ticket), ..ClientConfig::default() };
    let mut client: NetClient<Arena, QuicClient> = NetClient::new(transport, sim_quic::Server, cfg);
    let start = Instant::now();
    while start.elapsed().as_millis() < ms as u128 {
        let now = start.elapsed().as_millis() as u64;
        let slot = client.slot().unwrap_or(0) as u32;
        client.update(now, &mut |tick| bot_input(seed, slot, tick));
        std::thread::sleep(Duration::from_millis(8));
    }
    let out = (client.state(), client.stats());
    client.disconnect();
    out
}

#[test]
fn guests_befriend_each_other_and_play_from_a_room() {
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 9)
        .unwrap()
        .with_accounts(Accounts::in_memory(), 99);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());

    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    let mut c = Client::quic(addr, &cert, [3; 32], true).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs.iter().all(|c| c.status() == SocialStatus::Ready));
    assert!(a.id != b.id && b.id != c.id);
    assert!(a.name.starts_with("Guest "), "{}", a.name);
    assert_eq!(lobby.social_stats().accounts, 3);

    // Renaming.
    let seq = a.set_name("Renée");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].name == "Renée");
    assert_eq!(a.result, (seq, Outcome::Ok as u8));

    // Names are unique (case-insensitive).
    let seq = b.set_name("renée");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result, (seq, Outcome::NameTaken as u8));
    let seq = b.set_name("Burak");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].name == "Burak");
    assert_eq!(b.result, (seq, Outcome::Ok as u8));

    // Player search: names containing the query and names spelled similarly; the searcher is not listed.
    let seq = a.search_players("bur");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && !cs[0].search.is_empty());
    assert_eq!(a.result, (seq, Outcome::Ok as u8));
    assert_eq!((a.search[0].id, a.search[0].name.as_str(), a.search[0].status), (b.id, "Burak", RELATION_NONE));
    let seq = a.search_players("Buraak");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!(a.search.iter().map(|f| f.id).collect::<Vec<_>>(), vec![b.id], "similar spellings are found too");
    let seq = a.search_players("ay");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && cs[0].search.is_empty());
    let seq = a.search_players("b");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!(a.result.1, Outcome::InvalidName as u8, "a single letter is not searched");

    // Request from a search result: the relation becomes "request sent"; then it is withdrawn.
    let seq = a.search_players("burak");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && cs[0].search.len() == 1);
    let seq = a.add_friend_id(a.search[0].id);
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && cs[0].search[0].status == RELATION_OUTGOING);
    assert_eq!(a.result, (seq, Outcome::RequestSent as u8));
    let seq = a.remove_friend(b.id);
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && cs[0].search[0].status == RELATION_NONE);
    let seq = a.search_players("");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq && cs[0].search.is_empty());

    // Request by player name, then accept. An unknown name is not found.
    assert!(a.add_friend_by_name("   ").is_none());
    let seq = a.add_friend_by_name("Nobody Here").unwrap();
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!(a.result, (seq, Outcome::NotFound as u8));
    let seq = a.add_friend_by_name(" burak ").unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].incoming.len() == 1 && cs[0].outgoing.len() == 1);
    assert_eq!(a.result, (seq, Outcome::RequestSent as u8));
    assert_eq!((b.incoming[0].id, b.incoming[0].name.as_str()), (a.id, "Renée"));
    let seq = b.accept_friend(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| {
        cs[0].friends.len() == 1 && cs[1].friends.len() == 1 && cs[0].outgoing.is_empty() && cs[1].incoming.is_empty()
    });
    assert_eq!(b.result, (seq, Outcome::BecameFriends as u8));
    assert_eq!((a.friends[0].id, a.friends[0].status), (b.id, FRIEND_ONLINE));
    assert!(a.outgoing.is_empty() && b.incoming.is_empty());

    // A creates a public two-player room: B sees it in the list and in its friend's status.
    a.create_room("", 2, true);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[0].room.is_some() && !cs[1].rooms.is_empty());
    let room = a.room.clone().unwrap();
    assert_eq!((room.name.as_str(), room.owner, room.members.len()), ("Renée's room", a.id, 1));
    assert_eq!((b.rooms[0].id, b.rooms[0].owner_name.as_str(), b.rooms[0].members), (room.id, "Renée", 1));
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].friends[0].status == FRIEND_IN_ROOM);
    assert_eq!(b.friends[0].room, room.id);

    // C joins and the room is full: B cannot join. C leaves, B joins its friend's room.
    c.join_room(room.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut c], |cs| cs[0].room.as_ref().unwrap().members.len() == 2);
    let seq = b.join_room(room.id);
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, RESULT_ROOM_FULL);
    assert!(b.room.is_none());
    c.leave_room();
    pump(&mut lobby, &clock, &mut [&mut a, &mut c], |cs| cs[1].room.is_none() && cs[0].room.as_ref().unwrap().members.len() == 1);
    b.join_room(b.friends[0].room);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.room.as_ref().is_some_and(|r| r.members.len() == 2)));
    // A full room drops off the list.
    pump(&mut lobby, &clock, &mut [&mut c], |cs| cs[0].rooms.is_empty());

    // Only the owner can start; both are assigned to the same match with different slots.
    let seq = b.start_match();
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, RESULT_NOT_OWNER);
    a.start_match();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.assignment.is_some()));
    let (ta, tb) = (a.assignment.unwrap(), b.assignment.unwrap());
    assert_eq!(ta.match_id, tb.match_id);
    assert_eq!((ta.slot, tb.slot), (0, 1));
    assert_eq!(ta.addr.ip(), addr.ip());
    assert!(a.room.as_ref().unwrap().playing);
    // The room cannot be joined while a match is in progress.
    let seq = c.join_room(room.id);
    pump(&mut lobby, &clock, &mut [&mut c], |cs| cs[0].result.0 == seq);
    assert_eq!(c.result.1, RESULT_ROOM_PLAYING);

    let players: Vec<_> = [(ta, 1u32), (tb, 2)]
        .into_iter()
        .map(|(t, seed)| {
            let cert = cert.clone();
            std::thread::spawn(move || play(t.addr, &cert, t.ticket, seed, 3000))
        })
        .collect();
    let mut reports = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    while reports.is_empty() && Instant::now() < deadline {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        reports.extend(lobby.update(clock.ms(), unix).unwrap());
        a.poll(clock.ms());
        b.poll(clock.ms());
        std::thread::sleep(Duration::from_millis(5));
    }
    for p in players {
        let (state, stats) = p.join().unwrap();
        assert_eq!(state, ClientState::Playing, "{stats:?}");
        assert_eq!(stats.desyncs, 0);
        assert!(stats.checksums_ok >= 2, "{stats:?}");
    }
    assert_eq!(reports.len(), 1, "match did not close");
    assert!(reports[0].1.ticks > 60);
    // When the match ends the room reopens and the assignment is cleared.
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| {
        cs.iter().all(|c| c.room.as_ref().is_some_and(|r| !r.playing) && c.assignment.is_none())
    });

    // A new connection with the same key logs into the same account (the old session drops); an
    // unknown key is rejected without permission to create an account.
    let mut again = Client::quic(addr, &cert, [1; 32], false).unwrap();
    let mut stranger = Client::quic(addr, &cert, [77; 32], false).unwrap();
    pump(&mut lobby, &clock, &mut [&mut again, &mut stranger], |cs| {
        cs[0].status() == SocialStatus::Ready && cs[1].status() != SocialStatus::Connecting
    });
    assert_eq!((again.id, again.name.as_str()), (a.id, "Renée"));
    assert_eq!(again.room.as_ref().map(|r| r.id), Some(room.id), "room membership should stay with the account");
    assert_eq!(stranger.status(), SocialStatus::Rejected(REJECT_CREDENTIAL));
    assert_eq!(lobby.social_stats().accounts, 3);
    lobby.shutdown();
}

/// Match invites: a non-friend cannot be invited; the invite reaches the other side and can be
/// declined; once accepted, both are assigned to the same match.
#[test]
fn friends_invite_each_other_to_a_match() {
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 11)
        .unwrap()
        .with_accounts(Accounts::in_memory(), 7);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());
    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.status() == SocialStatus::Ready));

    let seq = a.invite(b.id);
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!(a.result.1, RESULT_NOT_FRIENDS);

    a.add_friend(&b.friend_code()).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].incoming.len() == 1);
    b.accept_friend(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.friends.len() == 1));

    // Invite, decline.
    let seq = a.invite(b.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].invites.len() == 1 && cs[0].invited == vec![cs[1].id]);
    assert_eq!(a.result, (seq, RESULT_INVITE_SENT));
    assert_eq!(b.invites[0].id, a.id);
    b.decline_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].invites.is_empty() && cs[0].invited.is_empty());
    let seq = b.accept_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, RESULT_INVITE_EXPIRED);

    // Invite, accept: both wait in the same room; when the inviter starts, they are assigned to the same match.
    a.invite(b.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].invites.len() == 1);
    b.accept_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.room.as_ref().is_some_and(|r| r.members.len() == 2)));
    assert!(a.assignment.is_none() && !a.room.as_ref().unwrap().playing, "the room owner starts the match");
    let seq = b.start_match();
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, RESULT_NOT_OWNER);
    a.start_match();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.assignment.is_some()));
    let (ta, tb) = (a.assignment.unwrap(), b.assignment.unwrap());
    assert_eq!(ta.match_id, tb.match_id);
    assert_ne!(ta.slot, tb.slot);
    assert!(a.invites.is_empty() && a.invited.is_empty() && b.invites.is_empty());
    let room = a.room.clone().unwrap();
    assert!(room.playing && !room.public && room.members.len() == 2);
    // A player in a match cannot be invited again.
    let seq = b.invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, RESULT_PLAYER_BUSY);
    lobby.shutdown();
}

/// Party: one player invites two friends; once both accept the match does not start by itself,
/// and when the inviter hits "Start match" all three are assigned to the same match with different slots.
#[test]
fn party_of_three_starts_when_the_host_starts() {
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 13)
        .unwrap()
        .with_accounts(Accounts::in_memory(), 5);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());
    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    let mut c = Client::quic(addr, &cert, [3; 32], true).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs.iter().all(|c| c.status() == SocialStatus::Ready));
    for other in [&mut b, &mut c] {
        a.add_friend(&other.friend_code()).unwrap();
        pump(&mut lobby, &clock, &mut [&mut a, other], |cs| cs[1].incoming.len() == 1);
        let id = a.id;
        other.accept_friend(id);
        pump(&mut lobby, &clock, &mut [&mut a, other], |cs| cs[1].friends.len() == 1);
    }
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].friends.len() == 2);

    let (bid, cid) = (b.id, c.id);
    a.invite(bid);
    a.invite(cid);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| {
        cs[1].invites.len() == 1 && cs[2].invites.len() == 1 && cs[0].invited.len() == 2
    });
    // A party room was created for the inviter.
    let party = a.room.clone().unwrap();
    assert_eq!((party.members.len(), party.max, party.public, party.playing), (1, 4, false, false));

    b.accept_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs[1].room.as_ref().is_some_and(|r| r.members.len() == 2));
    assert!(!b.room.as_ref().unwrap().playing, "should wait for the other invite");
    assert!(a.assignment.is_none() && b.assignment.is_none());

    c.accept_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs[0].room.as_ref().is_some_and(|r| r.members.len() == 3));
    assert!(a.assignment.is_none(), "the room owner starts the match");
    a.start_match();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs.iter().all(|c| c.assignment.is_some()));
    let ids: Vec<u64> = [&a, &b, &c].iter().map(|x| x.assignment.unwrap().match_id).collect();
    assert!(ids.iter().all(|m| *m == ids[0]));
    let mut slots: Vec<u8> = [&a, &b, &c].iter().map(|x| x.assignment.unwrap().slot).collect();
    slots.sort();
    assert_eq!(slots, vec![0, 1, 2]);
    lobby.shutdown();
}

/// After an invite is declined, the inviter starts the match with whoever accepted.
#[test]
fn host_starts_the_party_with_who_accepted() {
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 17)
        .unwrap()
        .with_accounts(Accounts::in_memory(), 6);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());
    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    let mut c = Client::quic(addr, &cert, [3; 32], true).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs.iter().all(|c| c.status() == SocialStatus::Ready));
    for other in [&mut b, &mut c] {
        a.add_friend(&other.friend_code()).unwrap();
        pump(&mut lobby, &clock, &mut [&mut a, other], |cs| cs[1].incoming.len() == 1);
        let id = a.id;
        other.accept_friend(id);
        pump(&mut lobby, &clock, &mut [&mut a, other], |cs| cs[1].friends.len() == 1);
    }
    let (bid, cid) = (b.id, c.id);
    a.invite(bid);
    a.invite(cid);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs[1].invites.len() == 1 && cs[2].invites.len() == 1);
    b.accept_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[0].room.as_ref().is_some_and(|r| r.members.len() == 2));
    assert!(a.assignment.is_none());
    c.decline_invite(a.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut c], |cs| cs[0].invited.is_empty() && cs[1].invites.is_empty());
    a.start_match();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b, &mut c], |cs| cs[0].assignment.is_some() && cs[1].assignment.is_some());
    assert!(c.assignment.is_none() && c.room.is_none());
    lobby.shutdown();
}

/// Like `pump`, but without waiting for unanswered commands (for a client whose session is closed).
fn pump_any(lobby: &mut Lobby, clock: &Clock, clients: &mut [&mut Client], mut done: impl FnMut(&[&mut Client]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        lobby.update(clock.ms(), unix).unwrap();
        for c in clients.iter_mut() {
            c.poll(clock.ms());
        }
        if done(clients) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Signup uses the chosen name: if the name is taken or invalid no account is created, and it is
/// created once the player picks another name. Deleting the account closes the session, removes
/// the friendship on the other side too, and frees the name.
#[test]
fn signup_needs_a_free_name_and_accounts_can_be_deleted() {
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 12)
        .unwrap()
        .with_accounts(Accounts::in_memory(), 8);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());
    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    a.set_signup_name("Melih");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].status() == SocialStatus::Ready);
    assert_eq!(a.name, "Melih");

    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    // U+0130 is the Turkish dotted capital I: it lowercases to "i" + U+0307, which `name_key` strips.
    b.set_signup_name("  MEL\u{130}H ");
    pump_any(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].status() == SocialStatus::Rejected(REJECT_NAME_TAKEN));
    b.set_signup_name(&"x".repeat(30));
    pump_any(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].status() == SocialStatus::Rejected(REJECT_NAME_INVALID));
    b.set_signup_name("Raven");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].status() == SocialStatus::Ready);
    assert_eq!(b.name, "Raven");
    // For an existing account the name in HELLO is ignored.
    let mut again = Client::quic(addr, &cert, [1; 32], true).unwrap();
    again.set_signup_name("Other");
    pump(&mut lobby, &clock, &mut [&mut again], |cs| cs[0].status() == SocialStatus::Ready);
    assert_eq!((again.id, again.name.as_str()), (a.id, "Melih"));
    drop(again);

    b.add_friend_by_name("melih").unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[0].incoming.len() == 1);
    a.accept_friend(b.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.friends.len() == 1));

    a.delete_account();
    pump_any(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| {
        cs[0].status() == SocialStatus::Rejected(REJECT_DELETED) && cs[1].friends.is_empty()
    });
    // The name is free again; the deleted key has no account (and does not ask to create one).
    let mut gone = Client::quic(addr, &cert, [1; 32], false).unwrap();
    pump_any(&mut lobby, &clock, &mut [&mut gone], |cs| cs[0].status() == SocialStatus::Rejected(REJECT_CREDENTIAL));
    let mut c = Client::quic(addr, &cert, [3; 32], true).unwrap();
    c.set_signup_name("melih");
    pump(&mut lobby, &clock, &mut [&mut c], |cs| cs[0].status() == SocialStatus::Ready);
    assert_eq!(c.name, "melih");
    let seq = b.search_players("meli");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.search.iter().map(|f| f.id).collect::<Vec<_>>(), vec![c.id]);
    lobby.shutdown();
}
