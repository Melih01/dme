use sim_core::{Game, SessionConfig, Sim, Snapshot};
use std::collections::{BTreeMap, VecDeque};

/// The prediction window is full: no further progress until the server confirms.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Stalled;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientStats {
    /// Number of rollbacks caused by mispredictions.
    pub rollbacks: u32,
    /// Total ticks re-simulated during rollbacks.
    pub resim_ticks: u32,
    /// Maximum ticks re-simulated in a single rollback.
    pub max_rollback: u32,
    /// Number of ticks run with confirmed inputs only because the client fell behind the server.
    pub catchup_ticks: u32,
    /// Total predicted ticks (simulated without waiting for confirmation).
    pub predicted_ticks: u32,
}

struct Entry<G: Game> {
    /// State before this tick's inputs are applied.
    snapshot: Snapshot,
    /// Inputs used while simulating this tick.
    used: Vec<G::Input>,
    /// Input produced by the local player for this tick.
    local: G::Input,
}

/// Client side: predicts, verifies as confirmations arrive, and rolls back when needed.
pub struct ClientSession<G: Game> {
    sim: Sim<G>,
    local: usize,
    /// Inputs of all ticks below this one have been confirmed and applied.
    verified: u32,
    /// `ring[k]` belongs to tick `verified + k`; covers the range [verified, predicted).
    ring: VecDeque<Entry<G>>,
    pool: Vec<Snapshot>,
    confirmed: BTreeMap<u32, Vec<G::Input>>,
    last_confirmed: Vec<G::Input>,
    checksum_interval: u32,
    checksums: VecDeque<(u32, u128)>,
    max_prediction: usize,
    stats: ClientStats,
    /// When enabled, the corrected state (at the last predicted tick) is stored after every rollback.
    capture_corrections: bool,
    correction: Option<Snapshot>,
    correction_fresh: bool,
}

impl<G: Game> ClientSession<G> {
    pub fn new(config: SessionConfig, local: usize, checksum_interval: u32, max_prediction: usize) -> Self {
        assert!(local < config.players as usize);
        Self::from_sim(Sim::new(config), local, checksum_interval, max_prediction)
    }

    /// Starts from a state received from the server (late join, reconnect).
    pub fn from_sim(sim: Sim<G>, local: usize, checksum_interval: u32, max_prediction: usize) -> Self {
        let players = sim.config().players as usize;
        ClientSession {
            verified: sim.tick(),
            sim,
            local,
            ring: VecDeque::new(),
            pool: Vec::new(),
            confirmed: BTreeMap::new(),
            last_confirmed: vec![G::Input::default(); players],
            checksum_interval: checksum_interval.max(1),
            checksums: VecDeque::new(),
            max_prediction: max_prediction.max(1),
            stats: ClientStats::default(),
            capture_corrections: false,
            correction: None,
            correction_fresh: false,
        }
    }

    /// Discards local state and replaces it with the state sent by the server (resync after desync).
    pub fn reset_to(&mut self, sim: Sim<G>) {
        self.verified = sim.tick();
        self.sim = sim;
        self.pool.extend(self.ring.drain(..).map(|e| e.snapshot));
        let v = self.verified;
        self.confirmed.retain(|t, _| *t >= v);
        self.last_confirmed.fill(G::Input::default());
        self.checksums.clear();
    }

    pub fn sim(&self) -> &Sim<G> {
        &self.sim
    }

    /// Only for corrupting state in tests.
    pub fn sim_mut(&mut self) -> &mut Sim<G> {
        &mut self.sim
    }

    /// For the presentation layer: when enabled, after every rollback the state reached by
    /// re-simulation (replacing the mispredicted one) is stored. Presentation can visually
    /// smooth the difference between the old prediction and this state. Off by default, so
    /// the server and bots pay no cost.
    pub fn set_capture_corrections(&mut self, on: bool) {
        self.capture_corrections = on;
        if !on {
            self.correction_fresh = false;
        }
    }

    /// Returns the corrected state (once) if a rollback happened since the last read.
    pub fn take_correction(&mut self) -> Option<&Snapshot> {
        if !std::mem::take(&mut self.correction_fresh) {
            return None;
        }
        self.correction.as_ref()
    }

    pub fn local_player(&self) -> usize {
        self.local
    }

    pub fn verified_tick(&self) -> u32 {
        self.verified
    }

    /// The tick the next `predict` call will simulate.
    pub fn predicted_tick(&self) -> u32 {
        self.sim.tick()
    }

    pub fn stats(&self) -> ClientStats {
        self.stats
    }

