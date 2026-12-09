//! Test fixture: balls (players) and crates on a floating platform.
//!
//! A small deterministic game ruleset that exercises physics, raycasts, RNG and entity
//! spawn/despawn, used by the workspace's tests. It is not part of the public library.
//!
//! Players roll, jump and dash; a player who falls off the platform returns to its spawn
//! point, a fallen crate is removed, and new crates drop from the sky at fixed intervals.

use bytemuck::{Pod, Zeroable};
use sim_core::{Game, SessionConfig, World};
use sim_frame::{Entity, LayoutBuilder};
use sim_math::Vec3;
use sim_physics::level::Level;
use sim_physics::rapier::{ColliderBuilder, RigidBodyBuilder, Vector};
use sim_physics::BodyRef;

pub const BTN_JUMP: u8 = 1;
pub const BTN_DASH: u8 = 2;

/// Static collision shapes. Exported from a Godot scene with `tools/godot/export_colliders.gd`
/// and embedded in the build.
pub const LEVEL: &str = include_str!("../level/arena.level");

const FALL_Y: f32 = -8.0;
const MOVE_ACCEL: f32 = 0.45;
const JUMP_SPEED: f32 = 6.0;
const DASH_SPEED: f32 = 9.0;
const JUMP_COOLDOWN: u16 = 12;
const DASH_COOLDOWN: u16 = 90;
const CRATE_INTERVAL: u32 = 240;
const MAX_CRATES: u32 = 16;
const INITIAL_CRATES: u32 = 10;

/// One player's input for one tick (4 bytes).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
#[repr(C)]
pub struct Input {
    pub move_x: i8,
    pub move_z: i8,
    pub buttons: u8,
    pub _pad: u8,
}

/// Clamps an input received from the network: axes to -127..127 (-128 would lengthen diagonal
/// movement), only defined button bits, zero padding. Returns `true` if nothing had to change.
pub fn sanitize(input: &mut Input, buttons: u8) -> bool {
    let clean = Input {
        move_x: input.move_x.max(-127),
        move_z: input.move_z.max(-127),
        buttons: input.buttons & buttons,
        _pad: 0,
    };
    let ok = clean == *input;
    *input = clean;
    ok
}

#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct Player {
    pub slot: u32,
    pub body: BodyRef,
    pub jump_cd: u16,
    pub dash_cd: u16,
    pub falls: u32,
}

#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct Crate {
    pub body: BodyRef,
}

#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub struct Match {
    pub crates_spawned: u32,
    pub crates_lost: u32,
}

pub struct Arena;

fn spawn_point(slot: u32) -> Vector {
    Vector::new(-6.0 + (slot % 4) as f32 * 4.0, 1.0, -6.0 + (slot / 4) as f32 * 4.0)
}

fn spawn_crate(world: &mut World, pos: Vector) {
    let Some(e) = world.frame.spawn() else { return };
    let body = world.physics.insert(
        RigidBodyBuilder::dynamic().translation(pos),
        ColliderBuilder::cuboid(0.5, 0.5, 0.5).friction(0.6),
    );
    world.frame.insert(e, Crate { body });
    world.frame.res_mut::<Match>().crates_spawned += 1;
}

impl Game for Arena {
    type Input = Input;

    const NAME: &'static str = "arena";
    const TICK_HZ: u32 = 60;
    const MAX_ENTITIES: u32 = 256;
    const CONTENT: &'static [u8] = LEVEL.as_bytes();

    fn sanitize_input(input: &mut Input) -> bool {
        sanitize(input, BTN_JUMP | BTN_DASH)
    }

    /// When time is up: fewer falls is better.
    fn outcome(world: &World, time_up: bool) -> Option<Vec<i64>> {
        if !time_up {
            return None;
        }
        let mut players: Vec<(u32, u32)> = world.frame.iter::<Player>().map(|(_, p)| (p.slot, p.falls)).collect();
        players.sort_unstable();
        Some(players.into_iter().map(|(_, falls)| -(falls as i64)).collect())
    }

    fn register(layout: &mut LayoutBuilder) {
        layout.component::<Player>("Player").component::<Crate>("Crate").resource::<Match>("Match");
    }

