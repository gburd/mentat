//! Persistent HAMT map (`PMap`) and set (`PSet`), ported from
//! `src/collections/map.c`. A 32-wide hash-array-mapped trie keyed by
//! [`hash_val`], with `eq_val` collision handling, plus a companion key
//! `PVec` recording insertion order (mino's `key_order`) so printing and
//! `entries()` iterate in the order keys first appeared -- a bare HAMT has
//! no such order.
//!
//! Ported: the persistent `hamt_assoc` / `hamt_get` walks and `mino_map` /
//! `mino_set` construction. Skipped (YAGNI): the flatmap small-map fast path
//! and the owned/transient `*_owned` mutators from map.c/map_owned.c -- pure
//! persistent path only, add if a profile ever demands it.
//!
//! ponytail: `dissoc` rebuilds the HAMT from the surviving keys rather than
//! porting a structural `hamt_dissoc` -- mino's persistent `mino_map_dissoc1`
//! does exactly this (rebuild from key_order minus the key). O(n) per dissoc;
//! add a structural node-collapse if dissoc-heavy workloads appear.

use crate::collections::hashing::{eq_val, hash_val};
use crate::collections::vector::PVec;
use crate::error::Throw;
use crate::value::Value;
use crate::work::{self, Pause};
use gc::{Finalize, Gc, Trace};

const B: u32 = 5;
const MASK: u32 = 31; // 5-bit digit

// A stored key/value pair (mino's hamt_entry_t).
#[derive(Trace, Finalize, Clone)]
struct Entry {
    key: Value,
    val: Value,
}

// A HAMT node: either a bitmap-indexed branch or a hash-collision bucket.
// Bitmap slots hold either a child Node or a leaf Entry.
#[derive(Trace, Finalize)]
enum Node {
    // bitmap: which of 32 digit-slots are populated.
    // subnode_mask: of those, which hold a child Node (rest hold an Entry).
    // slots: packed by digit index, length popcount(bitmap).
    Bitmap {
        bitmap: u32,
        subnode_mask: u32,
        slots: Vec<Slot>,
    },
    // All entries share collision_hash but differ by key (hash exhausted).
    Collision {
        hash: u32,
        entries: Vec<Entry>,
    },
}

#[derive(Trace, Finalize, Clone)]
enum Slot {
    Child(Gc<Node>),
    Leaf(Entry),
}

fn popcount(x: u32) -> u32 {
    x.count_ones()
}

fn digit(h: u32, shift: u32) -> u32 {
    (h >> shift) & MASK
}

// Build the smallest subtree separating two leaves at level `shift`.
fn merge_entries(e1: Entry, h1: u32, e2: Entry, h2: u32, shift: u32) -> Gc<Node> {
    if h1 == h2 || shift >= 32 {
        return Gc::new(Node::Collision {
            hash: h1,
            entries: vec![e1, e2],
        });
    }
    let i1 = digit(h1, shift);
    let i2 = digit(h2, shift);
    if i1 == i2 {
        let child = merge_entries(e1, h1, e2, h2, shift + B);
        Gc::new(Node::Bitmap {
            bitmap: 1 << i1,
            subnode_mask: 1 << i1,
            slots: vec![Slot::Child(child)],
        })
    } else {
        let (a, b) = if i1 < i2 {
            (Slot::Leaf(e1), Slot::Leaf(e2))
        } else {
            (Slot::Leaf(e2), Slot::Leaf(e1))
        };
        Gc::new(Node::Bitmap {
            bitmap: (1 << i1) | (1 << i2),
            subnode_mask: 0,
            slots: vec![a, b],
        })
    }
}

