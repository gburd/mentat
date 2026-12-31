//! Transaction-scoped advisory locks that keep the transactor's
//! read-check-write steps correct under READ COMMITTED (#376), and give each
//! datom's transaction ids the order in which its transactions took effect
//! (#412).
//!
//! `edn_t` runs at the caller's isolation level. Without locks, two sessions
//! replacing one cardinality-one value both read the old value, both retract
//! it and both assert their own: two live values. The same goes for two
//! `:db/cas` calls from one old value, two new entities claiming one
//! `:db/unique` value, a write to an entity another session is retracting, and
//! a `many -> one` (or add-`:db/unique`) alteration checked while another
//! session writes the attribute.
//!
//! So a call reads current data only under a lock that covers the read, and
//! writes a datom only under a lock that covers the datom, held until the
//! transaction ends. The second of two writers of one datom waits for the
//! first to commit; under READ COMMITTED its next statement then sees the
//! first's data. The call draws its transaction id last, once it holds every
//! lock it needs: an earlier writer of any of its datoms has committed, so has
//! a smaller id. That orders the ids per datom, and per (e, a) of a
//! cardinality-one attribute, not across unrelated datoms: of two transactions
//! with nothing in common, the one that commits first can have the larger id.
//!
//! # Key scheme
//!
//! Every lock is a two-int4 advisory lock (what `pg_advisory_xact_lock(int4,
//! int4)` takes), acquired with `LockAcquire` directly: one key costs a hash
//! and a lock-table insert, no SQL. In `pg_locks` they show as
//! `locktype = 'advisory'`, `objsubid = 2`, `classid` = the first key,
//! `objid` = the second.
//!
//! * `classid` is a namespace: [`NS_STORE`], [`NS_ATTR`], [`NS_UNIQUE`],
//!   [`NS_EA`] or [`NS_EAV`] (ASCII "Mnt0".."Mnt4", 0x4D6E7430..), so other
//!   users of two-int advisory locks collide with pg_mentat only if they pick
//!   the same 32-bit tags. The one-bigint form (`objsubid = 1`) never collides
//!   with these.
//! * `objid` is a 32-bit FNV-1a hash of the locked tuple. Two tuples can share
//!   a hash; the only cost is that two unrelated writers wait for each other.
//!
//! What a call takes:
//!
//! * [`NS_STORE`] (store_id), before it resolves any ident or reads the schema
//!   cache, in the mode [`StoreUse`] says. ROW EXCLUSIVE for a plain write:
//!   these never conflict. SHARE UPDATE EXCLUSIVE for a schema change: these
//!   conflict with each other, not with plain writes. EXCLUSIVE, which conflicts with
//!   all of them, if the call invokes a transaction function, which may read
//!   anything, or retracts a `:db/ident`, which any other call may be resolving;
//!   then it needs no other key. `mentat_excise`, `drop_store`, `rename_store`,
//!   `mentat.repair_moved_idents`, the projection's repair functions, and all that
//!   make or drop the triggers on a store's `datoms` view take it EXCLUSIVE too
//!   (`mentat.repair_moved_idents` computes the same key in plpgsql). The library
//!   of 1.22.0 and before takes it SHARE, which conflicts with all three: a
//!   session that has it loaded still, and can write until the extension is
//!   updated (see write_symbols.rs), takes other keys for what it writes, so it
//!   and the sessions of this version write in turns. It draws transaction ids in
//!   blocks, though, so the ids are in order only once no such session is left.
//! * [`NS_ATTR`] (store_id, a): ROW EXCLUSIVE for every attribute it writes,
//!   ROW SHARE for one it only reads through a lookup ref: these never
//!   conflict. EXCLUSIVE for an attribute it alters from many to one or makes
//!   `:db/unique`, so that the check of the existing data runs with no writer
//!   of the attribute in flight and none starting.
//! * [`NS_UNIQUE`] (store_id, a, value): exclusive for every `:db/unique` value
//!   it asserts; shared for one a lookup ref names. So nobody else can claim
//!   the value. That its holder keeps it, the holder's own key below covers.
//! * [`NS_EA`] (store_id, e, a) and [`NS_EAV`] (store_id, e, a, value), for
//!   what it asserts or retracts: the (e, a) exclusive if the attribute is
//!   cardinality-one, a `:db/cas` reads it, or the call writes several of its
//!   values; else the (e, a) shared and the one value exclusive, so writers of
//!   different values of a cardinality-many attribute don't wait. A transaction
//!   that has the (e, a) shared from an earlier call takes a key for each value
//!   instead of making it exclusive. Shared, for
//!   the datom that makes an entity the one a lookup ref names. The holder of a
//!   unique value is found before its key can be known, so the call checks that
//!   it still holds the value once it has the key.
//!
//! The keys below the attribute's are bounded, since each takes a slot in the
//! shared lock table (sized `max_locks_per_transaction` per connection): once a
//! top-level transaction would hold more than `max_locks_per_transaction` of
//! them (64 by default), a call takes only [`NS_ATTR`] keys instead: EXCLUSIVE
//! for each attribute it writes, SHARE for each it only looks up. Such an
//! attribute then has one writer at a time until the transaction ends.
//! Raising `max_locks_per_transaction` raises the bound.
//!
//! # Order, and deadlocks
//!
//! [`CallLocks`] takes keys in ascending (namespace, hash) order only. Some are
//! known only after a read: the entities a tempid upserts into, the datoms of
//! an entity being retracted. When such a key sorts below one already held, the
//! call lets go of the keys above it, takes them again with the new one in
//! order, and resolves the transaction again. It has written nothing yet, so
//! letting go is safe. So calls that change no schema can't
//! deadlock on these keys, whatever they write. That covers the advisory locks
//! only, not PostgreSQL's row and index locks; but a key covers every datom row
//! a call writes, so two calls don't meet on one either (#411).
//!
//! Whoever bumps the store's row in `mentat.cache_generation` (a schema change,
//! an excision, a repair, a drop or rename) holds the store's key in a mode that
//! conflicts with the others that do, so the row itself is never waited for.
//! Transactions whose first schema-changing call comes before any data call
//! ("install schema, then write") can't deadlock with each other through schema:
//! the second waits for the store's key before it holds anything (#413). A
//! schema alteration, a transaction that writes data and then changes schema or
//! calls a transaction function, or one that runs several `edn_t` calls (or
//! takes its own locks) can deadlock with another; PostgreSQL detects it and
//! aborts one transaction (SQLSTATE 40P01), and the client retries.
//!
//! # Isolation levels
//!
//! Under READ COMMITTED each statement takes a new snapshot, so a writer that
//! waited reads the committed result. Under SERIALIZABLE PostgreSQL's own
//! checks already abort one of two conflicting writers; the locks change
//! which one, and when. Under REPEATABLE READ a transaction keeps its first
//! snapshot: a replacement or `:db/cas` that waited fails with "could not
//! serialize access" (it deletes a row another transaction deleted), but two
//! first assertions of one (e, a), two claims of one unique value, or a
//! write racing a `many -> one` alteration can still both commit.

