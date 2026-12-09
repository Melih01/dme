//! Determinism tests for joints, the kinematic character and collision events.

use sim_physics::rapier::{ActiveEvents, ColliderBuilder, RigidBodyBuilder, Vector};
use sim_physics::{BodyRef, Contact, Physics};
use xxhash_rust::xxh3::Xxh3;

struct Scene {
    physics: Physics,
    character: BodyRef,
    chain_joint: sim_physics::JointRef,
    contacts: Vec<Contact>,
    started: u32,
    stopped: u32,
    grounded_ticks: u32,
    tick: u32,
}

fn v(x: f32, y: f32, z: f32) -> Vector {
    Vector::new(x, y, z)
}

fn build() -> Scene {
    let mut p = Physics::new(1.0 / 60.0);
    p.insert(RigidBodyBuilder::fixed().translation(v(0.0, -0.5, 0.0)), ColliderBuilder::cuboid(40.0, 0.5, 40.0));
    // A low ledge (8 cm) the character can step over and a wall it cannot pass.
    p.insert(RigidBodyBuilder::fixed().translation(v(4.0, 0.04, 0.0)), ColliderBuilder::cuboid(0.5, 0.04, 3.0));
    p.insert(RigidBodyBuilder::fixed().translation(v(9.0, 1.5, 0.0)), ColliderBuilder::cuboid(0.5, 1.5, 6.0));

    // A five-link chain hung from the ceiling by a ball joint, links connected by hinges.
    let anchor = p.insert(RigidBodyBuilder::fixed().translation(v(-6.0, 8.0, 0.0)), ColliderBuilder::ball(0.1));
    let mut prev = anchor;
    let mut chain_joint = None;
    for i in 0..5 {
        let link = p.insert(
            RigidBodyBuilder::dynamic().translation(v(-6.0 + 1.0 + i as f32, 8.0, 0.0)),
            ColliderBuilder::cuboid(0.45, 0.1, 0.1).active_events(ActiveEvents::COLLISION_EVENTS),
        );
        let j = if i == 0 {
            p.joint_spherical(prev, link, v(0.0, 0.0, 0.0), v(-0.5, 0.0, 0.0))
        } else {
            p.joint_revolute(prev, link, v(0.0, 0.0, 1.0), v(0.5, 0.0, 0.0), v(-0.5, 0.0, 0.0), Some([-1.2, 1.2]))
        };
        if i == 3 {
            chain_joint = Some(j);
        }
        prev = link;
    }
    // A weight fixed to the end of the chain.
    let weight = p.insert(RigidBodyBuilder::dynamic().translation(v(-0.5, 8.0, 0.0)), ColliderBuilder::ball(0.4));
    p.joint_fixed(prev, weight, v(0.5, 0.0, 0.0), v(-0.45, 0.0, 0.0));

    // Boxes in the chain's swing path (they produce events).
    for i in 0..6 {
        p.insert(
            RigidBodyBuilder::dynamic().translation(v(-6.0 + (i % 3) as f32 * 0.6, 0.5 + (i / 3) as f32, 0.0)),
            ColliderBuilder::cuboid(0.3, 0.5, 0.3).active_events(ActiveEvents::COLLISION_EVENTS),
        );
    }

    let character = p.insert(
        RigidBodyBuilder::kinematic_position_based().translation(v(0.0, 0.9, 0.0)),
        ColliderBuilder::capsule_y(0.5, 0.4),
    );
    Scene {
        physics: p,
        character,
        chain_joint: chain_joint.unwrap(),
        contacts: Vec::new(),
        started: 0,
        stopped: 0,
        grounded_ticks: 0,
        tick: 0,
    }
}

