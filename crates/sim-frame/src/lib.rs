//! Flat-memory (POD) game state store.
//!
//! All game state lives in a single `Vec<u64>`, with a fixed layout determined at
//! registration time. Consequences:
//!
//! - taking and restoring a snapshot is a single memory copy,
//! - the state hash is computed in a single pass over the memory,
//! - components cannot contain pointers, `Vec` or `String` (only `bytemuck::Pod`),
//! - iteration order is always ascending entity index, independent of platform.
//!
//! Every unused byte is zero (removed components are zeroed), so the same logical
//! state always maps to the same bytes and the same hash.

#![forbid(unsafe_code)]

use bytemuck::{Pod, Zeroable};
use sim_math::Rng;
use std::any::TypeId;
use std::sync::Arc;
use xxhash_rust::xxh3::{xxh3_128, xxh3_64};

/// An entity's identity. `generation` distinguishes reuses of the same index.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Pod, Zeroable)]
#[repr(C)]
pub struct Entity {
    pub index: u32,
    pub generation: u32,
}

impl Entity {
    /// A value that never refers to a live entity (generation 0 is never issued).
    pub const NONE: Entity = Entity { index: u32::MAX, generation: 0 };

    pub fn is_none(self) -> bool {
        self.generation == 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// The loaded bytes do not belong to this layout (size or fingerprint mismatch).
    LayoutMismatch,
}

struct Slot {
    type_id: TypeId,
    name: &'static str,
    size: usize,
    /// Word where the presence bits start (components only).
    bits: usize,
    /// Word where the data starts.
    data: usize,
}

const HDR_FINGERPRINT: usize = 0;
const HDR_TICK: usize = 1;
const HDR_RNG: usize = 2; // two words
const HDR_ALIVE: usize = 4;
const HDR_WORDS: usize = 5;

/// In-memory layout of component and resource types.
pub struct Layout {
    max_entities: u32,
    comps: Vec<Slot>,
    resources: Vec<Slot>,
    gens: usize,
    alive: usize,
    bit_words: usize,
    total_words: usize,
    fingerprint: u64,
}

pub struct LayoutBuilder {
    max_entities: u32,
    comps: Vec<(TypeId, &'static str, usize)>,
    resources: Vec<(TypeId, &'static str, usize)>,
}

fn words_for(bytes: usize) -> usize {
    bytes.div_ceil(8)
}

impl LayoutBuilder {
    pub fn new(max_entities: u32) -> Self {
        assert!(max_entities > 0 && max_entities < u32::MAX);
        Self { max_entities, comps: Vec::new(), resources: Vec::new() }
    }

    fn check<T: Pod>(name: &str) {
        assert!(core::mem::align_of::<T>() <= 8, "{name}: alignment cannot exceed 8 bytes");
        assert!(core::mem::size_of::<T>() > 0, "{name}: zero-sized types cannot be registered");
    }

    /// Registers a component type. `name` must be stable across platforms; it feeds into
    /// the layout fingerprint.
    pub fn component<T: Pod>(&mut self, name: &'static str) -> &mut Self {
        Self::check::<T>(name);
        let id = TypeId::of::<T>();
        assert!(self.comps.iter().all(|c| c.0 != id), "{name}: iki kez kaydedildi");
        self.comps.push((id, name, core::mem::size_of::<T>()));
        self
    }

    /// Registers a singleton state type (not attached to an entity).
    pub fn resource<T: Pod>(&mut self, name: &'static str) -> &mut Self {
        Self::check::<T>(name);
        let id = TypeId::of::<T>();
        assert!(self.resources.iter().all(|c| c.0 != id), "{name}: iki kez kaydedildi");
        self.resources.push((id, name, core::mem::size_of::<T>()));
        self
    }

    pub fn build(self) -> Arc<Layout> {
        let n = self.max_entities as usize;
        let bit_words = n.div_ceil(64);
        let mut cursor = HDR_WORDS;
        let gens = cursor;
        cursor += words_for(n * 4);
        let alive = cursor;
        cursor += bit_words;

        let mut fp = Vec::new();
        fp.extend_from_slice(&self.max_entities.to_le_bytes());

        let mut comps = Vec::new();
        for (type_id, name, size) in self.comps {
            let bits = cursor;
            cursor += bit_words;
            let data = cursor;
            cursor += words_for(n * size);
            fp.extend_from_slice(b"C");
            fp.extend_from_slice(name.as_bytes());
            fp.extend_from_slice(&(size as u32).to_le_bytes());
            comps.push(Slot { type_id, name, size, bits, data });
        }
        let mut resources = Vec::new();
        for (type_id, name, size) in self.resources {
            let data = cursor;
            cursor += words_for(size);
            fp.extend_from_slice(b"R");
            fp.extend_from_slice(name.as_bytes());
            fp.extend_from_slice(&(size as u32).to_le_bytes());
            resources.push(Slot { type_id, name, size, bits: 0, data });
        }

        Arc::new(Layout {
            max_entities: self.max_entities,
            comps,
            resources,
            gens,
            alive,
            bit_words,
            total_words: cursor,
            fingerprint: xxh3_64(&fp),
        })
    }
}

impl Layout {
    pub fn max_entities(&self) -> u32 {
        self.max_entities
    }

    /// The layout's identity: equal if both sides registered the same set of types in the same order.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub fn size_bytes(&self) -> usize {
        self.total_words * 8
    }

    fn comp<T: Pod>(&self) -> &Slot {
        let id = TypeId::of::<T>();
        self.comps
            .iter()
            .find(|c| c.type_id == id)
            .unwrap_or_else(|| panic!("component not registered: {}", core::any::type_name::<T>()))
    }

    fn res<T: Pod>(&self) -> &Slot {
        let id = TypeId::of::<T>();
        self.resources
            .iter()
            .find(|c| c.type_id == id)
            .unwrap_or_else(|| panic!("resource not registered: {}", core::any::type_name::<T>()))
    }

    pub fn component_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.comps.iter().map(|c| c.name)
    }
}

/// The complete game state of the simulation at one tick.
#[derive(Clone)]
pub struct Frame {
    layout: Arc<Layout>,
    words: Vec<u64>,
}

#[inline]
fn bit(words: &[u64], base: usize, i: usize) -> bool {
    words[base + i / 64] >> (i % 64) & 1 == 1
}

#[inline]
fn set_bit(words: &mut [u64], base: usize, i: usize, on: bool) {
    let w = &mut words[base + i / 64];
    if on {
        *w |= 1 << (i % 64);
    } else {
        *w &= !(1 << (i % 64));
    }
}

impl Frame {
    pub fn new(layout: Arc<Layout>) -> Self {
        let mut words = vec![0u64; layout.total_words];
        words[HDR_FINGERPRINT] = layout.fingerprint;
        let mut f = Frame { layout, words };
        *f.rng() = Rng::new(0, 0);
        f
    }

