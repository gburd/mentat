//! What a transaction changes: resolves its lookup refs, upserts and
//! `:db/retractEntity`s, checks it against the current data, and lists the
//! datoms to write. Every read of current data is made under a lock that covers
//! it, and nothing is written, so when a key turns out to be missing the caller
//! can start over (see write_locks.rs).

use super::rows::{by_index, Datom, Pair, Rows};
use super::{
    bootstrap_entids, format_typed_value, store_cache, tag_to_value_type_name,
    typed_value_key_bytes, value_type_to_tag, BoxErr, Fact, PendingCas, PendingDatom, TypedValue,
};
use crate::cache::AttributeInfo;
use crate::error::{self, entity_name, MentatError, TX_PENDING};
use crate::functions::write_locks::{CallLocks, Restart};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The `i`th lookup ref of the transaction, until it is resolved.
pub(super) fn lookup_placeholder(i: usize) -> i64 {
    TX_PENDING + 1 + i as i64
}

/// Is it a `lookup_placeholder` or `TX_PENDING`? A transaction's text is at most
/// 1 GB, so it has fewer lookup refs than this leaves room for.
pub(super) fn is_placeholder(e: i64) -> bool {
    e < TX_PENDING + (1 << 32)
}

/// One operation of the transaction, its idents and tempids resolved.
pub(super) enum Op {
    Write(PendingDatom),
    Cas(PendingCas),
    RetractEntity(i64),
}

/// A transaction as given: entities can be new entids (`fresh`), lookup refs
/// (`lookup_placeholder`) or the transaction (`TX_PENDING`).
pub(super) struct Request<'t> {
    pub(super) ops: &'t [Op],
    /// The (attribute, value) of each lookup ref.
    pub(super) lookups: &'t [(i64, TypedValue)],
    /// The entids allocated for its tempids and its maps without a :db/id.
    pub(super) fresh: &'t HashSet<i64>,
    pub(super) tempids: &'t BTreeMap<String, i64>,
    /// Upserts on :db/ident, resolved already.
    pub(super) ident_upserts: &'t BTreeMap<i64, i64>,
}

/// A datom the transaction changes.
pub(super) struct Change {
    pub(super) e: i64,
    pub(super) a: i64,
    pub(super) v: TypedValue,
    pub(super) added: bool,
    /// False for a value a :db/noHistory assertion replaces: it is reported,
    /// but leaves no trace in the log.
    pub(super) logged: bool,
}

/// What to write.
pub(super) struct Plan {
    pub(super) changes: Vec<Change>,
    /// (e, a) of :db/noHistory cardinality-one attributes, with the value type,
    /// whose log rows go.
    pub(super) forget_pairs: Vec<(Pair, String)>,
    /// Datoms of :db/noHistory cardinality-many attributes whose log rows go.
    pub(super) forget_datoms: Vec<(i64, i64, TypedValue)>,
    /// What it decides about (see `Writing`).
    pub(super) facts: HashSet<Fact>,
    /// Tempid -> entid, after upserts.
    pub(super) tempids: BTreeMap<String, i64>,
    pub(super) entities: Entities,
}

/// Why planning stopped.
pub(super) enum Stop {
    Restart,
    Fail(BoxErr),
}

impl From<Restart> for Stop {
    fn from(_: Restart) -> Self {
        Stop::Restart
    }
}

impl From<BoxErr> for Stop {
    fn from(e: BoxErr) -> Self {
        Stop::Fail(e)
    }
}

impl From<MentatError> for Stop {
    fn from(e: MentatError) -> Self {
        Stop::Fail(e.into())
    }
}

/// Which entity each entid of the request stands for.
pub(super) struct Entities {
    same_as: HashMap<i64, i64>,
    fresh: HashSet<i64>,
}

impl Entities {
    pub(super) fn resolve(&self, mut e: i64) -> i64 {
        // No cycles: only an entity that stands for itself is ever pointed at
        // another one.
        while let Some(&next) = self.same_as.get(&e) {
            e = next;
        }
        e
    }