    fn init(world: &mut World, config: &SessionConfig) {
        Level::parse(LEVEL).expect("embedded level file is corrupt").insert_into(&mut world.physics);
        for slot in 0..config.players as u32 {
            let e = world.frame.spawn().expect("no room for player");
            let body = world.physics.insert(
                RigidBodyBuilder::dynamic()
                    .translation(spawn_point(slot))
                    .linear_damping(0.9)
                    .can_sleep(false),
                ColliderBuilder::ball(0.5).restitution(0.3).friction(0.8),
            );
            world.frame.insert(e, Player { slot, body, jump_cd: 0, dash_cd: 0, falls: 0 });
        }
        for _ in 0..INITIAL_CRATES {
            let rng = world.frame.rng();
            let pos = Vector::new(rng.range_f32(-9.0, 9.0), 0.5, rng.range_f32(-9.0, 9.0));
            spawn_crate(world, pos);
        }
    }

    fn pre_physics(world: &mut World, inputs: &[Input]) {
        let mut players: Vec<(Entity, Player)> = Vec::with_capacity(inputs.len());
        players.extend(world.frame.iter::<Player>().map(|(e, p)| (e, *p)));

        for (e, mut p) in players {
            let input = inputs[p.slot as usize];
            let mut dir = Vec3::new(input.move_x as f32 / 127.0, 0.0, input.move_z as f32 / 127.0);
            let len = dir.length();
            if len > 1.0 {
                dir /= len;
            }

            let grounded = {
                let pos = world.physics.body(p.body).map(|b| b.translation());
                pos.is_some_and(|pos| world.physics.ray_down(pos, 0.62, p.body).is_some())
            };

            if let Some(body) = world.physics.body_mut(p.body) {
                let mut v = body.linvel();
                v.x += dir.x * MOVE_ACCEL;
                v.z += dir.z * MOVE_ACCEL;
                if input.buttons & BTN_JUMP != 0 && grounded && p.jump_cd == 0 {
                    v.y = JUMP_SPEED;
                    p.jump_cd = JUMP_COOLDOWN;
                }
                if input.buttons & BTN_DASH != 0 && p.dash_cd == 0 && len > 0.1 {
                    let n = dir / len.max(1.0e-6);
                    v.x += n.x * DASH_SPEED;
                    v.z += n.z * DASH_SPEED;
                    p.dash_cd = DASH_COOLDOWN;
                }
                body.set_linvel(v, true);
            }
            p.jump_cd = p.jump_cd.saturating_sub(1);
            p.dash_cd = p.dash_cd.saturating_sub(1);
            world.frame.insert(e, p);
        }

        let tick = world.frame.tick();
        if tick > 0 && tick % CRATE_INTERVAL == 0 && world.frame.count::<Crate>() < MAX_CRATES {
            let rng = world.frame.rng();
            let pos = Vector::new(rng.range_f32(-8.0, 8.0), 7.0, rng.range_f32(-8.0, 8.0));
            spawn_crate(world, pos);
        }
    }

    fn post_physics(world: &mut World) {
        let mut ids = Vec::new();

        world.frame.collect::<Player>(&mut ids);
        for e in &ids {
            let mut p = *world.frame.get::<Player>(*e).unwrap();
            let Some(body) = world.physics.body_mut(p.body) else { continue };
            if body.translation().y < FALL_Y {
                body.set_translation(spawn_point(p.slot), true);
                body.set_linvel(Vector::new(0.0, 0.0, 0.0), true);
                body.set_angvel(Vector::new(0.0, 0.0, 0.0), true);
                p.falls += 1;
                world.frame.insert(*e, p);
            }
        }

        world.frame.collect::<Crate>(&mut ids);
        for e in &ids {
            let c = *world.frame.get::<Crate>(*e).unwrap();
            let fell = world.physics.body(c.body).is_none_or(|b| b.translation().y < FALL_Y);
            if fell {
                world.physics.remove(c.body);
                world.frame.despawn(*e);
                world.frame.res_mut::<Match>().crates_lost += 1;
            }
        }
    }
}

