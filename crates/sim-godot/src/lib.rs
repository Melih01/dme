//! Godot 4 bridge: exposes any `Game`'s simulation to Godot for presentation.
//!
//! This crate is game-agnostic. A game uses it like this:
//!
//! 1. Implement `GodotBinding` on an empty type: it converts input coming from Godot into the
//!    game's `Input` type and lists the bodies to draw.
//! 2. In the game's own `cdylib` crate, invoke `client_class!(ClassName, BindingType)`. The macro
//!    generates a `Node` class registered with Godot (see the macro's docs).
//!
//! Godot makes no game decisions in this layer: it only writes input and reads body positions.
//! The simulation runs at the tick rate; positions between render frames are interpolated between
//! the last two ticks.
//!
//! For example, a `mygame-godot` `cdylib` crate depends on `godot` and `sim-godot`, implements
//! `GodotBinding for MyGameBinding`, calls `sim_godot::client_class!(MyGameClient, MyGameBinding)`
//! and defines the `#[gdextension]` entry point; GDScript then drives a `MyGameClient` node.

use sim_platform::lobby::{LobbyClient, LobbyStatus};
use sim_platform::social::SocialClient;
use sim_core::{Game, SessionConfig, Sim};
use sim_math::{Quat, Vec3};
use sim_net::{ClientConfig, ClientState, NetClient, UdpTransport};
use sim_quic::QuicClient;
use std::collections::BTreeMap;

/// The godot crate used by the code the macro generates.
pub use godot;

/// Number of floats per body in the `views()` output: id, kind, position (3), rotation (4).
pub const FLOATS_PER_VIEW: usize = 9;

/// What a game must provide to be presented in Godot. Implemented on a separate (empty) type
/// rather than the game's own type, so the game crate does not depend on Godot.
pub trait GodotBinding: 'static {
    type Game: Game;

    /// Converts input from Godot into the game's input type: axes are in [-1, 1], `buttons` is a
    /// game-defined bit mask.
    fn make_input(move_x: f32, move_z: f32, buttons: u32) -> <Self::Game as Game>::Input;

    /// For games whose input carries a view direction (first person): `yaw` and `pitch` are in
    /// radians and come from GDScript via `set_aim`. Default: the angles are ignored.
    fn make_aimed_input(move_x: f32, move_z: f32, buttons: u32, _yaw: f32, _pitch: f32) -> <Self::Game as Game>::Input {
        Self::make_input(move_x, move_z, buttons)
    }

    /// Calls `emit(id, kind, position, rotation)` for every body to draw. `id` must stay stable
    /// for the same body across ticks (interpolation matches on it); `kind` is a small game-defined
    /// integer that selects which visual to use on the Godot side.
    fn collect_views(sim: &Sim<Self::Game>, emit: &mut dyn FnMut(u32, u32, Vec3, Quat));

    /// Game-specific presentation data that is not a body (score, selected tool, etc.); its meaning
    /// is up to the game. The Godot side reads it with `game_info()`. Default: empty.
    fn info(_sim: &Sim<Self::Game>) -> Vec<f32> {
        Vec::new()
    }

    /// Converts a discrete command (e.g. "move the selected units here" in a strategy game) into
    /// an input. `prev` is the last input in the command queue; the game derives the new one from
    /// it (a sequence number, for example). Commands are queued and at most one is consumed per
    /// tick; while the queue is empty the last input is held. Default: the game takes no commands.
    fn make_command(_prev: &<Self::Game as Game>::Input, _args: &[i32]) -> Option<<Self::Game as Game>::Input> {
        None
    }

    /// A game-specific question the presentation asks the simulation (e.g. "can a building go on
    /// this cell?"). Read-only; the meaning of the result is up to the game. Default: empty.
    fn query(_sim: &Sim<Self::Game>, _args: &[i32]) -> Vec<f32> {
        Vec::new()
    }

    /// Offline mode only: a developer command that changes the simulation directly (e.g. hand a
    /// slot to the AI or fast-forward the match, for screenshots and experiments). Never called in
    /// a networked match, where only inputs may change the world. Default: does nothing.
    fn dev_command(_sim: &mut Sim<Self::Game>, _args: &[i32]) -> bool {
        false
    }
}

/// The view of a drawable body at one tick.
#[derive(Copy, Clone)]
struct View {
    kind: f32,
    pos: Vec3,
    rot: Quat,
}

/// Visual smoothing of misprediction corrections.
///
/// When a rollback moves a body away from where it was drawn, the difference is added to the
/// body's visual offset, which decays to zero over time; the body slides to the right place
/// instead of teleporting. The same is done for rotation: the difference is kept as a rotation
/// offset that decays to identity. It never touches the simulation: it only affects the drawn
/// position and rotation.
#[derive(Default)]
pub struct Smoother {
    offsets: BTreeMap<u32, Vec3>,
    turns: BTreeMap<u32, Quat>,
}

impl Smoother {
    /// Half-life of the offset (seconds).
    pub const HALF_LIFE: f32 = 0.06;
    /// Jumps larger than this (e.g. respawns) are not smoothed.
    pub const MAX_ERROR: f32 = 3.0;
    /// Rotation differences larger than this (radians) are not smoothed.
    pub const MAX_TURN: f32 = core::f32::consts::FRAC_PI_2;
    const EPSILON: f32 = 0.001;