    pub fn layout(&self) -> &Arc<Layout> {
        &self.layout
    }

    // ---- header fields ----------------------------------------------------

    pub fn tick(&self) -> u32 {
        self.words[HDR_TICK] as u32
    }

    pub fn set_tick(&mut self, tick: u32) {
        self.words[HDR_TICK] = tick as u64;
    }

    /// Random number generator embedded in the Frame; rolled back together with snapshots.
    pub fn rng(&mut self) -> &mut Rng {
        bytemuck::from_bytes_mut(bytemuck::cast_slice_mut(&mut self.words[HDR_RNG..HDR_RNG + 2]))
    }

    pub fn alive_count(&self) -> u32 {
        self.words[HDR_ALIVE] as u32
    }

    // ---- entity lifecycle -------------------------------------------------

    fn gens(&self) -> &[u32] {
        let n = self.layout.max_entities as usize;
        let l = &self.layout;
        &bytemuck::cast_slice::<u64, u32>(&self.words[l.gens..l.gens + words_for(n * 4)])[..n]
    }

    fn gens_mut(&mut self) -> &mut [u32] {
        let n = self.layout.max_entities as usize;
        let (g, len) = (self.layout.gens, words_for(n * 4));
        &mut bytemuck::cast_slice_mut::<u64, u32>(&mut self.words[g..g + len])[..n]
    }

    /// Spawns a new entity at the lowest free index. `None` if capacity is full.
    pub fn spawn(&mut self) -> Option<Entity> {
        let l = self.layout.clone();
        let n = l.max_entities as usize;
        for w in 0..l.bit_words {
            let word = self.words[l.alive + w];
            if word != u64::MAX {
                let i = w * 64 + (!word).trailing_zeros() as usize;
                if i >= n {
                    return None;
                }
                set_bit(&mut self.words, l.alive, i, true);
                self.words[HDR_ALIVE] += 1;
                let gens = self.gens_mut();
                // generation 0 means "none"; it is skipped on wraparound too.
                gens[i] = gens[i].wrapping_add(1).max(1);
                return Some(Entity { index: i as u32, generation: gens[i] });
            }
        }
        None
    }