use pgrx::pg_sys;
use std::cell::Cell;
use std::collections::BTreeMap;

/// Namespace of the per-store key (see [`StoreUse`]).
pub const NS_STORE: u32 = u32::from_be_bytes(*b"Mnt0");
/// Namespace of the per-(store_id, a) key: one attribute and its schema.
pub const NS_ATTR: u32 = u32::from_be_bytes(*b"Mnt1");
/// Namespace of the per-(store_id, a, v) key: one `:db/unique` value.
pub const NS_UNIQUE: u32 = u32::from_be_bytes(*b"Mnt2");
/// Namespace of the per-(store_id, e, a) key: one entity's values of an attribute.
pub const NS_EA: u32 = u32::from_be_bytes(*b"Mnt3");
/// Namespace of the per-(store_id, e, a, v) key: one value of a cardinality-many attribute.
pub const NS_EAV: u32 = u32::from_be_bytes(*b"Mnt4");

thread_local! {
    /// (top-level FullTransactionId, per-value keys it has taken).
    static TAKEN: Cell<(u64, usize)> = const { Cell::new((0, 0)) };
}

/// The current top-level transaction's id (0 if it has none yet).
fn top_xid() -> u64 {
    // SAFETY: reads backend-local transaction state.
    unsafe { pg_sys::GetTopFullTransactionIdIfAny().value }
}

