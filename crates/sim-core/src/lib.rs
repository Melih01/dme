//! Simulation core: fixed tick loop, state hash, snapshots and serialization.
//!
//! This crate does no I/O, never reads the clock and spawns no threads. The same `SessionConfig`
//! and the same input sequence must produce the same state on every platform; the entire
//! network model relies on this.

use bytemuck::Pod;
use sim_frame::{Frame, Layout, LayoutBuilder};
use sim_math::Rng;
use sim_physics::{Contact, Physics, PhysicsSnapshot};
use std::fmt::Debug;
use std::marker::PhantomData;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub use sim_frame as frame;
pub use sim_math as math;
pub use sim_physics as physics;

/// Engine version, part of the protocol. Bumped on every change that alters simulation
/// results (including dependency versions).
pub const SIM_VERSION: u32 = 1;

/// Values that fully define a match up front; identical on all participants.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    pub seed: u64,
    pub players: u8,
}

/// Game state: POD game data + physics world.
pub struct World {
    pub frame: Frame,
    pub physics: Physics,
    /// Contacts that started/stopped in the last physics step (sorted). Read in `post_physics`;
    /// not persistent state, not included in snapshots.
    pub contacts: Vec<Contact>,
}

/// A game's rules. All methods must be deterministic: they look only at the `World` and the
/// given inputs, and call no float functions outside `sim_math`.
pub trait Game: Sized + 'static {
    /// One player's input for one tick.
    type Input: Pod + PartialEq + Default + Debug + Send + Sync;

    const NAME: &'static str;
    const TICK_HZ: u32 = 60;
    const MAX_ENTITIES: u32 = 1024;
    /// Content embedded in the build that affects the simulation (e.g. a level collider file).
    /// Feeds into `content_id`: two peers built with different levels cannot join the same match.
    const CONTENT: &'static [u8] = &[];
    /// Version of the game rules. Bumped on every rule change that alters simulation results
    /// (e.g. a part limit); feeds into `content_id`, so old builds cannot join a new match.
    const RULES: u32 = 0;

    /// Registers component and resource types.
    fn register(layout: &mut LayoutBuilder);

    /// Builds the initial world.
    fn init(world: &mut World, config: &SessionConfig);

    /// Runs before the physics step; `inputs[i]` is player i's input for this tick.
    fn pre_physics(world: &mut World, inputs: &[Self::Input]);

    /// Runs after the physics step.
    fn post_physics(_world: &mut World) {}

    /// Makes an input received from the network conform to the rules (clamps values, clears
    /// unknown button bits). The server calls it before confirming each input, and the client
    /// before predicting with its own input; both see the same result, so determinism holds.
    /// Returns `true` if the input was already valid (the server counts invalid ones). Default:
    /// every input is valid.
    fn sanitize_input(_input: &mut Self::Input) -> bool {
        true
    }

    /// If the match is over, the per-player scores (in slot order; higher is better). The server
    /// reads this result from its own simulation and signs it; results reported by clients are
    /// never consulted. The server asks with `time_up = false` after every tick (a game may end on
    /// its own), and once with `time_up = true` when the match time limit expires (current scores).
    /// Default: no result.
    fn outcome(_world: &World, _time_up: bool) -> Option<Vec<i64>> {
        None
    }

    /// Creates the game's referee for one match, or `None` (the default) for games without
    /// hidden information. Called by whoever is the authority: the server, or the client itself
    /// in an offline match. `entropy` is unpredictable randomness that is never sent to clients
    /// (unlike `config.seed`), e.g. for shuffling secret decks. See `Referee`.
    fn referee(_config: &SessionConfig, _entropy: u64) -> Option<Box<dyn Referee<Self>>> {
        None
    }

    /// The input the client predicts for its own slot while the server has not confirmed it yet.
    /// `None` predicts like a remote player (the last confirmed input is repeated); games with a
    /// referee usually want that, because their public input is decided by the referee. Default:
    /// the local input itself.
    fn predict_local(input: &Self::Input) -> Option<Self::Input> {
        Some(*input)
    }
}

/// Server-side keeper of hidden information (card hands, deck order, face-down moves).
///
/// Rollback clients simulate the whole world, so everything in the `World` and in the confirmed
/// inputs is visible to a modified client. A referee keeps secrets out of both: players send
/// their raw inputs only to the authority, the referee turns them into the *public* inputs that
/// every peer (and the server's own simulation) steps with, and reveals secrets by writing them
/// into public inputs only when the rules make them public. Each player can additionally receive
/// private data (their own hand) through `private_view`, which never enters the simulation.
///
/// The referee itself is not part of the simulation: it may keep any state (`Vec`, `HashMap`,
/// its own RNG seeded from `entropy`), it is not snapshotted, and replays contain only public
/// inputs. It must be deterministic only in the sense that the public inputs it produces fully
/// determine the simulation.
pub trait Referee<G: Game>: Send {
    /// Called once per tick before the tick is simulated, with `world` at that tick and the raw
    /// inputs of every player (sanitized; a missing or disconnected player's input is repeated
    /// or default as usual). Rewrite `inputs` in place into the public inputs.
    fn referee(&mut self, world: &World, inputs: &mut [G::Input]);

