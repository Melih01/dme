//! End-to-end tests of the server and client drivers on the virtual-time network simulator.
//! Because time and the network are seeded, every run is exactly identical.

use sim_testkit::{bot_input, Arena, Match};
use sim_core::{Game, SessionConfig, World};
use sim_net::proto::{REJECT_CONTENT, REJECT_FULL};
use sim_net::{
    ClientConfig, ClientState, InputDelay, LinkConditions, MemEndpoint, MemoryNet, NetClient, NetServer,
    ServerConfig,
};

type Server = NetServer<Arena, MemEndpoint>;
type Client = NetClient<Arena, MemEndpoint>;

struct Sim {
    net: MemoryNet,
    server: Server,
    server_addr: u32,
    clients: Vec<Client>,
    /// Network endpoint ID of each client.
    ids: Vec<u32>,
    now: u64,
}

fn server_config(players: u8) -> ServerConfig {
    ServerConfig {
        session: SessionConfig { seed: 2024, players },
        checksum_interval: 30,
        timeout_ms: 2000,
        token_seed: 0xC0FFEE,
        auth: None,
    }
}

impl Sim {
    fn new(seed: u64, links: &[LinkConditions]) -> Self {
        Self::with_config(seed, links, ClientConfig::default())
    }

    fn with_config(seed: u64, links: &[LinkConditions], config: ClientConfig) -> Self {
        let net = MemoryNet::new(seed);
        let server_ep = net.endpoint(LinkConditions::PERFECT);
        let server_addr = server_ep.id();
        let server = Server::new(server_ep, server_config(links.len() as u8));
        let mut clients = Vec::new();
        let mut ids = Vec::new();
        for l in links {
            let ep = net.endpoint(*l);
            ids.push(ep.id());
            clients.push(Client::new(ep, server_addr, config));
        }
        Sim { net, server, server_addr, clients, ids, now: 0 }
    }

    /// Advances virtual time by `ms`. The server updates every 2 ms, clients at ~60 Hz
    /// (staggered relative to each other).
    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.net.set_time(self.now);
            if self.now % 2 == 0 {
                self.server.update(self.now);
            }
            for (i, c) in self.clients.iter_mut().enumerate() {
                if self.now % 16 == (i as u64 * 5) % 16 {
                    let slot = c.slot().unwrap_or(0) as u32;
                    c.update(self.now, &mut |tick| bot_input(11, slot, tick));
                }
            }
            self.now += 1;
        }
    }
}

fn mixed_links() -> Vec<LinkConditions> {
    vec![
        LinkConditions::new(8, 2, 0),     // wired
        LinkConditions::new(35, 10, 20),  // good Wi-Fi
        LinkConditions::new(70, 25, 50),  // 4G
        LinkConditions::new(140, 40, 50), // poor cellular link (round trip ~300 ms)
    ]
}

#[test]
fn four_clients_stay_in_sync_on_mixed_links() {
    let mut sim = Sim::new(1, &mixed_links());
    sim.run(20_000);

    assert!(sim.server.started());
    let server_tick = sim.server.session().tick();
    assert!((1100..=1250).contains(&server_tick), "unexpected server tick: {server_tick}");

    println!("player  rtt(ms)    verified  predict  rollback  avg.back     max  sums  stall");
    for (i, c) in sim.clients.iter().enumerate() {
        assert_eq!(c.state(), ClientState::Playing, "client {i}");
        let n = c.stats();
        let s = c.session().unwrap();
        let r = s.stats();
        println!(
            "{i:>6}  {:>7.0}  {:>10}  {:>6}  {:>8}  {:>8.1}  {:>6}  {:>4}  {:>5}",
            n.rtt_ms,
            s.verified_tick(),
            s.predicted_tick(),
            r.rollbacks,
            r.resim_ticks as f32 / r.rollbacks.max(1) as f32,
            r.max_rollback,
            n.checksums_ok,
            n.stalls
        );
        assert_eq!(n.desyncs, 0, "client {i} diverged");
        assert_eq!(n.syncs, 0, "client {i} downloaded state unnecessarily");
        assert_eq!(n.packets_bad, 0);
        assert!(n.checksums_ok >= 30, "client {i}: only {} checksums verified", n.checksums_ok);
        assert!(r.rollbacks > 0);
        // The client predicts ahead of the server, while the verified state lags behind by the latency.
        assert!(s.predicted_tick() > server_tick, "client {i} is not ahead of the server");
        assert!(server_tick - s.verified_tick() < 40, "client {i} is too far behind");
    }
    // Rollback depth should grow with latency.
    let depth = |i: usize| sim.clients[i].session().unwrap().stats().max_rollback;
    assert!(depth(3) > depth(0));

    // The vast majority of inputs should reach the server in time.
    let st = sim.server.stats();
    println!("server: {st:?}");
    assert_eq!(st.packets_bad, 0);
    assert_eq!(st.timeouts, 0);
    let missed = sim.server.session().missed_inputs();
    let total = server_tick as u64 * 4;
    println!("inputs not arriving in time: {missed}/{total} ({:.1}%)", missed as f64 * 100.0 / total as f64);
    assert!(missed * 100 < total * 4, "more than 4% of inputs arrived late");

    // The recorded match, replayed from the start independently of the network, reaches the same state.
    let replay = sim.server.session().replay();
    let replayed = replay.verify::<Arena>().expect("replay diverged");
    assert_eq!(replayed.hash(), sim.server.session().sim().hash());
}