    fn value(&self, v: &TypedValue) -> TypedValue {
        match v {
            TypedValue::Ref(r) => TypedValue::Ref(self.resolve(*r)),
            other => other.clone(),
        }
    }

    /// Is `e` an entity this transaction creates? No stored datom names it.
    fn is_new(&self, e: i64) -> bool {
        e == TX_PENDING || self.fresh.contains(&e)
    }

    /// A tempid's entity `e` asserts an identity value `holder` has.
    fn upsert(&mut self, e: i64, holder: i64) -> Result<bool, MentatError> {
        let now = self.resolve(e);
        if now == holder {
            return Ok(false);
        }
        if !self.fresh.contains(&now) {
            return Err(MentatError::InvalidTransaction {
                message: format!(
                    "Conflicting upsert: tempid for entity {e} resolves to both {now} and \
                     {holder} via different :db.unique/identity attributes"
                ),
            });
        }
        self.same_as.insert(now, holder);
        Ok(true)
    }

    /// Two entities of the transaction assert one identity value: they are one,
    /// if one of them is still new. (Two existing ones are a unique conflict.)
    fn merge(&mut self, first: i64, second: i64) -> bool {
        let (first, second) = (self.resolve(first), self.resolve(second));
        if first == second {
            return false;
        }
        if self.fresh.contains(&second) {
            self.same_as.insert(second, first);
        } else if self.fresh.contains(&first) {
            self.same_as.insert(first, second);
        } else {
            return false;
        }
        true
    }
}

/// The attributes the transaction touches.
#[derive(Default)]
struct Attributes(HashMap<i64, AttributeInfo>);

impl Attributes {
    /// Does the schema cache say something else about one of them now?
    fn changed(&self) -> bool {
        self.0
            .iter()
            .any(|(&a, info)| store_cache().get_attribute(a).as_ref() != Some(info))
    }

    fn get(&mut self, a: i64) -> Result<&AttributeInfo, MentatError> {
        match self.0.entry(a) {
            Entry::Occupied(o) => Ok(o.into_mut()),
            Entry::Vacant(v) => {
                let info = store_cache().get_attribute(a).ok_or_else(|| {
                    error::attribute_not_found(&attr_name(a), store_cache().db_schema())
                })?;
                if !matches!(info.cardinality.as_str(), "one" | "many") {
                    return Err(MentatError::InvalidCardinality {
                        cardinality: info.cardinality,
                        attr_entid: a,
                    });
                }
                Ok(v.insert(info))
            }
        }
    }
}

fn attr_name(a: i64) -> String {
    store_cache()
        .get_ident(a)
        .unwrap_or_else(|| format!("entid:{a}"))
}

/// The entity that holds each `:db/unique` value the transaction asserts.
type Holders = HashMap<(i64, TypedValue), Option<i64>>;

/// A datom that makes an entity the one a lookup ref names.
type Named<'t> = Datom<'t>;

