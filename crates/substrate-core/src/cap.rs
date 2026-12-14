// SPDX-License-Identifier: MPL-2.0
//! Capabilities and the capability derivation tree (CDT).
//!
//! Every capability lives in a [`Slot`]. Slots are linked into one list in
//! depth-first order of the derivation tree, each with its depth, so the
//! descendants of a slot are exactly the nodes that follow it with greater
//! depth. This gives O(1) derive and O(descendants) revoke without any
//! allocation. (seL4's "mapping database" solves the same problem; this
//! depth-annotated list is our own, simpler encoding of it.)
//!
//! Invariants, checked by the tests (spec §6, I3):
//! * the list is well formed (`prev`/`next` agree);
//! * a node's depth is at most one more than its predecessor's;
//! * rights never grow from a node to any of its descendants;
//! * after `revoke(s)`, `s` has no descendants.
//!
//! Slots are addressed by opaque, non-zero [`SlotRef`]s; the substrate
//! uses the slot's physical address. Storage is abstracted by [`SlotStore`].

/// Opaque, non-zero slot address. 0 means "none".
pub type SlotRef = u64;
pub const NONE: SlotRef = 0;

/// Access rights carried by a capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct Rights(pub u8);

impl Rights {
    pub const READ: Rights = Rights(1 << 0);
    pub const WRITE: Rights = Rights(1 << 1);
    pub const EXECUTE: Rights = Rights(1 << 2);
    pub const GRANT: Rights = Rights(1 << 3);
    pub const REVOKE: Rights = Rights(1 << 4);
    pub const ALL: Rights = Rights(0x1f);
    pub const NONE: Rights = Rights(0);

    pub const fn contains(self, other: Rights) -> bool {
        self.0 & other.0 == other.0
    }
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
    pub const fn intersect(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }
}

/// Kernel object types (spec §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjType {
    Memory = 1,
    Frame = 2,
    AddressSpace = 3,
    CapTable = 4,
    Thread = 5,
    Endpoint = 6,
    Notification = 7,
    Interrupt = 8,
    InterruptControl = 9,
    IoPorts = 10,
    DeviceMemory = 11,
    /// A DMA address space for one device (an IOMMU domain).
    IoSpace = 12,
    /// Authority to bind devices to `IoSpace`s.
    DmaControl = 13,
    /// Authority to mark frames `TRUSTED` (spec I7, O1): held by the
    /// supervisor, which vouches only for code its own IR compiler wrote.
    CodeSigning = 14,
}

/// A capability: which object, with which rights, with which badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Cap {
    pub kind: ObjType,
    pub rights: Rights,
    /// Object identity; the substrate uses the object's physical address.
    pub object: u64,
    /// Delivered to receivers (endpoints, notifications); 0 = unbadged.
    pub badge: u64,
    /// Type-specific data (for `Memory`: size in bytes; for `Frame`: the
    /// `TRUSTED` flag of spec I7; for `AddressSpace`/`CapTable`: size).
    pub extra: u64,
    /// Type-specific mutable state (for `Memory`: bytes already retyped;
    /// for `Frame`: where it is mapped, see the substrate's `object` module).
    pub aux: [u64; 3],
}

impl Cap {
    pub const fn new(kind: ObjType, object: u64, rights: Rights) -> Cap {
        Cap { kind, rights, object, badge: 0, extra: 0, aux: [0; 3] }
    }
}

/// `Frame` caps: code in this frame has been vouched for (spec I7, O1).
pub const FRAME_TRUSTED: u64 = 1;
/// `Frame` caps: device registers, mapped uncached and never executable.
pub const FRAME_DEVICE: u64 = 2;

/// One capability slot and its place in the derivation list.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct Slot {
    pub cap: Option<Cap>,
    prev: SlotRef,
    next: SlotRef,
    depth: u32,
}

impl Slot {
    pub const EMPTY: Slot = Slot { cap: None, prev: NONE, next: NONE, depth: 0 };
}