// Insert/rebind `entry` (hash `h`) into the subtree at `node`. Returns the
// new subtree and sets `*replaced` when the key was already present.
fn hamt_assoc(
    node: Option<&Gc<Node>>,
    entry: Entry,
    h: u32,
    shift: u32,
    replaced: &mut bool,
) -> Gc<Node> {
    let node = match node {
        None => {
            let i = digit(h, shift);
            return Gc::new(Node::Bitmap {
                bitmap: 1 << i,
                subnode_mask: 0,
                slots: vec![Slot::Leaf(entry)],
            });
        }
        Some(n) => n,
    };
    match &**node {
        Node::Collision { hash, entries } => {
            if h == *hash {
                // Update in place, or append a new colliding key.
                if let Some(j) = entries.iter().position(|e| eq_val(&e.key, &entry.key)) {
                    let mut new = entries.clone();
                    new[j] = entry;
                    *replaced = true;
                    return Gc::new(Node::Collision {
                        hash: *hash,
                        entries: new,
                    });
                }
                let mut new = entries.clone();
                new.push(entry);
                return Gc::new(Node::Collision {
                    hash: *hash,
                    entries: new,
                });
            }
            // Different hash: promote the bucket into a bitmap node at this
            // level, then route the new entry.
            let ib = digit(*hash, shift);
            let in_ = digit(h, shift);
            if ib == in_ {
                let sub = hamt_assoc(Some(node), entry, h, shift + B, replaced);
                Gc::new(Node::Bitmap {
                    bitmap: 1 << ib,
                    subnode_mask: 1 << ib,
                    slots: vec![Slot::Child(sub)],
                })
            } else {
                let bucket = Slot::Child(node.clone());
                let leaf = Slot::Leaf(entry);
                let slots = if ib < in_ {
                    vec![bucket, leaf]
                } else {
                    vec![leaf, bucket]
                };
                Gc::new(Node::Bitmap {
                    bitmap: (1 << ib) | (1 << in_),
                    subnode_mask: 1 << ib,
                    slots,
                })
            }
        }
        Node::Bitmap {
            bitmap,
            subnode_mask,
            slots,
        } => {
            let i = digit(h, shift);
            let bit = 1u32 << i;
            let phys = popcount(bitmap & (bit - 1)) as usize;
            if bitmap & bit == 0 {
                // Empty slot: insert a leaf.
                let mut new = slots.clone();
                new.insert(phys, Slot::Leaf(entry));
                return Gc::new(Node::Bitmap {
                    bitmap: bitmap | bit,
                    subnode_mask: *subnode_mask,
                    slots: new,
                });
            }
            match &slots[phys] {
                Slot::Child(child) => {
                    let new_child = hamt_assoc(Some(child), entry, h, shift + B, replaced);
                    let mut new = slots.clone();
                    new[phys] = Slot::Child(new_child);
                    Gc::new(Node::Bitmap {
                        bitmap: *bitmap,
                        subnode_mask: *subnode_mask,
                        slots: new,
                    })
                }
                Slot::Leaf(existing) => {
                    if eq_val(&existing.key, &entry.key) {
                        let mut new = slots.clone();
                        new[phys] = Slot::Leaf(entry);
                        *replaced = true;
                        return Gc::new(Node::Bitmap {
                            bitmap: *bitmap,
                            subnode_mask: *subnode_mask,
                            slots: new,
                        });
                    }
                    // Split: two distinct keys share this slot.
                    let eh = hash_val(&existing.key) as u32;
                    let sub = merge_entries(existing.clone(), eh, entry, h, shift + B);
                    let mut new = slots.clone();
                    new[phys] = Slot::Child(sub);
                    Gc::new(Node::Bitmap {
                        bitmap: *bitmap,
                        subnode_mask: subnode_mask | bit,
                        slots: new,
                    })
                }
            }
        }
    }
}

/// The nanoseconds that [`bulk`] takes for each entry, and adding one to a large
/// map.
const BUILD: u64 = 600;
const ADD: u64 = 2000;

/// The memory that [`bulk`] takes for each entry while it works.
const SCRATCH: u64 = 64;

/// The digits of a hash with the first one, which picks the slot at the root, in
/// the highest bits: hashes in this order go through the trie from left to right.
fn root_first(hash: u32) -> u32 {
    (0..32).step_by(B as usize).fold(0, |acc, shift| {
        let bits = B.min(32 - shift);
        (acc << bits) | digit(hash, shift)
    })
}