/// Scripted input for tests and tools, generated purely with integer arithmetic.
pub fn bot_input(seed: u32, slot: u32, tick: u32) -> Input {
    fn mix(mut x: u32) -> u32 {
        x ^= x >> 16;
        x = x.wrapping_mul(0x7feb_352d);
        x ^= x >> 15;
        x = x.wrapping_mul(0x846c_a68b);
        x ^ (x >> 16)
    }
    // Direction changes every 16 ticks; buttons are evaluated independently each tick.
    let phase = mix(seed ^ slot.wrapping_mul(0x9e37_79b9) ^ (tick / 16).wrapping_mul(0x85eb_ca6b));
    let per_tick = mix(phase ^ tick);
    let mut buttons = 0;
    if per_tick % 23 == 0 {
        buttons |= BTN_JUMP;
    }
    if per_tick % 61 == 0 {
        buttons |= BTN_DASH;
    }
    Input {
        move_x: ((phase & 0xff) as i32 - 128).clamp(-127, 127) as i8,
        move_z: (((phase >> 8) & 0xff) as i32 - 128).clamp(-127, 127) as i8,
        buttons,
        _pad: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sim_core::Sim;
    use xxhash_rust::xxh3::Xxh3;

    const PLAYERS: u8 = 4;
    const TICKS: u32 = 1500;
    const CFG: SessionConfig = SessionConfig { seed: 0xA4E7A, players: PLAYERS };

    /// Hash chain of a scripted 4-player, 1500-tick match (generated on x86-64).
    /// If this test passes on another target, that target produces a bit-identical simulation.
    const GOLDEN: u128 = 0xc363952b8dbe6a5565ef0a6445d7e606;

    fn inputs(tick: u32) -> Vec<Input> {
        (0..PLAYERS as u32).map(|s| bot_input(7, s, tick)).collect()
    }

    fn chain(sim: &mut Sim<Arena>, ticks: u32, h: &mut Xxh3) {
        for _ in 0..ticks {
            let i = inputs(sim.tick());
            sim.step(&i);
            h.update(&sim.hash().to_le_bytes());
        }
    }

    fn full_run() -> (u128, Sim<Arena>) {
        let mut sim = Sim::<Arena>::new(CFG);
        let mut h = Xxh3::new();
        chain(&mut sim, TICKS, &mut h);
        (h.digest128(), sim)
    }

    #[test]
    fn golden_hash_chain() {
        let (d, sim) = full_run();
        // The scenario must actually do something; otherwise the test is meaningless.
        let m = *sim.world.frame.res::<Match>();
        let falls: u32 = sim.world.frame.iter::<Player>().map(|(_, p)| p.falls).sum();
        assert!(m.crates_spawned > INITIAL_CRATES, "no crate spawned");
        assert!(m.crates_lost > 0 || falls > 0, "nothing fell: {m:?} falls={falls}");
        assert_eq!(d, GOLDEN, "arena hash chain changed: {d:#034x}");
    }

    #[test]
    fn save_load_matches_uninterrupted_run() {
        let (expected, _) = full_run();
        let mut sim = Sim::<Arena>::new(CFG);
        let mut h = Xxh3::new();
        chain(&mut sim, 700, &mut h);
        let snap = sim.save();
        assert_eq!(snap.hash(), sim.hash());
        let mut scratch = h.clone();
        chain(&mut sim, 300, &mut scratch); // future to be discarded
        sim.load(&snap);
        assert_eq!(sim.tick(), 700);
        chain(&mut sim, TICKS - 700, &mut h);
        assert_eq!(h.digest128(), expected);
    }

    #[test]
    fn rollback_every_tick_matches() {
        // Rolling back 5 ticks and resimulating on every tick must not change the result.
        let mut reference = Sim::<Arena>::new(CFG);
        let mut sim = Sim::<Arena>::new(CFG);
        let mut ring = std::collections::VecDeque::new();
        for _ in 0..400 {
            let i = inputs(reference.tick());
            reference.step(&i);

            ring.push_back(sim.save());
            if ring.len() > 6 {
                ring.pop_front();
            }
            let i = inputs(sim.tick());
            sim.step(&i);
            let target = sim.tick();
            sim.load(&ring[0]);
            while sim.tick() < target {
                let i = inputs(sim.tick());
                sim.step(&i);
            }
            assert_eq!(sim.hash(), reference.hash(), "tick {target}");
        }
    }

    #[test]
    fn encode_decode_matches() {
        let (expected, _) = full_run();
        let mut sim = Sim::<Arena>::new(CFG);
        let mut h = Xxh3::new();
        chain(&mut sim, 900, &mut h);
        let bytes = sim.encode();
        let mut other = Sim::<Arena>::decode(CFG, &bytes).expect("decode");
        assert_eq!(other.hash(), sim.hash());
        chain(&mut other, TICKS - 900, &mut h);
        assert_eq!(h.digest128(), expected);

        assert!(Sim::<Arena>::decode(CFG, &bytes[..bytes.len() / 2]).is_err());
        assert!(Sim::<Arena>::decode(CFG, &[]).is_err());
    }

    #[test]
    fn different_inputs_diverge() {
        let mut a = Sim::<Arena>::new(CFG);
        let mut b = Sim::<Arena>::new(CFG);
        for _ in 0..60 {
            let mut i = inputs(a.tick());
            a.step(&i);
            i[2].move_x = i[2].move_x.wrapping_add(50);
            b.step(&i);
        }
        assert_ne!(a.hash(), b.hash());
    }
}
