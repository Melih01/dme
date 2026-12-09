//! Multiple matches running concurrently in the same process over real UDP.
#![cfg(not(target_family = "wasm"))]

use sim_testkit::{bot_input, Arena, Input};
use sim_core::SessionConfig;
use sim_net::host::{spawn_match, MatchLimits};
use sim_net::{ClientConfig, ClientState, NetClient, NetStats, ServerConfig, UdpTransport};
use sim_rollback::Replay;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fn bot(server: SocketAddr, seed: u32, seconds: u64) -> (NetStats, ClientState, u32) {
    let transport = UdpTransport::bind("127.0.0.1:0").unwrap();
    let mut client: NetClient<Arena, UdpTransport> = NetClient::new(transport, server, ClientConfig::default());
    let start = Instant::now();
    loop {
        let now = start.elapsed().as_millis() as u64;
        let slot = client.slot().unwrap_or(0) as u32;
        client.update(now, &mut |tick| bot_input(seed, slot, tick));
        if now >= seconds * 1000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let verified = client.session().map_or(0, |s| s.verified_tick());
    client.disconnect();
    (client.stats(), client.state(), verified)
}

#[test]
fn concurrent_matches_run_independently() {
    const MATCHES: usize = 4;
    const PLAYERS: u8 = 3;
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();

    let mut handles = Vec::new();
    let mut bots = Vec::new();
    for m in 0..MATCHES {
        let config = ServerConfig {
            session: SessionConfig { seed: 100 + m as u64, players: PLAYERS },
            checksum_interval: 30,
            timeout_ms: 3000,
            token_seed: 7 + m as u64,
            auth: None,
        };
        let limits = MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 10_000 };
        let handle = spawn_match::<Arena>(bind, config, limits).unwrap();
        for p in 0..PLAYERS as u32 {
            let addr = handle.addr();
            bots.push(std::thread::spawn(move || bot(addr, m as u32 * 10 + p, 5)));
        }
        handles.push(handle);
    }
    // Each match listens on its own port.
    let mut ports: Vec<u16> = handles.iter().map(|h| h.addr().port()).collect();
    ports.sort_unstable();
    ports.dedup();
    assert_eq!(ports.len(), MATCHES);

    for (i, b) in bots.into_iter().enumerate() {
        let (stats, state, verified) = b.join().unwrap();
        assert_eq!(state, ClientState::Playing, "bot {i}: {stats:?}");
        assert_eq!(stats.desyncs, 0, "bot {i} diverged");
        assert!(stats.checksums_ok >= 3, "bot {i}: {stats:?}");
        assert!(verified > 150, "bot {i} verified only {verified} ticks");
    }

    // Matches shut down on their own once the bots leave; each one's replay is verified.
    let mut hashes = Vec::new();
    for h in handles {
        let report = h.wait();
        assert!(report.ticks > 200, "match was too short: {}", report.ticks);
        assert_eq!(report.stats.packets_bad, 0);
        let replay = Replay::<Input>::decode(&report.replay).unwrap();
        let sim = replay.verify::<Arena>().expect("replay diverged");
        assert_eq!(sim.hash(), report.final_hash);
        hashes.push(report.final_hash);
    }
    // Matches with different seeds end differently (matches did not get mixed up).
    hashes.sort_unstable();
    hashes.dedup();
    assert_eq!(hashes.len(), MATCHES);
}

#[test]
fn match_that_never_fills_shuts_down() {
    let config = ServerConfig {
        session: SessionConfig { seed: 1, players: 2 },
        checksum_interval: 30,
        timeout_ms: 1000,
        token_seed: 1,
        auth: None,
    };
    let limits = MatchLimits { max_seconds: 0, empty_timeout_ms: 200, start_timeout_ms: 300 };
    let handle = spawn_match::<Arena>("127.0.0.1:0".parse().unwrap(), config, limits).unwrap();
    let report = handle.wait();
    assert_eq!(report.ticks, 0);
}