impl Scene {
    fn step(&mut self) {
        // The character first walks in +x (over the ledge, up against the wall), then walks back.
        let dir = if self.tick < 420 { 1.0 } else { -1.0 };
        let m = self.physics.move_character(self.character, v(dir * 0.06, -0.1, 0.0)).unwrap();
        self.grounded_ticks += m.grounded as u32;
        if self.tick == 300 {
            // Break the chain in the middle.
            assert!(self.physics.remove_joint(self.chain_joint));
            assert!(!self.physics.remove_joint(self.chain_joint), "the same joint cannot be removed twice");
        }
        self.physics.step_collect(&mut self.contacts);
        for c in &self.contacts {
            assert!(c.a <= c.b);
            if c.started {
                self.started += 1;
            } else {
                self.stopped += 1;
            }
        }
        assert!(self.contacts.windows(2).all(|w| w[0] <= w[1]), "events are not sorted");
        self.tick += 1;
    }

    fn digest(&self, h: &mut Xxh3) {
        self.physics.hash_into(h);
        h.update(&self.started.to_le_bytes());
        h.update(&self.stopped.to_le_bytes());
        h.update(&self.grounded_ticks.to_le_bytes());
    }
}

fn run(ticks: u32) -> (u128, Scene) {
    let mut s = build();
    let mut h = Xxh3::new();
    for _ in 0..ticks {
        s.step();
        s.digest(&mut h);
    }
    (h.digest128(), s)
}

/// Hash chain generated on x86-64; passing on another target means bit-level equality.
const GOLDEN: u128 = 0x00332ee5d7cdcd2487e1575a12f89bbe;

#[test]
fn joints_character_and_events_are_deterministic() {
    let (a, s) = run(700);
    let (b, _) = run(700);
    assert_eq!(a, b, "two runs with the same input differ");

    // Every feature of the scenario must actually have been exercised.
    let x = s.physics.body(s.character).unwrap().translation().x;
    assert!(s.started > 5, "no contact events produced: {}", s.started);
    assert!(s.stopped > 0, "no contact-stop events produced");
    assert!(s.grounded_ticks > 500, "character was not counted as grounded: {}", s.grounded_ticks);
    assert!(x < 0.0 && x > -9.0, "character did not walk back: x={x}");
    assert_eq!(a, GOLDEN, "hash chain changed: {a:#034x}");
}

#[test]
fn character_is_blocked_by_wall_and_crosses_low_sill() {
    let mut s = build();
    let mut max_x = 0.0f32;
    let mut max_y = 0.0f32;
    for _ in 0..420 {
        s.step();
        let t = s.physics.body(s.character).unwrap().translation();
        max_x = max_x.max(t.x);
        max_y = max_y.max(t.y);
    }
    // The wall's front face is at x=8.5; capsule radius 0.4 → the center cannot pass 8.1.
    assert!(max_x > 7.5 && max_x < 8.2, "wall did not stop the character: {max_x}");
    // It must have risen while crossing the 8 cm ledge (center height on the ground is ~0.9).
    assert!(max_y > 0.96, "character could not step over the ledge: {max_y}");
}

#[test]
fn save_restore_and_serialization_with_joints() {
    let (expected, _) = run(700);
    let mut s = build();
    let mut h = Xxh3::new();
    for _ in 0..350 {
        s.step();
        s.digest(&mut h);
    }
    // Save at a point after the joint broke, advance, restore.
    let snap = s.physics.save();
    let counters = (s.started, s.stopped, s.grounded_ticks, s.tick);
    for _ in 0..100 {
        s.step();
    }
    s.physics.restore(&snap);
    (s.started, s.stopped, s.grounded_ticks, s.tick) = counters;

    // A serialized copy from the same point must follow the same path too.
    let mut copy = Scene {
        physics: Physics::from_bytes(&s.physics.to_bytes()).unwrap(),
        character: s.character,
        chain_joint: s.chain_joint,
        contacts: Vec::new(),
        started: s.started,
        stopped: s.stopped,
        grounded_ticks: s.grounded_ticks,
        tick: s.tick,
    };
    let mut hc = h.clone();
    for _ in 350..700 {
        s.step();
        s.digest(&mut h);
        copy.step();
        copy.digest(&mut hc);
    }
    assert_eq!(h.digest128(), expected, "diverged after restore");
    assert_eq!(hc.digest128(), expected, "serialized copy diverged");
}