/// Plan the transaction, taking the locks it needs. After `Stop::Restart` the
/// keys it asked for are held and the schema cache is current: resolve the
/// request again and plan it again.
pub(super) fn plan(
    req: &Request<'_>,
    locks: &mut CallLocks,
    rows: &Rows<'_>,
) -> Result<Plan, Stop> {
    by_index(|| {
        let mut attrs = Attributes::default();
        lock_known(req, &mut attrs, locks)?;
        // The cache was loaded before the attributes' keys were held, so it can
        // predate an alteration of one that committed in between. None can commit
        // now. (Any other schema change makes no difference to this transaction.)
        if store_cache().refresh_if_stale() && attrs.changed() {
            return Err(Stop::Restart);
        }
        let mut entities = Entities {
            same_as: resolve_lookups(req.lookups, rows)?,
            fresh: req.fresh.clone(),
        };
        entities
            .same_as
            .extend(req.ident_upserts.iter().map(|(&e, &to)| (e, to)));
        let holders = resolve_upserts(req, &mut entities, &mut attrs, locks, rows)?;
        let (mut writes, cas) = resolved(req, &entities);
        check_tempids(req, &entities, &writes)?;
        // What makes each entity the one its lookup ref names.
        let named: Vec<Named<'_>> = req
            .lookups
            .iter()
            .enumerate()
            .map(|(i, (a, v))| (entities.same_as[&lookup_placeholder(i)], *a, v))
            .collect();

        let doomed: Vec<i64> = req
            .ops
            .iter()
            .filter_map(|op| match op {
                Op::RetractEntity(e) => Some(entities.resolve(*e)),
                _ => None,
            })
            .collect();
        writes.extend(entity_retractions(&doomed, &mut attrs, rows)?);
        // A transaction is a set of datoms: the same one twice, as given or
        // after two tempids merged, is one.
        let mut seen = HashSet::new();
        writes.retain(|d| seen.insert((d.e, d.a, d.v.clone(), d.added)));
        // Any call may be resolving an ident, holding only the store's key.
        if writes
            .iter()
            .any(|d| !d.added && d.a == bootstrap_entids::DB_IDENT)
        {
            locks.take_whole_store()?;
        }
        let new_keys = lock_values(&writes, &cas, &named, &mut attrs, locks)?;
        if new_keys && !doomed.is_empty() {
            // What an entity holds was read before the keys of its datoms.
            return Err(Stop::Restart);
        }

        let mut plan = changes(writes, &cas, &named, holders, entities, &mut attrs, rows)?;
        check_schema_retractions(&plan.changes)?;
        for c in &plan.changes {
            let info = attrs.get(c.a)?;
            let value = (info.cardinality == "many").then(|| c.v.clone());
            plan.facts.insert((rows.store_id, Some(c.e), c.a, value));
            if c.added && info.unique_constraint.is_some() {
                plan.facts
                    .insert((rows.store_id, None, c.a, Some(c.v.clone())));
            }
        }
        for (name, &e) in req.tempids {
            let e = plan.entities.resolve(e);
            plan.tempids.insert(name.clone(), e);
        }
        Ok(plan)
    })
}

/// Take the keys the transaction's text names: its attributes, lookup refs and
/// the unique values it asserts.
fn lock_known(
    req: &Request<'_>,
    attrs: &mut Attributes,
    locks: &mut CallLocks,
) -> Result<(), Stop> {
    for op in req.ops {
        match op {
            Op::Write(d) => {
                locks.want_attr(d.a);
                let to_resolve = matches!(d.v, TypedValue::Ref(r) if is_placeholder(r) || req.fresh.contains(&r));
                if d.added && attrs.get(d.a)?.unique_constraint.is_some() && !to_resolve {
                    locks.want_unique(d.a, d.v.type_tag(), &typed_value_key_bytes(&d.v));
                }
            }
            Op::Cas(c) => locks.want_attr(c.a),
            Op::RetractEntity(_) => {}
        }
    }
    for (a, v) in req.lookups {
        attrs.get(*a)?;
        locks.want_lookup(*a, v.type_tag(), &typed_value_key_bytes(v));
    }
    locks.ensure()?;
    Ok(())
}

/// The entity each lookup ref names, by its placeholder. The refs' keys are held.
pub(super) fn resolve_lookups(
    lookups: &[(i64, TypedValue)],
    rows: &Rows<'_>,
) -> Result<HashMap<i64, i64>, BoxErr> {
    let keys: Vec<(i64, &TypedValue)> = lookups.iter().map(|(a, v)| (*a, v)).collect();
    let mut out = HashMap::with_capacity(lookups.len());
    for (i, holder) in rows.holders(&keys)?.into_iter().enumerate() {
        let e = holder.ok_or_else(|| MentatError::LookupRefNotFound {
            attr: attr_name(lookups[i].0),
            message: "Ensure an entity with this attribute value has been transacted.".to_string(),
        })?;
        out.insert(lookup_placeholder(i), e);
    }
    Ok(out)
}

