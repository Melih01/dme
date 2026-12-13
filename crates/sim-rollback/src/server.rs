use crate::Replay;
use sim_core::{Game, Referee, SessionConfig, Sim};
use std::collections::BTreeMap;

/// Result of `ServerSession::submit`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Submit {
    Accepted,
    /// This tick has already been simulated; the input is ignored.
    TooLate,
    /// A tick beyond the allowed window (buggy or malicious client).
    TooEarly,
    /// An input for this tick was already received from this player; the first one wins.
    Duplicate,
    BadPlayer,
}

/// Authoritative simulation: collects inputs and finalizes each tick.
pub struct ServerSession<G: Game> {
    sim: Sim<G>,
    pending: Vec<BTreeMap<u32, G::Input>>,
    last: Vec<G::Input>,
    connected: Vec<bool>,
    /// `history[t]`: finalized inputs of tick t.
    history: Vec<Vec<G::Input>>,
    checksum_interval: u32,
    checksums: BTreeMap<u32, u128>,
    max_future: u32,
    missed_inputs: u64,
    /// Number of rule-violating (clamped and corrected) inputs, per player.
    invalid_inputs: Vec<u64>,
    /// Match outcome read from the server's own simulation (`Game::outcome`).
    outcome: Option<Vec<i64>>,
    /// Keeper of hidden information (`Game::referee`); `history` holds its public inputs.
    referee: Option<Box<dyn Referee<G>>>,
}

/// Unpredictable 64 bits from the OS-seeded hasher keys (no extra dependency). Used only for the
/// referee's secrets, never inside the simulation.
fn os_entropy() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(0x5eed);
    h.finish()
}

impl<G: Game> ServerSession<G> {
    pub fn new(config: SessionConfig, checksum_interval: u32) -> Self {
        Self::with_entropy(config, checksum_interval, os_entropy())
    }

    /// Like `new`, with explicit referee entropy (tests and reproducible tools).
    pub fn with_entropy(config: SessionConfig, checksum_interval: u32, entropy: u64) -> Self {
        let n = config.players as usize;
        ServerSession {
            sim: Sim::new(config),
            pending: (0..n).map(|_| BTreeMap::new()).collect(),
            last: vec![G::Input::default(); n],
            connected: vec![true; n],
            history: Vec::new(),
            checksum_interval: checksum_interval.max(1),
            checksums: BTreeMap::new(),
            max_future: G::TICK_HZ * 2,
            missed_inputs: 0,
            invalid_inputs: vec![0; n],
            outcome: None,
            referee: G::referee(&config, entropy),
        }
    }

    /// True if the game hides information through a referee.
    pub fn has_referee(&self) -> bool {
        self.referee.is_some()
    }

    /// The referee's private data for `player` at the current tick (empty without a referee).
    pub fn private_view(&self, player: usize) -> Vec<u8> {
        match &self.referee {
            Some(r) => r.private_view(&self.sim.world, player),
            None => Vec::new(),
        }
    }

    pub fn sim(&self) -> &Sim<G> {
        &self.sim
    }

    /// Only for corrupting state in tests.
    pub fn sim_mut(&mut self) -> &mut Sim<G> {
        &mut self.sim
    }

    /// The tick the next `advance` call will simulate.
    pub fn tick(&self) -> u32 {
        self.sim.tick()
    }

    pub fn players(&self) -> usize {
        self.last.len()
    }

    /// Number of (player, tick) pairs where a connected player's input did not arrive in
    /// time and their last input was repeated.
    pub fn missed_inputs(&self) -> u64 {
        self.missed_inputs
    }

    pub fn checksum_interval(&self) -> u32 {
        self.checksum_interval
    }

    /// A disconnected player's input is the default value for every tick.
    pub fn set_connected(&mut self, player: usize, connected: bool) {
        if let Some(c) = self.connected.get_mut(player) {
            *c = connected;
            if !connected {
                self.pending[player].clear();
                self.last[player] = G::Input::default();
            }
        }
    }

    pub fn is_connected(&self, player: usize) -> bool {
        self.connected.get(player).copied().unwrap_or(false)
    }

    /// Per player, the number of inputs corrected for violating the rules.
    pub fn invalid_inputs(&self) -> &[u64] {
        &self.invalid_inputs
    }

    /// The match outcome: scores, if the game ended on its own or `finish_time_up` was called.
    pub fn outcome(&self) -> Option<&[i64]> {
        self.outcome.as_deref()
    }

    /// The time limit expired: if the game has not produced its own outcome yet, the current scores are taken.
    pub fn finish_time_up(&mut self) -> Option<&[i64]> {
        if self.outcome.is_none() {
            self.outcome = G::outcome(&self.sim.world, true);
        }
        self.outcome.as_deref()
    }

    pub fn submit(&mut self, player: usize, tick: u32, mut input: G::Input) -> Submit {
        if player >= self.pending.len() {
            return Submit::BadPlayer;
        }
        // Rule-violating values are corrected before finalization; all clients receive
        // the corrected version.
        if !G::sanitize_input(&mut input) {
            self.invalid_inputs[player] += 1;
        }
        let now = self.sim.tick();
        if tick < now {
            return Submit::TooLate;
        }
        if tick > now + self.max_future {
            return Submit::TooEarly;
        }
        match self.pending[player].entry(tick) {
            std::collections::btree_map::Entry::Occupied(_) => Submit::Duplicate,
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(input);
                Submit::Accepted
            }
        }
    }

    /// Finalizes and simulates the current tick; returns the number of the simulated tick.
    pub fn advance(&mut self) -> u32 {
        let tick = self.sim.tick();
        let mut inputs = Vec::with_capacity(self.last.len());
        for p in 0..self.last.len() {
            let input = if !self.connected[p] {
                G::Input::default()
            } else if let Some(i) = self.pending[p].remove(&tick) {
                i
            } else {
                self.missed_inputs += 1;
                self.last[p]
            };
            self.last[p] = input;
            inputs.push(input);
        }
        if let Some(referee) = &mut self.referee {
            referee.referee(&self.sim.world, &mut inputs);
        }
        self.sim.step(&inputs);
        self.history.push(inputs);
        if self.outcome.is_none() {
            self.outcome = G::outcome(&self.sim.world, false);
        }

        let next = self.sim.tick();
        if next % self.checksum_interval == 0 {
            self.checksums.insert(next, self.sim.hash());
            // Very old digests are unnecessary; clients that fall this far behind resync.
            while self.checksums.len() > 256 {
                self.checksums.pop_first();
            }
        }
        tick
    }

    /// Finalized inputs of `tick`.
    pub fn frame(&self, tick: u32) -> Option<&[G::Input]> {
        self.history.get(tick as usize).map(|v| v.as_slice())
    }

    /// Digest of the state at `tick` (before that tick's inputs are applied).
    pub fn checksum(&self, tick: u32) -> Option<u128> {
        self.checksums.get(&tick).copied()
    }

    pub fn checksums_from(&self, tick: u32) -> impl Iterator<Item = (u32, u128)> + '_ {
        self.checksums.range(tick..).map(|(t, h)| (*t, *h))
    }

    /// Encodes the current state for a client that joins late or resynchronizes.
    pub fn encode_state(&self) -> (u32, Vec<u8>) {
        (self.sim.tick(), self.sim.encode())
    }

    /// Recording of the match from the start up to now.
    pub fn replay(&self) -> Replay<G::Input> {
        Replay {
            config: self.sim.config(),
            frames: self.history.clone(),
            checksums: self.checksums.iter().map(|(t, h)| (*t, *h)).collect(),
        }
    }
}
