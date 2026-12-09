//! Network-free end-to-end tests of rollback sessions: latency, jitter and loss are
//! emulated with a simple delivery queue.

use sim_testkit::{bot_input, Arena, Input, Match};
use sim_core::{SessionConfig, Sim};
use sim_math::Rng;
use sim_rollback::{ClientSession, Replay, ReplayError, ServerSession, Stalled, Submit};

const CFG: SessionConfig = SessionConfig { seed: 99, players: 4 };
const INTERVAL: u32 = 20;

struct Link {
    /// Client-to-server latency (steps).
    up: u32,
    /// Server-to-client latency (steps).
    down: u32,
    jitter: u32,
    /// Probability of losing an input packet (per mille).
    loss_permille: u32,
    /// How many ticks ahead of the server tick the client runs.
    lead: u32,
}

struct Harness {
    server: ServerSession<Arena>,
    clients: Vec<ClientSession<Arena>>,
    links: Vec<Link>,
    to_server: Vec<(u32, usize, u32, Input)>,
    to_client: Vec<Vec<(u32, u32, Vec<Input>)>>,
    rng: Rng,
    step: u32,
    checksums_compared: u32,
    late_inputs: u32,
}

impl Harness {
    fn new(links: Vec<Link>) -> Self {
        let n = links.len();
        assert_eq!(n, CFG.players as usize);
        Harness {
            server: ServerSession::new(CFG, INTERVAL),
            clients: (0..n).map(|p| ClientSession::new(CFG, p, INTERVAL, 64)).collect(),
            links,
            to_server: Vec::new(),
            to_client: (0..n).map(|_| Vec::new()).collect(),
            rng: Rng::new(1234, 5),
            step: 0,
            checksums_compared: 0,
            late_inputs: 0,
        }
    }

    fn run_step(&mut self, predict: bool) {
        self.run_step_with(predict, true);
    }

    fn run_step_with(&mut self, predict: bool, advance: bool) {
        let s = self.step;
        // Clients predict and send their inputs.
        if predict {
            for c in 0..self.clients.len() {
                let target = self.server.tick() + self.links[c].lead;
                while self.clients[c].predicted_tick() < target {
                    let tick = self.clients[c].predicted_tick();
                    let input = bot_input(3, c as u32, tick);
                    if self.clients[c].predict(input).is_err() {
                        break;
                    }
                    let l = &self.links[c];
                    if self.rng.below(1000) >= l.loss_permille {
                        let at = s + l.up + self.rng.below(l.jitter + 1);
                        self.to_server.push((at, c, tick, input));
                    }
                }
            }
        }
        // Inputs reaching the server.
        let mut i = 0;
        while i < self.to_server.len() {
            if self.to_server[i].0 <= s {
                let (_, p, tick, input) = self.to_server.swap_remove(i);
                if self.server.submit(p, tick, input) == Submit::TooLate {
                    self.late_inputs += 1;
                }
            } else {
                i += 1;
            }
        }
        // The server finalizes one tick and broadcasts it.
        if advance {
            let tick = self.server.advance();
            let frame = self.server.frame(tick).unwrap().to_vec();
            for c in 0..self.clients.len() {
                let l = &self.links[c];
                let at = s + l.down + self.rng.below(l.jitter + 1);
                self.to_client[c].push((at, tick, frame.clone()));
            }
        }
        // Confirmations reaching the clients.
        for c in 0..self.clients.len() {
            let mut i = 0;
            while i < self.to_client[c].len() {
                if self.to_client[c][i].0 <= s {
                    let (_, tick, frame) = self.to_client[c].swap_remove(i);
                    self.clients[c].add_confirmed(tick, &frame);
                } else {
                    i += 1;
                }
            }
            self.clients[c].reconcile(u32::MAX);
            let sums: Vec<_> = self.clients[c].take_checksums().collect();
            for (tick, hash) in sums {
                let expected = self.server.checksum(tick).expect("server digest");
                assert_eq!(hash, expected, "client {c} diverged at tick {tick}");
                self.checksums_compared += 1;
            }
        }
        self.step += 1;
    }

