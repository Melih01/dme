//! Lobby and match hosts as separate parts: registration, placement by load, tickets verified by
//! the host, results flowing back, capacity limits, draining, a lost host and a host with the wrong key.

use sim_net::host::MatchLimits;
use sim_net::{ClientConfig, ClientState, NetClient, NetStats, TicketBytes, UdpTransport};
use sim_platform::cluster::{ClusterServer, HostInfo, MatchHost};
use sim_platform::{InputKind, Matchmaker, MatchmakerConfig, PlayerId};
use sim_testkit::{bot_input, Arena};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CLUSTER_KEY: [u8; 32] = [0x11; 32];
const TICKET_KEY: [u8; 32] = [0x5A; 32];

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn config() -> MatchmakerConfig {
    MatchmakerConfig {
        players_per_match: 2,
        bind_ip: "127.0.0.1".parse().unwrap(),
        public_ip: "127.0.0.1".parse().unwrap(),
        match_ports: None,
        ticket_lifetime_secs: 60,
        checksum_interval: 30,
        client_timeout_ms: 3000,
        limits: MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 8000 },
    }
}

/// A free block of `n` UDP ports on the loopback interface (best effort: bound and released).
fn free_ports(n: u16) -> (u16, u16) {
    loop {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let first = probe.local_addr().unwrap().port();
        drop(probe);
        if first > 60_000 {
            continue;
        }
        let ok = (first..first + n).all(|p| std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok());
        if ok {
            return (first, first + n - 1);
        }
    }
}

fn host(lobby: SocketAddr, name: &str, key: [u8; 32], capacity: u16) -> MatchHost<Arena> {
    let (first_port, last_port) = free_ports(capacity);
    let info = HostInfo { name: name.into(), public_ip: "127.0.0.1".parse().unwrap(), first_port, last_port, capacity };
    MatchHost::new(&lobby.to_string(), key, TICKET_KEY, None, info, "127.0.0.1".parse().unwrap(), 7)
}

/// Runs lobby and hosts until `done` holds or the time is up.
fn pump(mm: &mut Matchmaker<Arena>, hosts: &mut [&mut MatchHost<Arena>], ms: u64, mut done: impl FnMut(&mut Matchmaker<Arena>) -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        let _ = mm.update(unix_now());
        for h in hosts.iter_mut() {
            h.update();
        }
        if done(mm) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn play(addr: SocketAddr, ticket: TicketBytes, seed: u32, ms: u64) -> (ClientState, NetStats) {
    let transport = UdpTransport::bind("127.0.0.1:0").unwrap();
    let cfg = ClientConfig { ticket: Some(ticket), ..ClientConfig::default() };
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
    let out = (client.state(), client.stats());
    client.disconnect();
    out
}

#[test]
fn matches_are_placed_on_registered_hosts() {
    let cluster = ClusterServer::bind("127.0.0.1:0".parse().unwrap(), CLUSTER_KEY).unwrap();
    let lobby = cluster.local_addr();
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(), TICKET_KEY, 1).with_cluster(cluster, false);
    let mut a = host(lobby, "a", CLUSTER_KEY, 1);
    let mut b = host(lobby, "b", CLUSTER_KEY, 1);
    // A host with another game's key never registers.
    let mut intruder = host(lobby, "intruder", [0x22; 32], 4);

    assert!(
        pump(&mut mm, &mut [&mut a, &mut b, &mut intruder], 5000, |mm| mm.cluster().unwrap().hosts().len() == 2),
        "hosts did not register"
    );
    pump(&mut mm, &mut [&mut a, &mut b, &mut intruder], 300, |_| false);
    let names: Vec<String> = mm.cluster().unwrap().hosts().iter().map(|h| h.info.name.clone()).collect();
    assert!(!names.contains(&"intruder".to_string()), "a host with the wrong key registered: {names:?}");
    assert!(!intruder.is_connected());

    // Two matches: one per host, since each takes one.
    for n in 1..=4 {
        assert!(mm.enqueue(PlayerId(n), InputKind::Touch));
    }
    assert!(pump(&mut mm, &mut [&mut a, &mut b], 3000, |mm| (1..=4).all(|n| mm.assignment(PlayerId(n)).is_some())));
    assert_eq!((a.running(), b.running()), (1, 1), "matches were not spread over the hosts");
    let a1 = mm.assignment(PlayerId(1)).unwrap();
    let a3 = mm.assignment(PlayerId(3)).unwrap();
    assert_eq!(a1.match_id, mm.assignment(PlayerId(2)).unwrap().match_id);
    assert_ne!(a1.addr, a3.addr);
    assert!(a1.match_id > 1_000_000, "cluster match numbers start from the clock");

    // No room left: new players wait in the queue instead of opening a match in the lobby.
    for n in 5..=6 {
        assert!(mm.enqueue(PlayerId(n), InputKind::Touch));
    }
    assert!(mm.update(unix_now()).is_err());
    assert_eq!(mm.queued(InputKind::Touch), 2);
    assert!(mm.is_busy(PlayerId(5)));
    let busy = mm.busy_players();
    assert!(busy.contains(&(PlayerId(1), true)) && busy.contains(&(PlayerId(5), false)), "{busy:?}");

    // The players join the hosts with their tickets and play; the hosts verify the tickets.
    let mut bots = Vec::new();
    for n in 1..=4u64 {
        let asg = mm.assignment(PlayerId(n)).unwrap();
        bots.push((n, std::thread::spawn(move || play(asg.addr, asg.ticket, n as u32, 3000))));
    }
    let mut reports = Vec::new();
    let all_done = pump(&mut mm, &mut [&mut a, &mut b], 4500, |_| bots.iter().all(|(_, t)| t.is_finished()));
    assert!(all_done);
    for (n, bot) in bots {
        let (state, stats) = bot.join().unwrap();
        assert_eq!(state, ClientState::Playing, "player {n}: {stats:?}");
        assert_eq!(stats.desyncs, 0);
    }

    // Matches close once the players leave; reports come back to the lobby, and the waiting
    // players get the freed room.
    assert!(pump(&mut mm, &mut [&mut a, &mut b], 5000, |mm| {
        reports.extend(mm.reap());
        reports.len() == 2
    }));
    for (id, report) in &reports {
        assert!(report.ticks > 100, "match {id} too short: {}", report.ticks);
        assert!(!report.replay.is_empty());
    }
    assert!(mm.assignment(PlayerId(1)).is_none(), "players of a finished match stay assigned");
    assert!(pump(&mut mm, &mut [&mut a, &mut b], 3000, |mm| mm.assignment(PlayerId(5)).is_some()));

    // A draining host gets no new matches.
    let busy = if a.running() == 1 { "a" } else { "b" };
    let (draining, other) = if busy == "a" { (&mut b, &mut a) } else { (&mut a, &mut b) };
    draining.set_draining(true);
    pump(&mut mm, &mut [&mut *draining, &mut *other], 300, |_| false);
    for n in 7..=8 {
        assert!(mm.enqueue(PlayerId(n), InputKind::Touch));
    }
    pump(&mut mm, &mut [&mut *draining, &mut *other], 500, |_| false);
    assert_eq!(draining.running(), 0, "a draining host took a match");
    assert!(mm.assignment(PlayerId(7)).is_none());

    // A host that disappears frees its players.
    let lost = mm.assignment(PlayerId(5)).unwrap().match_id;
    let (mut keep, gone) = if busy == "a" { (b, a) } else { (a, b) };
    drop(gone);
    let mut freed = Vec::new();
    assert!(pump(&mut mm, &mut [&mut keep], 3000, |mm| {
        freed.extend(mm.reap());
        freed.iter().any(|(id, _)| *id == lost)
    }));
    assert!(mm.assignment(PlayerId(5)).is_none());
    assert_eq!(mm.cluster().unwrap().hosts().len(), 1);
}