#[test]
fn whole_simulation_is_reproducible() {
    let run = |seed| {
        let mut sim = Sim::new(seed, &mixed_links());
        sim.run(6_000);
        let stats: Vec<_> = sim.clients.iter().map(|c| c.session().unwrap().stats()).collect();
        (sim.server.session().sim().hash(), sim.net.totals(), stats)
    };
    let a = run(5);
    assert_eq!(a, run(5), "two runs with the same seed differed");
    assert_ne!(a.1, run(6).1, "a different seed produced the same network behavior");
}

#[test]
fn forced_desync_is_detected_and_repaired() {
    let mut sim = Sim::new(2, &[LinkConditions::new(20, 5, 10), LinkConditions::new(40, 10, 10)]);
    sim.run(4_000);
    assert_eq!(sim.clients[1].stats().desyncs, 0);

    // Corrupt client 1's state. A one-off corruption is erased by the next rollback, which
    // restores a clean snapshot; a real determinism bug, however, is persistent.
    // So the corruption is repeated every millisecond until it is detected.
    let mut corrupted_for = 0;
    while sim.clients[1].stats().desyncs == 0 {
        let session = sim.clients[1].session_mut().unwrap();
        session.sim_mut().world.frame.res_mut::<Match>().crates_lost += 7;
        sim.run(1);
        corrupted_for += 1;
        assert!(corrupted_for < 2_000, "corruption not detected within 2 seconds");
    }
    println!("divergence detected within {corrupted_for} ms");
    sim.run(3_000);
    let n = sim.clients[1].stats();
    assert_eq!(n.desyncs, 1, "corruption should have been detected exactly once: {n:?}");
    assert_eq!(n.syncs, 1, "state should have been downloaded again");
    assert_eq!(sim.clients[1].state(), ClientState::Playing);
    assert!(n.snapshot_bytes > 1000);
    assert_eq!(sim.clients[0].stats().desyncs, 0, "the healthy client must not be affected");
    // The server knows which player reported the divergence.
    let reports = sim.server.desync_reports();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].slot, 1);
    assert_ne!(reports[0].local, reports[0].server);
    assert_eq!(sim.server.stats().desync_reports, 1);

    let before = n.checksums_ok;
    sim.run(3_000);
    let n = sim.clients[1].stats();
    assert_eq!(n.desyncs, 1, "there must be no further divergence after repair");
    assert!(n.checksums_ok > before + 3, "checksums are not being verified after repair");
}

#[test]
fn network_cut_times_out_then_client_rejoins() {
    let links = [LinkConditions::new(15, 5, 0), LinkConditions::new(30, 10, 10), LinkConditions::new(50, 10, 10)];
    let mut sim = Sim::new(3, &links);
    sim.run(3_000);
    let tick_before = sim.clients[2].session().unwrap().verified_tick();

    // Client 2's network is cut for 5 seconds (like the app being sent to the background).
    sim.net.set_cut(sim.ids[2], true);
    sim.run(5_000);
    assert_eq!(sim.server.stats().timeouts, 1);
    assert!(!sim.server.session().is_connected(2));
    assert_eq!(sim.server.connected_players(), 2);
    // The match continues for the others.
    assert!(sim.server.session().tick() > tick_before + 250);
    assert_eq!(sim.clients[0].stats().desyncs, 0);

    // The connection comes back: the client reconnects on its own and downloads the state.
    sim.net.set_cut(sim.ids[2], false);
    sim.run(4_000);
    let n = sim.clients[2].stats();
    assert_eq!(sim.clients[2].state(), ClientState::Playing, "{n:?}");
    assert_eq!(n.reconnects, 1);
    assert_eq!(n.syncs, 1);
    assert_eq!(n.desyncs, 0);
    assert!(sim.server.session().is_connected(2));
    assert_eq!(sim.server.stats().reconnects, 1);
    let behind = sim.server.session().tick() - sim.clients[2].session().unwrap().verified_tick();
    assert!(behind < 30, "reconnected client is {behind} ticks behind");

    let ok = n.checksums_ok;
    sim.run(3_000);
    assert!(sim.clients[2].stats().checksums_ok > ok + 3);
    for c in &sim.clients {
        assert_eq!(c.stats().desyncs, 0);
    }
}

