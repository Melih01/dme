//! Physics engine boundary.
//!
//! The engine's types (Rapier 3D, `enhanced-determinism`) are exposed to game code through
//! the `rapier` module, but the rest of the simulation uses only the narrow surface here:
//! step, save, restore, hash, serialize. If the engine changes, this is the place to change.
//!
//! Measured: after save/restore and serialization the simulation stays bit-identical to an
//! uninterrupted run; x86-64, x86 and wasm32 produce the same hash chain.

use bytemuck::{Pod, Zeroable};
use rapier3d::prelude::*;
use xxhash_rust::xxh3::Xxh3;

pub mod level;

/// Rapier types that game code may use directly.
pub mod rapier {
    pub use rapier3d::prelude::*;
}

/// A rigid body handle that can be stored in the Frame (POD).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Pod, Zeroable)]
#[repr(C)]
pub struct BodyRef {
    index: u32,
    generation: u32,
}

impl BodyRef {
    pub const NONE: BodyRef = BodyRef { index: u32::MAX, generation: u32::MAX };

    pub fn handle(self) -> RigidBodyHandle {
        RigidBodyHandle::from_raw_parts(self.index, self.generation)
    }
}

impl From<RigidBodyHandle> for BodyRef {
    fn from(h: RigidBodyHandle) -> Self {
        let (index, generation) = h.into_raw_parts();
        BodyRef { index, generation }
    }
}

/// A joint handle that can be stored in the Frame (POD).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Pod, Zeroable)]
#[repr(C)]
pub struct JointRef {
    index: u32,
    generation: u32,
}

impl JointRef {
    pub fn handle(self) -> ImpulseJointHandle {
        ImpulseJointHandle::from_raw_parts(self.index, self.generation)
    }
}

impl From<ImpulseJointHandle> for JointRef {
    fn from(h: ImpulseJointHandle) -> Self {
        let (index, generation) = h.into_raw_parts();
        JointRef { index, generation }
    }
}

/// Event reporting that contact between two bodies started or stopped. Ordered so that
/// `a <= b`; a step's events are returned sorted too, so the order game code sees does not
/// depend on the engine's internal order.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Contact {
    pub a: BodyRef,
    pub b: BodyRef,
    pub started: bool,
}

/// Result of a kinematic character move.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CharacterMove {
    /// The displacement actually applied after accounting for obstacles.
    pub translation: Vector,
    pub grounded: bool,
}

struct Collector(std::sync::Mutex<Vec<Contact>>);

impl EventHandler for Collector {
    fn handle_collision_event(
        &self,
        _bodies: &RigidBodySet,
        colliders: &ColliderSet,
        event: CollisionEvent,
        _pair: Option<&ContactPair>,
    ) {
        let (h1, h2, started) = match event {
            CollisionEvent::Started(a, b, _) => (a, b, true),
            CollisionEvent::Stopped(a, b, _) => (a, b, false),
        };
        let parent = |h: ColliderHandle| colliders.get(h).and_then(|c| c.parent()).map(BodyRef::from);
        if let (Some(a), Some(b)) = (parent(h1), parent(h2)) {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            self.0.lock().unwrap().push(Contact { a, b, started });
        }
    }

    fn handle_contact_force_event(&self, _: Real, _: &RigidBodySet, _: &ColliderSet, _: &ContactPair, _: Real) {}

    fn handle_soft_body_tear_event(&self, _: &SoftBodySet, _: &SoftBodyTearEvent) {}
}

#[derive(Debug)]
pub struct DecodeError;

pub struct Physics {
    pub world: PhysicsWorld,
}

/// In-memory copy of the physics state; kept in the rollback ring.
#[derive(Clone)]
pub struct PhysicsSnapshot {
    islands: IslandManager,
    broad_phase: BroadPhaseBvh,
    narrow_phase: NarrowPhase,
    bodies: RigidBodySet,
    colliders: ColliderSet,
    impulse_joints: ImpulseJointSet,
    multibody_joints: MultibodyJointSet,
    ccd_solver: CCDSolver,
}