/// Where slots live. Implementations must return the same slot for the
/// same reference every time.
pub trait SlotStore {
    fn slot(&self, r: SlotRef) -> &Slot;
    fn slot_mut(&mut self, r: SlotRef) -> &mut Slot;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapError {
    EmptySlot,
    SlotOccupied,
    InsufficientRights,
    /// Badges can only be set when deriving from an unbadged endpoint or
    /// notification capability.
    InvalidBadge,
}

/// Places `cap` in an empty slot as a new root of the derivation tree
/// (used for capabilities created at boot and by retype's caller).
pub fn insert_root<S: SlotStore>(s: &mut S, at: SlotRef, cap: Cap) -> Result<(), CapError> {
    if s.slot(at).cap.is_some() {
        return Err(CapError::SlotOccupied);
    }
    *s.slot_mut(at) = Slot { cap: Some(cap), prev: NONE, next: NONE, depth: 0 };
    Ok(())
}

/// Places `cap` in empty slot `child` as a new child of `parent`, without
/// rights checks (for retype, where the child is a new object).
pub fn insert_child<S: SlotStore>(s: &mut S, parent: SlotRef, child: SlotRef, cap: Cap) -> Result<(), CapError> {
    let p = *s.slot(parent);
    if p.cap.is_none() {
        return Err(CapError::EmptySlot);
    }
    if s.slot(child).cap.is_some() {
        return Err(CapError::SlotOccupied);
    }
    // Insert directly after the parent: every older descendant keeps a
    // depth greater than the parent's, and the new child's own subtree is
    // empty, so both subtrees stay contiguous.
    *s.slot_mut(child) = Slot { cap: Some(cap), prev: parent, next: p.next, depth: p.depth + 1 };
    if p.next != NONE {
        s.slot_mut(p.next).prev = child;
    }
    s.slot_mut(parent).next = child;
    Ok(())
}

/// Copies the capability in `src` into empty slot `dest` with `rights`
/// (which must not exceed the source's) and an optional badge.
pub fn derive<S: SlotStore>(
    s: &mut S,
    src: SlotRef,
    dest: SlotRef,
    rights: Rights,
    badge: Option<u64>,
) -> Result<Cap, CapError> {
    let mut cap = s.slot(src).cap.ok_or(CapError::EmptySlot)?;
    if !cap.rights.contains(rights) {
        return Err(CapError::InsufficientRights);
    }
    cap.rights = rights;
    // Mutable per-capability state (retype watermark, mapping) belongs to
    // the original; a copy starts fresh.
    cap.aux = [0; 3];
    if let Some(b) = badge {
        let badgeable = matches!(cap.kind, ObjType::Endpoint | ObjType::Notification);
        if !badgeable || cap.badge != 0 || b == 0 {
            return Err(CapError::InvalidBadge);
        }
        cap.badge = b;
    }
    insert_child(s, src, dest, cap)?;
    Ok(cap)
}

/// Copies the frame capability in `src` into empty slot `dest`, marked
/// `TRUSTED` (spec I7): the caller vouches that the code in it may share
/// an address space with other cells' code. The source must be a RAM frame
/// that is readable and executable and not writable, and the copy gets
/// exactly read and execute, so the trusted capability itself can never
/// make the frame writable. (Checking the caller's `CodeSigning`
/// capability is the substrate's part.)
pub fn vouch<S: SlotStore>(s: &mut S, src: SlotRef, dest: SlotRef) -> Result<Cap, CapError> {
    let c = s.slot(src).cap.ok_or(CapError::EmptySlot)?;
    let rx = Rights::READ.union(Rights::EXECUTE);
    if c.kind != ObjType::Frame || c.extra & FRAME_DEVICE != 0 || c.rights.contains(Rights::WRITE) {
        return Err(CapError::InsufficientRights);
    }
    let mut cap = derive(s, src, dest, rx, None)?;
    cap.extra |= FRAME_TRUSTED;
    s.slot_mut(dest).cap = Some(cap);
    Ok(cap)
}

/// Empties a slot and returns the capability it held. Its children, if any,
/// move up to its parent.
pub fn delete<S: SlotStore>(s: &mut S, at: SlotRef) -> Result<Cap, CapError> {
    let node = *s.slot(at);
    let cap = node.cap.ok_or(CapError::EmptySlot)?;
    // Lift the subtree one level so it attaches to our parent.
    let mut n = node.next;
    while n != NONE && s.slot(n).depth > node.depth {
        s.slot_mut(n).depth -= 1;
        n = s.slot(n).next;
    }
    if node.prev != NONE {
        s.slot_mut(node.prev).next = node.next;
    }
    if node.next != NONE {
        s.slot_mut(node.next).prev = node.prev;
    }
    *s.slot_mut(at) = Slot::EMPTY;
    Ok(cap)
}

/// Deletes every descendant of `at` (the slot itself stays), calling
/// `deleted` with each removed capability, deepest-last-first order not
/// guaranteed. Returns how many were deleted.
pub fn revoke<S: SlotStore>(s: &mut S, at: SlotRef, mut deleted: impl FnMut(Cap)) -> Result<usize, CapError> {
    let node = *s.slot(at);
    if node.cap.is_none() {
        return Err(CapError::EmptySlot);
    }
    let mut count = 0;
    loop {
        let next = s.slot(at).next;
        if next == NONE || s.slot(next).depth <= node.depth {
            break;
        }
        deleted(delete(s, next)?);
        count += 1;
    }
    Ok(count)
}

/// Iterates over the descendants of `at`.
pub fn descendants<S: SlotStore>(s: &S, at: SlotRef) -> impl Iterator<Item = SlotRef> + '_ {
    let depth = s.slot(at).depth;
    let mut n = s.slot(at).next;
    core::iter::from_fn(move || {
        if n == NONE || s.slot(n).depth <= depth {
            return None;
        }
        let r = n;
        n = s.slot(n).next;
        Some(r)
    })
}