#[test]
fn restarted_process_rejoins_with_token_from_new_address() {
    let links = [LinkConditions::new(15, 5, 0), LinkConditions::new(30, 5, 0)];
    let mut sim = Sim::new(4, &links);
    sim.run(3_000);
    let token = sim.clients[1].token();
    let slot = sim.clients[1].slot();
    assert_ne!(token, 0);

    // The client process dies (its network is cut); the server drops it on timeout.
    sim.net.set_cut(sim.ids[1], true);
    sim.run(3_000);
    assert!(!sim.server.session().is_connected(1));

    // A new process connects with the same token from a new address (e.g. cellular instead of Wi-Fi).
    let ep = sim.net.endpoint(LinkConditions::new(60, 15, 20));
    sim.ids[1] = ep.id();
    sim.clients[1] = Client::new(ep, sim.server_addr, ClientConfig { token, ..ClientConfig::default() });
    sim.run(5_000);

    let c = &sim.clients[1];
    assert_eq!(c.state(), ClientState::Playing);
    assert_eq!(c.slot(), slot, "player should have returned to their old slot");
    assert_eq!(c.stats().syncs, 1);
    assert_eq!(c.stats().desyncs, 0);
    assert!(c.stats().checksums_ok > 3);
    assert!(sim.server.session().is_connected(1));

    // A stranger with a wrong token cannot join the full match.
    let ep = sim.net.endpoint(LinkConditions::PERFECT);
    let mut stranger = Client::new(ep, sim.server_addr, ClientConfig { token: token ^ 0xFF00, ..ClientConfig::default() });
    for _ in 0..500 {
        sim.net.set_time(sim.now);
        sim.server.update(sim.now);
        stranger.update(sim.now, &mut |_| Default::default());
        sim.now += 1;
    }
    assert_eq!(stranger.state(), ClientState::Rejected(REJECT_FULL));
}

/// A fake game with a different content ID.
struct OtherGame;

impl Game for OtherGame {
    type Input = sim_testkit::Input;
    const NAME: &'static str = "other";
    fn register(_: &mut sim_core::frame::LayoutBuilder) {}
    fn init(_: &mut World, _: &SessionConfig) {}
    fn pre_physics(_: &mut World, _: &[sim_testkit::Input]) {}
}

#[test]
fn mismatched_build_is_rejected() {
    let net = MemoryNet::new(1);
    let server_ep = net.endpoint(LinkConditions::PERFECT);
    let addr = server_ep.id();
    let mut server = Server::new(server_ep, server_config(2));
    let mut wrong: NetClient<OtherGame, MemEndpoint> =
        NetClient::new(net.endpoint(LinkConditions::PERFECT), addr, ClientConfig::default());
    for now in 0..300 {
        net.set_time(now);
        server.update(now);
        wrong.update(now, &mut |_| Default::default());
    }
    assert_eq!(wrong.state(), ClientState::Rejected(REJECT_CONTENT));
    assert_eq!(server.connected_players(), 0);
    assert!(!server.started());
}

#[test]
fn server_survives_garbage_and_spoofed_packets() {
    use sim_net::Transport;
    let mut sim = Sim::new(9, &[LinkConditions::new(10, 2, 0), LinkConditions::new(20, 5, 0)]);
    let mut attacker = sim.net.endpoint(LinkConditions::PERFECT);
    let mut rng = sim_math::Rng::new(77, 1);
    for round in 0..3_000u64 {
        sim.run(1);
        // Random bytes and malformed bodies with valid headers.
        let len = rng.below(80) as usize;
        let mut junk: Vec<u8> = (0..len).map(|_| rng.next_u32() as u8).collect();
        if len >= 3 && round % 2 == 0 {
            junk[0] = sim_net::proto::PROTOCOL_ID as u8;
            junk[1] = (sim_net::proto::PROTOCOL_ID >> 8) as u8;
            junk[2] = 1 + rng.below(5) as u8;
        }
        attacker.send(sim.server_addr, &junk);
    }
    // The attacker took no slot and the match was not disrupted.
    assert_eq!(sim.server.connected_players(), 2);
    // A flood from an unknown address mostly hits the rate limit; what gets through is counted as bad.
    let st = sim.server.stats();
    assert!(st.rate_limited > 2000, "{st:?}");
    assert!(st.packets_bad > 0, "{st:?}");
    for c in &sim.clients {
        assert_eq!(c.state(), ClientState::Playing);
        assert_eq!(c.stats().desyncs, 0);
        assert!(c.stats().checksums_ok > 3);
    }
    while attacker.recv().is_some() {}
}