    /// Body `id` was drawn at `shown`; the correct position turned out to be `corrected`.
    pub fn correct(&mut self, id: u32, shown: Vec3, corrected: Vec3) {
        let error = shown - corrected;
        let total = self.offsets.get(&id).copied().unwrap_or(Vec3::ZERO) + error;
        if total.length() > Self::MAX_ERROR {
            self.offsets.remove(&id);
        } else if total.length() > Self::EPSILON {
            self.offsets.insert(id, total);
        }
    }

    /// Body `id` was drawn with rotation `shown`; the correct one turned out to be `corrected`.
    /// Since the drawn rotation is `turn(id) * rotation`, it does not change at the moment of correction.
    pub fn correct_turn(&mut self, id: u32, shown: Quat, corrected: Quat) {
        let total = (self.turn(id) * shown * corrected.inverse()).normalize();
        let angle = Self::angle(total);
        if angle > Self::MAX_TURN {
            self.turns.remove(&id);
        } else if angle > Self::EPSILON {
            self.turns.insert(id, total);
        }
    }

    /// Angle of the rotation from identity (radians, [0, π]).
    fn angle(q: Quat) -> f32 {
        2.0 * sim_math::scalar::acos(q.w.abs().min(1.0))
    }

    /// Decays the offsets by `delta` seconds.
    pub fn decay(&mut self, delta: f32) {
        let keep = sim_math::scalar::exp(-core::f32::consts::LN_2 * delta.max(0.0) / Self::HALF_LIFE);
        self.offsets.retain(|_, o| {
            *o *= keep;
            o.length() > Self::EPSILON
        });
        self.turns.retain(|_, q| {
            *q = Quat::IDENTITY.slerp(*q, keep);
            Self::angle(*q) > Self::EPSILON
        });
    }

    pub fn offset(&self, id: u32) -> Vec3 {
        self.offsets.get(&id).copied().unwrap_or(Vec3::ZERO)
    }

    pub fn turn(&self, id: u32) -> Quat {
        self.turns.get(&id).copied().unwrap_or(Quat::IDENTITY)
    }

    /// Drops offsets of bodies that no longer exist.
    pub fn retain(&mut self, mut alive: impl FnMut(u32) -> bool) {
        self.offsets.retain(|id, _| alive(*id));
        self.turns.retain(|id, _| alive(*id));
    }

    pub fn clear(&mut self) {
        self.offsets.clear();
        self.turns.clear();
    }
}

/// Online client: the transport is either plain UDP (development) or encrypted QUIC.
enum Net<G: Game> {
    Udp(NetClient<G, UdpTransport>),
    Quic(NetClient<G, QuicClient>),
}

/// Runs the same expression on the client regardless of transport.
macro_rules! with_client {
    ($net:expr, $c:ident => $body:expr) => {
        match $net {
            Net::Udp($c) => $body,
            Net::Quic($c) => $body,
        }
    };
}

enum Mode<G: Game> {
    Idle,
    /// Offline, in-process simulation (for developing scenes and rendering).
    Offline { sim: Box<Sim<G>>, accumulator_ms: f64 },
    /// In the matchmaking lobby: once assigned, connects to the match with the same certificate.
    Lobby { client: Box<LobbyClient<QuicClient>>, certificate: Vec<u8> },
    Online(Box<Net<G>>),
}

fn extract<B: GodotBinding>(sim: &Sim<B::Game>) -> BTreeMap<u32, View> {
    let mut out = BTreeMap::new();
    B::collect_views(sim, &mut |id, kind, pos, rot| {
        out.insert(id, View { kind: kind as f32, pos, rot });
    });
    out
}

/// The core behind the Godot class, independent of Godot types.
pub struct ClientCore<B: GodotBinding> {
    mode: Mode<B::Game>,
    input: <B::Game as Game>::Input,
    /// Raw values from `set_input` and `set_aim`; `input` is built from them.
    raw_input: (f32, f32, u32),
    aim: (f32, f32),
    /// Command inputs handed to ticks one at a time (`GodotBinding::make_command`).
    commands: std::collections::VecDeque<<B::Game as Game>::Input>,
    clock_ms: f64,
    tick_ms: f64,
    /// The tick the views belong to and the moment that tick was observed.
    view_tick: u32,
    view_time_ms: f64,
    prev: BTreeMap<u32, View>,
    curr: BTreeMap<u32, View>,
    /// Join ticket to send on the next QUIC connection.
    ticket: Option<sim_net::TicketBytes>,
    smoother: Smoother,
    /// Duration of the last `process` call and the longest recent call (ms); for performance measurement.
    process_ms: f32,
    process_peak_ms: f32,
    /// Scratch simulation used to turn a corrected state into views.
    scratch: Option<Sim<B::Game>>,
    /// Social lobby connection (guest account, friends, rooms); stays open during matches too.
    social: Option<Box<SocialClient<QuicClient>>>,
    social_certificate: Vec<u8>,
    /// The room's most recently joined match: the same assignment is not auto-joined again.
    joined_match: Option<u64>,
}

/// Whether a friend code parses (syntax check only; does not say whether the account exists).
pub fn friend_code_valid(code: &str) -> bool {
    sim_platform::accounts::parse_friend_code(code).is_some()
}