/// Moves a capability between slots, keeping its place in the tree.
pub fn move_cap<S: SlotStore>(s: &mut S, from: SlotRef, to: SlotRef) -> Result<(), CapError> {
    let node = *s.slot(from);
    if node.cap.is_none() {
        return Err(CapError::EmptySlot);
    }
    if s.slot(to).cap.is_some() {
        return Err(CapError::SlotOccupied);
    }
    *s.slot_mut(to) = node;
    if node.prev != NONE {
        s.slot_mut(node.prev).next = to;
    }
    if node.next != NONE {
        s.slot_mut(node.next).prev = to;
    }
    *s.slot_mut(from) = Slot::EMPTY;
    Ok(())
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    struct Arena(Vec<Slot>);

    impl Arena {
        fn new(n: usize) -> Arena {
            Arena(std::vec![Slot::EMPTY; n + 1])
        }
    }

    impl SlotStore for Arena {
        fn slot(&self, r: SlotRef) -> &Slot {
            &self.0[r as usize]
        }
        fn slot_mut(&mut self, r: SlotRef) -> &mut Slot {
            &mut self.0[r as usize]
        }
    }

    fn ep(obj: u64) -> Cap {
        Cap::new(ObjType::Endpoint, obj, Rights::ALL)
    }

    /// Checks the structural invariants over every slot.
    fn check(a: &Arena) {
        for r in 1..a.0.len() as u64 {
            let s = a.slot(r);
            if s.cap.is_none() {
                assert_eq!((s.prev, s.next), (NONE, NONE), "empty slot {r} still linked");
                continue;
            }
            if s.next != NONE {
                assert_eq!(a.slot(s.next).prev, r, "next/prev disagree at {r}");
                assert!(a.slot(s.next).depth <= s.depth + 1, "depth jump after {r}");
            }
            if s.prev != NONE {
                assert_eq!(a.slot(s.prev).next, r);
            } else {
                assert_eq!(s.depth, 0, "head of a list must be a root");
            }
            for d in descendants(a, r) {
                let (pr, dr) = (s.cap.unwrap().rights, a.slot(d).cap.unwrap().rights);
                assert!(pr.contains(dr), "rights grew from {r} to {d}");
            }
        }
    }

    #[test]
    fn derive_and_revoke() {
        let mut a = Arena::new(10);
        insert_root(&mut a, 1, ep(100)).unwrap();
        derive(&mut a, 1, 2, Rights::READ.union(Rights::WRITE), None).unwrap();
        derive(&mut a, 2, 3, Rights::READ, Some(7)).unwrap();
        derive(&mut a, 1, 4, Rights::READ, None).unwrap();
        check(&a);
        assert_eq!(descendants(&a, 1).count(), 3);
        assert_eq!(descendants(&a, 2).collect::<Vec<_>>(), [3]);
        let mut gone = Vec::new();
        assert_eq!(revoke(&mut a, 2, |c| gone.push(c.badge)).unwrap(), 1);
        assert_eq!(gone, [7]);
        assert!(a.slot(3).cap.is_none());
        assert_eq!(descendants(&a, 1).count(), 2);
        assert_eq!(revoke(&mut a, 1, |_| {}).unwrap(), 2);
        assert_eq!(descendants(&a, 1).count(), 0);
        check(&a);
    }

    #[test]
    fn rights_and_badges() {
        let mut a = Arena::new(6);
        insert_root(&mut a, 1, ep(1)).unwrap();
        derive(&mut a, 1, 2, Rights::READ, None).unwrap();
        assert_eq!(derive(&mut a, 2, 3, Rights::WRITE, None), Err(CapError::InsufficientRights));
        derive(&mut a, 1, 3, Rights::ALL, Some(5)).unwrap();
        assert_eq!(derive(&mut a, 3, 4, Rights::ALL, Some(6)), Err(CapError::InvalidBadge), "re-badging");
        assert_eq!(derive(&mut a, 1, 2, Rights::READ, None), Err(CapError::SlotOccupied));
        let mem = Cap { extra: 4096, ..Cap::new(ObjType::Memory, 9, Rights::ALL) };
        insert_root(&mut a, 5, mem).unwrap();
        assert_eq!(derive(&mut a, 5, 6, Rights::ALL, Some(1)), Err(CapError::InvalidBadge));
        check(&a);
    }

    #[test]
    fn vouch_needs_a_read_execute_frame() {
        let mut a = Arena::new(8);
        let f = Cap::new(ObjType::Frame, 0x1000, Rights::ALL);
        insert_root(&mut a, 1, f).unwrap();
        assert_eq!(vouch(&mut a, 1, 2), Err(CapError::InsufficientRights), "writable source");
        derive(&mut a, 1, 2, Rights::READ.union(Rights::EXECUTE), None).unwrap();
        let t = vouch(&mut a, 2, 3).unwrap();
        assert_eq!((t.extra & FRAME_TRUSTED, t.rights), (FRAME_TRUSTED, Rights::READ.union(Rights::EXECUTE)));
        assert_eq!(a.slot(2).cap.unwrap().extra & FRAME_TRUSTED, 0, "the source stays untrusted");
        derive(&mut a, 1, 4, Rights::READ, None).unwrap();
        assert_eq!(vouch(&mut a, 4, 5), Err(CapError::InsufficientRights), "no execute right");
        insert_root(&mut a, 6, ep(1)).unwrap();
        assert_eq!(vouch(&mut a, 6, 7), Err(CapError::InsufficientRights), "not a frame");
        assert_eq!(revoke(&mut a, 1, |_| {}).unwrap(), 3, "revoking the frame takes the trusted copy too");
        check(&a);
    }

    #[test]
    fn delete_reparents_children() {
        // P -> q, P -> s -> c ; deleting s must make c P's child, not q's.
        let mut a = Arena::new(6);
        insert_root(&mut a, 1, ep(1)).unwrap();
        derive(&mut a, 1, 2, Rights::ALL, None).unwrap(); // s
        derive(&mut a, 2, 3, Rights::ALL, None).unwrap(); // c
        derive(&mut a, 1, 4, Rights::ALL, None).unwrap(); // q (inserted right after P)
        delete(&mut a, 2).unwrap();
        check(&a);
        assert_eq!(descendants(&a, 4).count(), 0, "c must not become q's child");
        assert_eq!(descendants(&a, 1).collect::<Vec<_>>(), [4, 3]);
    }

    #[test]
    fn move_keeps_tree() {
        let mut a = Arena::new(6);
        insert_root(&mut a, 1, ep(1)).unwrap();
        derive(&mut a, 1, 2, Rights::ALL, None).unwrap();
        derive(&mut a, 2, 3, Rights::READ, None).unwrap();
        move_cap(&mut a, 2, 5).unwrap();
        check(&a);
        assert_eq!(descendants(&a, 5).collect::<Vec<_>>(), [3]);
        assert_eq!(revoke(&mut a, 1, |_| {}).unwrap(), 2);
        check(&a);
    }

    #[test]
    #[allow(clippy::needless_range_loop)]
    fn random_operations_keep_invariants() {
        // Random derive/delete/revoke/move against a reference model of
        // parent links, checking structure and the revoke guarantee.
        const N: usize = 40;
        let mut a = Arena::new(N);
        let mut parent: [Option<u64>; N + 1] = [None; N + 1];
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rnd = |m: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % m
        };
        insert_root(&mut a, 1, ep(1)).unwrap();
        for _ in 0..30_000 {
            let r = rnd(N as u64) + 1;
            let t = rnd(N as u64) + 1;
            match rnd(5) {
                0 | 1 => {
                    if a.slot(r).cap.is_some() && a.slot(t).cap.is_none() {
                        let rights = Rights(a.slot(r).cap.unwrap().rights.0 & rnd(32) as u8);
                        derive(&mut a, r, t, rights, None).unwrap();
                        parent[t as usize] = Some(r);
                    }
                }
                2 => {
                    if r != 1 && a.slot(r).cap.is_some() {
                        delete(&mut a, r).unwrap();
                        let gp = parent[r as usize];
                        for p in parent.iter_mut() {
                            if *p == Some(r) {
                                *p = gp;
                            }
                        }
                        parent[r as usize] = None;
                    }
                }
                3 => {
                    if a.slot(r).cap.is_some() {
                        revoke(&mut a, r, |_| {}).unwrap();
                        assert_eq!(descendants(&a, r).count(), 0);
                        // Model: remove every slot whose ancestor chain hits r.
                        for i in 1..=N {
                            let mut p = parent[i];
                            let mut hit = false;
                            while let Some(q) = p {
                                if q == r {
                                    hit = true;
                                    break;
                                }
                                p = parent[q as usize];
                            }
                            if hit {
                                assert!(a.slot(i as u64).cap.is_none(), "revoke missed {i}");
                            }
                        }
                        for i in 1..=N {
                            if a.slot(i as u64).cap.is_none() {
                                parent[i] = None;
                            }
                        }
                    }
                }
                _ => {
                    if r != 1 && a.slot(r).cap.is_some() && a.slot(t).cap.is_none() {
                        move_cap(&mut a, r, t).unwrap();
                        parent[t as usize] = parent[r as usize];
                        parent[r as usize] = None;
                        for p in parent.iter_mut() {
                            if *p == Some(r) {
                                *p = Some(t);
                            }
                        }
                    }
                }
            }
            check(&a);
            // The tree in the list must match the model's parent links.
            for i in 1..=N as u64 {
                if a.slot(i).cap.is_some() {
                    for d in descendants(&a, i) {
                        let mut p = parent[d as usize];
                        let mut found = false;
                        while let Some(q) = p {
                            if q == i {
                                found = true;
                                break;
                            }
                            p = parent[q as usize];
                        }
                        assert!(found, "{d} listed under {i} but is not its descendant");
                    }
                }
            }
        }
    }
}