#[test]
fn adaptive_input_delay_shortens_rollbacks() {
    let run = |delay| {
        let config = ClientConfig { input_delay: delay, ..ClientConfig::default() };
        let mut sim = Sim::with_config(1, &mixed_links(), config);
        sim.run(20_000);
        let missed = sim.server.session().missed_inputs();
        let rows: Vec<(u32, f32, u32, u32)> = sim
            .clients
            .iter()
            .map(|c| {
                let r = c.session().unwrap().stats();
                assert_eq!(c.stats().desyncs, 0);
                assert!(c.stats().checksums_ok >= 30);
                (c.input_delay(), r.resim_ticks as f32 / r.rollbacks.max(1) as f32, r.max_rollback, c.stats().stalls)
            })
            .collect();
        (rows, missed)
    };
    let (fixed, missed_fixed) = run(InputDelay::Fixed(0));
    let (adaptive, missed_adaptive) = run(InputDelay::Adaptive { target_rollback: 8, max: 5 });
    println!("no delay : {fixed:?} missed={missed_fixed}");
    println!("adaptive : {adaptive:?} missed={missed_adaptive}");

    // No delay is added on a fast link; on slow links it is added and rollbacks get shorter.
    assert_eq!(adaptive[0].0, 0, "delay was added to the fast link");
    assert_eq!(adaptive[3].0, 5, "the slowest link should have reached the maximum");
    for i in 2..4 {
        assert!(adaptive[i].0 > 0);
        assert!(
            adaptive[i].1 + 2.0 < fixed[i].1,
            "client {i}: average rollback did not get shorter ({} → {})",
            fixed[i].1,
            adaptive[i].1
        );
    }
    // The delay must not hurt inputs arriving at the server in time.
    assert!(missed_adaptive < missed_fixed + 150, "missed inputs increased: {missed_fixed} → {missed_adaptive}");
}

/// Rule-violating inputs are corrected and counted; a flood from a connected client hits the
/// rate limit, and the match goes on.
#[test]
fn invalid_inputs_are_sanitized_and_floods_are_limited() {
    use sim_net::proto::{ClientMsg, ServerMsg};
    use sim_net::Transport;
    let net = MemoryNet::new(5);
    let server_ep = net.endpoint(LinkConditions::PERFECT);
    let server_addr = server_ep.id();
    let mut server = Server::new(server_ep, server_config(2));
    let mut honest = Client::new(net.endpoint(LinkConditions::PERFECT), server_addr, ClientConfig::default());
    let mut raw = net.endpoint(LinkConditions::PERFECT);
    let hello: ClientMsg<sim_testkit::Input> = ClientMsg::Hello { content_id: sim_core::Sim::<Arena>::content_id(), token: 0, ticket: None };
    raw.send(server_addr, &hello.encode());
    let bad = sim_testkit::Input { move_x: -128, move_z: 100, buttons: 0xFF, _pad: 9 };
    let mut now = 0;
    let mut sent_bad = false;
    while now < 3_000 {
        net.set_time(now);
        server.update(now);
        honest.update(now, &mut |tick| bot_input(1, 0, tick));
        while raw.recv().is_some() {}
        let tick = server.session().tick();
        if server.started() && !sent_bad {
            let msg: ClientMsg<sim_testkit::Input> =
                ClientMsg::Input { ack: 0, client_ms: 0, first_tick: tick + 5, inputs: vec![bad; 4] };
            raw.send(server_addr, &msg.encode());
            sent_bad = true;
        }
        if now == 2_000 {
            // 3000 packets at once from a connected address.
            let msg: ClientMsg<sim_testkit::Input> = ClientMsg::Input { ack: 0, client_ms: 0, first_tick: tick, inputs: vec![] };
            for _ in 0..3_000 {
                raw.send(server_addr, &msg.encode());
            }
        }
        now += 1;
    }
    let st = server.stats();
    assert!(sent_bad);
    assert_eq!(st.inputs_invalid, 4, "{st:?}");
    // The finalized frames contain the corrected version.
    let fixed = (0..server.session().tick())
        .filter_map(|t| server.session().frame(t))
        .flat_map(|f| f.iter().copied())
        .find(|i| i.move_z == 100)
        .expect("the corrected input should have been finalized");
    assert_eq!(fixed, sim_testkit::Input { move_x: -127, move_z: 100, buttons: sim_testkit::BTN_JUMP | sim_testkit::BTN_DASH, _pad: 0 });
    assert!(st.rate_limited > 2_500, "{st:?}");
    assert_eq!(honest.state(), ClientState::Playing);
    assert!(honest.stats().checksums_ok > 3);
    let _ = ServerMsg::<sim_testkit::Input>::Reject { reason: 0 };
}