impl Physics {
    pub fn new(dt: f32) -> Self {
        let mut world = PhysicsWorld::new();
        world.gravity = Vector::new(0.0, -9.81, 0.0);
        world.integration_parameters.dt = dt;
        Physics { world }
    }

    pub fn step(&mut self) {
        self.world.step();
    }

    /// Steps and writes the contacts that started/stopped in this step into `out`, sorted.
    /// Only colliders with `ActiveEvents::COLLISION_EVENTS` enabled produce events.
    pub fn step_collect(&mut self, out: &mut Vec<Contact>) {
        let collector = Collector(std::sync::Mutex::new(std::mem::take(out)));
        collector.0.lock().unwrap().clear();
        self.world.step_with_events(&(), &collector);
        *out = collector.0.into_inner().unwrap();
        out.sort_unstable();
    }

    /// Fixes two bodies relative to each other. Anchors are in the bodies' local space.
    pub fn joint_fixed(&mut self, a: BodyRef, b: BodyRef, anchor_a: Vector, anchor_b: Vector) -> JointRef {
        let joint = FixedJointBuilder::new().local_anchor1(anchor_a).local_anchor2(anchor_b);
        self.world.insert_impulse_joint(a.handle(), b.handle(), joint).into()
    }

    /// Hinge: allows rotation around `axis`; `limits` is the angle limit in radians.
    pub fn joint_revolute(
        &mut self,
        a: BodyRef,
        b: BodyRef,
        axis: Vector,
        anchor_a: Vector,
        anchor_b: Vector,
        limits: Option<[f32; 2]>,
    ) -> JointRef {
        let mut joint = RevoluteJointBuilder::new(axis).local_anchor1(anchor_a).local_anchor2(anchor_b);
        if let Some(l) = limits {
            joint = joint.limits(l);
        }
        self.world.insert_impulse_joint(a.handle(), b.handle(), joint).into()
    }

    /// Ball joint: allows rotation in every direction around the anchor.
    pub fn joint_spherical(&mut self, a: BodyRef, b: BodyRef, anchor_a: Vector, anchor_b: Vector) -> JointRef {
        let joint = SphericalJointBuilder::new().local_anchor1(anchor_a).local_anchor2(anchor_b);
        self.world.insert_impulse_joint(a.handle(), b.handle(), joint).into()
    }

    pub fn remove_joint(&mut self, j: JointRef) -> bool {
        self.world.remove_impulse_joint(j.handle()).is_some()
    }

    /// Moves a kinematic body, colliding with obstacles and accounting for slopes.
    /// The body's first collider is used as the character shape.
    ///
    /// Stopping at walls and stepping over low ledges are tested. The engine's automatic step
    /// climbing is enabled, but it was observed not to work with a capsule on a 20 cm step;
    /// its tuning is not yet verified.
    pub fn move_character(&mut self, body: BodyRef, desired: Vector) -> Option<CharacterMove> {
        let h = body.handle();
        let rb = self.world.bodies.get(h)?;
        let collider = self.world.colliders.get(*rb.colliders().first()?)?;
        let pose = *rb.position();
        use rapier3d::control::{CharacterAutostep, CharacterLength, KinematicCharacterController};
        // Step climbing and snap-to-ground enabled; other settings are the engine defaults.
        let controller = KinematicCharacterController {
            autostep: Some(CharacterAutostep::default()),
            snap_to_ground: Some(CharacterLength::Relative(0.2)),
            ..KinematicCharacterController::default()
        };
        let dt = self.world.integration_parameters.dt;
        let moved = {
            let queries = self.world.query_pipeline_with_filter(QueryFilter::default().exclude_rigid_body(h));
            controller.move_shape(dt, &queries, collider.shape(), &pose, desired, |_| {})
        };
        let target = pose.translation + moved.translation;
        self.world.bodies.get_mut(h)?.set_next_kinematic_translation(target);
        Some(CharacterMove { translation: moved.translation, grounded: moved.grounded })
    }

    pub fn body(&self, r: BodyRef) -> Option<&RigidBody> {
        self.world.bodies.get(r.handle())
    }

