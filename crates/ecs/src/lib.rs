// SPDX-License-Identifier: MPL-2.0
//! The policy layer's entity-component system (Phase 7).
//!
//! Policy above the substrate is written as *systems* over *components*
//! stored in packed columns, one column per component kind, indexed by
//! *entity* (design doc, "Policy layer: ECS"). This crate is the runtime:
//!
//! * [`Entities`]: entity ids with generations, so a stale id never
//!   reaches a recycled entity.
//! * [`Column`]: one component kind as a sparse set. Values sit back to
//!   back in a dense array, which is what a system sweeps.
//! * [`schedule`]: systems declare the components they read and write;
//!   [`schedule::plan`] groups them into batches whose members never
//!   conflict, and keeps conflicting systems in their declared order.
//!   Today every cell has one thread, so batches run one after another;
//!   the plan is what lets them spread over cores later. Kani proves the
//!   plan's two properties for every input (`cargo xtask verify`).
//! * [`digest`]: a digest of component state and a [`digest::replay`]
//!   that re-runs recorded inputs from a snapshot and reports the first
//!   step whose state differs. Snapshots are plain copies, because
//!   components are `Copy` and columns have fixed capacity.
//!
//! The world itself is an ordinary struct of columns written by each
//! policy cell: there is no type-erased storage, so no allocation and no
//! dynamic lookup on the paths a system sweeps. The cost is that adding a
//! component kind means editing that struct. Bevy and EnTT are the prior
//! art for the sparse-set layout and the read/write declarations; nothing
//! here is new except where it sits.
//!
//! The ECS is kept out of the substrate and out of single-object hot
//! paths, as the design says: it is used by policy cells only.

#![cfg_attr(not(test), no_std)]

pub mod digest;
pub mod schedule;

/// An entity: a slot index and the generation it was spawned in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Entity {
    index: u32,
    generation: u32,
}

impl Entity {
    pub const fn index(self) -> usize {
        self.index as usize
    }
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

/// Live entities, at most `N`. Freed indices are reused with the next
/// generation.
#[derive(Clone)]
pub struct Entities<const N: usize> {
    generation: [u32; N],
    live: [bool; N],
    free: [u32; N],
    free_len: usize,
    /// Indices handed out so far (those at or above are untouched).
    used: usize,
    count: usize,
}

impl<const N: usize> Default for Entities<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Entities<N> {
    pub const fn new() -> Self {
        Entities { generation: [0; N], live: [false; N], free: [0; N], free_len: 0, used: 0, count: 0 }
    }

    /// A new entity, or `None` when all `N` are live.
    pub fn spawn(&mut self) -> Option<Entity> {
        let index = if self.free_len > 0 {
            self.free_len -= 1;
            self.free[self.free_len] as usize
        } else if self.used < N {
            self.used += 1;
            self.used - 1
        } else {
            return None;
        };
        self.live[index] = true;
        self.count += 1;
        Some(Entity { index: index as u32, generation: self.generation[index] })
    }

    /// Ends `e`. Its components are the caller's to remove (each column
    /// also refuses stale ids on its own). Returns false if `e` was not live.
    pub fn despawn(&mut self, e: Entity) -> bool {
        if !self.alive(e) {
            return false;
        }
        let i = e.index();
        self.live[i] = false;
        self.generation[i] = self.generation[i].wrapping_add(1);
        self.free[self.free_len] = i as u32;
        self.free_len += 1;
        self.count -= 1;
        true
    }

    pub fn alive(&self, e: Entity) -> bool {
        e.index() < N && self.live[e.index()] && self.generation[e.index()] == e.generation
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Live entities in index order.
    pub fn iter(&self) -> impl Iterator<Item = Entity> + '_ {
        (0..self.used).filter(|&i| self.live[i]).map(|i| Entity { index: i as u32, generation: self.generation[i] })
    }
}

/// One component kind for up to `N` entities: a sparse set. `values` and
/// `owners` are packed (positions `0..len`); `at[index]` is the position
/// of that entity index plus one, or 0 when it has no value here.
#[derive(Clone)]
pub struct Column<T: Copy, const N: usize> {
    values: [T; N],
    owners: [Entity; N],
    at: [u32; N],
    len: usize,
}

impl<T: Copy, const N: usize> Column<T, N> {
    /// An empty column; `fill` only initialises unused storage.
    pub const fn new(fill: T) -> Self {
        Column { values: [fill; N], owners: [Entity { index: 0, generation: 0 }; N], at: [0; N], len: 0 }
    }