/// Upsert on `:db.unique/identity`: a new entity that asserts a value an entity
/// holds is that entity, and two that assert one value are one. The transaction
/// and an explicit entid never upsert, as in Datomic. Repeats until nothing
/// changes, since an upsert can settle the value of a ref-valued identity
/// attribute.
fn resolve_upserts(
    req: &Request<'_>,
    entities: &mut Entities,
    attrs: &mut Attributes,
    locks: &mut CallLocks,
    rows: &Rows<'_>,
) -> Result<Holders, Stop> {
    let mut unique: Vec<(&PendingDatom, bool)> = Vec::new();
    for op in req.ops {
        if let Op::Write(d) = op {
            match attrs.get(d.a)?.unique_constraint.as_deref() {
                Some(kind) if d.added => unique.push((d, kind == "identity")),
                _ => {}
            }
        }
    }
    let mut holders = Holders::new();
    loop {
        let mut unknown: Vec<(i64, TypedValue)> = Vec::new();
        let mut claims: HashMap<(i64, TypedValue), i64> = HashMap::new();
        let mut changed = false;
        for (d, identity) in &unique {
            let key = (d.a, entities.value(&d.v));
            if !matches!(key.1, TypedValue::Ref(r) if entities.is_new(r)) {
                match holders.entry(key.clone()) {
                    Entry::Occupied(o) => {
                        if let (Some(h), true) = (*o.get(), *identity && req.fresh.contains(&d.e)) {
                            changed |= entities.upsert(d.e, h)?;
                        }
                    }
                    Entry::Vacant(v) => {
                        v.insert(None);
                        unknown.push(key.clone());
                    }
                }
            }
            if *identity && d.e != TX_PENDING {
                match claims.entry(key) {
                    Entry::Occupied(o) => changed |= entities.merge(*o.get(), d.e),
                    Entry::Vacant(v) => {
                        v.insert(d.e);
                    }
                }
            }
        }
        if unknown.is_empty() && !changed {
            return Ok(holders);
        }
        for (a, v) in &unknown {
            locks.want_unique(*a, v.type_tag(), &typed_value_key_bytes(v));
        }
        locks.ensure()?;
        let keys: Vec<(i64, &TypedValue)> = unknown.iter().map(|(a, v)| (*a, v)).collect();
        let found = rows.holders(&keys)?;
        holders.extend(unknown.into_iter().zip(found));
    }
}

/// The datoms and cas calls with their entities resolved.
fn resolved(req: &Request<'_>, entities: &Entities) -> (Vec<PendingDatom>, Vec<PendingCas>) {
    let (mut writes, mut cas) = (Vec::new(), Vec::new());
    for op in req.ops {
        match op {
            Op::Write(d) => writes.push(PendingDatom {
                e: entities.resolve(d.e),
                a: d.a,
                v: entities.value(&d.v),
                added: d.added,
            }),
            Op::Cas(c) => cas.push(PendingCas {
                e: entities.resolve(c.e),
                a: c.a,
                old: c.old.as_ref().map(|v| entities.value(v)),
                old_edn: c.old_edn.clone(),
            }),
            Op::RetractEntity(_) => {}
        }
    }
    (writes, cas)
}

/// A tempid that is a ref value but the entity of no assertion would be a new
/// entity with no datoms: Datomic's :db.error/tempid-not-an-entity (#384).
fn check_tempids(
    req: &Request<'_>,
    entities: &Entities,
    writes: &[PendingDatom],
) -> Result<(), MentatError> {
    let asserted: HashSet<i64> = writes.iter().filter(|d| d.added).map(|d| d.e).collect();
    let values: HashSet<i64> = writes
        .iter()
        .filter_map(|d| match d.v {
            TypedValue::Ref(r) if d.added => Some(r),
            _ => None,
        })
        .collect();
    let dangling = req.tempids.iter().find(|(_, &e)| {
        let e = entities.resolve(e);
        e != TX_PENDING && values.contains(&e) && !asserted.contains(&e)
    });
    match dangling {
        Some((tempid, _)) => Err(MentatError::TempIdNotAnEntity {
            tempid: tempid.clone(),
        }),
        None => Ok(()),
    }
}