    /// Stops prediction, advances the server past the last tick the clients predicted,
    /// then stops the server too and waits for all in-flight confirmations to be delivered.
    fn drain(&mut self) {
        let furthest = self.clients.iter().map(|c| c.predicted_tick()).max().unwrap();
        while self.server.tick() < furthest {
            self.run_step(false);
        }
        for _ in 0..200 {
            self.run_step_with(false, false);
            let t = self.server.tick();
            let pending = self.to_client.iter().any(|q| !q.is_empty());
            if !pending && self.clients.iter().all(|c| c.verified_tick() == t) {
                return;
            }
        }
        panic!("clients failed to catch up with the server");
    }
}

fn links(jitter: u32, loss: u32) -> Vec<Link> {
    vec![
        Link { up: 1, down: 1, jitter, loss_permille: loss, lead: 3 + jitter },
        Link { up: 3, down: 3, jitter, loss_permille: loss, lead: 5 + jitter },
        Link { up: 6, down: 5, jitter, loss_permille: loss, lead: 8 + jitter },
        // This client's lead is smaller than its latency: its inputs always arrive late.
        Link { up: 4, down: 4, jitter, loss_permille: loss, lead: 2 },
    ]
}

#[test]
fn clients_converge_under_latency_jitter_and_loss() {
    let mut h = Harness::new(links(2, 80));
    for _ in 0..900 {
        h.run_step(true);
    }
    h.drain();

    let expected = h.server.sim().hash();
    for (i, c) in h.clients.iter().enumerate() {
        assert_eq!(c.sim().hash(), expected, "client {i} differs in final state");
        assert_eq!(c.predicted_tick(), h.server.tick());
        let s = c.stats();
        assert!(s.rollbacks > 0, "client {i} never rolled back: {s:?}");
        assert!(s.max_rollback <= 64);
    }
    assert!(h.checksums_compared > 4 * 30, "too few digests compared");
    assert!(h.late_inputs > 0, "late input scenario did not occur");
    // The late client also mispredicts its own inputs; it rolls back the most.
    assert!(h.clients[3].stats().rollbacks >= h.clients[0].stats().rollbacks);
}

#[test]
fn perfect_prediction_never_rolls_back() {
    // If nobody changes input, prediction is always correct.
    let mut server = ServerSession::<Arena>::new(CFG, INTERVAL);
    let mut client = ClientSession::<Arena>::new(CFG, 0, INTERVAL, 64);
    let steady = Input { move_x: 40, move_z: -20, buttons: 0, _pad: 0 };
    // Everyone sends the same input so the server's "last input" guess holds from the first tick.
    for tick in 0..300u32 {
        while client.predicted_tick() < tick + 4 {
            let t = client.predict(steady).unwrap();
            assert_eq!(server.submit(0, t, steady), Submit::Accepted);
        }
        for p in 1..4 {
            server.submit(p, tick, Input::default());
        }
        let t = server.advance();
        client.add_confirmed(t, server.frame(t).unwrap());
        client.reconcile(u32::MAX);
    }
    let s = client.stats();
    // Mispredictions could only happen in the first ticks, before other players' first input is known.
    assert_eq!(s.rollbacks, 0, "{s:?}");
    assert_eq!(client.verified_tick(), 300);
}

#[test]
fn prediction_window_stalls() {
    let mut client = ClientSession::<Arena>::new(CFG, 1, INTERVAL, 8);
    for _ in 0..8 {
        client.predict(Input::default()).unwrap();
    }
    assert_eq!(client.predict(Input::default()), Err(Stalled));
    assert_eq!(client.unconfirmed_local().count(), 8);
    assert_eq!(client.unconfirmed_local().next().unwrap().0, 0);
}

