//! Level collider file: static collision shapes exported from an editor.
//!
//! The format is line-based plain text; on the Godot side `tools/godot/export_colliders.gd`
//! produces it:
//!
//! ```text
//! level 1
//! box     px py pz  qx qy qz qw  hx hy hz
//! sphere  px py pz  qx qy qz qw  r
//! capsule px py pz  qx qy qz qw  half_height r
//! convex  px py pz  qx qy qz qw  N          followed by N lines:  p x y z
//! mesh    px py pz  qx qy qz qw  N          followed by N lines:  tri x1 y1 z1 x2 y2 z2 x3 y3 z3
//! ```
//!
//! Lines starting with `#` and blank lines are skipped. The capsule's axis is local Y and
//! `half_height` is half the distance between the centers of its hemispheres. `convex` is the
//! convex hull of the given points. `mesh` is a triangle mesh that may be concave (static
//! geometry only); vertices with identical coordinates are merged. Points are in the shape's
//! local space.
//!
//! Numbers are read with Rust's `f32` parser, which rounds correctly and is platform-independent,
//! so the same file yields the same bits on every target. Shapes are inserted in file order;
//! the order is part of the simulation.

use crate::{BodyRef, Physics};
use rapier3d::prelude::*;
use std::collections::BTreeMap;

