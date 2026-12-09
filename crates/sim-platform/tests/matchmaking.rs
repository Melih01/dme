//! End to end: identity → queue → pooling → match allocation → ticketed join → play → shutdown.

use sim_testkit::{bot_input, Arena, Input};
use sim_platform::{DevIdentity, IdentityError, IdentityProvider, InputKind, Matchmaker, MatchmakerConfig, PlayerId};
use sim_net::host::MatchLimits;
use sim_net::proto::REJECT_AUTH;
use sim_net::{ClientConfig, ClientState, NetClient, NetStats, TicketBytes, UdpTransport};
use sim_rollback::Replay;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn config(lifetime: u64) -> MatchmakerConfig {
    MatchmakerConfig {
        players_per_match: 2,
        bind_ip: "127.0.0.1".parse().unwrap(),
        public_ip: "127.0.0.1".parse().unwrap(),
        match_ports: None,
        ticket_lifetime_secs: lifetime,
        checksum_interval: 30,
        client_timeout_ms: 3000,
        limits: MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 8000 },
    }
}

fn play(addr: SocketAddr, ticket: Option<TicketBytes>, seed: u32, ms: u64) -> (ClientState, NetStats, Option<u8>) {
    let transport = UdpTransport::bind("127.0.0.1:0").unwrap();
    let cfg = ClientConfig { ticket, ..ClientConfig::default() };
    let mut client: NetClient<Arena, UdpTransport> = NetClient::new(transport, addr, cfg);
    let start = Instant::now();
    loop {
        let now = start.elapsed().as_millis() as u64;
        let slot = client.slot().unwrap_or(0) as u32;
        client.update(now, &mut |tick| bot_input(seed, slot, tick));
        if now >= ms || matches!(client.state(), ClientState::Rejected(_)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let out = (client.state(), client.stats(), client.slot());
    client.disconnect();
    out
}

#[test]
fn dev_identity_parses_and_rejects() {
    let id = DevIdentity;
    assert_eq!(id.verify(b"dev:42"), Ok(PlayerId(42)));
    assert_eq!(id.verify(b"steam:42"), Err(IdentityError::Malformed));
    assert_eq!(id.verify(b"dev:abc"), Err(IdentityError::Malformed));
    assert_eq!(id.verify(&[0xFF, 0xFE]), Err(IdentityError::Malformed));
    assert_eq!(id.name(), "dev");
}

#[test]
fn players_are_pooled_matched_and_authenticated() {
    let identity = DevIdentity;
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(60), [0x5A; 32], 1);

    // Four touch players, two keyboard-and-mouse players and one lone gamepad player.
    let kinds = [
        (1u64, InputKind::Touch),
        (2, InputKind::KeyboardMouse),
        (3, InputKind::Touch),
        (4, InputKind::Touch),
        (5, InputKind::KeyboardMouse),
        (6, InputKind::Touch),
        (7, InputKind::Gamepad),
    ];
    for (n, kind) in kinds {
        let player = identity.verify(format!("dev:{n}").as_bytes()).unwrap();
        assert!(mm.enqueue(player, kind));
        assert!(!mm.enqueue(player, kind), "the same player was queued twice");
    }
    assert_eq!(mm.update(unix_now()).unwrap(), 3);
    assert_eq!(mm.running_matches(), 3);
    assert_eq!(mm.queued(InputKind::Gamepad), 1, "the lone gamepad player should wait");
    assert!(mm.assignment(PlayerId(7)).is_none());

    // Pools did not mix: players in the same match share an input kind.
    let match_of = |n: u64| mm.assignment(PlayerId(n)).unwrap().match_id;
    assert_eq!(match_of(1), match_of(3));
    assert_eq!(match_of(4), match_of(6));
    assert_eq!(match_of(2), match_of(5));
    assert_ne!(match_of(1), match_of(4));
    assert_ne!(match_of(1), match_of(2));
    // An assigned player cannot queue again.
    assert!(!mm.enqueue(PlayerId(1), InputKind::Touch));

    let a1 = mm.assignment(PlayerId(1)).unwrap();
    let a2 = mm.assignment(PlayerId(2)).unwrap();

    // Unauthorized join attempts (made before the match fills, before the real players).
    let (state, _, _) = play(a1.addr, None, 0, 1500);
    assert_eq!(state, ClientState::Rejected(REJECT_AUTH), "client without a ticket was accepted");
    let mut forged = a1.ticket;
    forged[8] ^= 1; // change the slot field
    let (state, _, _) = play(a1.addr, Some(forged), 0, 1500);
    assert_eq!(state, ClientState::Rejected(REJECT_AUTH), "tampered ticket was accepted");
    let (state, _, _) = play(a1.addr, Some(a2.ticket), 0, 1500);
    assert_eq!(state, ClientState::Rejected(REJECT_AUTH), "another match's ticket was accepted");

    // The real players join with their tickets and play.
    let mut bots = Vec::new();
    for n in 1..=6u64 {
        let a = mm.assignment(PlayerId(n)).unwrap();
        bots.push((n, a.slot, std::thread::spawn(move || play(a.addr, Some(a.ticket), n as u32, 4500))));
    }
    for (n, slot, bot) in bots {
        let (state, stats, got_slot) = bot.join().unwrap();
        assert_eq!(state, ClientState::Playing, "player {n}: {stats:?}");
        assert_eq!(got_slot, Some(slot), "player {n} did not take the slot from the ticket");
        assert_eq!(stats.desyncs, 0);
        assert!(stats.checksums_ok >= 2, "player {n}: {stats:?}");
    }

    // Matches close once the players leave; reports are collected.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reports = Vec::new();
    while reports.len() < 3 && Instant::now() < deadline {
        reports.extend(mm.reap());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(reports.len(), 3, "matches did not close");
    for (id, report) in &reports {
        assert!(report.ticks > 100, "match {id} too short: {}", report.ticks);
        assert!(report.stats.auth_rejected <= 3);
        let replay = Replay::<Input>::decode(&report.replay).unwrap();
        assert_eq!(replay.verify::<Arena>().unwrap().hash(), report.final_hash);
    }
    let rejected: u32 = reports.iter().map(|r| r.1.stats.auth_rejected).sum();
    assert!(rejected >= 3, "rejected attempts were not counted: {rejected}");

    // A player whose match has ended can queue again.
    assert!(mm.assignment(PlayerId(1)).is_none());
    assert!(mm.enqueue(PlayerId(1), InputKind::Gamepad));
    assert_eq!(mm.update(unix_now()).unwrap(), 1);
    assert_eq!(mm.shutdown().len(), 1);
}

#[test]
fn expired_ticket_is_rejected() {
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(60), [9; 32], 2);
    mm.enqueue(PlayerId(1), InputKind::Touch);
    mm.enqueue(PlayerId(2), InputKind::Touch);
    // As if the ticket was issued an hour ago: it has long expired.
    mm.update(unix_now() - 3600).unwrap();
    let a = mm.assignment(PlayerId(1)).unwrap();
    let (state, _, _) = play(a.addr, Some(a.ticket), 0, 1500);
    assert_eq!(state, ClientState::Rejected(REJECT_AUTH));
    let reports = mm.shutdown();
    assert_eq!(reports[0].1.stats.auth_rejected > 0, true);
    assert_eq!(reports[0].1.ticks, 0);
}

#[test]
fn returning_player_gets_a_fresh_ticket() {
    let key = [7; 32];
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(60), key, 3);
    mm.enqueue(PlayerId(1), InputKind::Touch);
    mm.enqueue(PlayerId(2), InputKind::Touch);
    // The match opened an hour ago; the original tickets have long expired.
    mm.update(unix_now() - 3600).unwrap();
    let first = mm.assignment(PlayerId(1)).unwrap();
    let auth = sim_net::Auth { key, match_id: first.match_id };
    assert!(sim_net::JoinTicket::verify(&first.ticket, &auth, unix_now()).is_err());
    // The player comes back now: same match and slot, with a ticket that is valid again.
    mm.set_time(unix_now());
    let again = mm.assignment(PlayerId(1)).unwrap();
    assert_eq!((again.match_id, again.slot), (first.match_id, first.slot));
    let ticket = sim_net::JoinTicket::verify(&again.ticket, &auth, unix_now()).expect("reissued ticket is valid");
    assert_eq!((ticket.player_id, ticket.slot), (1, first.slot));
    // The clock never goes back.
    mm.set_time(0);
    assert!(sim_net::JoinTicket::verify(&mm.assignment(PlayerId(1)).unwrap().ticket, &auth, unix_now()).is_ok());
    mm.shutdown();
}