/// Bounded model checks (`cargo kani`): any sequence of three derive,
/// delete or revoke operations on four slots keeps the derivation list well
/// formed, never grows rights, and leaves no descendants after revoke.
#[cfg(kani)]
mod verification {
    use super::*;

    const N: usize = 4;

    struct Fixed([Slot; N + 1]);

    impl SlotStore for Fixed {
        fn slot(&self, r: SlotRef) -> &Slot {
            &self.0[r as usize]
        }
        fn slot_mut(&mut self, r: SlotRef) -> &mut Slot {
            &mut self.0[r as usize]
        }
    }

    fn well_formed(a: &Fixed) {
        for r in 1..=N as u64 {
            let s = a.slot(r);
            if s.cap.is_none() {
                assert!(s.prev == NONE && s.next == NONE);
                continue;
            }
            if s.next != NONE {
                assert!(a.slot(s.next).prev == r);
                assert!(a.slot(s.next).depth <= s.depth + 1);
                // Rights never grow from parent to child.
                if a.slot(s.next).depth == s.depth + 1 {
                    assert!(s.cap.unwrap().rights.contains(a.slot(s.next).cap.unwrap().rights));
                }
            }
            if s.prev != NONE {
                assert!(a.slot(s.prev).next == r);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn operations_keep_tree_sound() {
        let mut a = Fixed([Slot::EMPTY; N + 1]);
        insert_root(&mut a, 1, Cap::new(ObjType::Endpoint, 7, Rights(kani::any::<u8>() & 0x1f))).unwrap();
        for _ in 0..3 {
            let r: u64 = kani::any();
            let t: u64 = kani::any();
            kani::assume(r >= 1 && r <= N as u64 && t >= 1 && t <= N as u64);
            match kani::any::<u8>() % 3 {
                0 => {
                    let rights = Rights(kani::any::<u8>() & 0x1f);
                    let res = derive(&mut a, r, t, rights, None);
                    if let Ok(c) = res {
                        assert!(c.rights == rights);
                    }
                }
                1 => {
                    let _ = delete(&mut a, r);
                }
                _ => {
                    if revoke(&mut a, r, |_| {}).is_ok() {
                        assert!(descendants(&a, r).next().is_none());
                    }
                }
            }
            well_formed(&a);
        }
    }
}