/// A trie being built out of all its entries at once.
struct Bulk<'a, 'b> {
    entries: &'a [(Value, Value)],
    /// For each entry whether its key is equal to an earlier one's.
    repeated: Vec<bool>,
    pause: Pause<'b>,
}

impl Bulk<'_, '_> {
    /// The subtree at level `shift` for the entries that `order` names. It isn't
    /// empty, and each element is the hash in `root_first` form and the place of
    /// one entry, sorted. Of equal keys the first stays, with the last value.
    fn subtree(&mut self, order: &[u64], shift: u32) -> Result<Slot, Throw> {
        let hash = |o: &u64| (o >> 32) as u32;
        if hash(&order[0]) != hash(&order[order.len() - 1]) {
            let (mut bitmap, mut subnode_mask, mut slots) = (0, 0, Vec::new());
            // The digit of this level, and how far down it is.
            let below = 32u32.saturating_sub(shift + B);
            let digit = |o: &u64| (hash(o) >> below) & (MASK >> (B - B.min(32 - shift)));
            for part in order.chunk_by(|a, b| digit(a) == digit(b)) {
                let slot = self.subtree(part, shift + B)?;
                bitmap |= 1 << digit(&part[0]);
                if matches!(slot, Slot::Child(_)) {
                    subnode_mask |= 1 << digit(&part[0]);
                }
                slots.push(slot);
            }
            return Ok(Slot::Child(Gc::new(Node::Bitmap {
                bitmap,
                subnode_mask,
                slots,
            })));
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(1);
        for o in order {
            work::spend(BUILD / 2, 0);
            (self.pause)()?;
            let place = *o as u32 as usize;
            let (key, val) = self.entries[place].clone();
            match entries.iter_mut().find(|e| eq_val(&e.key, &key)) {
                Some(e) => {
                    e.val = val;
                    self.repeated[place] = true;
                }
                None => entries.push(Entry { key, val }),
            }
        }
        if let [entry] = entries.as_slice() {
            return Ok(Slot::Leaf(entry.clone()));
        }
        let hash = hash_val(&entries[0].key) as u32;
        Ok(Slot::Child(Gc::new(Node::Collision { hash, entries })))
    }
}

/// The trie of `entries`, and their distinct keys in the order in which they
/// first appear. Adding one entry at a time copies a path each time, and the
/// garbage collector then spends seconds on the copies for a large map.
fn bulk(entries: Vec<(Value, Value)>, pause: Pause) -> Result<(Option<Gc<Node>>, PVec), Throw> {
    if entries.is_empty() {
        return Ok((None, PVec::empty()));
    }
    work::fits(SCRATCH * entries.len() as u64)?;
    let mut order = Vec::with_capacity(entries.len());
    for (place, (key, _)) in entries.iter().enumerate() {
        work::spend(BUILD / 2, 0);
        pause()?;
        let hash = root_first(hash_val(key) as u32);
        order.push(u64::from(hash) << 32 | place as u64);
    }
    order.sort_unstable();
    let mut bulk = Bulk {
        entries: &entries,
        repeated: vec![false; entries.len()],
        pause,
    };
    let root = match &bulk.subtree(&order, 0)? {
        Slot::Child(node) => node.clone(),
        Slot::Leaf(entry) => {
            let hash = hash_val(&entry.key) as u32;
            hamt_assoc(None, entry.clone(), hash, 0, &mut false)
        }
    };
    let repeated = bulk.repeated;
    let keys = entries.into_iter().zip(repeated);
    let keys = keys.filter_map(|((key, _), repeated)| (!repeated).then_some(key));
    Ok((Some(root), keys.collect()))
}

/// Whether to add `more` entries to a map of `len` one by one.
fn one_by_one(len: usize, more: usize) -> bool {
    more <= 1 || more < len / 16
}

// Look up a key; None if absent.
fn hamt_get<'a>(
    mut node: Option<&'a Gc<Node>>,
    key: &Value,
    h: u32,
    mut shift: u32,
) -> Option<&'a Value> {
    while let Some(n) = node {
        match &**n {
            Node::Collision { hash, entries } => {
                if h != *hash {
                    return None;
                }
                return entries.iter().find(|e| eq_val(&e.key, key)).map(|e| &e.val);
            }
            Node::Bitmap {
                bitmap,
                subnode_mask,
                slots,
            } => {
                let bit = 1u32 << digit(h, shift);
                if bitmap & bit == 0 {
                    return None;
                }
                let phys = popcount(bitmap & (bit - 1)) as usize;
                if subnode_mask & bit != 0 {
                    match &slots[phys] {
                        Slot::Child(child) => {
                            node = Some(child);
                            shift += B;
                        }
                        Slot::Leaf(_) => unreachable!("subnode_mask/slot disagree"),
                    }
                } else {
                    return match &slots[phys] {
                        Slot::Leaf(e) if eq_val(&e.key, key) => Some(&e.val),
                        _ => None,
                    };
                }
            }
        }
    }
    None
}