    pub fn is_alive(&self, e: Entity) -> bool {
        let i = e.index as usize;
        i < self.layout.max_entities as usize
            && e.generation != 0
            && bit(&self.words, self.layout.alive, i)
            && self.gens()[i] == e.generation
    }

    /// Despawns the entity and removes all its components.
    pub fn despawn(&mut self, e: Entity) -> bool {
        if !self.is_alive(e) {
            return false;
        }
        let l = self.layout.clone();
        let i = e.index as usize;
        for c in &l.comps {
            if bit(&self.words, c.bits, i) {
                set_bit(&mut self.words, c.bits, i, false);
                self.zero_slot(c, i);
            }
        }
        set_bit(&mut self.words, l.alive, i, false);
        self.words[HDR_ALIVE] -= 1;
        true
    }

    fn zero_slot(&mut self, c: &Slot, i: usize) {
        let n = self.layout.max_entities as usize;
        let bytes: &mut [u8] =
            bytemuck::cast_slice_mut(&mut self.words[c.data..c.data + words_for(n * c.size)]);
        bytes[i * c.size..(i + 1) * c.size].fill(0);
    }

    // ---- components -------------------------------------------------------

    fn data<T: Pod>(&self, c: &Slot) -> &[T] {
        let n = self.layout.max_entities as usize;
        let bytes: &[u8] = bytemuck::cast_slice(&self.words[c.data..c.data + words_for(n * c.size)]);
        bytemuck::cast_slice(&bytes[..n * c.size])
    }