    /// Private data for `player` after the latest tick; sent only to that player. Keep it small
    /// (it travels in one packet, at most `MAX_PRIVATE_BYTES` in `sim-net`). Default: nothing.
    fn private_view(&self, _world: &World, _player: usize) -> Vec<u8> {
        Vec::new()
    }
}

/// A restorable copy of the entire simulation.
pub struct Snapshot {
    frame: Frame,
    physics: PhysicsSnapshot,
}

impl Snapshot {
    pub fn tick(&self) -> u32 {
        self.frame.tick()
    }

    pub fn hash(&self) -> u128 {
        let mut h = Xxh3::new();
        h.update(self.frame.as_bytes());
        self.physics.hash_into(&mut h);
        h.digest128()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Truncated,
    Frame,
    Physics,
}

pub struct Sim<G: Game> {
    pub world: World,
    config: SessionConfig,
    _game: PhantomData<G>,
}

impl<G: Game> Sim<G> {
    pub fn layout() -> Arc<Layout> {
        let mut b = LayoutBuilder::new(G::MAX_ENTITIES);
        G::register(&mut b);
        b.build()
    }

    /// Identity of the game and engine; two peers that disagree on it cannot join the same match.
    pub fn content_id() -> u64 {
        let mut h = Xxh3::new();
        h.update(&SIM_VERSION.to_le_bytes());
        h.update(G::NAME.as_bytes());
        h.update(&G::TICK_HZ.to_le_bytes());
        h.update(&Self::layout().fingerprint().to_le_bytes());
        h.update(&(core::mem::size_of::<G::Input>() as u32).to_le_bytes());
        h.update(&(G::CONTENT.len() as u64).to_le_bytes());
        h.update(G::CONTENT);
        h.update(&G::RULES.to_le_bytes());
        h.digest()
    }

    pub fn new(config: SessionConfig) -> Self {
        let mut frame = Frame::new(Self::layout());
        *frame.rng() = Rng::new(config.seed, 1);
        let physics = Physics::new(1.0 / G::TICK_HZ as f32);
        let mut world = World { frame, physics, contacts: Vec::new() };
        G::init(&mut world, &config);
        Sim { world, config, _game: PhantomData }
    }

    pub fn config(&self) -> SessionConfig {
        self.config
    }

    /// The tick the next step will simulate. Starts at 0.
    pub fn tick(&self) -> u32 {
        self.world.frame.tick()
    }

    /// Advances the simulation by one tick.
    pub fn step(&mut self, inputs: &[G::Input]) {
        assert_eq!(inputs.len(), self.config.players as usize, "one input per player is required");
        G::pre_physics(&mut self.world, inputs);
        self.world.physics.step_collect(&mut self.world.contacts);
        G::post_physics(&mut self.world);
        let t = self.world.frame.tick();
        self.world.frame.set_tick(t + 1);
    }

    pub fn hash(&self) -> u128 {
        let mut h = Xxh3::new();
        h.update(self.world.frame.as_bytes());
        self.world.physics.hash_into(&mut h);
        h.digest128()
    }

    pub fn save(&self) -> Snapshot {
        Snapshot { frame: self.world.frame.clone(), physics: self.world.physics.save() }
    }

    /// Overwrites an existing snapshot, reusing its Frame memory.
    pub fn save_into(&self, snap: &mut Snapshot) {
        snap.frame.copy_from(&self.world.frame);
        snap.physics = self.world.physics.save();
    }

    pub fn load(&mut self, snap: &Snapshot) {
        self.world.frame.copy_from(&snap.frame);
        self.world.physics.restore(&snap.physics);
    }

    /// Serializes the state into bytes that can be sent over the network.
    pub fn encode(&self) -> Vec<u8> {
        let frame = self.world.frame.as_bytes();
        let physics = self.world.physics.to_bytes();
        let mut out = Vec::with_capacity(8 + frame.len() + physics.len());
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(frame);
        out.extend_from_slice(&(physics.len() as u32).to_le_bytes());
        out.extend_from_slice(&physics);
        out
    }

    /// Rebuilds the state from `encode` output. The input is treated as untrusted; corrupt data
    /// returns an error instead of panicking.
    pub fn decode(config: SessionConfig, bytes: &[u8]) -> Result<Self, DecodeError> {
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], DecodeError> {
            if b.len() < n {
                return Err(DecodeError::Truncated);
            }
            let (head, tail) = b.split_at(n);
            *b = tail;
            Ok(head)
        }
        let mut rest = bytes;
        let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().unwrap()) as usize;
        let frame_bytes = take(&mut rest, n)?;
        let n = u32::from_le_bytes(take(&mut rest, 4)?.try_into().unwrap()) as usize;
        let physics_bytes = take(&mut rest, n)?;

        let mut frame = Frame::new(Self::layout());
        frame.load_bytes(frame_bytes).map_err(|_| DecodeError::Frame)?;
        let physics = Physics::from_bytes(physics_bytes).map_err(|_| DecodeError::Physics)?;
        Ok(Sim { world: World { frame, physics, contacts: Vec::new() }, config, _game: PhantomData })
    }
}