/// A persistent HAMT map with insertion-order tracking. Immutable: every
/// `assoc`/`dissoc` returns a fresh map sharing unmodified subtrees.
#[derive(Trace, Finalize)]
pub struct PMap {
    root: Option<Gc<Node>>,
    key_order: PVec, // keys in first-insertion order (for iteration/printing)
    len: usize,
    // Metadata map (ignored by eq/hash/type); derive-methods copy it forward.
    pub meta: Option<Gc<PMap>>,
}

impl PMap {
    /// The empty map.
    pub fn empty() -> PMap {
        PMap {
            root: None,
            key_order: PVec::empty(),
            len: 0,
            meta: None,
        }
    }

    /// The map that `assoc` of each entry in turn makes. When the budget for
    /// native work runs out, it is empty.
    pub fn from_entries(entries: Vec<(Value, Value)>) -> PMap {
        PMap::build(entries, &mut work::go_on).unwrap_or_else(|_| PMap::empty())
    }

    /// [`PMap::from_entries`] that calls `pause` for each entry.
    pub fn build(entries: Vec<(Value, Value)>, pause: Pause) -> Result<PMap, Throw> {
        let (root, key_order) = bulk(entries, pause)?;
        Ok(PMap {
            root,
            len: key_order.len(),
            key_order,
            meta: None,
        })
    }

    /// Copies of the entries with a key that `keep` is true for.
    fn copy_entries(
        &self,
        keep: impl Fn(&Value) -> bool,
        pause: Pause,
    ) -> Result<Vec<(Value, Value)>, Throw> {
        work::fits(SCRATCH * self.len as u64)?;
        let mut out = Vec::with_capacity(self.len);
        for (k, v) in self.entries() {
            pause()?;
            if keep(k) {
                out.push((k.clone(), v.clone()));
            }
        }
        Ok(out)
    }

    /// `assoc` of each entry in turn.
    pub fn with_entries(&self, more: Vec<(Value, Value)>, pause: Pause) -> Result<PMap, Throw> {
        if !one_by_one(self.len, more.len()) {
            let mut all = self.copy_entries(|_| true, pause)?;
            all.extend(more);
            return Ok(PMap::build(all, pause)?.with_meta(self.meta.clone()));
        }
        let mut out = self.clone_shallow();
        // A script takes steps of its own for each call that adds one entry.
        let cost = if more.len() > 1 { ADD } else { 0 };
        for (k, v) in more {
            out = out.assoc(k, v);
            work::spend(cost, 0);
            pause()?;
        }
        Ok(out)
    }

    /// `dissoc` of each key for which `gone` is true.
    pub fn without(&self, gone: impl Fn(&Value) -> bool, pause: Pause) -> Result<PMap, Throw> {
        let left = self.copy_entries(|k| !gone(k), pause)?;
        Ok(PMap::build(left, pause)?.with_meta(self.meta.clone()))
    }