    fn data_mut<'a, T: Pod>(words: &'a mut [u64], n: usize, c: &Slot) -> &'a mut [T] {
        let bytes: &mut [u8] =
            bytemuck::cast_slice_mut(&mut words[c.data..c.data + words_for(n * c.size)]);
        bytemuck::cast_slice_mut(&mut bytes[..n * c.size])
    }

    /// Inserts or overwrites the component. `false` if the entity is not alive.
    pub fn insert<T: Pod>(&mut self, e: Entity, value: T) -> bool {
        if !self.is_alive(e) {
            return false;
        }
        let l = self.layout.clone();
        let c = l.comp::<T>();
        let i = e.index as usize;
        set_bit(&mut self.words, c.bits, i, true);
        Self::data_mut::<T>(&mut self.words, l.max_entities as usize, c)[i] = value;
        true
    }

    pub fn remove<T: Pod>(&mut self, e: Entity) -> Option<T> {
        if !self.has::<T>(e) {
            return None;
        }
        let l = self.layout.clone();
        let c = l.comp::<T>();
        let i = e.index as usize;
        let old = self.data::<T>(c)[i];
        set_bit(&mut self.words, c.bits, i, false);
        self.zero_slot(c, i);
        Some(old)
    }

    pub fn has<T: Pod>(&self, e: Entity) -> bool {
        self.is_alive(e) && bit(&self.words, self.layout.comp::<T>().bits, e.index as usize)
    }

    pub fn get<T: Pod>(&self, e: Entity) -> Option<&T> {
        if !self.is_alive(e) {
            return None;
        }
        let c = self.layout.comp::<T>();
        let i = e.index as usize;
        bit(&self.words, c.bits, i).then(|| &self.data::<T>(c)[i])
    }

    pub fn get_mut<T: Pod>(&mut self, e: Entity) -> Option<&mut T> {
        if !self.is_alive(e) {
            return None;
        }
        let l = self.layout.clone();
        let c = l.comp::<T>();
        let i = e.index as usize;
        if !bit(&self.words, c.bits, i) {
            return None;
        }
        Some(&mut Self::data_mut::<T>(&mut self.words, l.max_entities as usize, c)[i])
    }

    /// Iterates entities that have component `T`, in ascending index order.
    pub fn iter<T: Pod>(&self) -> impl Iterator<Item = (Entity, &'_ T)> + '_ {
        let c = self.layout.comp::<T>();
        let data = self.data::<T>(c);
        let gens = self.gens();
        let bits = &self.words[c.bits..c.bits + self.layout.bit_words];
        bits.iter().enumerate().flat_map(move |(w, &word)| {
            BitIter(word).map(move |b| {
                let i = w * 64 + b;
                (Entity { index: i as u32, generation: gens[i] }, &data[i])
            })
        })
    }

    /// Writes the ids of entities that have component `T` into `out`, in ascending index order.
    /// Use it when the Frame must be modified while iterating.
    pub fn collect<T: Pod>(&self, out: &mut Vec<Entity>) {
        out.clear();
        out.extend(self.iter::<T>().map(|(e, _)| e));
    }

    /// Modifies the component in place while iterating.
    pub fn for_each_mut<T: Pod>(&mut self, mut f: impl FnMut(Entity, &mut T)) {
        let l = self.layout.clone();
        let c = l.comp::<T>();
        let n = l.max_entities as usize;
        for w in 0..l.bit_words {
            let word = self.words[c.bits + w];
            for b in BitIter(word) {
                let i = w * 64 + b;
                let e = Entity { index: i as u32, generation: self.gens()[i] };
                f(e, &mut Self::data_mut::<T>(&mut self.words, n, c)[i]);
            }
        }
    }

    pub fn count<T: Pod>(&self) -> u32 {
        let c = self.layout.comp::<T>();
        self.words[c.bits..c.bits + self.layout.bit_words].iter().map(|w| w.count_ones()).sum()
    }

    // ---- resources --------------------------------------------------------

    pub fn res<T: Pod>(&self) -> &T {
        let c = self.layout.res::<T>();
        let bytes: &[u8] = bytemuck::cast_slice(&self.words[c.data..c.data + words_for(c.size)]);
        bytemuck::from_bytes(&bytes[..c.size])
    }

    pub fn res_mut<T: Pod>(&mut self) -> &mut T {
        let l = self.layout.clone();
        let c = l.res::<T>();
        let bytes: &mut [u8] =
            bytemuck::cast_slice_mut(&mut self.words[c.data..c.data + words_for(c.size)]);
        bytemuck::from_bytes_mut(&mut bytes[..c.size])
    }

    // ---- snapshot and hash ------------------------------------------------

    /// Copies another Frame's state without allocating.
    pub fn copy_from(&mut self, other: &Frame) {
        assert_eq!(self.layout.fingerprint, other.layout.fingerprint, "layout mismatch");
        self.words.copy_from_slice(&other.words);
    }

    pub fn as_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.words)
    }

    pub fn load_bytes(&mut self, bytes: &[u8]) -> Result<(), FrameError> {
        if bytes.len() != self.words.len() * 8 {
            return Err(FrameError::LayoutMismatch);
        }
        let fp = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        if fp != self.layout.fingerprint {
            return Err(FrameError::LayoutMismatch);
        }
        // Bytes are interpreted as little-endian words (all supported targets are LE).
        for (w, chunk) in self.words.iter_mut().zip(bytes.chunks_exact(8)) {
            *w = u64::from_le_bytes(chunk.try_into().unwrap());
        }
        Ok(())
    }

    pub fn hash(&self) -> u128 {
        xxh3_128(self.as_bytes())
    }
}

struct BitIter(u64);