#[test]
fn late_join_from_server_state() {
    let mut h = Harness::new(links(1, 0));
    for _ in 0..300 {
        h.run_step(true);
    }
    // Client 2 drops and comes back with the state sent by the server.
    h.server.set_connected(2, false);
    for _ in 0..100 {
        h.run_step(true); // the old client may still be sending; the server ignores it
    }
    let (tick, bytes) = h.server.encode_state();
    let sim = Sim::<Arena>::decode(CFG, &bytes).unwrap();
    assert_eq!(sim.tick(), tick);
    h.clients[2] = ClientSession::from_sim(sim, 2, INTERVAL, 64);
    h.to_client[2].clear();
    h.server.set_connected(2, true);
    for _ in 0..300 {
        h.run_step(true);
    }
    h.drain();
    let expected = h.server.sim().hash();
    for c in &h.clients {
        assert_eq!(c.sim().hash(), expected);
    }
}

#[test]
fn catch_up_is_budgeted_and_exact() {
    // A non-predicting client (e.g. returning from background) catches up with confirmed inputs.
    let mut server = ServerSession::<Arena>::new(CFG, INTERVAL);
    let mut client = ClientSession::<Arena>::new(CFG, 2, INTERVAL, 64);
    for tick in 0..200u32 {
        for p in 0..4 {
            server.submit(p, tick, bot_input(5, p as u32, tick));
        }
        let t = server.advance();
        client.add_confirmed(t, server.frame(t).unwrap());
    }
    client.reconcile(30);
    assert_eq!(client.verified_tick(), 30, "catch-up budget exceeded");
    let mut calls = 1;
    while client.verified_tick() < 200 {
        client.reconcile(30);
        calls += 1;
    }
    assert_eq!(calls, 7);
    assert_eq!(client.stats().catchup_ticks, 200);
    assert_eq!(client.stats().rollbacks, 0);
    assert_eq!(client.sim().hash(), server.sim().hash());
    let sums: Vec<_> = client.take_checksums().collect();
    assert_eq!(sums.len(), 10);
    for (t, h) in sums {
        assert_eq!(server.checksum(t), Some(h));
    }
}

#[test]
fn desync_is_detected_and_resync_recovers() {
    let mut server = ServerSession::<Arena>::new(CFG, INTERVAL);
    let mut client = ClientSession::<Arena>::new(CFG, 0, INTERVAL, 64);
    let mut detected = None;
    let mut verified_after = 0;
    for tick in 0..400u32 {
        while client.predicted_tick() < tick + 3 {
            let t = client.predicted_tick();
            let i = bot_input(1, 0, t);
            client.predict(i).unwrap();
            server.submit(0, t, i);
        }
        if tick == 150 {
            // Silently corrupt the client's state (emulating a memory error or cheating).
            client.sim_mut().world.frame.res_mut::<Match>().crates_lost += 1;
        }
        let t = server.advance();
        client.add_confirmed(t, server.frame(t).unwrap());
        client.reconcile(u32::MAX);
        let sums: Vec<_> = client.take_checksums().collect();
        for (ct, hash) in sums {
            if server.checksum(ct) != Some(hash) && detected.is_none() {
                detected = Some(ct);
                // Resync: take the server's state, discard the local state.
                let (_, bytes) = server.encode_state();
                client.reset_to(Sim::decode(CFG, &bytes).unwrap());
            } else if detected.is_some() {
                assert_eq!(server.checksum(ct), Some(hash), "tick {ct} after resync");
                verified_after += 1;
            }
        }
    }
    let at = detected.expect("corruption was not detected");
    assert!((150..=150 + 2 * INTERVAL).contains(&at), "detected too late: {at}");
    assert!(verified_after > 5, "too few digests verified after resync");
}