    /// A copy carrying `meta` (None clears it). Ports `with-meta` on a map.
    pub fn with_meta(&self, meta: Option<Gc<PMap>>) -> PMap {
        PMap {
            root: self.root.clone(),
            key_order: self.key_order.clone(),
            len: self.len,
            meta,
        }
    }

    /// Number of entries.
    pub fn count(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Look up a value by key.
    pub fn get(&self, key: &Value) -> Option<&Value> {
        if self.len == 0 {
            return None;
        }
        hamt_get(self.root.as_ref(), key, hash_val(key) as u32, 0)
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &Value) -> bool {
        self.get(key).is_some()
    }

    /// Associate `key` -> `val`, returning a new map. A new key appends to
    /// insertion order; a rebind leaves order unchanged.
    pub fn assoc(&self, key: Value, val: Value) -> PMap {
        let h = hash_val(&key) as u32;
        let mut replaced = false;
        let entry = Entry {
            key: key.clone(),
            val,
        };
        let root = hamt_assoc(self.root.as_ref(), entry, h, 0, &mut replaced);
        let (key_order, len) = if replaced {
            (self.key_order.clone(), self.len)
        } else {
            (self.key_order.conj(key), self.len + 1)
        };
        PMap {
            root: Some(root),
            key_order,
            len,
            meta: self.meta.clone(),
        }
    }

    /// Remove `key`, returning a new map. Absent key returns a clone.
    /// Rebuilds the HAMT from surviving keys (mino's persistent dissoc).
    pub fn dissoc(&self, key: &Value) -> PMap {
        if self.len == 0 || !self.contains(key) {
            return self.clone_shallow();
        }
        let left = self.without(|k| eq_val(k, key), &mut work::go_on);
        left.unwrap_or_else(|_| self.clone_shallow())
    }

    // Cheap structural clone (shares the trie + key_order via Gc/PVec clone).
    fn clone_shallow(&self) -> PMap {
        PMap {
            root: self.root.clone(),
            key_order: self.key_order.clone(),
            len: self.len,
            meta: self.meta.clone(),
        }
    }

    /// Public shallow clone, preserving metadata. Used by `merge`/`merge-with`
    /// to seed the accumulator from the first map so its meta survives.
    pub fn clone_shallow_pub(&self) -> PMap {
        self.clone_shallow()
    }

    /// Iterate `(key, value)` in insertion order. A key is missing only when
    /// the budget for native work ran out while it was looked up.
    pub fn entries(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.key_order
            .iter()
            .filter_map(move |k| Some((k, self.get(k)?)))
    }

    /// Iterate keys in insertion order.
    pub fn keys(&self) -> impl Iterator<Item = &Value> {
        self.key_order.iter()
    }

    /// Iterate values in insertion order.
    pub fn vals(&self) -> impl Iterator<Item = &Value> {
        self.entries().map(|(_, v)| v)
    }
}

/// A persistent HAMT set with insertion-order tracking. Backed by the same
/// HAMT with a sentinel value per element (mino stores `true`); a companion
/// key vector records insertion order for `#{...}` printing.
#[derive(Trace, Finalize)]
pub struct PSet {
    root: Option<Gc<Node>>,
    order: PVec,
    len: usize,
    // Metadata map (ignored by eq/hash/type); derive-methods copy it forward.
    pub meta: Option<Gc<PMap>>,
}

impl PSet {
    /// The empty set.
    pub fn empty() -> PSet {
        PSet {
            root: None,
            order: PVec::empty(),
            len: 0,
            meta: None,
        }
    }

    /// The set that `conj` of each item in turn makes. When the budget for native
    /// work runs out, it is empty.
    pub fn from_items(items: Vec<Value>) -> PSet {
        PSet::build(items, &mut work::go_on).unwrap_or_else(|_| PSet::empty())
    }

    /// [`PSet::from_items`] that calls `pause` for each item.
    pub fn build(items: Vec<Value>, pause: Pause) -> Result<PSet, Throw> {
        work::fits(SCRATCH * items.len() as u64)?;
        let entries = items.into_iter().map(|x| (x, Value::Bool(true)));
        let (root, order) = bulk(entries.collect(), pause)?;
        Ok(PSet {
            root,
            len: order.len(),
            order,
            meta: None,
        })
    }