impl Iterator for BitIter {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            None
        } else {
            let b = self.0.trailing_zeros() as usize;
            self.0 &= self.0 - 1;
            Some(b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
    #[repr(C)]
    struct Pos {
        x: f32,
        y: f32,
        z: f32,
    }

    #[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
    #[repr(C)]
    struct Health(u32);

    #[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
    #[repr(C)]
    struct Score {
        total: u64,
    }

    fn layout(n: u32) -> Arc<Layout> {
        let mut b = LayoutBuilder::new(n);
        b.component::<Pos>("Pos").component::<Health>("Health").resource::<Score>("Score");
        b.build()
    }

    #[test]
    fn spawn_insert_get_remove() {
        let mut f = Frame::new(layout(100));
        let a = f.spawn().unwrap();
        let b = f.spawn().unwrap();
        assert_eq!((a.index, b.index), (0, 1));
        assert!(f.insert(a, Pos { x: 1.0, y: 2.0, z: 3.0 }));
        assert!(f.insert(b, Health(7)));
        assert_eq!(f.get::<Pos>(a), Some(&Pos { x: 1.0, y: 2.0, z: 3.0 }));
        assert_eq!(f.get::<Pos>(b), None);
        f.get_mut::<Health>(b).unwrap().0 = 9;
        assert_eq!(f.remove::<Health>(b), Some(Health(9)));
        assert_eq!(f.remove::<Health>(b), None);
        assert_eq!(f.alive_count(), 2);
    }

    #[test]
    fn stale_handles_are_rejected() {
        let mut f = Frame::new(layout(4));
        let a = f.spawn().unwrap();
        f.insert(a, Health(1));
        assert!(f.despawn(a));
        assert!(!f.despawn(a));
        let b = f.spawn().unwrap();
        assert_eq!(b.index, a.index);
        assert_ne!(b.generation, a.generation);
        assert!(!f.is_alive(a));
        assert!(f.get::<Health>(a).is_none());
        assert!(f.get::<Health>(b).is_none(), "old component must not leak into the new entity");
        assert!(!f.insert(a, Health(5)));
        assert!(!f.is_alive(Entity::NONE));
    }

    #[test]
    fn capacity_is_enforced() {
        let mut f = Frame::new(layout(70));
        let all: Vec<_> = (0..70).map(|_| f.spawn().unwrap()).collect();
        assert!(f.spawn().is_none());
        f.despawn(all[65]);
        assert_eq!(f.spawn().unwrap().index, 65);
    }

    #[test]
    fn iteration_is_ascending_and_skips_holes() {
        let mut f = Frame::new(layout(200));
        let es: Vec<_> = (0..150).map(|_| f.spawn().unwrap()).collect();
        for (i, e) in es.iter().enumerate() {
            if i % 3 == 0 {
                f.insert(*e, Health(i as u32));
            }
        }
        f.despawn(es[66]);
        let seen: Vec<u32> = f.iter::<Health>().map(|(e, h)| {
            assert_eq!(e.index, h.0);
            e.index
        }).collect();
        let expect: Vec<u32> = (0..150).filter(|i| i % 3 == 0 && *i != 66).collect();
        assert_eq!(seen, expect);
        assert_eq!(f.count::<Health>(), expect.len() as u32);

        f.for_each_mut::<Health>(|_, h| h.0 += 1);
        assert_eq!(f.get::<Health>(es[3]).unwrap().0, 4);
    }

    #[test]
    fn hash_is_canonical() {
        // Reaching the same logical state by different paths must yield the same bytes.
        let mut a = Frame::new(layout(16));
        let e = a.spawn().unwrap();
        a.insert(e, Pos { x: 1.0, y: 0.0, z: 0.0 });

        let mut b = Frame::new(layout(16));
        let e2 = b.spawn().unwrap();
        b.insert(e2, Pos { x: 9.0, y: 9.0, z: 9.0 });
        b.insert(e2, Health(3));
        b.remove::<Health>(e2);
        b.insert(e2, Pos { x: 1.0, y: 0.0, z: 0.0 });
        assert_eq!(a.hash(), b.hash());

        b.res_mut::<Score>().total = 1;
        assert_ne!(a.hash(), b.hash());
    }

    #[test]
    fn snapshot_roundtrip() {
        let mut f = Frame::new(layout(32));
        let e = f.spawn().unwrap();
        f.insert(e, Health(11));
        f.set_tick(42);
        let r1 = f.rng().next_u32();
        let saved = f.clone();
        let bytes = f.as_bytes().to_vec();

        f.despawn(e);
        f.set_tick(99);
        let _ = f.rng().next_u32();
        assert_ne!(f.hash(), saved.hash());

        f.copy_from(&saved);
        assert_eq!(f.hash(), saved.hash());
        assert_eq!(f.get::<Health>(e), Some(&Health(11)));

        let mut g = Frame::new(layout(32));
        g.load_bytes(&bytes).unwrap();
        assert_eq!(g.hash(), saved.hash());
        assert_eq!(g.tick(), 42);
        // The restored RNG produces the number that followed the save.
        let mut h = saved.clone();
        assert_eq!(g.rng().next_u32(), h.rng().next_u32());
        let _ = r1;

        let mut other = Frame::new(layout(33));
        assert_eq!(other.load_bytes(&bytes), Err(FrameError::LayoutMismatch));
    }

    #[test]
    fn fingerprint_depends_on_registration() {
        let a = layout(8);
        let mut b = LayoutBuilder::new(8);
        b.component::<Health>("Health").component::<Pos>("Pos").resource::<Score>("Score");
        assert_ne!(a.fingerprint(), b.build().fingerprint());
        assert_eq!(a.fingerprint(), layout(8).fingerprint());
    }
}
