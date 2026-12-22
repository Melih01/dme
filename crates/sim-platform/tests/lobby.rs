//! End to end, entirely over encrypted QUIC: connect to the lobby → authenticate → queue → match
//! allocation → join the match with a ticket → play → the match closes and the replay is verified.

use sim_testkit::{bot_input, Arena, Input};
use sim_platform::lobby::{LobbyClient, LobbyServer, LobbyStatus, REJECT_CREDENTIAL};
use sim_platform::{Assignment, DevIdentity, InputKind, MatchmakerConfig};
use sim_net::host::MatchLimits;
use sim_net::proto::REJECT_AUTH;
use sim_net::{ClientConfig, ClientState, NetClient, NetStats, TicketBytes};
use sim_quic::{Identity, QuicClient};
use sim_rollback::Replay;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn config() -> MatchmakerConfig {
    MatchmakerConfig {
        players_per_match: 2,
        bind_ip: "127.0.0.1".parse().unwrap(),
        // Unspecified address: the client uses the lobby's address for the match.
        public_ip: "0.0.0.0".parse().unwrap(),
        match_ports: None,
        ticket_lifetime_secs: 60,
        checksum_interval: 30,
        client_timeout_ms: 3000,
        limits: MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 10_000 },
    }
}

/// Waits until the lobby sends an assignment (or a rejection).
fn queue(lobby: SocketAddr, certificate: &[u8], credential: &str, kind: InputKind, ms: u64) -> LobbyStatus {
    let mut client = LobbyClient::quic(lobby, certificate, credential.as_bytes(), kind).unwrap();
    let start = Instant::now();
    loop {
        let now = start.elapsed().as_millis() as u64;
        let status = client.poll(now);
        if matches!(status, LobbyStatus::Assigned(_) | LobbyStatus::Rejected(_)) || now >= ms {
            return status;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn play(addr: SocketAddr, certificate: &[u8], ticket: Option<TicketBytes>, seed: u32, ms: u64) -> (ClientState, NetStats, Option<u8>) {
    let transport = QuicClient::connect(addr, certificate).unwrap();
    let cfg = ClientConfig { ticket, ..ClientConfig::default() };
    let mut client: NetClient<Arena, QuicClient> = NetClient::new(transport, sim_quic::Server, cfg);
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
fn players_queue_over_the_lobby_and_play_an_encrypted_match() {
    let identity = Identity::generate().unwrap();
    let certificate = identity.certificate.clone();
    let mut lobby: LobbyServer<Arena, _> =
        LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 7).unwrap();
    let lobby_addr = lobby.local_addr();

    // The lobby is driven on the main thread; players run on their own threads.
    let done = Arc::new(AtomicBool::new(false));
    let players: Vec<_> = [(11u64, InputKind::Touch), (12, InputKind::Touch)]
        .into_iter()
        .map(|(id, kind)| {
            let certificate = certificate.clone();
            std::thread::spawn(move || {
                let status = queue(lobby_addr, &certificate, &format!("dev:{id}"), kind, 8000);
                let LobbyStatus::Assigned(a) = status else { panic!("player {id} was not assigned: {status:?}") };
                assert_eq!(a.addr.ip(), lobby_addr.ip(), "an unspecified match address should be filled in with the lobby address");
                (a, play(a.addr, &certificate, Some(a.ticket), id as u32, 4000))
            })
        })
        .collect();
    // An invalid credential is rejected; the lone keyboard player waits in the queue.
    let bad = {
        let certificate = certificate.clone();
        std::thread::spawn(move || queue(lobby_addr, &certificate, "steam:1", InputKind::Touch, 3000))
    };
    let lonely = {
        let certificate = certificate.clone();
        std::thread::spawn(move || queue(lobby_addr, &certificate, "dev:13", InputKind::KeyboardMouse, 1500))
    };
    // An observer that waits for an assignment in order to try joining without a ticket: a player
    // asking again with the same identity gets the same assignment.
    let again = {
        let certificate = certificate.clone();
        let done = done.clone();
        std::thread::spawn(move || {
            let status = queue(lobby_addr, &certificate, "dev:11", InputKind::Touch, 8000);
            let LobbyStatus::Assigned(a) = status else { panic!("repeated request was not assigned: {status:?}") };
            let (state, _, _) = play(a.addr, &certificate, None, 0, 1500);
            done.store(true, Ordering::Relaxed);
            (a, state)
        })
    };

    let start = Instant::now();
    let mut reports = Vec::new();
    let mut peak_waiting = 0;
    while start.elapsed() < Duration::from_secs(20) {
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        reports.extend(lobby.update(start.elapsed().as_millis() as u64, unix).unwrap());
        peak_waiting = peak_waiting.max(lobby.waiting());
        if !reports.is_empty() && players.iter().all(|p| p.is_finished()) && done.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let results: Vec<(Assignment, (ClientState, NetStats, Option<u8>))> =
        players.into_iter().map(|p| p.join().unwrap()).collect();
    assert_eq!(results[0].0.match_id, results[1].0.match_id);
    assert_ne!(results[0].0.slot, results[1].0.slot);
    for (a, (state, stats, slot)) in &results {
        assert_eq!(*state, ClientState::Playing, "{stats:?}");
        assert_eq!(*slot, Some(a.slot), "player did not take the slot from the ticket");
        assert_eq!(stats.desyncs, 0);
        assert!(stats.checksums_ok >= 2, "{stats:?}");
    }

    assert!(matches!(bad.join().unwrap(), LobbyStatus::Rejected(REJECT_CREDENTIAL)));
    assert!(matches!(lonely.join().unwrap(), LobbyStatus::Queued { waiting: 1 }));
    let (a, state) = again.join().unwrap();
    assert_eq!((a.match_id, a.slot, a.ticket), (results[0].0.match_id, results[0].0.slot, results[0].0.ticket));
    assert_eq!(state, ClientState::Rejected(REJECT_AUTH), "client without a ticket was admitted to the match");

    // The match closes; its report and replay are consistent.
    assert_eq!(reports.len(), 1, "match did not close");
    let (_, report) = &reports[0];
    assert!(report.ticks > 100, "match too short: {}", report.ticks);
    assert!(report.stats.auth_rejected >= 1);
    let replay = Replay::<Input>::decode(&report.replay).unwrap();
    assert_eq!(replay.verify::<Arena>().unwrap().hash(), report.final_hash);

    let stats = lobby.stats();
    assert_eq!(stats.matches_opened, 1);
    assert_eq!(stats.joins, 3, "{stats:?}");
    assert!(stats.rejected_credentials >= 1);
    assert!(peak_waiting >= 1);
    // The lone player who stops repeating its request drops out of the queue.
    let deadline = Instant::now() + Duration::from_secs(8);
    while lobby.waiting() > 0 && Instant::now() < deadline {
        lobby.update(start.elapsed().as_millis() as u64, 0).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(lobby.waiting(), 0, "lone player stayed in the queue");
    assert_eq!(lobby.stats().expired, 1);
    assert_eq!(lobby.matchmaker().queued(InputKind::KeyboardMouse), 0);
    lobby.shutdown();
}

/// Leaving the queue takes effect at once, even though the client is dropped right after `cancel`
/// (what a game does when the player presses "cancel"): nobody is matched with a player who left.
#[test]
fn a_player_who_cancels_and_disconnects_leaves_the_queue_at_once() {
    let identity = Identity::generate().unwrap();
    let mut lobby: LobbyServer<Arena, _> =
        LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 7).unwrap();
    let addr = lobby.local_addr();
    for round in 0..5 {
        let mut client =
            LobbyClient::quic(addr, &identity.certificate, format!("dev:{}", 20 + round).as_bytes(), InputKind::Touch).unwrap();
        let start = Instant::now();
        let step = |lobby: &mut LobbyServer<Arena, _>| {
            lobby.update(start.elapsed().as_millis() as u64, 0).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        };
        while !matches!(client.poll(start.elapsed().as_millis() as u64), LobbyStatus::Queued { .. }) {
            assert!(start.elapsed() < Duration::from_secs(5), "never queued");
            step(&mut lobby);
        }
        client.cancel();
        drop(client);
        let left = Instant::now();
        while lobby.waiting() > 0 {
            // Well below the 5 s after which a silent player is dropped anyway.
            assert!(left.elapsed() < Duration::from_secs(1), "round {round}: still queued after cancelling");
            step(&mut lobby);
        }
    }
    assert_eq!(lobby.stats().expired, 0);
    lobby.shutdown();
}