    /// `conj` of each item in turn.
    pub fn with_items(&self, more: Vec<Value>, pause: Pause) -> Result<PSet, Throw> {
        if !one_by_one(self.len, more.len()) {
            let all = self.iter().cloned().chain(more).collect();
            return Ok(PSet::build(all, pause)?.with_meta(self.meta.clone()));
        }
        let mut out = self.with_meta(self.meta.clone());
        let cost = if more.len() > 1 { ADD } else { 0 };
        for x in more {
            out = out.conj(x);
            work::spend(cost, 0);
            pause()?;
        }
        Ok(out)
    }

    /// `disj` of each element for which `gone` is true.
    pub fn without(&self, gone: impl Fn(&Value) -> bool, pause: Pause) -> Result<PSet, Throw> {
        let mut left = Vec::new();
        for x in self.iter() {
            pause()?;
            if !gone(x) {
                left.push(x.clone());
            }
        }
        Ok(PSet::build(left, pause)?.with_meta(self.meta.clone()))
    }

    /// A copy carrying `meta` (None clears it). Ports `with-meta` on a set.
    pub fn with_meta(&self, meta: Option<Gc<PMap>>) -> PSet {
        PSet {
            root: self.root.clone(),
            order: self.order.clone(),
            len: self.len,
            meta,
        }
    }

    /// Number of elements.
    pub fn count(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether `elem` is a member.
    pub fn contains(&self, elem: &Value) -> bool {
        if self.len == 0 {
            return false;
        }
        hamt_get(self.root.as_ref(), elem, hash_val(elem) as u32, 0).is_some()
    }

    /// Add `elem`, returning a new set. A duplicate returns an equivalent set
    /// unchanged (dedup, as `set`/`conj` do in mino).
    pub fn conj(&self, elem: Value) -> PSet {
        let h = hash_val(&elem) as u32;
        let mut replaced = false;
        let entry = Entry {
            key: elem.clone(),
            val: Value::Bool(true),
        };
        let root = hamt_assoc(self.root.as_ref(), entry, h, 0, &mut replaced);
        if replaced {
            // Already present: order and len unchanged.
            return PSet {
                root: Some(root),
                order: self.order.clone(),
                len: self.len,
                meta: self.meta.clone(),
            };
        }
        PSet {
            root: Some(root),
            order: self.order.conj(elem),
            len: self.len + 1,
            meta: self.meta.clone(),
        }
    }

    /// Remove `elem`, returning a new set. Rebuilds from survivors.
    pub fn disj(&self, elem: &Value) -> PSet {
        if self.len == 0 || !self.contains(elem) {
            return PSet {
                root: self.root.clone(),
                order: self.order.clone(),
                len: self.len,
                meta: self.meta.clone(),
            };
        }
        let left = self.without(|x| eq_val(x, elem), &mut work::go_on);
        left.unwrap_or_else(|_| self.with_meta(self.meta.clone()))
    }

    /// Iterate elements in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = &Value> {
        self.order.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::print_str;
    use crate::reader::read_one;

    fn kw(name: &str) -> Value {
        Value::Keyword(crate::symbol::Symbol::plain(name))
    }

    /// A collection built in one go is the one that adding its entries in turn
    /// makes: the same order, first keys, last values, and still a base for more.
    #[test]
    fn building_in_bulk_is_adding_one_by_one() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut pick = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..400 {
            let (n, range) = (pick(200), 1 + pick(300));
            // `1` and `1.0` hash the same but aren't equal; so do small and
            // integral floats of any size.
            let mut entries: Vec<(Value, Value)> = Vec::new();
            for i in 0..n {
                let k = pick(range) as i64;
                let key = match pick(3) {
                    0 => Value::Int(k),
                    1 => Value::Float(k as f64),
                    _ => kw(&format!("k{k}")),
                };
                entries.push((key, Value::Int(i as i64)));
            }
            let one_by_one = |base: &PMap, more: &[(Value, Value)]| {
                more.iter().fold(base.clone_shallow_pub(), |m, (k, v)| {
                    m.assoc(k.clone(), v.clone())
                })
            };
            let print = |m: PMap| print_str(&Value::Map(Gc::new(m)));
            let split = pick(n + 1) as usize;
            let base = one_by_one(&PMap::empty(), &entries[..split]);
            let all = one_by_one(&base, &entries[split..]);
            let built = PMap::from_entries(entries.clone());
            assert_eq!(built.count(), all.count(), "{round}");
            for (k, v) in all.entries() {
                assert!(eq_val(built.get(k).unwrap(), v), "{round}");
            }
            assert_eq!(
                print(built.assoc(kw("x"), Value::Nil)),
                print(all.assoc(kw("x"), Value::Nil))
            );
            assert_eq!(
                print(
                    base.with_entries(entries[split..].to_vec(), &mut work::go_on)
                        .unwrap()
                ),
                print(all)
            );

            let items: Vec<Value> = entries.iter().map(|(k, _)| k.clone()).collect();
            let set = items.iter().fold(PSet::empty(), |s, x| s.conj(x.clone()));
            let print = |s: PSet| print_str(&Value::Set(Gc::new(s)));
            let gone = Value::Int(pick(range) as i64);
            assert_eq!(
                print(PSet::from_items(items.clone()).disj(&gone)),
                print(set.disj(&gone))
            );
            let base = items[..split]
                .iter()
                .fold(PSet::empty(), |s, x| s.conj(x.clone()));
            assert_eq!(
                print(
                    base.with_items(items[split..].to_vec(), &mut work::go_on)
                        .unwrap()
                ),
                print(set)
            );
        }
    }