/// The per-value keys this top-level transaction has taken.
fn taken() -> usize {
    let (xid, n) = TAKEN.with(Cell::get);
    if xid == top_xid() {
        n
    } else {
        0
    }
}

fn set_taken(n: usize) {
    TAKEN.with(|t| t.set((top_xid(), n)));
}

/// How many per-value keys a transaction may take. (See the module doc.)
fn budget() -> usize {
    // SAFETY: a GUC variable, read in the backend's own thread.
    usize::try_from(unsafe { pg_sys::max_locks_per_xact }).unwrap_or(0)
}

/// 32-bit FNV-1a, fixed across builds and platforms (unlike `DefaultHasher`).
pub fn fnv1a(parts: &[&[u8]]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for part in parts {
        for &b in *part {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    h
}

/// The key of one (store_id, e, a).
pub fn ea_key(store_id: i64, e: i64, a: i64) -> (u32, u32) {
    let h = fnv1a(&[&store_id.to_le_bytes(), &e.to_le_bytes(), &a.to_le_bytes()]);
    (NS_EA, h)
}

/// The key of one store (sql/32_moved_idents.sql computes the same).
pub fn store_key(store_id: i64) -> (u32, u32) {
    (NS_STORE, fnv1a(&[&store_id.to_le_bytes()]))
}

/// What a transaction does to the store as a whole: the mode of its key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StoreUse {
    /// Writes data.
    Write,
    /// Changes the schema: one transaction at a time, beside writers.
    Schema,
    /// Needs every other writer out.
    Whole,
}

impl StoreUse {
    fn mode(self) -> Mode {
        match self {
            StoreUse::Write => pg_sys::RowExclusiveLock,
            StoreUse::Schema => pg_sys::ShareUpdateExclusiveLock,
            StoreUse::Whole => pg_sys::ExclusiveLock,
        }
    }
}

/// Take the store's key until the transaction ends.
pub fn lock_store(store_id: i64, use_: StoreUse) {
    let (ns, h) = store_key(store_id);
    acquire(ns, h, use_.mode());
}

/// The key of one attribute's schema.
pub fn attr_key(store_id: i64, a: i64) -> (u32, u32) {
    (NS_ATTR, fnv1a(&[&store_id.to_le_bytes(), &a.to_le_bytes()]))
}

/// The key of one unique value: `tag` is the value-type tag, `bytes` the value.
pub fn unique_key(store_id: i64, a: i64, tag: i16, bytes: &[u8]) -> (u32, u32) {
    let h = fnv1a(&[
        &store_id.to_le_bytes(),
        &a.to_le_bytes(),
        &tag.to_le_bytes(),
        bytes,
    ]);
    (NS_UNIQUE, h)
}

/// The key of one datom of a cardinality-many attribute.
pub fn eav_key(store_id: i64, e: i64, a: i64, tag: i16, bytes: &[u8]) -> (u32, u32) {
    let h = fnv1a(&[
        &store_id.to_le_bytes(),
        &e.to_le_bytes(),
        &a.to_le_bytes(),
        &tag.to_le_bytes(),
        bytes,
    ]);
    (NS_EAV, h)
}

type Key = (u32, u32);
type Mode = u32;

/// The call let go of its keys and took a larger set: what it read before no
/// longer holds, so it resolves the transaction again.
#[derive(Debug, PartialEq)]
pub struct Restart;

/// Restarts before a call takes the store's key exclusive instead. Each needs
/// another transaction to change what the call reads, between two attempts.
const MAX_RESTARTS: u32 = 8;

/// The keys one `edn_t` call holds. Ask for keys with the methods below, then
/// take them with [`CallLocks::ensure`] before the read or write they cover.
pub struct CallLocks {
    store_id: i64,
    /// With `Whole`, no other key is needed.
    store: StoreUse,
    /// Over the budget: attribute keys only.
    whole_attrs: bool,
    held: BTreeMap<Key, Mode>,
    /// Held keys a restart keeps: what they cover is already written.
    pinned: BTreeMap<Key, Mode>,
    wanted: BTreeMap<Key, Mode>,
    restarts: u32,
}

impl CallLocks {
    /// Take the store's key.
    pub fn new(store_id: i64, store: StoreUse) -> Self {
        lock_store(store_id, store);
        CallLocks {
            store_id,
            store,
            whole_attrs: false,
            held: BTreeMap::new(),
            pinned: BTreeMap::new(),
            wanted: BTreeMap::new(),
            restarts: 0,
        }
    }

    fn want(&mut self, key: Key, mode: Mode) {
        // The modes a call asks for on one key are ordered: a higher one
        // conflicts with everything a lower one does. (RowExclusive and Share
        // aren't, but only a call that locks whole attributes asks for Share.)
        let m = self.wanted.entry(key).or_insert(mode);
        *m = (*m).max(mode);
    }

    /// The call writes attribute `a`.
    pub fn want_attr(&mut self, a: i64) {
        let mode = if self.whole_attrs {
            pg_sys::ExclusiveLock
        } else {
            pg_sys::RowExclusiveLock
        };
        self.want(attr_key(self.store_id, a), mode);
    }

    /// The call alters attribute `a` in a way its existing data can violate.
    pub fn want_alteration(&mut self, a: i64) {
        self.want(attr_key(self.store_id, a), pg_sys::ExclusiveLock);
    }

    /// The call asserts value (`tag`, `bytes`) of the `:db/unique` attribute `a`.
    pub fn want_unique(&mut self, a: i64, tag: i16, bytes: &[u8]) {
        if !self.whole_attrs {
            let key = unique_key(self.store_id, a, tag, bytes);
            self.want(key, pg_sys::ExclusiveLock);
        }
    }

    /// The call resolves the lookup ref [`a` value].
    pub fn want_lookup(&mut self, a: i64, tag: i16, bytes: &[u8]) {
        if self.whole_attrs {
            self.want(attr_key(self.store_id, a), pg_sys::ShareLock);
        } else {
            self.want(attr_key(self.store_id, a), pg_sys::RowShareLock);
            let key = unique_key(self.store_id, a, tag, bytes);
            self.want(key, pg_sys::ShareLock);
        }
    }

    /// The call writes (`e`, `a`), or decides something by its values.
    pub fn want_values(&mut self, e: i64, a: i64) {
        if !self.whole_attrs {
            self.want(ea_key(self.store_id, e, a), pg_sys::ExclusiveLock);
        }
    }

    /// The call writes several values of the cardinality-many (`e`, `a`): one key for
    /// them all, unless an earlier call of the transaction has that key shared. Another
    /// transaction can have it shared too, and two that each wait for the other to let
    /// go of it deadlock.
    pub fn want_several(&mut self, e: i64, a: i64, values: &[(i16, Vec<u8>)]) {
        let (ns, h) = ea_key(self.store_id, e, a);
        if !held_by_me(ns, h, pg_sys::ShareLock) {
            return self.want_values(e, a);
        }
        for (tag, bytes) in values {
            self.want_value(e, a, *tag, bytes);
        }
    }

    /// The call writes one value of the cardinality-many (`e`, `a`).
    pub fn want_value(&mut self, e: i64, a: i64, tag: i16, bytes: &[u8]) {
        if !self.whole_attrs {
            self.want(ea_key(self.store_id, e, a), pg_sys::ShareLock);
            let key = eav_key(self.store_id, e, a, tag, bytes);
            self.want(key, pg_sys::ExclusiveLock);
        }
    }

    /// The call relies on (`e`, `a`) holding the value; `many` if `a` is
    /// cardinality-many.
    pub fn want_held(&mut self, e: i64, a: i64, many: bool, tag: i16, bytes: &[u8]) {
        if !self.whole_attrs {
            self.want(ea_key(self.store_id, e, a), pg_sys::ShareLock);
            if many {
                let key = eav_key(self.store_id, e, a, tag, bytes);
                self.want(key, pg_sys::ShareLock);
            }
        }
    }

    /// Take the store's key exclusive, instead of every other key.
    pub fn take_whole_store(&mut self) -> Result<(), Restart> {
        if self.store == StoreUse::Whole {
            return Ok(());
        }
        self.let_go((0, 0));
        let (ns, h) = store_key(self.store_id);
        // Not an upgrade: two calls doing that would wait for each other.
        release(ns, h, self.store.mode());
        lock_store(self.store_id, StoreUse::Whole);
        self.store = StoreUse::Whole;
        Err(Restart)
    }

    /// Take the keys asked for since the last call. `Ok(true)` if one of them
    /// was not held yet, so a read made before this call wasn't covered by it.
    pub fn ensure(&mut self) -> Result<bool, Restart> {
        let wanted = std::mem::take(&mut self.wanted);
        if self.store == StoreUse::Whole {
            return Ok(false);
        }
        let missing: BTreeMap<Key, Mode> = wanted
            .into_iter()
            .filter(|(k, m)| self.held.get(k).is_none_or(|h| h < m))
            .collect();
        let Some(&first) = missing.keys().next() else {
            return Ok(false);
        };
        let mut above = self.held.split_off(&first);
        self.held.append(&mut above.clone());
        let in_order = above.is_empty();
        for (k, m) in missing {
            let have = above.entry(k).or_insert(m);
            *have = (*have).max(m);
        }
        let new = above.keys().filter(|k| !self.held.contains_key(k));
        let new = new.filter(|&&k| is_value_key(k)).count();
        if !self.whole_attrs && taken() + new > budget() {
            self.let_go((0, 0));
            self.whole_attrs = true;
            return Err(Restart);
        }
        if in_order {
            self.take(&above);
            return Ok(true);
        }
        self.let_go(first);
        self.restarts += 1;
        if self.restarts > MAX_RESTARTS {
            self.take_whole_store()?;
        }
        self.take(&above);
        Err(Restart)
    }

    /// Keep the keys held now across restarts: the call has written what they
    /// cover.
    pub fn pin(&mut self) {
        self.pinned = self.held.clone();
    }

    fn take(&mut self, keys: &BTreeMap<Key, Mode>) {
        for (&(ns, h), &mode) in keys {
            if self.held.get(&(ns, h)).is_none_or(|&held| held < mode) {
                acquire(ns, h, mode);
                if self.held.insert((ns, h), mode).is_none() && is_value_key((ns, h)) {
                    set_taken(taken() + 1);
                }
            }
        }
    }

    /// Release the keys from `first` up, except the pinned ones.
    fn let_go(&mut self, first: Key) {
        for ((ns, h), mode) in self.held.split_off(&first) {
            match self.pinned.get(&(ns, h)) {
                Some(&pinned) if pinned == mode => {
                    self.held.insert((ns, h), mode);
                }
                pinned => {
                    release(ns, h, mode);
                    if let Some(&pinned) = pinned {
                        self.held.insert((ns, h), pinned);
                    } else if is_value_key((ns, h)) {
                        set_taken(taken().saturating_sub(1));
                    }
                }
            }
        }
    }
}

fn is_value_key((ns, _): Key) -> bool {
    ns > NS_ATTR
}

/// The LOCKTAG `SET_LOCKTAG_INT32` builds for the two-int4 form.
fn lock_tag(ns: u32, h: u32) -> pg_sys::LOCKTAG {
    pg_sys::LOCKTAG {
        // SAFETY: set in any backend that runs SQL.
        locktag_field1: unsafe { pg_sys::MyDatabaseId }.to_u32(),
        locktag_field2: ns,
        locktag_field3: h,
        locktag_field4: 2,
        locktag_type: pg_sys::LockTagType::LOCKTAG_ADVISORY as u8,
        locktag_lockmethodid: pg_sys::USER_LOCKMETHOD as u8,
    }
}

/// `pg_advisory_xact_lock(ns, h)`, in any lock mode and without the SQL round
/// trip.
fn acquire(ns: u32, h: u32, mode: Mode) {
    // SAFETY: pg_guard'ed by pgrx: an ERROR (out of shared lock memory, a
    // deadlock, a cancel while waiting) unwinds into the caller's ERROR.
    unsafe { pg_sys::LockAcquire(&lock_tag(ns, h), mode as pg_sys::LOCKMODE, false, false) };
}

/// Does this session hold the key in this mode?
fn held_by_me(ns: u32, h: u32, mode: Mode) -> bool {
    let (tag, mode) = (lock_tag(ns, h), mode as pg_sys::LOCKMODE);
    // SAFETY: looks the key up in the backend's own lock table.
    #[cfg(any(feature = "pg17", feature = "pg18", feature = "pg19"))]
    let held = unsafe { pg_sys::LockHeldByMe(&tag, mode, false) };
    #[cfg(not(any(feature = "pg17", feature = "pg18", feature = "pg19")))]
    let held = unsafe { pg_sys::LockHeldByMe(&tag, mode) };
    held
}

/// Undo one `acquire` of this call (an earlier call's hold on the key stays).
fn release(ns: u32, h: u32, mode: Mode) {
    // SAFETY: as acquire. The lock was taken by this call, so under the same
    // resource owner.
    unsafe { pg_sys::LockRelease(&lock_tag(ns, h), mode as pg_sys::LOCKMODE, false) };
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn namespaces_are_distinct_ascii_tags() {
        assert_eq!(NS_STORE, 0x4D6E_7430);
        assert_eq!(NS_ATTR, NS_STORE + 1);
        assert_eq!(NS_ATTR, 0x4D6E_7431);
        assert_eq!(NS_UNIQUE, NS_ATTR + 1);
        assert_eq!(NS_EA, NS_ATTR + 2);
        assert_eq!(NS_EAV, NS_ATTR + 3);
    }

    #[test]
    fn fnv1a_matches_reference_vectors() {
        assert_eq!(fnv1a(&[b""]), 0x811c_9dc5);
        assert_eq!(fnv1a(&[b"a"]), 0xe40c_292c);
        assert_eq!(fnv1a(&[b"foobar"]), 0xbf9c_f968);
        assert_eq!(fnv1a(&[b"foo", b"bar"]), fnv1a(&[b"foobar"]));
    }

    #[test]
    fn keys_separate_their_inputs() {
        assert_ne!(ea_key(1, 2, 3), ea_key(1, 3, 2));
        assert_ne!(ea_key(1, 2, 3), ea_key(2, 2, 3));
        assert_ne!(attr_key(1, 7), attr_key(2, 7));
        assert_ne!(store_key(0), store_key(1));
        // FNV-1a of the eight zero bytes of store_id 0 (the default store).
        assert_eq!(store_key(0), (NS_STORE, 0x9be1_7165));
        assert_ne!(unique_key(1, 7, 7, b"x"), unique_key(1, 7, 8, b"x"));
        assert_eq!(ea_key(1, 2, 3).0, NS_EA);
        assert_ne!(eav_key(1, 2, 3, 7, b"x"), eav_key(1, 2, 3, 7, b"y"));
        assert_ne!(eav_key(1, 2, 3, 7, b"x"), eav_key(1, 3, 2, 7, b"x"));
    }
}