/// `:db/retractEntity`: retractions of every current datom of `entities`, of
/// their `:db/isComponent` children (and theirs), and of the refs to any of
/// them, so that none dangles (#326).
fn entity_retractions(
    entities: &[i64],
    attrs: &mut Attributes,
    rows: &Rows<'_>,
) -> Result<Vec<PendingDatom>, Stop> {
    let mut out = Vec::new();
    let mut visited: HashSet<i64> = HashSet::new();
    let mut level: Vec<i64> = entities.to_vec();
    loop {
        level.retain(|&e| visited.insert(e));
        if level.is_empty() {
            return Ok(out);
        }
        let mut children = Vec::new();
        for (e, a, v) in rows.of_entities(&level)? {
            if let TypedValue::Ref(target) = v {
                if visited.contains(&e) && attrs.get(a)?.component {
                    children.push(target);
                }
            }
            out.push(PendingDatom {
                e,
                a,
                v,
                added: false,
            });
        }
        level = children;
    }
}

/// Take the key of every datom the transaction writes or a lookup ref relies on,
/// and of every (e, a) a cas reads. True if one was not held before.
fn lock_values(
    writes: &[PendingDatom],
    cas: &[PendingCas],
    named: &[Named<'_>],
    attrs: &mut Attributes,
    locks: &mut CallLocks,
) -> Result<bool, Stop> {
    let mut values: BTreeMap<Pair, Vec<(i16, Vec<u8>)>> = BTreeMap::new();
    for d in writes {
        let value = (d.v.type_tag(), typed_value_key_bytes(&d.v));
        values.entry((d.e, d.a)).or_default().push(value);
    }
    for (&(e, a), values) in &values {
        let info = attrs.get(a)?;
        locks.want_attr(a);
        // Nobody else can name this transaction's entity before it commits.
        if e == TX_PENDING {
            continue;
        }
        match values.as_slice() {
            _ if info.cardinality == "one" => locks.want_values(e, a),
            [(tag, bytes)] => locks.want_value(e, a, *tag, bytes),
            several => locks.want_several(e, a, several),
        }
    }
    for c in cas.iter().filter(|c| c.e != TX_PENDING) {
        locks.want_values(c.e, c.a);
    }
    for &(e, a, v) in named {
        let many = attrs.get(a)?.cardinality == "many";
        locks.want_held(e, a, many, v.type_tag(), &typed_value_key_bytes(v));
    }
    Ok(locks.ensure()?)
}

/// Check the writes against each other and the current data, and list what they
/// change. Asserting a datom that is live and retracting one that isn't change
/// nothing, so they are neither logged nor reported (#362).
fn changes(
    writes: Vec<PendingDatom>,
    cas: &[PendingCas],
    named: &[Named<'_>],
    holders: Holders,
    entities: Entities,
    attrs: &mut Attributes,
    rows: &Rows<'_>,
) -> Result<Plan, Stop> {
    let mut pairs: BTreeMap<Pair, String> = BTreeMap::new();
    for d in writes.iter().filter(|d| d.added) {
        let info = attrs.get(d.a)?;
        if info.cardinality == "one" {
            pairs.insert((d.e, d.a), info.value_type.clone());
        }
    }
    for c in cas {
        pairs.insert((c.e, c.a), attrs.get(c.a)?.value_type.clone());
    }
    let mut current = rows.values(&pairs)?;
    for c in cas {
        let values = current.get(&(c.e, c.a)).map_or(&[][..], Vec::as_slice);
        check_cas(c, values, attrs.get(c.a)?)?;
    }
    check_writes(&writes, &holders, attrs)?;

    let datoms = writes.iter().map(|d| (d.e, d.a, &d.v));
    let datoms: Vec<Datom<'_>> = datoms.chain(named.iter().copied()).collect();
    let live = rows.live(&datoms)?;
    // An entity was found by a unique value before the key of that datom was
    // held, and has given the value up since: look again. (The value's own key
    // keeps others from claiming it, so this ends.)
    let upserted = |&(e, a, v): &Datom<'_>| {
        attrs
            .0
            .get(&a)
            .is_some_and(|info| info.unique_constraint.is_some())
            && holders.get(&(a, v.clone())) == Some(&Some(e))
    };
    if datoms
        .iter()
        .zip(&live)
        .enumerate()
        .any(|(i, (d, live))| !live && (i >= writes.len() || upserted(d)))
    {
        return Err(Stop::Restart);
    }
    let mut plan = Plan {
        changes: Vec::with_capacity(writes.len()),
        forget_pairs: Vec::new(),
        forget_datoms: Vec::new(),
        facts: HashSet::new(),
        tempids: BTreeMap::new(),
        entities,
    };
    // A cardinality-one assertion retracts what it replaces, which the
    // transaction (or its cas) can also retract itself: one retraction, logged
    // even for :db/noHistory, since it was asked for.
    let retracted: HashSet<(i64, i64, TypedValue)> = writes
        .iter()
        .zip(&live)
        .filter(|(d, &live)| !d.added && live)
        .map(|(d, _)| (d.e, d.a, d.v.clone()))
        .collect();
    for (d, live) in writes.into_iter().zip(live) {
        let PendingDatom { e, a, v, added } = d;
        if !added {
            if live {
                plan.changes.push(Change {
                    e,
                    a,
                    v,
                    added,
                    logged: true,
                });
            }
            continue;
        }
        let info = attrs.get(a)?;
        let one = info.cardinality == "one";
        // More than one only in a store damaged under REPEATABLE READ.
        let replaced = current.remove(&(e, a)).filter(|_| one).unwrap_or_default();
        for old in replaced.into_iter().filter(|old| *old != v) {
            if !retracted.contains(&(e, a, old.clone())) {
                plan.changes.push(Change {
                    e,
                    a,
                    v: old,
                    added: false,
                    logged: !info.no_history,
                });
            }
        }
        if live {
            continue;
        }
        if info.no_history && one {
            plan.forget_pairs.push(((e, a), info.value_type.clone()));
        } else if info.no_history {
            plan.forget_datoms.push((e, a, v.clone()));
        }
        plan.changes.push(Change {
            e,
            a,
            v,
            added,
            logged: true,
        });
    }
    Ok(plan)
}

/// An attribute's definition can be altered by asserting another value, not by
/// retracting one: the schema would keep what the datoms no longer say (#361).
fn check_schema_retractions(changes: &[Change]) -> Result<(), MentatError> {
    let defines = bootstrap_entids::DB_IDENT..=bootstrap_entids::DB_IS_COMPONENT;
    let asserted: HashSet<Pair> = changes
        .iter()
        .filter(|c| c.added && defines.contains(&c.a))
        .map(|c| (c.e, c.a))
        .collect();
    let retracted = changes.iter().find(|c| {
        !c.added
            && defines.contains(&c.a)
            && !asserted.contains(&(c.e, c.a))
            && store_cache().get_attribute(c.e).is_some()
    });
    match retracted {
        None => Ok(()),
        Some(c) => Err(MentatError::InvalidTransaction {
            message: format!(
                "can't retract {} from the attribute {}: an attribute's definition can't be \
                 retracted. Assert another value to change it where that is allowed (for example \
                 a new :db/ident to rename it, or false for :db/index).",
                attr_name(c.a),
                attr_name(c.e)
            ),
        }),
    }
}

/// A `:db/cas` applies only if (e, a) holds exactly the old value (none, for
/// nil).
fn check_cas(
    cas: &PendingCas,
    current: &[TypedValue],
    info: &AttributeInfo,
) -> Result<(), MentatError> {
    let failed = |expected: String, actual: String| MentatError::CasFailed {
        entity: cas.e,
        attr: attr_name(cas.a),
        expected,
        actual,
    };
    if info.cardinality == "many" && current.len() > 1 {
        return Err(failed(
            "at most one existing value".to_string(),
            format!(
                "cardinality-many attribute has {} values; CAS requires at most one existing value",
                current.len()
            ),
        ));
    }
    let matches = match &cas.old {
        None => current.is_empty(),
        Some(old) => current == std::slice::from_ref(old),
    };
    if matches {
        return Ok(());
    }
    let actual = if current.is_empty() {
        "nil".to_string()
    } else {
        let shown: Vec<String> = current.iter().map(format_typed_value).collect();
        shown.join(", ")
    };
    Err(failed(format!("{:?}", cas.old_edn), actual))
}

/// The checks that need only the writes and the unique values' holders: value
/// types, one value per cardinality-one (e, a), one entity per unique value, and
/// no datom both asserted and retracted (#368, #369).
fn check_writes(
    writes: &[PendingDatom],
    holders: &Holders,
    attrs: &mut Attributes,
) -> Result<(), MentatError> {
    let retracted: HashSet<Datom<'_>> = writes
        .iter()
        .filter(|d| !d.added)
        .map(|d| (d.e, d.a, &d.v))
        .collect();
    let mut asserted: HashMap<Pair, usize> = HashMap::new();
    for d in writes.iter().filter(|d| d.added) {
        *asserted.entry((d.e, d.a)).or_default() += 1;
    }
    let mut claimed: HashMap<(i64, &TypedValue), i64> = HashMap::new();
    for d in writes.iter().filter(|d| d.added) {
        if retracted.contains(&(d.e, d.a, &d.v)) {
            return Err(MentatError::InvalidTransaction {
                message: format!(
                    "cardinality conflicts: AddRetractConflict {{ e: {}, a: {}, vs: {{{}}} }}: \
                     a transaction cannot assert and retract the same datom",
                    entity_name(d.e),
                    attr_name(d.a),
                    format_typed_value(&d.v)
                ),
            });
        }
        let info = attrs.get(d.a)?;
        let (expected, got) = (value_type_to_tag(&info.value_type), d.v.type_tag());
        if got != expected {
            return Err(MentatError::TypeMismatch {
                attr: attr_name(d.a),
                expected: info.value_type.clone(),
                got: tag_to_value_type_name(got).to_string(),
                expected_tag: expected,
                got_tag: got,
            });
        }
        let count = asserted[&(d.e, d.a)];
        if info.cardinality == "one" && count > 1 {
            return Err(MentatError::CardinalityViolation {
                attr: attr_name(d.a),
                entity: d.e,
                count,
            });
        }
        let Some(unique_type) = &info.unique_constraint else {
            continue;
        };
        let other = *claimed.entry((d.a, &d.v)).or_insert(d.e);
        // A value this transaction retracts from its holder is free: one
        // transaction can move a unique value, as Datomic checks uniqueness on
        // the resulting database.
        let holder = holders
            .get(&(d.a, d.v.clone()))
            .copied()
            .flatten()
            .filter(|&h| !retracted.contains(&(h, d.a, &d.v)));
        if let Some(existing) = Some(other).filter(|&o| o != d.e).or(holder) {
            if existing != d.e {
                return Err(MentatError::UniqueConstraintViolation {
                    attr: attr_name(d.a),
                    unique_type: unique_type.clone(),
                    value: format_typed_value(&d.v),
                    existing_eid: existing,
                    new_eid: d.e,
                });
            }
        }
    }
    Ok(())
}