    #[test]
    fn assoc_get_dissoc_count_100() {
        // Exercise HAMT growth well past one bitmap node.
        let mut m = PMap::empty();
        for i in 0..100 {
            m = m.assoc(Value::Int(i), Value::Int(i * 10));
        }
        assert_eq!(m.count(), 100);
        for i in 0..100 {
            assert!(matches!(m.get(&Value::Int(i)), Some(Value::Int(n)) if *n == i * 10));
        }
        assert!(m.get(&Value::Int(100)).is_none());
        // Dissoc half, verify count + membership.
        let mut m2 = m.clone_shallow();
        for i in (0..100).step_by(2) {
            m2 = m2.dissoc(&Value::Int(i));
        }
        assert_eq!(m2.count(), 50);
        assert!(m2.get(&Value::Int(0)).is_none());
        assert!(matches!(m2.get(&Value::Int(1)), Some(Value::Int(10))));
        // Original unchanged (persistence).
        assert_eq!(m.count(), 100);
        assert!(matches!(m.get(&Value::Int(0)), Some(Value::Int(0))));
    }

    #[test]
    fn assoc_is_persistent_and_rebind_keeps_order() {
        let m = PMap::empty()
            .assoc(kw("a"), Value::Int(1))
            .assoc(kw("b"), Value::Int(2));
        let m2 = m.assoc(kw("a"), Value::Int(9)); // rebind
        assert!(matches!(m2.get(&kw("a")), Some(Value::Int(9))));
        // Original unchanged.
        assert!(matches!(m.get(&kw("a")), Some(Value::Int(1))));
        // Rebind preserves insertion order: a before b.
        let keys: Vec<_> = m2.keys().map(print_str).collect();
        assert_eq!(keys, [":a", ":b"]);
        assert_eq!(m2.count(), 2);
    }

    #[test]
    fn insertion_order_preserved_in_entries_and_print() {
        let m = PMap::empty()
            .assoc(kw("c"), Value::Int(3))
            .assoc(kw("a"), Value::Int(1))
            .assoc(kw("b"), Value::Int(2));
        let order: Vec<_> = m.entries().map(|(k, _)| print_str(k)).collect();
        assert_eq!(order, [":c", ":a", ":b"]);
        assert_eq!(print_str(&Value::Map(Gc::new(m))), "{:c 3, :a 1, :b 2}");
    }

