# Writing a game

A game is a type implementing `sim_core::Game`. The engine calls it identically on the server
and on every client, so it must be **deterministic**: same `SessionConfig` + same inputs =
bit-identical state on every platform.

## The `Game` trait

| Item | Required | Purpose |
|---|---|---|
| `type Input` | yes | One player's input for one tick. `Pod + Default + PartialEq`, keep it small (4-8 bytes). |
| `const NAME` | yes | Game id; part of `content_id`, the accounts file name and leaderboard names. |
| `fn register(layout)` | yes | Register every component (`layout.component::<T>("T")`) and resource (`layout.resource::<T>("T")`). |
| `fn init(world, config)` | yes | Build the initial world: level colliders, one entity per player (`config.players`), RNG-driven spawns. |
| `fn pre_physics(world, inputs)` | yes | Apply `inputs[slot]` before the physics step. |
| `fn post_physics(world)` | no | Game rules after the physics step; `world.contacts` holds this step's contacts. |
| `fn sanitize_input(input) -> bool` | no | Clamp values and clear unknown bits of untrusted network input; return `false` if it changed. |
| `fn outcome(world, time_up) -> Option<Vec<i64>>` | no | Per-slot scores when the match is over (higher is better). Drives signed results and Elo. |
| `TICK_HZ` | no | Simulation rate, default 60. |
| `MAX_ENTITIES` | no | Entity capacity, default 1024. |
| `CONTENT` | no | Embedded data that affects the simulation (e.g. a level file). Hashed into `content_id`. |
| `RULES` | no | Rules version. Bump it whenever a change alters simulation results. |

## World API

- `world.frame` (ECS): `spawn()`, `despawn(e)`, `insert(e, component)`, `get::<T>(e)`,
  `get_mut::<T>(e)`, `iter::<T>()`, `res::<T>()`, `res_mut::<T>()`, `rng()` (the only allowed
  randomness).
- `world.physics` (Rapier 3D, re-exported as `sim_core::physics::rapier`): `insert(body, collider)
  -> BodyRef`, `remove`, `body`, `body_mut`, `ray_down`, `move_character`, joints.
- Store `BodyRef`s inside components; never keep Rust references across ticks.

## Determinism rules

1. No `std` float transcendental functions (`sin`, `cos`, `powf`, `exp`, `mul_add`, ...). Use
   `sim_core::math::scalar::*`. Copy `clippy.toml` into your crate and set
   `[workspace.lints.clippy] disallowed_methods = "deny"` so Clippy enforces it.
2. Components and resources are `bytemuck::Pod`: no pointers, `Vec`, `String`, `Box`.
3. Never iterate a `HashMap`/`HashSet`, read the clock, use thread-local or OS randomness, spawn
   threads or do I/O inside `Game` methods.
4. Iterate entities in ECS order (`frame.iter`), which is deterministic.
5. Bump `RULES` when results change, so old clients cannot join new matches.

## Testing determinism

Run two simulations with the same scripted inputs and compare `sim.hash()` every tick; also
`save()` mid-run, continue, `load()` and replay. Pin a golden hash of a long scripted run in a
test: if it passes on x86-64, ARM64 (CI) and your phones, the platforms agree bit for bit.

```rust
let mut a = Sim::<MyGame>::new(SessionConfig { seed: 7, players: 4 });
let mut b = Sim::<MyGame>::new(SessionConfig { seed: 7, players: 4 });
for tick in 0..1200 {
    let inputs: Vec<_> = (0..4).map(|s| bot_input(1, s, tick)).collect();
    a.step(&inputs);
    b.step(&inputs);
    assert_eq!(a.hash(), b.hash());
}
```

## Levels

Author static colliders in a Godot scene, export them with `tools/godot/export_colliders.gd`
(box, sphere, capsule, convex hull, triangle mesh), embed the file with `include_str!`, set
`CONTENT = LEVEL.as_bytes()` and call
`sim_core::physics::level::Level::parse(LEVEL)?.insert_into(&mut world.physics)` in `init`.