pub const LEVEL_VERSION: u32 = 1;
/// Upper bound on the number of points or triangles in a single shape (guards against corrupt files).
pub const MAX_ELEMENTS: usize = 1 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Box { half: [f32; 3] },
    Sphere { radius: f32 },
    Capsule { half_height: f32, radius: f32 },
    /// Convex hull of the points.
    Convex { points: Vec<[f32; 3]> },
    /// Triangle mesh: merged vertices and vertex indices.
    Mesh { vertices: Vec<[f32; 3]>, triangles: Vec<[u32; 3]> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct LevelCollider {
    pub position: [f32; 3],
    /// Unit quaternion (x, y, z, w).
    pub rotation: [f32; 4],
    pub shape: Shape,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Level {
    pub colliders: Vec<LevelCollider>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelError {
    /// 1-based line number.
    pub line: usize,
    pub message: &'static str,
}

impl core::fmt::Display for LevelError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "level file line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for LevelError {}

/// Reads a line's numbers; expects exactly `out.len()` numbers.
fn numbers<'a>(words: impl Iterator<Item = &'a str>, out: &mut [f32], line: usize) -> Result<(), LevelError> {
    let err = |message| LevelError { line, message };
    let mut count = 0;
    for w in words {
        if count == out.len() {
            return Err(err("too many numbers"));
        }
        let v: f32 = w.parse().map_err(|_| err("could not parse number"))?;
        if !v.is_finite() {
            return Err(err("non-finite number"));
        }
        out[count] = v;
        count += 1;
    }
    if count != out.len() {
        return Err(err("number count does not match shape"));
    }
    Ok(())
}

fn vector(p: [f32; 3]) -> Vector {
    Vector::new(p[0], p[1], p[2])
}

/// Converts the shape into a physics engine collider; `None` if the geometry is unusable.
fn collider(shape: &Shape) -> Option<ColliderBuilder> {
    match shape {
        Shape::Box { half } => Some(ColliderBuilder::cuboid(half[0], half[1], half[2])),
        Shape::Sphere { radius } => Some(ColliderBuilder::ball(*radius)),
        Shape::Capsule { half_height, radius } => Some(ColliderBuilder::capsule_y(*half_height, *radius)),
        Shape::Convex { points } => {
            let points: Vec<Vector> = points.iter().copied().map(vector).collect();
            ColliderBuilder::convex_hull(&points)
        }
        Shape::Mesh { vertices, triangles } => {
            // Internal edge fix: shared edges of adjacent triangles produce no collision normals;
            // otherwise bodies sliding or rolling over a flat mesh snag on triangle boundaries.
            ColliderBuilder::trimesh_with_flags(
                vertices.iter().copied().map(vector).collect(),
                triangles.clone(),
                TriMeshFlags::FIX_INTERNAL_EDGES,
            )
            .ok()
        }
    }
}

impl Level {
    pub fn parse(text: &str) -> Result<Level, LevelError> {
        // Meaningful lines (not comments or blank), with their original line numbers.
        let lines: Vec<(usize, &str)> = text
            .lines()
            .enumerate()
            .map(|(i, raw)| (i + 1, raw.trim()))
            .filter(|(_, raw)| !raw.is_empty() && !raw.starts_with('#'))
            .collect();
        let header_error = LevelError { line: lines.first().map_or(1, |l| l.0), message: "header must be `level 1`" };
        let Some((_, first)) = lines.first() else { return Err(header_error) };
        let mut words = first.split_ascii_whitespace();
        if words.next() != Some("level") || words.next().and_then(|w| w.parse::<u32>().ok()) != Some(LEVEL_VERSION) {
            return Err(header_error);
        }

        let mut colliders = Vec::new();
        let mut at = 1;
        while at < lines.len() {
            let (line, raw) = lines[at];
            at += 1;
            let err = |message| LevelError { line, message };
            let mut words = raw.split_ascii_whitespace();
            let kind = words.next().unwrap_or("");
            let extra = match kind {
                "box" => 3,
                "sphere" | "convex" | "mesh" => 1,
                "capsule" => 2,
                _ => return Err(err("unknown shape")),
            };
            let mut n = [0.0f32; 10];
            numbers(words, &mut n[..7 + extra], line)?;
            let q = [n[3], n[4], n[5], n[6]];
            let len2 = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
            if !(0.999..=1.001).contains(&len2) {
                return Err(err("rotation is not a unit quaternion"));
            }

            // For `convex` and `mesh`, the header line is followed by N element lines.
            let elements = |prefix: &str, width: usize, at: &mut usize| -> Result<Vec<[f32; 9]>, LevelError> {
                let count = n[7];
                if count < 1.0 || count.fract() != 0.0 || count as usize > MAX_ELEMENTS {
                    return Err(err("invalid element count"));
                }
                let mut out = Vec::with_capacity(count as usize);
                for _ in 0..count as usize {
                    let Some(&(l, raw)) = lines.get(*at) else { return Err(err("missing element lines")) };
                    *at += 1;
                    let mut words = raw.split_ascii_whitespace();
                    if words.next() != Some(prefix) {
                        return Err(LevelError { line: l, message: "expected an element line" });
                    }
                    let mut v = [0.0f32; 9];
                    numbers(words, &mut v[..width], l)?;
                    out.push(v);
                }
                Ok(out)
            };

            let shape = match kind {
                "box" => Shape::Box { half: [n[7], n[8], n[9]] },
                "sphere" => Shape::Sphere { radius: n[7] },
                "capsule" => Shape::Capsule { half_height: n[7], radius: n[8] },
                "convex" => {
                    let points = elements("p", 3, &mut at)?;
                    Shape::Convex { points: points.iter().map(|v| [v[0], v[1], v[2]]).collect() }
                }
                _ => {
                    // Vertices with identical bits are merged into one (in order of first appearance).
                    let mut index: BTreeMap<[u32; 3], u32> = BTreeMap::new();
                    let mut vertices: Vec<[f32; 3]> = Vec::new();
                    let mut triangles = Vec::new();
                    for v in elements("tri", 9, &mut at)? {
                        let mut tri = [0u32; 3];
                        for (k, corner) in tri.iter_mut().enumerate() {
                            let p = [v[k * 3], v[k * 3 + 1], v[k * 3 + 2]];
                            // Zero is added so that -0.0 and 0.0 count as the same vertex.
                            let key = [(p[0] + 0.0).to_bits(), (p[1] + 0.0).to_bits(), (p[2] + 0.0).to_bits()];
                            *corner = *index.entry(key).or_insert_with(|| {
                                vertices.push(p);
                                vertices.len() as u32 - 1
                            });
                        }
                        if tri[0] == tri[1] || tri[1] == tri[2] || tri[0] == tri[2] {
                            return Err(err("degenerate triangle (two identical vertices)"));
                        }
                        triangles.push(tri);
                    }
                    Shape::Mesh { vertices, triangles }
                }
            };
            let positive = match &shape {
                Shape::Box { half } => half.iter().all(|h| *h > 0.0),
                Shape::Sphere { radius } => *radius > 0.0,
                Shape::Capsule { half_height, radius } => *half_height >= 0.0 && *radius > 0.0,
                Shape::Convex { .. } | Shape::Mesh { .. } => true,
            };
            if !positive {
                return Err(err("dimensions must be positive"));
            }
            if collider(&shape).is_none() {
                return Err(err("could not build a collision shape from the geometry"));
            }
            colliders.push(LevelCollider { position: [n[0], n[1], n[2]], rotation: q, shape });
        }
        Ok(Level { colliders })
    }

    /// Inserts all shapes as fixed bodies, in file order.
    pub fn insert_into(&self, physics: &mut Physics) -> Vec<BodyRef> {
        self.colliders
            .iter()
            .map(|c| {
                let pose = Pose::from_parts(
                    vector(c.position),
                    Rotation::from_xyzw(c.rotation[0], c.rotation[1], c.rotation[2], c.rotation[3]),
                );
                // `parse` verified that every shape can be built; if a hand-built `Level` is broken,
                // stopping is better than silently skipping it.
                let collider = collider(&c.shape).expect("could not convert level shape into a collision shape");
                physics.insert(RigidBodyBuilder::fixed().pose(pose), collider)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_shapes() {
        let text = "# comment\nlevel 1\n\nbox 0 -0.5 0  0 0 0 1  12 0.5 12\nsphere 1 2 3 0 0 0 1 0.75\ncapsule -1 1 0 0 0 0.70710677 0.70710677 0.5 0.25\n";
        let level = Level::parse(text).unwrap();
        assert_eq!(level.colliders.len(), 3);
        assert_eq!(level.colliders[0].shape, Shape::Box { half: [12.0, 0.5, 12.0] });
        assert_eq!(level.colliders[0].position, [0.0, -0.5, 0.0]);
        assert_eq!(level.colliders[1].shape, Shape::Sphere { radius: 0.75 });
        assert_eq!(level.colliders[2].shape, Shape::Capsule { half_height: 0.5, radius: 0.25 });

        let mut physics = Physics::new(1.0 / 60.0);
        let bodies = level.insert_into(&mut physics);
        assert_eq!(bodies.len(), 3);
        let b = physics.body(bodies[2]).unwrap();
        assert!(b.is_fixed());
        assert_eq!(b.translation(), Vector::new(-1.0, 1.0, 0.0));
    }

    #[test]
    fn parses_exporter_output() {
        // Actual output of the Godot exporter script (tools/godot/export_colliders.gd).
        let level = Level::parse(include_str!("../testdata/export_test.level")).unwrap();
        assert_eq!(level.colliders.len(), 5);
        assert_eq!(level.colliders[0].position, [10.0, 2.0, -1.0]);
        assert_eq!(level.colliders[0].shape, Shape::Box { half: [1.0, 2.0, 3.0] });
        assert_eq!(level.colliders[2].shape, Shape::Capsule { half_height: 0.5, radius: 0.25 });
        assert!(matches!(&level.colliders[3].shape, Shape::Convex { points } if points.len() == 4));
        assert_eq!(level.colliders[3].position, [0.0, 0.0, 5.0]);
        let Shape::Mesh { vertices, triangles } = &level.colliders[4].shape else { panic!("expected mesh") };
        assert_eq!((vertices.len(), triangles.len()), (4, 2));
        assert_eq!(level.colliders[4].position, [0.0, -2.0, 0.0]);
    }

    #[test]
    fn rejects_bad_input() {
        let line = |text: &str| Level::parse(text).unwrap_err().line;
        assert_eq!(line(""), 1);
        assert_eq!(line("box 0 0 0 0 0 0 1 1 1 1\n"), 1); // no header
        assert_eq!(line("level 2\n"), 1);
        assert_eq!(line("level 1\nbox 0 0 0 0 0 0 1 1 1\n"), 2); // missing number
        assert_eq!(line("level 1\nsphere 0 0 0 0 0 0 1 1 1\n"), 2); // too many numbers
        assert_eq!(line("level 1\n\nmesh 0 0 0\n"), 3);
        assert_eq!(line("level 1\nsphere 0 0 0 0 0 0 2 1\n"), 2); // not a unit quaternion
        assert_eq!(line("level 1\nsphere 0 0 0 0 0 0 1 -1\n"), 2);
        assert_eq!(line("level 1\nsphere 0 0 0 0 0 0 1 nan\n"), 2);
        assert_eq!(line("level 1\nsphere 0 x 0 0 0 0 1 1\n"), 2);
    }

    #[test]
    fn rotated_box_stops_a_falling_ball_like_an_unrotated_one() {
        // A square-based box rotated 90 degrees around Y gives the same floor as an unrotated one.
        let rest = |level: &str| {
            let mut physics = Physics::new(1.0 / 60.0);
            Level::parse(level).unwrap().insert_into(&mut physics);
            let ball = physics.insert(
                RigidBodyBuilder::dynamic().translation(Vector::new(0.0, 3.0, 0.0)),
                ColliderBuilder::ball(0.5),
            );
            for _ in 0..240 {
                physics.step();
            }
            physics.body(ball).unwrap().translation().y
        };
        let flat = rest("level 1\nbox 0 -0.5 0 0 0 0 1 4 0.5 4\n");
        let turned = rest("level 1\nbox 0 -0.5 0 0 0.70710677 0 0.70710677 4 0.5 4\n");
        assert!((flat - 0.5).abs() < 0.02, "ball did not rest on the floor: {flat}");
        assert!((turned - 0.5).abs() < 0.02, "ball did not rest on the rotated floor: {turned}");
    }

    #[test]
    fn parses_convex_and_mesh() {
        let text = "level 1\n\
            convex 0 1 0 0 0 0 1 4\n p 0 0 0\n p 1 0 0\n p 0 1 0\n p 0 0 1\n\
            # square from two triangles: four vertices should be merged\n\
            mesh 0 0 0 0 0 0 1 2\n tri -1 0 -1  -1 0 1  1 0 1\n tri -1 0 -1  1 0 1  1 0 -1\n\
            sphere 0 5 0 0 0 0 1 1\n";
        let level = Level::parse(text).unwrap();
        assert_eq!(level.colliders.len(), 3);
        let Shape::Convex { points } = &level.colliders[0].shape else { panic!("expected convex") };
        assert_eq!(points.len(), 4);
        let Shape::Mesh { vertices, triangles } = &level.colliders[1].shape else { panic!("expected mesh") };
        assert_eq!(vertices.len(), 4, "shared vertices should be merged");
        assert_eq!(triangles, &vec![[0, 1, 2], [0, 2, 3]]);
        assert_eq!(level.colliders[2].shape, Shape::Sphere { radius: 1.0 });

        let line = |text: &str| Level::parse(text).unwrap_err().line;
        assert_eq!(line("level 1\nmesh 0 0 0 0 0 0 1 2\ntri 0 0 0 1 0 0 0 0 1\n"), 2); // missing triangle line
        assert_eq!(line("level 1\nmesh 0 0 0 0 0 0 1 1\ntri 0 0 0 1 0 0\n"), 3); // missing number
        assert_eq!(line("level 1\nmesh 0 0 0 0 0 0 1 1\ntri 0 0 0 0 0 0 1 0 0\n"), 2); // degenerate
        assert_eq!(line("level 1\nmesh 0 0 0 0 0 0 1 0\n"), 2);
        assert_eq!(line("level 1\nmesh 0 0 0 0 0 0 1 1.5\n"), 2);
        assert_eq!(line("level 1\nconvex 0 0 0 0 0 0 1 2\np 0 0 0\nbox 0 0 0 0 0 0 1 1 1 1\n"), 4);
    }

    /// Physics digest after 300 ticks of bodies rolling over a sloped triangle mesh and a convex
    /// wedge (generated on x86-64). If this test passes on another target, triangle mesh and
    /// convex hull collisions are bit-identical on that target too.
    const MESH_GOLDEN: u128 = 0xcf4b81449710939652cfdebcb9218856;

    #[test]
    fn mesh_and_convex_collisions_are_deterministic() {
        let text = "level 1\n\
            box 0 -0.5 0 0 0 0 1 20 0.5 20\n\
            mesh 0 0 0 0 0 0 1 2\n tri -4 0 -2  -4 0 2  0 2 2\n tri -4 0 -2  0 2 2  0 2 -2\n\
            convex 3 0 0 0 0 0 1 6\n p -1 0 -1\n p 1 0 -1\n p -1 0 1\n p 1 0 1\n p -1 1.5 -1\n p -1 1.5 1\n";
        let mut physics = Physics::new(1.0 / 60.0);
        Level::parse(text).unwrap().insert_into(&mut physics);
        let on_mesh = physics.insert(
            RigidBodyBuilder::dynamic().translation(Vector::new(-1.0, 4.0, 0.3)),
            ColliderBuilder::ball(0.4).restitution(0.2),
        );
        let on_wedge = physics.insert(
            RigidBodyBuilder::dynamic().translation(Vector::new(2.6, 4.0, -0.2)),
            ColliderBuilder::cuboid(0.3, 0.3, 0.3),
        );
        for _ in 0..300 {
            physics.step();
        }
        // The scenario must be meaningful: both bodies must have hit the shapes and moved sideways.
        let a = physics.body(on_mesh).unwrap().translation();
        let b = physics.body(on_wedge).unwrap().translation();
        assert!(a.y > 0.0 && a.y < 3.0 && (a.x + 1.0).abs() > 0.5, "ball did not roll off the mesh: {a:?}");
        assert!(b.y > 0.0 && b.y < 3.0 && (b.x - 2.6).abs() > 0.2, "box did not slide off the wedge: {b:?}");

        let mut h = xxhash_rust::xxh3::Xxh3::new();
        physics.hash_into(&mut h);
        let digest = h.digest128();
        assert_eq!(digest, MESH_GOLDEN, "mesh/convex physics digest changed: {digest:#034x}");
    }

    /// Flat grid mesh of `n` x `n` squares (2·n² triangles), `size` meters per side, in the y = 0 plane.
    fn grid_mesh(n: usize, size: f32) -> String {
        let mut text = format!("level 1\nmesh 0 0 0 0 0 0 1 {}\n", 2 * n * n);
        let at = |i: usize| -size / 2.0 + size * i as f32 / n as f32;
        for i in 0..n {
            for k in 0..n {
                let (x0, x1, z0, z1) = (at(i), at(i + 1), at(k), at(k + 1));
                text += &format!("tri {x0} 0 {z0}  {x0} 0 {z1}  {x1} 0 {z1}\n");
                text += &format!("tri {x0} 0 {z0}  {x1} 0 {z1}  {x1} 0 {z0}\n");
            }
        }
        text
    }

    #[test]
    fn box_slides_over_internal_edges() {
        // A frictionless box slides diagonally across a flat grid: it must not snag on triangle
        // boundaries, i.e. it must keep its horizontal velocity and not bounce.
        let mut physics = Physics::new(1.0 / 60.0);
        Level::parse(&grid_mesh(16, 16.0)).unwrap().insert_into(&mut physics);
        let body = physics.insert(
            RigidBodyBuilder::dynamic().translation(Vector::new(-6.0, 0.3, -5.9)).linvel(Vector::new(4.0, 0.0, 3.7)),
            ColliderBuilder::cuboid(0.3, 0.3, 0.3).friction(0.0).friction_combine_rule(CoefficientCombineRule::Min),
        );
        let mut max_height: f32 = 0.0;
        for _ in 0..150 {
            physics.step();
            max_height = max_height.max(physics.body(body).unwrap().translation().y);
        }
        let b = physics.body(body).unwrap();
        let (p, v) = (b.translation(), b.linvel());
        assert!(max_height < 0.32, "box bounced on a triangle edge: {max_height}");
        assert!((v.x - 4.0).abs() < 0.05 && (v.z - 3.7).abs() < 0.05, "box snagged on an edge: {v:?}");
        assert!(p.x > 3.5 && p.z > 3.0, "box did not travel the expected path: {p:?}");
    }

    #[test]
    fn large_mesh_state_size() {
        // Measurement: bytes a large mesh adds to state transfer (join / reconnect).
        // Read with `cargo test -p sim-physics large_mesh -- --nocapture`.
        for n in [8usize, 32, 100] {
            let mut physics = Physics::new(1.0 / 60.0);
            Level::parse(&grid_mesh(n, 100.0)).unwrap().insert_into(&mut physics);
            let bytes = physics.to_bytes().len();
            println!("{} triangles: {} bytes ({} bytes/triangle)", 2 * n * n, bytes, bytes / (2 * n * n));
            assert!(Physics::from_bytes(&physics.to_bytes()).is_ok());
        }
    }
}