    fn position(&self, e: Entity) -> Option<usize> {
        let p = *self.at.get(e.index())? as usize;
        (p != 0 && self.owners[p - 1] == e).then(|| p - 1)
    }

    /// Sets `e`'s value. An older generation's value at the same index is
    /// replaced. Fails only if `e`'s index is out of range.
    pub fn insert(&mut self, e: Entity, v: T) -> Result<(), T> {
        if e.index() >= N {
            return Err(v);
        }
        match self.at[e.index()] as usize {
            0 => {
                // `len < N` holds: every entity index owns at most one position.
                self.values[self.len] = v;
                self.owners[self.len] = e;
                self.len += 1;
                self.at[e.index()] = self.len as u32;
            }
            p => {
                self.values[p - 1] = v;
                self.owners[p - 1] = e;
            }
        }
        Ok(())
    }

    /// Removes `e`'s value; the last value moves into its place.
    pub fn remove(&mut self, e: Entity) -> Option<T> {
        let p = self.position(e)?;
        let v = self.values[p];
        let last = self.len - 1;
        self.values[p] = self.values[last];
        self.owners[p] = self.owners[last];
        self.at[self.owners[p].index()] = p as u32 + 1;
        self.at[e.index()] = 0;
        self.len = last;
        Some(v)
    }

    pub fn get(&self, e: Entity) -> Option<&T> {
        self.position(e).map(|p| &self.values[p])
    }

    pub fn get_mut(&mut self, e: Entity) -> Option<&mut T> {
        self.position(e).map(|p| &mut self.values[p])
    }

    pub fn contains(&self, e: Entity) -> bool {
        self.position(e).is_some()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The packed values, in storage order: what a system sweeps.
    pub fn values(&self) -> &[T] {
        &self.values[..self.len]
    }

    pub fn values_mut(&mut self) -> &mut [T] {
        &mut self.values[..self.len]
    }

    /// The entity owning each packed value.
    pub fn owners(&self) -> &[Entity] {
        &self.owners[..self.len]
    }

    pub fn iter(&self) -> impl Iterator<Item = (Entity, &T)> {
        self.owners().iter().copied().zip(self.values())
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Entity, &mut T)> {
        let len = self.len;
        self.owners[..len].iter().copied().zip(self.values[..len].iter_mut())
    }

    pub fn clear(&mut self) {
        for i in 0..self.len {
            self.at[self.owners[i].index()] = 0;
        }
        self.len = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_stop_stale_ids() {
        let mut es = Entities::<2>::new();
        let a = es.spawn().unwrap();
        let b = es.spawn().unwrap();
        assert!(es.spawn().is_none());
        assert!(es.despawn(a));
        assert!(!es.despawn(a));
        let c = es.spawn().unwrap();
        assert_eq!(c.index(), a.index());
        assert!(!es.alive(a) && es.alive(c) && es.alive(b));
        assert_eq!(es.iter().collect::<Vec<_>>(), [c, b]);
    }

    #[test]
    fn columns_stay_packed() {
        let mut es = Entities::<8>::new();
        let mut col = Column::<u64, 8>::new(0);
        let ids: Vec<_> = (0..5).map(|_| es.spawn().unwrap()).collect();
        for (i, &e) in ids.iter().enumerate() {
            col.insert(e, i as u64 * 10).unwrap();
        }
        assert_eq!(col.remove(ids[1]), Some(10));
        assert_eq!(col.remove(ids[1]), None);
        assert_eq!(col.values(), [0, 40, 20, 30]);
        assert_eq!(col.get(ids[4]), Some(&40));
        *col.get_mut(ids[2]).unwrap() += 1;
        assert_eq!(col.get(ids[2]), Some(&21));
        // A recycled index with a new generation does not see the old value.
        es.despawn(ids[3]);
        let n = es.spawn().unwrap();
        assert_eq!(n.index(), ids[3].index());
        assert_eq!(col.get(n), None);
        col.insert(n, 7).unwrap();
        assert_eq!(col.get(n), Some(&7));
        assert_eq!(col.get(ids[3]), None);
        assert_eq!(col.len(), 4);
        col.clear();
        assert!(col.is_empty() && col.get(ids[0]).is_none());
    }
}