    pub fn body_mut(&mut self, r: BodyRef) -> Option<&mut RigidBody> {
        self.world.bodies.get_mut(r.handle())
    }

    pub fn insert(&mut self, body: impl Into<RigidBody>, collider: impl Into<Collider>) -> BodyRef {
        self.world.insert(body, collider).0.into()
    }

    pub fn remove(&mut self, r: BodyRef) -> bool {
        self.world.remove_body(r.handle()).is_some()
    }

    /// Casts a ray downward; returns the distance to the first hit. The `exclude` body is ignored.
    pub fn ray_down(&self, origin: Vector, max_dist: f32, exclude: BodyRef) -> Option<f32> {
        let ray = Ray::new(origin, Vector::new(0.0, -1.0, 0.0));
        let filter = QueryFilter::default().exclude_rigid_body(exclude.handle());
        self.world.cast_ray(&ray, max_dist, true, filter).map(|(_, toi)| toi)
    }

    /// Casts a ray along `dir` (a unit vector) against fixed bodies only and returns the distance
    /// to the first hit. For queries where moving bodies are handled separately, such as
    /// hitscan bullets tested against level geometry first and player hit spheres afterwards.
    pub fn ray_static(&self, origin: Vector, dir: Vector, max_dist: f32) -> Option<f32> {
        let ray = Ray::new(origin, dir);
        self.world.cast_ray(&ray, max_dist, true, QueryFilter::only_fixed()).map(|(_, toi)| toi)
    }

    pub fn save(&self) -> PhysicsSnapshot {
        let w = &self.world;
        PhysicsSnapshot {
            islands: w.islands.clone(),
            broad_phase: w.broad_phase.clone(),
            narrow_phase: w.narrow_phase.clone(),
            bodies: w.bodies.clone(),
            colliders: w.colliders.clone(),
            impulse_joints: w.impulse_joints.clone(),
            multibody_joints: w.multibody_joints.clone(),
            ccd_solver: w.ccd_solver.clone(),
        }
    }

    pub fn restore(&mut self, s: &PhysicsSnapshot) {
        let w = &mut self.world;
        w.islands.clone_from(&s.islands);
        w.broad_phase.clone_from(&s.broad_phase);
        w.narrow_phase.clone_from(&s.narrow_phase);
        w.bodies.clone_from(&s.bodies);
        w.colliders.clone_from(&s.colliders);
        w.impulse_joints.clone_from(&s.impulse_joints);
        w.multibody_joints.clone_from(&s.multibody_joints);
        w.ccd_solver.clone_from(&s.ccd_solver);
    }

    pub fn hash_into(&self, h: &mut Xxh3) {
        hash_bodies(&self.world.bodies, h);
        h.update(&(self.world.impulse_joints.len() as u32).to_le_bytes());
    }

    /// Serializes the whole physics world into bytes that can be sent over the network (resync,
    /// late join). Rollback uses `save`; this path is slower.
    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(&self.world).expect("failed to serialize physics world")
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, DecodeError> {
        postcard::from_bytes(bytes).map(|world| Physics { world }).map_err(|_| DecodeError)
    }
}

impl PhysicsSnapshot {
    pub fn hash_into(&self, h: &mut Xxh3) {
        hash_bodies(&self.bodies, h);
        h.update(&(self.impulse_joints.len() as u32).to_le_bytes());
    }
}

/// Feeds the bodies' motion state into the hash in handle order (platform-independent).
fn hash_bodies(bodies: &RigidBodySet, h: &mut Xxh3) {
    h.update(&(bodies.len() as u32).to_le_bytes());
    for (handle, rb) in bodies.iter() {
        let (i, g) = handle.into_raw_parts();
        h.update(&i.to_le_bytes());
        h.update(&g.to_le_bytes());
        let t = rb.translation();
        let r = rb.rotation();
        let lv = rb.linvel();
        let av = rb.angvel();
        for f in [t.x, t.y, t.z, r.x, r.y, r.z, r.w, lv.x, lv.y, lv.z, av.x, av.y, av.z] {
            h.update(&f.to_bits().to_le_bytes());
        }
        h.update(&[rb.is_sleeping() as u8]);
    }
}