impl<B: GodotBinding> Default for ClientCore<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B: GodotBinding> ClientCore<B> {
    pub fn new() -> Self {
        ClientCore {
            mode: Mode::Idle,
            input: Default::default(),
            raw_input: (0.0, 0.0, 0),
            aim: (0.0, 0.0),
            commands: std::collections::VecDeque::new(),
            clock_ms: 0.0,
            tick_ms: 1000.0 / <B::Game as Game>::TICK_HZ as f64,
            view_tick: u32::MAX,
            view_time_ms: 0.0,
            prev: BTreeMap::new(),
            curr: BTreeMap::new(),
            ticket: None,
            smoother: Smoother::default(),
            process_ms: 0.0,
            process_peak_ms: 0.0,
            scratch: None,
            social: None,
            social_certificate: Vec::new(),
            joined_match: None,
        }
    }

    /// Sets the join ticket (raw bytes from the matchmaking service); an empty array clears it.
    /// Returns `false` if the length is wrong. The ticket is only sent over QUIC: since it
    /// authorizes its bearer, it is never sent over unencrypted UDP.
    pub fn set_ticket(&mut self, ticket: &[u8]) -> bool {
        if ticket.is_empty() {
            self.ticket = None;
            return true;
        }
        match sim_net::TicketBytes::try_from(ticket) {
            Ok(t) => {
                self.ticket = Some(t);
                true
            }
            Err(_) => false,
        }
    }

    /// Called every render frame; `delta` is in seconds.
    pub fn process(&mut self, delta: f64) {
        let started = std::time::Instant::now();
        self.advance(delta);
        self.process_ms = started.elapsed().as_secs_f32() * 1000.0;
        // The peak decays over roughly one second.
        self.process_peak_ms = (self.process_peak_ms * (1.0 - delta.clamp(0.0, 1.0) as f32)).max(self.process_ms);
    }

    /// Time spent in `process`: (last call, longest recent call), in milliseconds.
    pub fn process_times(&self) -> (f32, f32) {
        (self.process_ms, self.process_peak_ms)
    }

    fn advance(&mut self, delta: f64) {
        self.clock_ms += delta * 1000.0;
        self.smoother.decay(delta as f32);
        // If the room's match opened in the social lobby, switch to it with the ticket (once per match).
        let mut room_match = None;
        if let Some(social) = &mut self.social {
            social.poll(self.clock_ms as u64);
            if let Some(a) = social.assignment {
                if self.joined_match != Some(a.match_id) {
                    room_match = Some(a);
                }
            }
        }
        if let Some(a) = room_match {
            self.joined_match = Some(a.match_id);
            self.ticket = Some(a.ticket);
            let certificate = self.social_certificate.clone();
            if !self.connect_quic(&a.addr.to_string(), &certificate) {
                self.stop();
            }
        }
        // If the lobby assigned a match, switch to the match server with the ticket.
        if let Mode::Lobby { client, certificate } = &mut self.mode {
            if let LobbyStatus::Assigned(assignment) = client.poll(self.clock_ms as u64) {
                let certificate = std::mem::take(certificate);
                self.ticket = Some(assignment.ticket);
                if !self.connect_quic(&assignment.addr.to_string(), &certificate) {
                    self.stop();
                }
            }
        }
        // Each tick takes the next input: a queued command if there is one, else the last input.
        let commands = &mut self.commands;
        let current = &mut self.input;
        let mut next_input = move || {
            if let Some(i) = commands.pop_front() {
                *current = i;
            }
            *current
        };
        // If a rollback happened: (tick, corrected views for that tick).
        let mut corrected: Option<(u32, BTreeMap<u32, View>)> = None;
        let scratch = &mut self.scratch;
        let observed = match &mut self.mode {
            Mode::Idle | Mode::Lobby { .. } => None,
            Mode::Offline { sim, accumulator_ms } => {
                *accumulator_ms += delta * 1000.0;
                // Don't try to catch up on accumulated time after a long pause.
                let mut budget = 8;
                while *accumulator_ms >= self.tick_ms && budget > 0 {
                    let inputs = vec![next_input(); sim.config().players as usize];
                    sim.step(&inputs);
                    *accumulator_ms -= self.tick_ms;
                    budget -= 1;
                }
                if budget == 0 {
                    *accumulator_ms = 0.0;
                }
                Some((sim.tick(), extract::<B>(sim)))
            }
            Mode::Online(net) => {
                let now = self.clock_ms as u64;
                with_client!(net.as_mut(), client => {
                    client.update(now, &mut |_tick| next_input());
                    if let Some(session) = client.session_mut() {
                        // The session may be replaced on reconnect; the setting is refreshed every frame.
                        session.set_capture_corrections(true);
                        let config = session.sim().config();
                        if let Some(snapshot) = session.take_correction() {
                            let sim = scratch.get_or_insert_with(|| Sim::new(config));
                            sim.load(snapshot);
                            corrected = Some((sim.tick(), extract::<B>(sim)));
                        }
                    }
                    client.session().map(|s| (s.predicted_tick(), extract::<B>(s.sim())))
                })
            }
        };
        // If the tick being drawn was resimulated, the difference between the old prediction and the
        // corrected state is added to the visual offset and the view is replaced by the corrected one.
        if let Some((tick, views)) = corrected {
            if tick == self.view_tick {
                for (id, new) in &views {
                    if let Some(old) = self.curr.get(id) {
                        self.smoother.correct(*id, old.pos, new.pos);
                        self.smoother.correct_turn(*id, old.rot, new.rot);
                    }
                }
                self.curr = views;
            }
        }
        if let Some((tick, views)) = observed {
            if tick != self.view_tick {
                self.prev = std::mem::replace(&mut self.curr, views);
                self.view_tick = tick;
                self.view_time_ms = self.clock_ms;
            } else {
                // The same tick may have been resimulated (rollback): refresh the view.
                self.curr = views;
            }
            let curr = &self.curr;
            self.smoother.retain(|id| curr.contains_key(&id));
        }
    }

