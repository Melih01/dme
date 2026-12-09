# DME: Deterministic Multiplayer Engine

A server-authoritative, deterministic rollback netcode engine for real-time multiplayer games
on PC, Android and iOS, written in Rust.

You write your game rules once as a pure function of `(world, inputs)`. The engine runs the same
simulation bit-for-bit on the server and on every client, predicts locally, rolls back and
re-simulates when the server's confirmed inputs differ, and keeps clients in sync over
encrypted QUIC (or plain UDP for development).

## Features

- **Deterministic simulation**: cross-platform bit-identical float math (`libm`-based), POD ECS
  where a snapshot is a memory copy, deterministic Rapier 3D physics. Verified on x86-64, x86,
  ARM64 (Linux, macOS, Android), wasm32 and the iOS simulator by golden-hash tests.
- **Rollback netcode**: server-authoritative sessions, client-side prediction, rollback and
  re-simulation, input sanitization, desync detection, replays.
- **Networking**: bit-packed protocol, encrypted QUIC transport (TLS 1.3, connection migration),
  signed join tickets, rate limiting, a network simulator for tests.
- **Platform services**: matchmaking lobby, guest accounts, friends, parties/rooms, and an
  optional PostgreSQL backend (accounts, profiles, match history, leaderboards, Elo).
- **Godot 4 integration**: one macro turns your game into a Godot `Node` class with
  interpolation and misprediction smoothing.
- **AI-agent ready**: an MCP server (`dme-mcp`) for Claude Code and Codex that scaffolds game
  projects, serves the engine docs and checks live servers; generated projects deploy to a VPS
  with one command or one prompt.

## Crates

| Crate | Purpose |
|---|---|
| `sim-math` | Deterministic float functions (`sim_math::scalar`), vectors, PCG32 RNG |
| `sim-frame` | Plain-old-data ECS; snapshot = memory copy |
| `sim-physics` | Rapier 3D wrapper: step, save/restore, hash, serialization, level files |
| `sim-core` | The `Game` trait, fixed-tick loop, state hash |
| `sim-rollback` | Server and client sessions, prediction, rollback, replays |
| `sim-net` | Protocol, UDP transport, server/client drivers, join tickets, metrics |
| `sim-quic` | Encrypted QUIC transport |
| `sim-platform` | Identity, matchmaking lobby, social features (friends, rooms) |
| `sim-server` | Ready-made headless server, bot and load-test entry points for any `Game` |
| `sim-backend` | Optional PostgreSQL backend service (`dme-api`) |
| `sim-godot` | Godot 4 bridge (`GodotBinding` trait and `client_class!` macro) |
| `dme-mcp` | MCP server for AI coding agents and the game project template |
| `sim-testkit` | Internal test fixture (not published) |

## Quick start

The fastest way to start is a generated project with rules, server binaries, a Godot
extension, agent files and a deploy script:

```sh
cargo install --git https://github.com/Melih01/dme dme-mcp
dme-mcp new ./space_race space_race
cd space_race && cargo test --release
```