/// The match result is read from the server's simulation and signed.
#[test]
fn match_result_comes_from_server_simulation() {
    let mut sim = Sim::new(3, &[LinkConditions::new(10, 2, 0), LinkConditions::new(20, 5, 0)]);
    sim.run(3_000);
    assert!(sim.server.match_result(1).is_none(), "the arena test game never ends on its own");
    sim.server.session_mut().finish_time_up();
    let result = sim.server.match_result(1).unwrap();
    // Arena test game: score = -number of falls, from the server's own world.
    let falls: Vec<i64> = {
        let mut v: Vec<(u32, u32)> =
            sim.server.session().sim().world.frame.iter::<sim_testkit::Player>().map(|(_, p)| (p.slot, p.falls)).collect();
        v.sort_unstable();
        v.into_iter().map(|(_, f)| -(f as i64)).collect()
    };
    assert_eq!(result.players.iter().map(|p| p.1).collect::<Vec<_>>(), falls);
    assert_eq!(result.final_hash, sim.server.session().sim().hash());
    let key = [3u8; 32];
    let sig = result.signature(&key);
    assert!(result.verify(&key, &sig));
}

/// A ticket's expiry only limits the first join: a player whose connection drops late in a long
/// match comes back (from a new address) with the ticket it started with, which has expired by
/// then, and the slot's session token. A stranger's expired ticket for an empty slot is still refused.
#[test]
fn returning_player_rejoins_with_an_expired_ticket() {
    use sim_net::proto::REJECT_AUTH;
    use sim_net::{Auth, JoinTicket};
    let key = [5u8; 32];
    let auth = Auth { key, match_id: 3 };
    let ticket = |slot: u8, player: u64| JoinTicket { match_id: 3, slot, player_id: player, expires_unix: 1_000 }.sign(&key);
    let net = MemoryNet::new(11);
    let server_ep = net.endpoint(LinkConditions::PERFECT);
    let addr = server_ep.id();
    let mut server = Server::new(server_ep, ServerConfig { auth: Some(auth), ..server_config(3) });
    server.set_wall_clock(900);
    let connect_with = |slot: u8, player: u64, token: u64| -> Client {
        let config = ClientConfig { ticket: Some(ticket(slot, player)), token, ..ClientConfig::default() };
        NetClient::new(net.endpoint(LinkConditions::PERFECT), addr, config)
    };
    let connect = |slot: u8, player: u64| connect_with(slot, player, 0);
    let mut clients = vec![connect(0, 10), connect(1, 11)];
    let mut now = 0;
    let mut step = |server: &mut Server, clients: &mut Vec<Client>, ms: u64| {
        for _ in 0..ms {
            now += 1;
            net.set_time(now);
            server.update(now);
            for (i, c) in clients.iter_mut().enumerate() {
                c.update(now, &mut |t| bot_input(1, i as u32, t));
            }
        }
    };
    step(&mut server, &mut clients, 1_000);
    assert!(clients.iter().all(|c| c.state() == ClientState::Playing));

    // Long into the match the tickets have expired; player 1 drops and returns from a new address
    // with its ticket and the slot's session token.
    server.set_wall_clock(5_000);
    let token = clients[1].token();
    clients[1] = connect_with(1, 11, token);
    step(&mut server, &mut clients, 3_000);
    assert_eq!(clients[1].state(), ClientState::Playing, "the returning player was refused");
    assert!(server.stats().reconnects > 0);

    // Someone else with an expired ticket for the never-used slot 2 is refused.
    clients.push(connect(2, 12));
    step(&mut server, &mut clients, 1_000);
    assert_eq!(clients[2].state(), ClientState::Rejected(REJECT_AUTH));
    // So is an expired ticket for slot 0 issued to a different player.
    clients[2] = connect(0, 99);
    step(&mut server, &mut clients, 1_000);
    assert_eq!(clients[2].state(), ClientState::Rejected(REJECT_AUTH));
    assert_eq!(clients[0].state(), ClientState::Playing);
}