    pub fn start_offline(&mut self, players: i32, seed: i64) {
        let config = SessionConfig { seed: seed as u64, players: players.clamp(1, 16) as u8 };
        self.mode = Mode::Offline { sim: Box::new(Sim::new(config)), accumulator_ms: 0.0 };
        self.reset_views();
    }

    /// Plain UDP (unencrypted; development only). `false` if the address cannot be resolved.
    pub fn connect_udp(&mut self, address: &str) -> bool {
        let Some(addr) = resolve(address) else { return false };
        let Ok(transport) = UdpTransport::bind("0.0.0.0:0") else { return false };
        self.mode = Mode::Online(Box::new(Net::Udp(NetClient::new(transport, addr, ClientConfig::default()))));
        self.reset_views();
        true
    }

    /// Encrypted QUIC. `certificate` is the server's certificate (DER); the client only accepts a
    /// server presenting it. The connection is established in the background and retried
    /// automatically when it drops.
    pub fn connect_quic(&mut self, address: &str, certificate: &[u8]) -> bool {
        let Some(addr) = resolve(address) else { return false };
        let Ok(transport) = QuicClient::connect(addr, certificate) else { return false };
        let config = ClientConfig { ticket: self.ticket, ..ClientConfig::default() };
        self.mode = Mode::Online(Box::new(Net::Quic(NetClient::new(transport, sim_quic::Server, config))));
        self.reset_views();
        true
    }

    /// Connects to the matchmaking lobby over encrypted QUIC and queues; once assigned, joins the
    /// match automatically with the ticket received. `credential` is the identity proof (in the
    /// format the lobby's identity provider expects); `kind` is the input pool: 0 touch, 1 gamepad,
    /// 2 keyboard-mouse. The lobby and match server present the same `certificate`.
    pub fn connect_lobby(&mut self, address: &str, certificate: &[u8], credential: &[u8], kind: i32) -> bool {
        let Some(addr) = resolve(address) else { return false };
        let kind = match kind {
            0 => sim_platform::InputKind::Touch,
            1 => sim_platform::InputKind::Gamepad,
            2 => sim_platform::InputKind::KeyboardMouse,
            _ => return false,
        };
        let Ok(client) = LobbyClient::quic(addr, certificate, credential, kind) else { return false };
        self.stop();
        self.mode = Mode::Lobby { client: Box::new(client), certificate: certificate.to_vec() };
        true
    }

    pub fn stop(&mut self) {
        match &mut self.mode {
            Mode::Online(net) => with_client!(net.as_mut(), client => client.disconnect()),
            Mode::Lobby { client, .. } => client.cancel(),
            _ => {}
        }
        self.mode = Mode::Idle;
        self.reset_views();
    }

    /// Connects to the social lobby over encrypted QUIC. `secret` is the 32-byte guest key stored
    /// on the device; the account is created if missing. The connection stays open until
    /// `social_close` is called and is re-established automatically when it drops. `false` if the
    /// address or key is invalid.
    pub fn social_connect(&mut self, address: &str, certificate: &[u8], secret: &[u8]) -> bool {
        // Host names (e.g. `play.example.com:7777`) are resolved like in `connect_lobby`.
        let Some(addr) = resolve(address) else { return false };
        let Ok(secret) = <[u8; 32]>::try_from(secret) else { return false };
        let Ok(client) = SocialClient::quic(addr, certificate, secret, true) else { return false };
        self.social = Some(Box::new(client));
        self.social_certificate = certificate.to_vec();
        self.joined_match = None;
        true
    }

    /// Like `social_connect`, but a new account is created with this name. If the name is taken
    /// or invalid, no account is created and the state becomes rejected (`REJECT_NAME_TAKEN` /
    /// `REJECT_NAME_INVALID` in `social_json`); for an existing account the name is ignored.
    pub fn social_sign_up(&mut self, address: &str, certificate: &[u8], secret: &[u8], name: &str) -> bool {
        if !self.social_connect(address, certificate, secret) {
            return false;
        }
        if let Some(client) = self.social.as_mut() {
            client.set_signup_name(name);
        }
        true
    }

    pub fn social_close(&mut self) {
        self.social = None;
    }

    /// JSON summary of the social state; `{"state":0}` without a social connection, otherwise
    /// `SocialClient::json`.
    pub fn social_json(&self) -> String {
        self.social.as_ref().map_or_else(|| "{\"state\":0}".into(), |c| c.json())
    }

    /// Sends a social command (see `SocialClient::text_command`); returns its sequence number or
    /// -1 for an invalid request or without a social connection.
    pub fn social_command(&mut self, op: &str, arg: &str) -> i64 {
        self.social.as_mut().map_or(-1, |c| c.text_command(op, arg))
    }

