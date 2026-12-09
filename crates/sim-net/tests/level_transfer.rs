//! Measures, with real physics state, that static level geometry is not resent during state
//! transfer: a large triangle mesh + moving bodies.

use sim_net::proto::{compress_state, decompress_state};
use sim_physics::level::Level;
use sim_physics::rapier::{ColliderBuilder, RigidBodyBuilder, Vector};
use sim_physics::Physics;

/// Slightly bumpy `n` x `n` grid mesh (2·n² triangles).
fn grid_level(n: usize, size: f32) -> String {
    let mut text = format!("level 1\nmesh 0 0 0 0 0 0 1 {}\n", 2 * n * n);
    let at = |i: usize| -size / 2.0 + size * i as f32 / n as f32;
    let h = |i: usize, k: usize| ((i * 7 + k * 13) % 5) as f32 * 0.02;
    for i in 0..n {
        for k in 0..n {
            let (x0, x1, z0, z1) = (at(i), at(i + 1), at(k), at(k + 1));
            let (a, b, c, d) = (h(i, k), h(i, k + 1), h(i + 1, k + 1), h(i + 1, k));
            text += &format!("tri {x0} {a} {z0}  {x0} {b} {z1}  {x1} {c} {z1}\n");
            text += &format!("tri {x0} {a} {z0}  {x1} {c} {z1}  {x1} {d} {z0}\n");
        }
    }
    text
}

#[test]
fn large_level_is_not_resent_in_state_transfer() {
    // 20,000-triangle level; the initial state is built identically on both ends.
    let mut physics = Physics::new(1.0 / 60.0);
    Level::parse(&grid_level(100, 100.0)).unwrap().insert_into(&mut physics);
    let mut bodies = Vec::new();
    for i in 0..16 {
        bodies.push(physics.insert(
            RigidBodyBuilder::dynamic().translation(Vector::new(i as f32 * 2.0 - 15.0, 1.0, (i % 4) as f32)),
            ColliderBuilder::ball(0.4),
        ));
    }
    let base = physics.to_bytes();

    // The match progresses: bodies fall and roll, one is removed, new ones are added.
    for _ in 0..240 {
        physics.step();
    }
    physics.remove(bodies[3]);
    for i in 0..4 {
        physics.insert(
            RigidBodyBuilder::dynamic().translation(Vector::new(i as f32, 3.0, -5.0)),
            ColliderBuilder::cuboid(0.3, 0.3, 0.3),
        );
    }
    for _ in 0..60 {
        physics.step();
    }
    let state = physics.to_bytes();

    let plain = compress_state(&[], &state);
    let delta = compress_state(&base, &state);
    println!("raw {} bytes; LZ4 only {} bytes; delta from initial state {} bytes", state.len(), plain.len(), delta.len());
    assert_eq!(decompress_state(&base, &delta).unwrap(), state);
    assert!(delta.len() * 20 < plain.len(), "level is being resent: {} / {}", delta.len(), plain.len());
}