    /// Local inputs not yet confirmed (to be resent to the server).
    pub fn unconfirmed_local(&self) -> impl Iterator<Item = (u32, G::Input)> + '_ {
        self.ring.iter().enumerate().map(|(k, e)| (self.verified + k as u32, e.local))
    }

    /// Takes confirmed and verified state digests: `(tick, digest at that tick)`.
    pub fn take_checksums(&mut self) -> impl Iterator<Item = (u32, u128)> + '_ {
        self.checksums.drain(..)
    }

    fn inputs_for(&self, tick: u32, local: G::Input) -> Vec<G::Input> {
        if let Some(c) = self.confirmed.get(&tick) {
            return c.clone();
        }
        // Prediction: other players repeat their last known inputs.
        let mut v = match self.confirmed.range(..tick).next_back() {
            Some((_, c)) => c.clone(),
            None => self.last_confirmed.clone(),
        };
        if let Some(own) = G::predict_local(&local) {
            v[self.local] = own;
        }
        v
    }

    fn take_snapshot(&mut self) -> Snapshot {
        match self.pool.pop() {
            Some(mut s) => {
                self.sim.save_into(&mut s);
                s
            }
            None => self.sim.save(),
        }
    }

    /// Predicts one tick ahead with the local input.
    pub fn predict(&mut self, local: G::Input) -> Result<u32, Stalled> {
        if self.ring.len() >= self.max_prediction {
            return Err(Stalled);
        }
        let tick = self.sim.tick();
        let used = self.inputs_for(tick, local);
        let snapshot = self.take_snapshot();
        self.sim.step(&used);
        self.ring.push_back(Entry { snapshot, used, local });
        self.stats.predicted_ticks += 1;
        Ok(tick)
    }

    /// Records the inputs the server finalized for a tick.
    pub fn add_confirmed(&mut self, tick: u32, inputs: &[G::Input]) {
        if tick >= self.verified && inputs.len() == self.last_confirmed.len() {
            self.confirmed.entry(tick).or_insert_with(|| inputs.to_vec());
        }
    }

    /// One past the highest contiguously confirmed tick.
    pub fn confirmed_end(&self) -> u32 {
        let mut end = self.verified;
        while self.confirmed.contains_key(&end) {
            end += 1;
        }
        end
    }

    fn note_checksum(&mut self) {
        // `verified` was just incremented; the state at that tick is either the next
        // snapshot in the ring or (if the ring is empty) the simulation itself.
        if self.verified % self.checksum_interval != 0 {
            return;
        }
        let hash = match self.ring.front() {
            Some(e) => e.snapshot.hash(),
            None => self.sim.hash(),
        };
        self.checksums.push_back((self.verified, hash));
    }

    /// Applies incoming confirmations: rolls back and re-simulates if needed, and advances
    /// the verified tick. If behind the server, advances at most `max_catchup` ticks using
    /// confirmed inputs only; the rest is left to the next call.
    pub fn reconcile(&mut self, max_catchup: u32) {
        let end = self.confirmed_end();
        if end == self.verified {
            return;
        }
        let predicted = self.sim.tick();

        // 1) Find the first misprediction; if any, roll back to it and re-simulate up to now.
        let mismatch = (self.verified..end.min(predicted))
            .find(|t| self.ring[(t - self.verified) as usize].used != self.confirmed[t]);
        if let Some(m) = mismatch {
            let first = (m - self.verified) as usize;
            self.sim.load(&self.ring[first].snapshot);
            for k in first..self.ring.len() {
                let tick = self.verified + k as u32;
                let used = self.inputs_for(tick, self.ring[k].local);
                if k > first {
                    // The snapshot at `first` is still valid; later ones are retaken.
                    self.sim.save_into(&mut self.ring[k].snapshot);
                }
                self.sim.step(&used);
                self.ring[k].used = used;
            }
            let n = predicted - m;
            self.stats.rollbacks += 1;
            self.stats.resim_ticks += n;
            self.stats.max_rollback = self.stats.max_rollback.max(n);
            if self.capture_corrections {
                match &mut self.correction {
                    Some(snap) => self.sim.save_into(snap),
                    None => self.correction = Some(self.sim.save()),
                }
                self.correction_fresh = true;
            }
        }

        // 2) Advance the verified tick through the prediction ring.
        while self.verified < end {
            let Some(entry) = self.ring.pop_front() else { break };
            self.pool.push(entry.snapshot);
            self.last_confirmed = self.confirmed.remove(&self.verified).expect("contiguous confirmation");
            self.verified += 1;
            self.note_checksum();
        }

        // 3) If the server is ahead of our prediction, catch up with confirmed inputs.
        let mut budget = max_catchup;
        while self.verified < end && budget > 0 {
            debug_assert!(self.ring.is_empty() && self.sim.tick() == self.verified);
            let inputs = self.confirmed.remove(&self.verified).expect("contiguous confirmation");
            self.sim.step(&inputs);
            self.last_confirmed = inputs;
            self.verified += 1;
            self.stats.catchup_ticks += 1;
            self.note_checksum();
            budget -= 1;
        }
    }
}