#[test]
fn a_room_match_without_hosts_fails_and_a_fallback_lobby_opens_it_locally() {
    let cluster = ClusterServer::bind("127.0.0.1:0".parse().unwrap(), CLUSTER_KEY).unwrap();
    let mut strict: Matchmaker<Arena> = Matchmaker::new(config(), TICKET_KEY, 1).with_cluster(cluster, false);
    assert!(strict.open_match(&[PlayerId(1), PlayerId(2)], unix_now()).is_err());

    let cluster = ClusterServer::bind("127.0.0.1:0".parse().unwrap(), CLUSTER_KEY).unwrap();
    let mut fallback: Matchmaker<Arena> = Matchmaker::new(config(), TICKET_KEY, 1).with_cluster(cluster, true);
    fallback.open_match(&[PlayerId(1), PlayerId(2)], unix_now()).unwrap();
    assert!(fallback.assignment(PlayerId(1)).is_some(), "the fallback match did not open in the lobby");
    fallback.shutdown();
}

#[test]
fn reports_survive_a_lobby_restart() {
    let cluster = ClusterServer::bind("127.0.0.1:0".parse().unwrap(), CLUSTER_KEY).unwrap();
    let addr = cluster.local_addr();
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(), TICKET_KEY, 1).with_cluster(cluster, false);
    let mut h = host(addr, "h", CLUSTER_KEY, 2);
    assert!(pump(&mut mm, &mut [&mut h], 5000, |mm| mm.cluster().unwrap().hosts().len() == 1));
    mm.open_match(&[PlayerId(1)], unix_now()).unwrap();
    assert!(pump(&mut mm, &mut [&mut h], 3000, |mm| mm.assignment(PlayerId(1)).is_some()));
    let id = mm.assignment(PlayerId(1)).unwrap().match_id;

    // The lobby goes away; the match keeps running on the host.
    drop(mm);
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        h.update();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(h.running(), 1, "the match stopped with the lobby");

    // A new lobby on the same address: the host registers again, and the match's report (it
    // closes unstarted after `start_timeout_ms`, so shorten that by stopping it) arrives there.
    let cluster = ClusterServer::bind(addr, CLUSTER_KEY).unwrap();
    let mut mm: Matchmaker<Arena> = Matchmaker::new(config(), TICKET_KEY, 1).with_cluster(cluster, false);
    assert!(pump(&mut mm, &mut [&mut h], 15_000, |mm| mm.cluster().unwrap().hosts().len() == 1));
    h.shutdown();
    let mut reports = Vec::new();
    assert!(
        pump(&mut mm, &mut [&mut h], 3000, |mm| {
            reports.extend(mm.reap());
            reports.iter().any(|(r, _)| *r == id)
        }),
        "the report of a match started under the old lobby did not arrive"
    );
}