#[test]
fn replay_reproduces_match_and_detects_tampering() {
    let mut h = Harness::new(links(1, 30));
    for _ in 0..500 {
        h.run_step(true);
    }
    let replay = h.server.replay();
    assert_eq!(replay.frames.len(), 500);
    assert!(!replay.checksums.is_empty());

    let bytes = replay.encode();
    let decoded = Replay::<Input>::decode(&bytes).unwrap();
    assert_eq!(decoded, replay);
    let sim = decoded.verify::<Arena>().expect("replay diverged");
    assert_eq!(sim.hash(), h.server.sim().hash());

    // Changing a single input must cause a digest mismatch.
    let mut tampered = replay.clone();
    tampered.frames[100][1].move_x = tampered.frames[100][1].move_x.wrapping_add(90);
    match tampered.verify::<Arena>() {
        Err(ReplayError::Diverged { tick }) => assert!(tick > 100 && tick <= 100 + 3 * INTERVAL),
        other => panic!("tampered replay was accepted: {:?}", other.map(|s| s.tick())),
    }

    // Corrupt bytes must return an error instead of panicking.
    for cut in [0, 3, 10, bytes.len() / 2, bytes.len() - 1] {
        assert!(Replay::<Input>::decode(&bytes[..cut]).is_err());
    }
    let mut huge = bytes.clone();
    huge[24..28].copy_from_slice(&u32::MAX.to_le_bytes()); // frame count field
    assert_eq!(Replay::<Input>::decode(&huge), Err(ReplayError::Malformed));
}

#[test]
fn server_rejects_out_of_window_input() {
    let mut server = ServerSession::<Arena>::new(CFG, INTERVAL);
    for _ in 0..10 {
        server.advance();
    }
    let i = Input::default();
    assert_eq!(server.submit(0, 9, i), Submit::TooLate);
    assert_eq!(server.submit(0, 10, i), Submit::Accepted);
    assert_eq!(server.submit(0, 10, Input { move_x: 1, ..i }), Submit::Duplicate);
    assert_eq!(server.submit(0, 10 + 10_000, i), Submit::TooEarly);
    assert_eq!(server.submit(9, 10, i), Submit::BadPlayer);
    // The first input received wins.
    let t = server.advance();
    assert_eq!(server.frame(t).unwrap()[0], i);
}

#[test]
fn correction_is_captured_after_rollback() {
    // Client 0 mispredicts player 1's input; when the confirmation arrives it rolls back and
    // the corrected state (at the last predicted tick) is stored for the presentation layer.
    let mut client = ClientSession::<Arena>::new(CFG, 0, INTERVAL, 64);
    client.set_capture_corrections(true);
    for _ in 0..6 {
        client.predict(Input::default()).unwrap();
    }
    assert!(client.take_correction().is_none(), "no correction without a rollback");
    let wrong_hash = client.sim().hash();

    let mut inputs = vec![Input::default(); CFG.players as usize];
    inputs[1] = Input { move_x: 127, move_z: 0, buttons: 0, _pad: 0 };
    client.add_confirmed(0, &inputs);
    client.reconcile(8);
    assert_eq!(client.stats().rollbacks, 1);

    let predicted = client.predicted_tick();
    let live_hash = client.sim().hash();
    let snap = client.take_correction().expect("correction should be captured");
    assert_eq!(snap.tick(), predicted);
    assert_eq!(snap.hash(), live_hash, "captured state is the state reached by re-simulation");
    assert_ne!(snap.hash(), wrong_hash, "corrected state differs from the old prediction");
    assert!(client.take_correction().is_none(), "a correction is read only once");

    // Nothing is captured while disabled.
    let mut quiet = ClientSession::<Arena>::new(CFG, 0, INTERVAL, 64);
    for _ in 0..6 {
        quiet.predict(Input::default()).unwrap();
    }
    quiet.add_confirmed(0, &inputs);
    quiet.reconcile(8);
    assert_eq!(quiet.stats().rollbacks, 1);
    assert!(quiet.take_correction().is_none());
}