Or let an agent do it (see [Using with Claude Code and Codex](#using-with-claude-code-and-codex)).

## Installation

The crates are not on crates.io yet; depend on them via git:

```toml
[dependencies]
sim-core   = { git = "https://github.com/Melih01/dme" }
sim-server = { git = "https://github.com/Melih01/dme" }   # dedicated server / bots
sim-godot  = { git = "https://github.com/Melih01/dme" }   # Godot client
bytemuck   = { version = "1", features = ["derive"] }
```

`sim-core` re-exports `sim_core::math`, `sim_core::frame` and `sim_core::physics`, so you
usually do not need to depend on those crates directly.

Rust 1.100 or newer is required (`rust-toolchain.toml`).

## Usage

### 1. Write your game

A game is a type implementing `sim_core::Game`. All state lives in the `World` (ECS + physics);
inputs are small `Pod` structs.

```rust
use bytemuck::{Pod, Zeroable};
use sim_core::frame::LayoutBuilder;
use sim_core::physics::rapier::{ColliderBuilder, RigidBodyBuilder, Vector};
use sim_core::physics::BodyRef;
use sim_core::{Game, SessionConfig, World};

/// One player's input for one tick.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
#[repr(C)]
pub struct Input {
    pub move_x: i8,
    pub move_z: i8,
    pub buttons: u8,
    pub _pad: u8,
}

/// A component. Components must be `Pod`: no pointers, `Vec` or `String`.
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct Player {
    pub slot: u32,
    pub body: BodyRef,
}

pub struct MyGame;

impl Game for MyGame {
    type Input = Input;
    const NAME: &'static str = "mygame";

    fn register(layout: &mut LayoutBuilder) {
        layout.component::<Player>("Player");
    }

    fn init(world: &mut World, config: &SessionConfig) {
        world.physics.insert(RigidBodyBuilder::fixed(), ColliderBuilder::cuboid(20.0, 0.5, 20.0));
        for slot in 0..config.players as u32 {
            let e = world.frame.spawn().expect("entity limit reached");
            let body = world.physics.insert(
                RigidBodyBuilder::dynamic().translation(Vector::new(slot as f32 * 2.0, 2.0, 0.0)),
                ColliderBuilder::ball(0.5),
            );
            world.frame.insert(e, Player { slot, body });
        }
    }

    fn pre_physics(world: &mut World, inputs: &[Input]) {
        let players: Vec<Player> = world.frame.iter::<Player>().map(|(_, p)| *p).collect();
        for p in players {
            let input = inputs[p.slot as usize];
            if let Some(body) = world.physics.body_mut(p.body) {
                let force = Vector::new(input.move_x as f32, 0.0, input.move_z as f32) * 0.01;
                body.apply_impulse(force, true);
            }
        }
    }
}
```

Optional `Game` items: `TICK_HZ` (default 60), `MAX_ENTITIES`, `CONTENT` (embedded level data),
`RULES` (bump when rules change), `post_physics`, `sanitize_input`, `outcome` (match result).

### 2. Run it

Offline / in tests, step the simulation directly:

```rust
use sim_core::{SessionConfig, Sim};

let mut sim = Sim::<MyGame>::new(SessionConfig { seed: 1, players: 2 });
sim.step(&[Input::default(), Input::default()]);
println!("tick {} hash {:032x}", sim.tick(), sim.hash());
```

Dedicated server: the binary is one line. Its command-line flags (`--port`, `--players`,
`--quic`, `--identity`, `--lobby`, ...) are documented in the `sim_server::host` module.

```rust
// src/bin/mygame-server.rs
fn main() -> std::io::Result<()> {
    sim_server::host::main::<mygame::MyGame>()
}
```

```sh
cargo run --release --bin mygame-server -- --port 7777 --players 2 --quic --identity srv
```

Headless bots for testing (`sim_server::bot`) and load testing (`sim_server::loadtest`) work the
same way; they take a `fn(seed, slot, tick) -> Input` that scripts the bot's input.

### 3. Connect from Godot 4

Create a `cdylib` crate that depends on `godot` and `sim-godot`, describe how to read input and
what to draw, and generate the Godot class:

```rust
use godot::prelude::*;
use sim_core::math::{Quat, Vec3};
use sim_core::Sim;

struct MyGameBinding;

impl sim_godot::GodotBinding for MyGameBinding {
    type Game = mygame::MyGame;

    fn make_input(move_x: f32, move_z: f32, buttons: u32) -> mygame::Input {
        mygame::Input { move_x: (move_x * 127.0) as i8, move_z: (move_z * 127.0) as i8, buttons: buttons as u8, _pad: 0 }
    }

    fn collect_views(sim: &Sim<mygame::MyGame>, emit: &mut dyn FnMut(u32, u32, Vec3, Quat)) {
        // emit(stable_id, kind, position, rotation) for every body to draw
    }
}

sim_godot::client_class!(MyGameClient, MyGameBinding);

struct Extension;
#[gdextension]
unsafe impl ExtensionLibrary for Extension {}
```

In GDScript, add a `MyGameClient` node, call `start_offline(players, seed)` or
`connect_quic(address, certificate)` / `connect_lobby(...)`, feed input every frame with
`set_input(x, z, buttons)` and read interpolated transforms from `views()`
(9 floats per body: id, kind, position xyz, rotation xyzw).

Static level geometry can be authored in Godot and exported with
[`tools/godot/export_colliders.gd`](tools/godot/export_colliders.gd); load it with
`sim_core::physics::level::Level::parse` and pass it via `Game::CONTENT`.

## Example game

[Skirmish](https://github.com/Melih01/dme-fps) is a complete first-person deathmatch on DME: the
same rules run on the server, in a Godot 4 client and in the browser (WebAssembly + Three.js,
through a WebSocket gateway), with rooms, friends, quick matchmaking and a one-command deploy.

## Using with Claude Code and Codex

1. Install the MCP server and register it once:

   ```sh
   cargo install --git https://github.com/Melih01/dme dme-mcp
   claude mcp add --scope user dme -- dme-mcp
   codex mcp add dme -- dme-mcp
   ```

2. Ask: *"Create a new DME game called space_race in ~/games/space_race where players push each
   other off a platform."*

The `dme` server provides `dme_new_game`, `dme_guide` (engine docs), `dme_server_status` (live
metrics) and `dme_join_ticket`. Generated projects also come with `AGENTS.md` / `CLAUDE.md`,
project MCP config for both agents (`.mcp.json`, `.codex/config.toml`) with the `dme`,
[Context7](https://context7.com) (current rapier, godot-rust, quinn, sqlx docs) and GitHub servers,
and a `deploy` skill. Details: [docs/ai-agents.md](docs/ai-agents.md).

## Deploying

Generated projects deploy to a Debian/Ubuntu server over SSH. The server builds from vendored
sources and needs no access to this repository:

```sh
deploy/deploy.sh --host root@203.0.113.10 --players 4 --with-api --domain api.example.com
```

It installs Rust, builds, sets up hardened systemd services (game server in lobby mode;
with `--with-api` PostgreSQL and `dme-api`; with `--domain` HTTPS via Caddy), health-checks them
and downloads the server certificate clients must embed. Re-running updates in place.

With an agent, one prompt is enough; the project's `deploy` skill runs the tests, the script and
a status check:

```sh
claude -p "Deploy to root@203.0.113.10 with 4 players per match" --allowedTools "Bash,Read,Skill,mcp__dme__dme_server_status"
codex exec --sandbox danger-full-access "Deploy to root@203.0.113.10 with 4 players per match"
```

Prerequisites, options and operations: [docs/deploy.md](docs/deploy.md).

## Documentation

[Game rules](docs/game.md) · [Server, bots, load tests](docs/server.md) ·
[Godot client](docs/godot.md) · [Backend](docs/backend.md) · [Deploy](docs/deploy.md) ·
[AI agents](docs/ai-agents.md)

## Rules for simulation code

Determinism breaks silently, so the simulation (everything reachable from `Game` methods) must:

- Use `sim_math::scalar` instead of `f32::sin`, `powf`, `mul_add`, etc. Clippy denies the `std`
  versions in this workspace (see `clippy.toml`); copy that file into your game crate and
  enable `clippy::disallowed_methods = "deny"` there too.
- Keep components and resources `bytemuck::Pod` (no pointers, `Vec`, `String`).
- Never iterate a `HashMap`, read the clock, use outside randomness (only `Frame::rng`) or do I/O.
- Bump `Game::RULES` whenever a rule change alters simulation results, so old clients cannot join
  new matches.

## Development

```sh
cargo test --release                       # all tests
bash scripts/test-all-targets.sh           # x86-64, x86 and wasm32 targets
bash scripts/test-android-device.sh        # on a USB-connected Android device
cargo clippy --all-targets -- -D clippy::disallowed_methods
```

`sim-godot` is not a default workspace member; build it with `cargo build -p sim-godot`.