#[test]
fn cancel_removes_from_queue() {
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(60), [1; 32], 3);
    assert!(mm.enqueue(PlayerId(1), InputKind::Touch));
    assert!(mm.cancel(PlayerId(1)));
    assert!(!mm.cancel(PlayerId(1)));
    assert!(mm.enqueue(PlayerId(2), InputKind::Touch));
    assert_eq!(mm.update(0).unwrap(), 0);
    assert_eq!(mm.queued(InputKind::Touch), 1);
}

#[test]
fn matches_use_the_configured_port_range() {
    let (first, last) = (47_810, 47_811);
    let mut mm: Matchmaker<Arena> = Matchmaker::new(MatchmakerConfig { match_ports: Some((first, last)), ..config(60) }, [4; 32], 5);
    for id in 1..=6 {
        mm.enqueue(PlayerId(id), InputKind::Touch);
    }
    // Two ports take two matches; no port is left for a third, so its players wait in the queue.
    let err = mm.update(unix_now()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    assert_eq!(mm.running_matches(), 2);
    assert_eq!(mm.queued(InputKind::Touch), 2);
    let mut ports = [mm.assignment(PlayerId(1)).unwrap().addr.port(), mm.assignment(PlayerId(3)).unwrap().addr.port()];
    ports.sort_unstable();
    assert_eq!(ports, [first, last]);
    mm.shutdown();
}

/// Flexible fill: a 4-player match opens immediately when 4 players arrive, or with whoever is
/// waiting once 2 players have waited out the fill timeout; it never opens with a single player.
#[test]
fn quick_match_fills_up_to_four_or_starts_with_two_after_waiting() {
    let mut cfg = config(60);
    cfg.players_per_match = 4;
    let mut mm: Matchmaker<Arena> = Matchmaker::new(cfg, [7; 32], 1).with_fill(2, 5);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for p in 1..=4 {
        assert!(mm.enqueue(PlayerId(p), InputKind::Touch));
    }
    assert_eq!(mm.update(now).unwrap(), 1);
    assert_eq!(mm.queued(InputKind::Touch), 0);
    let slots: Vec<u8> = (1..=4).map(|p| mm.assignment(PlayerId(p)).unwrap().slot).collect();
    assert_eq!(slots, vec![0, 1, 2, 3]);

    mm.enqueue(PlayerId(10), InputKind::Touch);
    assert_eq!(mm.update(now + 60).unwrap(), 0, "a match should not open with a single player");
    mm.enqueue(PlayerId(11), InputKind::Touch);
    assert_eq!(mm.update(now + 1).unwrap(), 0, "fill timeout has not elapsed");
    assert_eq!(mm.update(now + 6).unwrap(), 1);
    assert_eq!(mm.assignment(PlayerId(11)).unwrap().slot, 1);
    mm.shutdown();
}