    pub fn set_input(&mut self, move_x: f32, move_z: f32, buttons: u32) {
        self.raw_input = (move_x.clamp(-1.0, 1.0), move_z.clamp(-1.0, 1.0), buttons);
        self.rebuild_input();
    }

    /// View angles in radians, for games that implement `GodotBinding::make_aimed_input`.
    pub fn set_aim(&mut self, yaw: f32, pitch: f32) {
        self.aim = (yaw, pitch);
        self.rebuild_input();
    }

    fn rebuild_input(&mut self) {
        let (x, z, buttons) = self.raw_input;
        self.input = B::make_aimed_input(x, z, buttons, self.aim.0, self.aim.1);
    }

    /// Queues a command; `false` if the game does not know it. The queue holds up to 64 commands.
    pub fn send_command(&mut self, args: &[i32]) -> bool {
        if self.commands.len() >= 64 {
            return false;
        }
        let prev = self.commands.back().copied().unwrap_or(self.input);
        match B::make_command(&prev, args) {
            Some(i) => {
                self.commands.push_back(i);
                true
            }
            None => false,
        }
    }

    /// The game's `GodotBinding::query` answer; empty if no simulation is running.
    pub fn query(&self, args: &[i32]) -> Vec<f32> {
        match &self.mode {
            Mode::Offline { sim, .. } => B::query(sim, args),
            Mode::Online(net) => {
                with_client!(net.as_ref(), c => c.session().map(|s| B::query(s.sim(), args))).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// Developer command in offline mode (`GodotBinding::dev_command`); `false` in other modes.
    pub fn dev_command(&mut self, args: &[i32]) -> bool {
        match &mut self.mode {
            Mode::Offline { sim, .. } => B::dev_command(sim, args),
            _ => false,
        }
    }

    /// `FLOATS_PER_VIEW` floats per body: id, kind, x, y, z, qx, qy, qz, qw.
    pub fn views(&self) -> Vec<f32> {
        let alpha = ((self.clock_ms - self.view_time_ms) / self.tick_ms).clamp(0.0, 1.0) as f32;
        let mut out = Vec::with_capacity(self.curr.len() * FLOATS_PER_VIEW);
        for (id, c) in &self.curr {
            // A body absent from the previous tick (newly spawned) is drawn without interpolation.
            let p = self.prev.get(id).copied().unwrap_or(*c);
            let pos = p.pos.lerp(c.pos, alpha) + self.smoother.offset(*id);
            let rot = self.smoother.turn(*id) * p.rot.slerp(c.rot, alpha);
            out.extend_from_slice(&[*id as f32, c.kind, pos.x, pos.y, pos.z, rot.x, rot.y, rot.z, rot.w]);
        }
        out
    }

    /// The game's `GodotBinding::info` data; empty if no simulation is running.
    pub fn info(&self) -> Vec<f32> {
        match &self.mode {
            Mode::Offline { sim, .. } => B::info(sim),
            Mode::Online(net) => {
                with_client!(net.as_ref(), c => c.session().map(|s| B::info(s.sim()))).unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// 0 idle, 1 offline, 2 connecting, 3 downloading state, 4 playing, 5 rejected,
    /// 6 in lobby (connecting or queued), 7 lobby rejected.
    pub fn state(&self) -> i32 {
        match &self.mode {
            Mode::Idle => 0,
            Mode::Offline { .. } => 1,
            Mode::Lobby { client, .. } => match client.status() {
                LobbyStatus::Rejected(_) => 7,
                _ => 6,
            },
            Mode::Online(net) => match with_client!(net.as_ref(), c => c.state()) {
                ClientState::Connecting => 2,
                ClientState::Syncing => 3,
                ClientState::Playing => 4,
                ClientState::Rejected(_) => 5,
            },
        }
    }

    /// The match server's rejection reason (`sim_net::proto::REJECT_*`); -1 if not rejected.
    /// 1: this build is not the same game version as the server's (the app is outdated).
    pub fn reject_reason(&self) -> i32 {
        match &self.mode {
            Mode::Online(net) => match with_client!(net.as_ref(), c => c.state()) {
                ClientState::Rejected(reason) => reason as i32,
                _ => -1,
            },
            _ => -1,
        }
    }

    /// The local player's slot; -1 if unknown.
    pub fn local_slot(&self) -> i32 {
        match &self.mode {
            Mode::Online(net) => with_client!(net.as_ref(), c => c.slot()).map_or(-1, |s| s as i32),
            Mode::Offline { .. } => 0,
            Mode::Idle | Mode::Lobby { .. } => -1,
        }
    }

    /// rtt (ms), input delay (ticks), verified tick, predicted tick, rollback count, deepest
    /// rollback, matching checksums, desyncs, stalls, reconnects. Empty when not online.
    pub fn net_stats(&self) -> Vec<f32> {
        let Mode::Online(net) = &self.mode else { return Vec::new() };
        let (n, input_delay, (verified, predicted, rollbacks, deepest)) = with_client!(net.as_ref(), c => (
            c.stats(),
            c.input_delay(),
            c.session().map_or((0, 0, 0, 0), |s| {
                let r = s.stats();
                (s.verified_tick(), s.predicted_tick(), r.rollbacks, r.max_rollback)
            }),
        ));
        vec![
            n.rtt_ms,
            input_delay as f32,
            verified as f32,
            predicted as f32,
            rollbacks as f32,
            deepest as f32,
            n.checksums_ok as f32,
            n.desyncs as f32,
            n.stalls as f32,
            n.reconnects as f32,
        ]
    }

    fn reset_views(&mut self) {
        self.commands.clear();
        // The held input may be the last command of the previous match (e.g. a resign): carried
        // into a new match, its sequence number would differ from the new simulation's and the
        // command would run again on the first tick. Start from the plain input instead.
        self.rebuild_input();
        self.smoother.clear();
        self.scratch = None;
        self.prev.clear();
        self.curr.clear();
        self.view_tick = u32::MAX;
    }
}

/// Encodes text as a QR code: `side × side` modules, row by row, 1 black 0 white. No quiet zone
/// is added (the renderer adds it). Empty if the text does not fit.
pub fn qr_matrix(text: &str) -> Vec<u8> {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M) else {
        return Vec::new();
    };
    code.to_colors().iter().map(|c| (*c == qrcode::Color::Dark) as u8).collect()
}

/// Text of the first readable QR code in a greyscale image (`width × height`, one byte per pixel);
/// empty if none. The mirrored image (front camera) is tried as well.
pub fn qr_decode(luma: &[u8], width: usize, height: usize) -> String {
    if width == 0 || height == 0 || luma.len() < width * height {
        return String::new();
    }
    for mirrored in [false, true] {
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| {
            let x = if mirrored { width - 1 - x } else { x };
            luma[y * width + x]
        });
        for grid in img.detect_grids() {
            if let Ok((_, text)) = grid.decode() {
                return text;
            }
        }
    }
    String::new()
}

/// Native iOS QR scanner (the app must link native code exporting `dme_qr_start`, `dme_qr_poll`
/// and `dme_qr_stop`; Godot 4.5.2's camera module is not available on iOS). The functions live in
/// the app binary, so they are looked up at runtime with `dlsym`; on other platforms, or if not
/// found, they are unavailable.
pub mod native_qr {
    #[cfg(target_os = "ios")]
    fn symbol(name: &std::ffi::CStr) -> Option<*mut std::ffi::c_void> {
        extern "C" {
            fn dlsym(handle: *mut std::ffi::c_void, symbol: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        }
        // On Darwin RTLD_DEFAULT = -2: searches all loaded images.
        let p = unsafe { dlsym(-2isize as *mut std::ffi::c_void, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }

    /// Opens the preview at screen fractions `(x, y, w, h)` (0..1); `false` if there is no scanner.
    pub fn start(x: f64, y: f64, w: f64, h: f64) -> bool {
        #[cfg(target_os = "ios")]
        if let Some(p) = symbol(c"dme_qr_start") {
            let f: extern "C" fn(f64, f64, f64, f64) = unsafe { std::mem::transmute(p) };
            f(x, y, w, h);
            return true;
        }
        let _ = (x, y, w, h);
        false
    }

    /// The scanned text (`!denied`, `!nocamera` are errors), or empty.
    pub fn poll() -> String {
        #[cfg(target_os = "ios")]
        if let Some(p) = symbol(c"dme_qr_poll") {
            let f: extern "C" fn() -> *const std::ffi::c_char = unsafe { std::mem::transmute(p) };
            let out = f();
            if !out.is_null() {
                return unsafe { std::ffi::CStr::from_ptr(out) }.to_string_lossy().into_owned();
            }
        }
        String::new()
    }

    pub fn stop() {
        #[cfg(target_os = "ios")]
        if let Some(p) = symbol(c"dme_qr_stop") {
            let f: extern "C" fn() = unsafe { std::mem::transmute(p) };
            f();
        }
    }
}

/// Generates a Godot `Node` class for a game.
///
/// ```ignore
/// sim_godot::client_class!(MyGameClient, MyGameBinding);
/// ```
///
/// Methods of the generated class callable from GDScript:
/// `start_offline(players, seed)`, `connect_to_server(address) -> bool` (plain UDP),
/// `connect_quic(address, certificate) -> bool`, `set_ticket(bytes) -> bool`,
/// `connect_lobby(address, certificate, credential, kind) -> bool`, `stop()`, `set_input(move_x, move_z, buttons)`,
/// `set_aim(yaw, pitch)`, `send_command(args) -> bool`, `query(args) -> PackedFloat32Array`,
/// `dev_command(args) -> bool`,
/// `views() -> PackedFloat32Array`, `game_info() -> PackedFloat32Array`, `state() -> int`, `local_slot() -> int`,
/// `net_stats() -> PackedFloat32Array`, `social_connect(address, certificate, secret) -> bool`,
/// `social_close()`, `social_json() -> String`, `social_command(op, arg) -> int`,
/// `friend_code_valid(code) -> bool`, `qr_matrix(text) -> PackedByteArray`,
/// `qr_decode(luma, width, height) -> String`, `native_qr_start(x, y, w, h) -> bool`,
/// `native_qr_poll() -> String`, `native_qr_stop()`. See the `ClientCore` methods of the same name for their meaning.
///
/// The calling crate must depend on the `godot` crate directly and define the extension entry
/// point (`#[gdextension] unsafe impl ExtensionLibrary for ...`) itself.
#[macro_export]
macro_rules! client_class {
    ($class:ident, $binding:ty) => {
        #[derive(::godot::prelude::GodotClass)]
        #[class(base=Node)]
        pub struct $class {
            base: ::godot::prelude::Base<::godot::classes::Node>,
            core: $crate::ClientCore<$binding>,
        }

        #[::godot::prelude::godot_api]
        impl ::godot::classes::INode for $class {
            fn init(base: ::godot::prelude::Base<::godot::classes::Node>) -> Self {
                $class { base, core: $crate::ClientCore::new() }
            }

            fn process(&mut self, delta: f64) {
                self.core.process(delta);
            }
        }

        #[::godot::prelude::godot_api]
        impl $class {
            #[func]
            fn start_offline(&mut self, players: i32, seed: i64) {
                self.core.start_offline(players, seed);
            }

            #[func]
            fn connect_to_server(&mut self, address: ::godot::prelude::GString) -> bool {
                self.core.connect_udp(&address.to_string())
            }

            #[func]
            fn connect_quic(
                &mut self,
                address: ::godot::prelude::GString,
                certificate: ::godot::prelude::PackedByteArray,
            ) -> bool {
                self.core.connect_quic(&address.to_string(), certificate.as_slice())
            }

            #[func]
            fn connect_lobby(
                &mut self,
                address: ::godot::prelude::GString,
                certificate: ::godot::prelude::PackedByteArray,
                credential: ::godot::prelude::PackedByteArray,
                kind: i32,
            ) -> bool {
                self.core.connect_lobby(&address.to_string(), certificate.as_slice(), credential.as_slice(), kind)
            }

            #[func]
            fn set_ticket(&mut self, ticket: ::godot::prelude::PackedByteArray) -> bool {
                self.core.set_ticket(ticket.as_slice())
            }

            #[func]
            fn stop(&mut self) {
                self.core.stop();
            }

            #[func]
            fn set_input(&mut self, move_x: f32, move_z: f32, buttons: i32) {
                self.core.set_input(move_x, move_z, buttons as u32);
            }

            #[func]
            fn set_aim(&mut self, yaw: f32, pitch: f32) {
                self.core.set_aim(yaw, pitch);
            }

            #[func]
            fn send_command(&mut self, args: ::godot::prelude::PackedInt32Array) -> bool {
                self.core.send_command(args.as_slice())
            }

            #[func]
            fn query(&self, args: ::godot::prelude::PackedInt32Array) -> ::godot::prelude::PackedFloat32Array {
                ::godot::prelude::PackedFloat32Array::from(self.core.query(args.as_slice()).as_slice())
            }

            #[func]
            fn dev_command(&mut self, args: ::godot::prelude::PackedInt32Array) -> bool {
                self.core.dev_command(args.as_slice())
            }

            #[func]
            fn views(&self) -> ::godot::prelude::PackedFloat32Array {
                ::godot::prelude::PackedFloat32Array::from(self.core.views().as_slice())
            }

            #[func]
            fn game_info(&self) -> ::godot::prelude::PackedFloat32Array {
                ::godot::prelude::PackedFloat32Array::from(self.core.info().as_slice())
            }

            /// The bridge's `process` time: [last frame, longest recent frame] (ms).
            #[func]
            fn process_times(&self) -> ::godot::prelude::PackedFloat32Array {
                let (last, peak) = self.core.process_times();
                ::godot::prelude::PackedFloat32Array::from(&[last, peak][..])
            }

            #[func]
            fn state(&self) -> i32 {
                self.core.state()
            }

            #[func]
            fn reject_reason(&self) -> i32 {
                self.core.reject_reason()
            }

            #[func]
            fn local_slot(&self) -> i32 {
                self.core.local_slot()
            }

            #[func]
            fn net_stats(&self) -> ::godot::prelude::PackedFloat32Array {
                ::godot::prelude::PackedFloat32Array::from(self.core.net_stats().as_slice())
            }

            #[func]
            fn social_connect(
                &mut self,
                address: ::godot::prelude::GString,
                certificate: ::godot::prelude::PackedByteArray,
                secret: ::godot::prelude::PackedByteArray,
            ) -> bool {
                self.core.social_connect(&address.to_string(), certificate.as_slice(), secret.as_slice())
            }

            #[func]
            fn social_sign_up(
                &mut self,
                address: ::godot::prelude::GString,
                certificate: ::godot::prelude::PackedByteArray,
                secret: ::godot::prelude::PackedByteArray,
                name: ::godot::prelude::GString,
            ) -> bool {
                self.core.social_sign_up(&address.to_string(), certificate.as_slice(), secret.as_slice(), &name.to_string())
            }

            #[func]
            fn social_close(&mut self) {
                self.core.social_close();
            }

            #[func]
            fn social_json(&self) -> ::godot::prelude::GString {
                ::godot::prelude::GString::from(self.core.social_json().as_str())
            }

            #[func]
            fn social_command(&mut self, op: ::godot::prelude::GString, arg: ::godot::prelude::GString) -> i64 {
                self.core.social_command(&op.to_string(), &arg.to_string())
            }

            /// QR modules of the text (side = sqrt(size)); see `sim_godot::qr_matrix`.
            #[func]
            fn qr_matrix(&self, text: ::godot::prelude::GString) -> ::godot::prelude::PackedByteArray {
                ::godot::prelude::PackedByteArray::from($crate::qr_matrix(&text.to_string()).as_slice())
            }

            /// Text of the QR in a greyscale image (empty if none); see `sim_godot::qr_decode`.
            #[func]
            fn qr_decode(&self, luma: ::godot::prelude::PackedByteArray, width: i32, height: i32) -> ::godot::prelude::GString {
                let text = $crate::qr_decode(luma.as_slice(), width.max(0) as usize, height.max(0) as usize);
                ::godot::prelude::GString::from(text.as_str())
            }

            /// Native iOS QR scanner; see `sim_godot::native_qr`.
            #[func]
            fn native_qr_start(&self, x: f64, y: f64, w: f64, h: f64) -> bool {
                $crate::native_qr::start(x, y, w, h)
            }

            #[func]
            fn native_qr_poll(&self) -> ::godot::prelude::GString {
                ::godot::prelude::GString::from($crate::native_qr::poll().as_str())
            }

            #[func]
            fn native_qr_stop(&self) {
                $crate::native_qr::stop();
            }

            #[func]
            fn friend_code_valid(&self, code: ::godot::prelude::GString) -> bool {
                $crate::friend_code_valid(&code.to_string())
            }
        }
    };
}

/// Resolves an `ip:port` or `domain.name:port` (e.g. `match.example.com:7777`) address. Domain
/// resolution is blocking; it is done only once, when connecting.
pub fn resolve(address: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let address = address.trim();
    if let Ok(addr) = address.parse() {
        return Some(addr);
    }
    let mut all: Vec<std::net::SocketAddr> = address.to_socket_addrs().ok()?.collect();
    // IPv4 is preferred (the server listens on IPv4).
    all.sort_by_key(|a| !a.is_ipv4());
    all.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_roundtrip_through_a_rendered_image() {
        let text = "MYGAME:FRIEND:K7Q2-M9XA";
        let m = qr_matrix(text);
        let side = (m.len() as f64).sqrt() as usize;
        assert_eq!(side * side, m.len());
        // 4-module quiet zone, 6 pixels per module, light grey background.
        let scale = 6;
        let w = (side + 8) * scale;
        let mut img = vec![200u8; w * w];
        for y in 0..side {
            for x in 0..side {
                if m[y * side + x] == 1 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            img[((y + 4) * scale + dy) * w + (x + 4) * scale + dx] = 30;
                        }
                    }
                }
            }
        }
        assert_eq!(qr_decode(&img, w, w), text);
        // The mirrored image is read too.
        let mirrored: Vec<u8> = (0..w * w).map(|i| img[(i / w) * w + (w - 1 - i % w)]).collect();
        assert_eq!(qr_decode(&mirrored, w, w), text);
        assert_eq!(qr_decode(&vec![128; 100 * 100], 100, 100), "");
    }

    #[test]
    fn correction_slides_instead_of_snapping() {
        let mut s = Smoother::default();
        // The body was drawn at (1, 0, 0); the correct position turned out to be (0, 0, 0).
        s.correct(7, Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO);
        // The drawn position does not change at the moment of correction: correct position + offset = old position.
        assert_eq!(Vec3::ZERO + s.offset(7), Vec3::new(1.0, 0.0, 0.0));
        s.decay(Smoother::HALF_LIFE);
        assert!((s.offset(7).x - 0.5).abs() < 1.0e-4, "offset should halve after one half-life");
        for _ in 0..120 {
            s.decay(1.0 / 60.0);
        }
        assert_eq!(s.offset(7), Vec3::ZERO, "offset should eventually decay completely");
    }

    #[test]
    fn corrections_accumulate_and_large_jumps_snap() {
        let mut s = Smoother::default();
        s.correct(1, Vec3::new(0.5, 0.0, 0.0), Vec3::ZERO);
        s.correct(1, Vec3::new(0.0, 0.25, 0.0), Vec3::ZERO);
        assert_eq!(s.offset(1), Vec3::new(0.5, 0.25, 0.0));
        // Large jumps such as respawns are not smoothed; the accumulated offset is dropped too.
        s.correct(1, Vec3::new(10.0, 0.0, 0.0), Vec3::ZERO);
        assert_eq!(s.offset(1), Vec3::ZERO);
        // Offsets of bodies that no longer exist are cleared.
        s.correct(2, Vec3::new(0.2, 0.0, 0.0), Vec3::ZERO);
        s.retain(|id| id != 2);
        assert_eq!(s.offset(2), Vec3::ZERO);
    }

    #[test]
    fn turn_correction_slides_instead_of_snapping() {
        let mut s = Smoother::default();
        let shown = Quat::from_rotation_y(0.8);
        let corrected = Quat::from_rotation_y(0.2);
        s.correct_turn(3, shown, corrected);
        // The drawn rotation does not change at the moment of correction.
        assert!((s.turn(3) * corrected).angle_between(shown) < 1.0e-4);
        s.decay(Smoother::HALF_LIFE);
        let half = (s.turn(3) * corrected).angle_between(corrected);
        assert!((half - 0.3).abs() < 1.0e-3, "angle difference should halve after one half-life: {half}");
        for _ in 0..120 {
            s.decay(1.0 / 60.0);
        }
        assert_eq!(s.turn(3), Quat::IDENTITY, "rotation offset should eventually decay completely");
        // Large rotation differences are not smoothed.
        s.correct_turn(3, Quat::from_rotation_y(3.0), Quat::IDENTITY);
        assert_eq!(s.turn(3), Quat::IDENTITY);
    }
}