    #[test]
    fn read_print_roundtrip_maps() {
        // Comma-separated with a space between k and v, insertion order.
        let (v, _) = read_one("{:a 1, :b 2}").unwrap();
        assert_eq!(print_str(&v), "{:a 1, :b 2}");
        // Nested map with vector value and set value.
        let (v, _) = read_one("{:a [1 2], :b #{:x}}").unwrap();
        assert_eq!(print_str(&v), "{:a [1 2], :b #{:x}}");
        // Empty map.
        let (v, _) = read_one("{}").unwrap();
        assert_eq!(print_str(&v), "{}");
    }

    #[test]
    fn set_dedup_and_roundtrip() {
        // `set`/`conj` dedup (mino: (set [1 1 2]) => #{1 2}).
        let s = PSet::empty()
            .conj(Value::Int(1))
            .conj(Value::Int(1))
            .conj(Value::Int(2));
        assert_eq!(s.count(), 2);
        assert!(s.contains(&Value::Int(1)));
        assert!(s.contains(&Value::Int(2)));
        assert!(!s.contains(&Value::Int(3)));
        // #{1 2} round-trips (insertion order).
        let (v, _) = read_one("#{1 2}").unwrap();
        assert_eq!(print_str(&v), "#{1 2}");
        let (v, _) = read_one("#{}").unwrap();
        assert_eq!(print_str(&v), "#{}");
        // disj.
        let s2 = s.disj(&Value::Int(1));
        assert_eq!(s2.count(), 1);
        assert!(!s2.contains(&Value::Int(1)));
        assert_eq!(s.count(), 2); // persistence
    }

    #[test]
    fn map_equality_ignores_order() {
        // (= {:a 1 :b 2} {:b 2 :a 1}) => true, but each prints its own order.
        let m1 = PMap::empty()
            .assoc(kw("a"), Value::Int(1))
            .assoc(kw("b"), Value::Int(2));
        let m2 = PMap::empty()
            .assoc(kw("b"), Value::Int(2))
            .assoc(kw("a"), Value::Int(1));
        assert!(eq_val(
            &Value::Map(Gc::new(m1.clone_shallow_pub())),
            &Value::Map(Gc::new(m2.clone_shallow_pub()))
        ));
        assert_eq!(print_str(&Value::Map(Gc::new(m1))), "{:a 1, :b 2}");
        assert_eq!(print_str(&Value::Map(Gc::new(m2))), "{:b 2, :a 1}");
    }

    #[test]
    fn hash_eq_contract() {
        use crate::collections::hashing::{eq_val, hash_val};
        // Integral floats hash like ints (mino tag collapse) but are NOT eq.
        assert_eq!(hash_val(&Value::Int(1)), hash_val(&Value::Float(1.0)));
        assert!(!eq_val(&Value::Int(1), &Value::Float(1.0)));
        // Equal collections hash equal.
        let (a, _) = read_one("[1 2]").unwrap();
        let (b, _) = read_one("[1 2]").unwrap();
        assert!(eq_val(&a, &b));
        assert_eq!(hash_val(&a), hash_val(&b));
        // Order-independent map hash.
        let (m1, _) = read_one("{:a 1 :b 2}").unwrap();
        let (m2, _) = read_one("{:b 2 :a 1}").unwrap();
        assert!(eq_val(&m1, &m2));
        assert_eq!(hash_val(&m1), hash_val(&m2));
        // Pinned to the mino binary: (hash :a) => 1080988421, (hash 1) =>
        // 1200595475, (hash "hello") => 886912120 (FNV-1a, low 32 bits).
        assert_eq!(hash_val(&kw("a")), 1080988421);
        assert_eq!(hash_val(&Value::Int(1)), 1200595475);
        assert_eq!(hash_val(&read_one("\"hello\"").unwrap().0), 886912120);
    }
}
