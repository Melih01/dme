//! Long-running soak test (on the virtual-time network simulator).
//!
//! Skipped by default. To run:
//!   SOAK_MINUTES=60 SOAK_PLAYERS=8 cargo test --release -p sim-net --test soak -- --ignored --nocapture
//!
//! Network conditions change throughout the match and clients drop and come back. At the end,
//! no client may have had an unexplained divergence and the whole match must be reproducible
//! from the replay.

use sim_testkit::{bot_input, Arena};
use sim_core::SessionConfig;
use sim_math::Rng;
use sim_net::{ClientConfig, ClientState, LinkConditions, MemEndpoint, MemoryNet, NetClient, NetServer, ServerConfig};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

#[test]
#[ignore = "long-running; configured via SOAK_MINUTES"]
fn soak() {
    let minutes = env("SOAK_MINUTES", 10);
    let players = env("SOAK_PLAYERS", 8) as usize;
    let duration_ms = minutes * 60_000;

    let net = MemoryNet::new(0x50AC);
    let server_ep = net.endpoint(LinkConditions::PERFECT);
    let addr = server_ep.id();
    let config = ServerConfig {
        session: SessionConfig { seed: 31337, players: players as u8 },
        checksum_interval: 60,
        timeout_ms: 3000,
        token_seed: 99,
        auth: None,
    };
    let mut server: NetServer<Arena, MemEndpoint> = NetServer::new(server_ep, config);

    let mut rng = Rng::new(4242, 9);
    let link = |rng: &mut Rng| {
        LinkConditions::new(5 + rng.below(120) as u64, rng.below(35) as u64, rng.below(60))
    };
    let mut ids = Vec::new();
    let mut clients: Vec<NetClient<Arena, MemEndpoint>> = Vec::new();
    for _ in 0..players {
        let ep = net.endpoint(link(&mut rng));
        ids.push(ep.id());
        clients.push(NetClient::new(ep, addr, ClientConfig::default()));
    }

    let mut cut_until = vec![0u64; players];
    let mut cuts = 0u32;
    let wall = std::time::Instant::now();
    for now in 0..duration_ms {
        net.set_time(now);
        if now % 2 == 0 {
            server.update(now);
        }
        for (i, c) in clients.iter_mut().enumerate() {
            if now % 16 == (i as u64 * 3) % 16 {
                let slot = c.slot().unwrap_or(0) as u32;
                c.update(now, &mut |tick| bot_input(21, slot, tick));
            }
        }
        // Every 20 seconds: a random client's link quality changes and, with probability
        // one in three, it suffers a 1–8 second outage.
        if now > 5_000 && now % 20_000 == 0 {
            let i = rng.below(players as u32) as usize;
            net.set_conditions(ids[i], link(&mut rng));
            if rng.below(3) == 0 && cut_until[i] == 0 {
                net.set_cut(ids[i], true);
                cut_until[i] = now + 1_000 + rng.below(7_000) as u64;
                cuts += 1;
            }
        }
        for i in 0..players {
            if cut_until[i] != 0 && now >= cut_until[i] {
                net.set_cut(ids[i], false);
                cut_until[i] = 0;
            }
        }
    }
    // End any open outages and run 10 more seconds so everyone can recover.
    for (i, id) in ids.iter().enumerate() {
        net.set_cut(*id, false);
        cut_until[i] = 0;
    }
    for now in duration_ms..duration_ms + 10_000 {
        net.set_time(now);
        if now % 2 == 0 {
            server.update(now);
        }
        for (i, c) in clients.iter_mut().enumerate() {
            if now % 16 == (i as u64 * 3) % 16 {
                let slot = c.slot().unwrap_or(0) as u32;
                c.update(now, &mut |tick| bot_input(21, slot, tick));
            }
        }
    }

    let s = server.session();
    let st = server.stats();
    let (packets, bytes, dropped) = net.totals();
    let secs = (duration_ms + 10_000) as f64 / 1000.0;
    println!(
        "{minutes} min, {players} players: tick={} missed inputs={} outages={cuts} timeouts={} reconnects={} state transfers={}",
        s.tick(),
        s.missed_inputs(),
        st.timeouts,
        st.reconnects,
        st.snapshots_sent
    );
    println!(
        "net: {packets} packets, {:.1} kbit/s total, {:.1} kbit/s per player (both directions), {dropped} lost | wall time {:.1} s",
        bytes as f64 * 8.0 / 1000.0 / secs,
        bytes as f64 * 8.0 / 1000.0 / secs / players as f64,
        wall.elapsed().as_secs_f64()
    );

    let expected_ticks = (secs * 60.0) as u32;
    assert!(s.tick() + 120 > expected_ticks, "server fell behind: {} / {expected_ticks}", s.tick());
    assert_eq!(st.packets_bad, 0);

    let mut total_ok = 0;
    for (i, c) in clients.iter().enumerate() {
        let n = c.stats();
        let sess = c.session().expect("no session");
        let r = sess.stats();
        println!(
            "  player {i:>2}: rtt={:>4.0}ms delay={} checksums ok={:>4} desyncs={} syncs={} reconnects={} rollbacks={} avg={:.1} max={} stalls={}",
            n.rtt_ms,
            c.input_delay(),
            n.checksums_ok,
            n.desyncs,
            n.syncs,
            n.reconnects,
            r.rollbacks,
            r.resim_ticks as f32 / r.rollbacks.max(1) as f32,
            r.max_rollback,
            n.stalls
        );
        assert_eq!(c.state(), ClientState::Playing, "player {i} is not in the match");
        assert_eq!(n.desyncs, 0, "player {i} diverged");
        assert!(s.tick() - sess.verified_tick() < 60, "player {i} fell behind");
        total_ok += n.checksums_ok;
    }
    assert!(total_ok as u64 > minutes * 60 * players as u64 / 2, "too few checksums verified: {total_ok}");

    // The whole match must be exactly reproducible from the recorded inputs.
    let replay = s.replay();
    let sim = replay.verify::<Arena>().expect("replay diverged");
    assert_eq!(sim.hash(), s.sim().hash());
    println!("replay verified: {} ticks, {} bytes", replay.frames.len(), replay.encode().len());
}
