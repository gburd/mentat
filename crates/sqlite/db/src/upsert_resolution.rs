// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

#![allow(dead_code)]

//! This module implements the upsert resolution algorithm described at
//! https://github.com/mozilla/mentat/wiki/Transacting:-upsert-resolution-algorithm.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use indexmap::{IndexMap, IndexSet};

use crate::internal_types::{
    Population, TempIdHandle, TempIdMap, Term, TermWithTempIds, TermWithoutTempIds, TypedValueOr,
};
use crate::types::AVPair;
use db_traits::errors::{DbErrorKind, Result};

use mentat_core::util::Either::*;

use core_traits::{attribute, Attribute, Entid, KnownEntid, TypedValue};

use crate::schema::SchemaBuilding;
use edn::entities::OpType;
use mentat_core::Schema;

/// A "Simple upsert" that looks like [:db/add TEMPID a v], where a is :db.unique/identity.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialOrd, PartialEq)]
struct UpsertE(TempIdHandle, Entid, TypedValue);

/// A "Complex upsert" that looks like [:db/add TEMPID a OTHERID], where a is :db.unique/identity
#[derive(Clone, Debug, Eq, Hash, Ord, PartialOrd, PartialEq)]
struct UpsertEV(TempIdHandle, Entid, TempIdHandle);

/// An identity value that a tempid asserts: [:db/add TEMPID a v], where v can be a tempid too.
pub(crate) type AssertedIdentity = (TempIdHandle, Entid, TypedValueOr<TempIdHandle>);

/// Which tempids are one entity: those that assert the same identity value.
///
/// Two values that are tempids are the same if those are one entity, so joining two tempids can
/// join others.  Every step looks only at the values it changes, because a list that is linked by
/// identity refs takes as many steps as it has links.
pub(crate) struct OneEntity {
    asserted: Vec<AssertedIdentity>,
    tempids: IndexSet<TempIdHandle>,
    group_of: Vec<usize>,
    groups: Vec<TempIdGroup>,
    /// A tempid that asserts the value.
    holders: HashMap<(Entid, IdentityValue), usize>,
}

/// Tempids, by their index, that are one entity.
#[derive(Default)]
struct TempIdGroup {
    tempids: Vec<usize>,
    /// The rows of `asserted` whose value is one of the tempids.
    values: Vec<usize>,
    /// The entity, once one of the tempids has resolved.
    entid: Option<KnownEntid>,
}

#[derive(Eq, Hash, PartialEq)]
enum IdentityValue {
    Entity(Entid),
    Group(usize),
    Other(TypedValue),
}

impl OneEntity {
    pub(crate) fn new(asserted: Vec<AssertedIdentity>) -> OneEntity {
        let mut tempids = IndexSet::with_capacity(asserted.len());
        let mut groups: Vec<TempIdGroup> = Vec::with_capacity(asserted.len());
        let mut index = |t: &TempIdHandle, groups: &mut Vec<TempIdGroup>| {
            let (t, new) = tempids.insert_full(t.clone());
            if new {
                groups.push(TempIdGroup {
                    tempids: vec![t],
                    ..Default::default()
                });
            }
            t
        };
        for (row, (t, _, v)) in asserted.iter().enumerate() {
            index(t, &mut groups);
            if let Right(v) = v {
                let v = index(v, &mut groups);
                groups[v].values.push(row);
            }
        }
        let mut one_entity = OneEntity {
            group_of: (0..groups.len()).collect(),
            holders: HashMap::with_capacity(asserted.len()),
            asserted,
            tempids,
            groups,
        };
        one_entity.join((0..one_entity.asserted.len()).collect(), &mut vec![]);
        one_entity
    }

    fn index(&self, t: &TempIdHandle) -> usize {
        self.tempids.get_index_of(t).expect("every tempid")
    }

    /// These tempids have resolved.  Returns the others that are the same entities.  If two that
    /// have are one, the others are either.
    pub(crate) fn resolve(&mut self, resolved: &TempIdMap) -> Vec<(TempIdHandle, KnownEntid)> {
        let mut resolved_here: Vec<_> = resolved.iter().map(|(t, &e)| (self.index(t), e)).collect();
        resolved_here.sort_unstable();
        let (mut rows, mut others) = (vec![], vec![]);
        for (t, e) in resolved_here {
            self.set_entid(self.group_of[t], e, &mut rows, &mut others);
        }
        self.join(rows, &mut others);
        let others = others
            .into_iter()
            .map(|(t, e)| (self.tempids[t].clone(), e));
        others.filter(|(t, _)| !resolved.contains_key(t)).collect()
    }

    /// The tempids of the group are this entity, and the values that are one of them have to be
    /// looked at again.
    fn set_entid(
        &mut self,
        group: usize,
        entid: KnownEntid,
        rows: &mut Vec<usize>,
        resolved: &mut Vec<(usize, KnownEntid)>,
    ) {
        let group = &mut self.groups[group];
        if group.entid.is_none() {
            group.entid = Some(entid);
            resolved.extend(group.tempids.iter().map(|&t| (t, entid)));
            rows.extend(&group.values);
        }
    }

    /// Join the tempids that assert the values in these rows with others that assert the same.
    /// Adds those that resolve by that to `resolved`.
    fn join(&mut self, mut rows: Vec<usize>, resolved: &mut Vec<(usize, KnownEntid)>) {
        while let Some(row) = rows.pop() {
            let (t, a, v) = &self.asserted[row];
            let value = match v {
                Left(TypedValue::Ref(e)) => IdentityValue::Entity(*e),
                Left(v) => IdentityValue::Other(v.clone()),
                Right(v) => {
                    let group = self.group_of[self.index(v)];
                    match self.groups[group].entid {
                        Some(e) => IdentityValue::Entity(e.0),
                        None => IdentityValue::Group(group),
                    }
                }
            };
            let t = self.index(t);
            let holder = *self.holders.entry((*a, value)).or_insert(t);
            let (mut from, mut to) = (self.group_of[t], self.group_of[holder]);
            if from == to {
                continue;
            }
            for (group, other) in [(from, to), (to, from)] {
                if let Some(e) = self.groups[other].entid {
                    self.set_entid(group, e, &mut rows, resolved);
                }
            }
            // Moving the smaller one keeps this fast for a group that grows by one at a time.
            if self.groups[from].tempids.len() > self.groups[to].tempids.len() {
                std::mem::swap(&mut from, &mut to);
            }
            let moved = std::mem::take(&mut self.groups[from]);
            for &t in &moved.tempids {
                self.group_of[t] = to;
            }
            rows.extend(&moved.values);
            self.groups[to].tempids.extend(moved.tempids);
            self.groups[to].values.extend(moved.values);
        }
    }

    /// One of the tempids that are one entity with `t`, the same for all of them.
    pub(crate) fn one_of<'t>(&'t self, t: &'t TempIdHandle) -> &'t TempIdHandle {
        match self.tempids.get_index_of(t) {
            Some(i) => &self.tempids[self.groups[self.group_of[i]].tempids[0]],
            None => t,
        }
    }
}

/// A generation collects entities into populations at a single evolutionary step in the upsert
/// resolution evolution process.
///
/// The upsert resolution process is only concerned with [:db/add ...] entities until the final
/// entid allocations.  That's why we separate into special simple and complex upsert types
/// immediately, and then collect the more general term types for final resolution.
#[derive(Clone, Debug, Default)]
pub(crate) struct Generation {
    /// "Simple upserts" that look like [:db/add TEMPID a v], where a is :db.unique/identity.
    upserts_e: Vec<UpsertE>,

    /// "Complex upserts" that look like [:db/add TEMPID a OTHERID], where a is
    /// :db.unique/identity, by OTHERID.
    upserts_ev: IndexMap<TempIdHandle, Vec<UpsertEV>>,

    /// Entities that look like:
    /// - [:db/add TEMPID b OTHERID].  b may be :db.unique/identity if it has failed to upsert.
    /// - [:db/add TEMPID b v].  b may be :db.unique/identity if it has failed to upsert.
    /// - [:db/add e b OTHERID].
    ///
    /// Some of these tempids may have resolved: `allocate_unresolved_upserts` replaces them, once.
    allocations: Vec<TermWithTempIds>,

    /// Entities that upserted, or resolved due to other upserts, and no longer reference tempids.
    /// These assertions may or may not be in the store: a tempid that upserts through one identity
    /// attribute can assert another, and the transaction can retract the value it upserted on.
    resolved: Vec<TermWithoutTempIds>,
}

#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialOrd, PartialEq)]
pub(crate) struct FinalPopulations {
    /// Upserts that upserted, and allocations that resolved due to other upserts.
    pub resolved: Vec<TermWithoutTempIds>,

    /// Allocations that required new entid allocations.
    pub allocated: Vec<TermWithoutTempIds>,
}

impl Generation {
    /// Split entities into a generation of populations that need to evolve to have their tempids
    /// resolved or allocated, and a population of inert entities that do not reference tempids.
    pub(crate) fn from<I>(terms: I, schema: &Schema) -> Result<(Generation, Population)>
    where
        I: IntoIterator<Item = TermWithTempIds>,
    {
        let mut generation = Generation::default();
        let mut inert = vec![];

        let is_unique = |a: Entid| -> Result<bool> {
            let attribute: &Attribute = schema.require_attribute_for_entid(a)?;
            Ok(attribute.unique == Some(attribute::Unique::Identity))
        };

        for term in terms.into_iter() {
            match term {
                Term::AddOrRetract(op, Right(e), a, Right(v)) => {
                    if op == OpType::Add && is_unique(a)? {
                        let upserts = generation.upserts_ev.entry(v.clone()).or_default();
                        upserts.push(UpsertEV(e, a, v));
                    } else {
                        generation
                            .allocations
                            .push(Term::AddOrRetract(op, Right(e), a, Right(v)));
                    }
                }
                Term::AddOrRetract(op, Right(e), a, Left(v)) => {
                    if op == OpType::Add && is_unique(a)? {
                        generation.upserts_e.push(UpsertE(e, a, v));
                    } else {
                        generation
                            .allocations
                            .push(Term::AddOrRetract(op, Right(e), a, Left(v)));
                    }
                }
                Term::AddOrRetract(op, Left(e), a, Right(v)) => {
                    generation
                        .allocations
                        .push(Term::AddOrRetract(op, Left(e), a, Right(v)));
                }
                Term::AddOrRetract(op, Left(e), a, Left(v)) => {
                    inert.push(Term::AddOrRetract(op, Left(e), a, Left(v)));
                }
            }
        }

        Ok((generation, inert))
    }

    /// Return true if it's possible to evolve this generation further.
    ///
    /// Note that there can be complex upserts but no simple upserts to help resolve them, and in
    /// this case, we cannot evolve further.
    pub(crate) fn can_evolve(&self) -> bool {
        !self.upserts_e.is_empty()
    }

    /// Evolve this generation one step further by rewriting the existing :db/add entities using the
    /// tempids that resolved in this step, and in `earlier` ones: an `UpsertEV` can turn into an
    /// `UpsertE` of a tempid that resolved before.
    ///
    /// The cost is that of the terms that change: there can be as many steps as terms.
    pub(crate) fn evolve_one_step(&mut self, step: &TempIdMap, earlier: &TempIdMap) {
        for UpsertE(t, a, v) in std::mem::take(&mut self.upserts_e) {
            match step.get(&*t).or_else(|| earlier.get(&*t)) {
                Some(&n) => self.resolved.push(Term::AddOrRetract(OpType::Add, n, a, v)),
                None => {
                    self.allocations
                        .push(Term::AddOrRetract(OpType::Add, Right(t), a, Left(v)))
                }
            }
        }

        for (t2, &n2) in step {
            for UpsertEV(t1, a, t2) in self.upserts_ev.swap_remove(t2).unwrap_or_default() {
                if earlier.contains_key(&*t1) {
                    self.allocations
                        .push(Term::AddOrRetract(OpType::Add, Right(t1), a, Right(t2)))
                } else {
                    // Even though we may be able to resolve entirely, it's possible that the
                    // remaining upsert could conflict.  Moving straight to resolved doesn't give
                    // us a chance to search the store for the conflict.
                    self.upserts_e.push(UpsertE(t1, a, TypedValue::Ref(n2.0)))
                }
            }
        }
    }

    // Collect id->[a v] pairs that might upsert at this evolutionary step.
    pub(crate) fn temp_id_avs(&self) -> Vec<(TempIdHandle, AVPair)> {
        let mut temp_id_avs: Vec<(TempIdHandle, AVPair)> = vec![];
        // TODO: map/collect.
        for UpsertE(t, a, v) in &self.upserts_e {
            // TODO: figure out how to make this less expensive, i.e., don't require
            // clone() of an arbitrary value.
            temp_id_avs.push((t.clone(), (*a, v.clone())));
        }
        temp_id_avs
    }

    /// The identity values that tempids assert, before any evolution.
    pub(crate) fn asserted_identities(&self) -> Vec<AssertedIdentity> {
        let upserts_e = self.upserts_e.iter();
        let upserts_ev = self.upserts_ev.values().flatten();
        upserts_e
            .map(|UpsertE(t, a, v)| (t.clone(), *a, Left(v.clone())))
            .chain(upserts_ev.map(|UpsertEV(t, a, v)| (t.clone(), *a, Right(v.clone()))))
            .collect()
    }

    /// Evolve potential upserts that haven't resolved into allocations, and replace the tempids that
    /// have resolved, in any step, in all allocations.
    pub(crate) fn allocate_unresolved_upserts(&mut self, upserted: &TempIdMap) {
        let unresolved = std::mem::take(&mut self.upserts_ev);
        self.allocations.extend(
            unresolved
                .into_values()
                .flatten()
                .map(|UpsertEV(t1, a, t2)| {
                    Term::AddOrRetract(OpType::Add, Right(t1), a, Right(t2))
                }),
        );

        for term in std::mem::take(&mut self.allocations) {
            // TODO: find an expression that destructures less?  I still expect this to be efficient
            // but it's a little verbose.
            match term {
                Term::AddOrRetract(op, Right(t1), a, Right(t2)) => {
                    match (upserted.get(&*t1), upserted.get(&*t2)) {
                        (Some(&n1), Some(&n2)) => {
                            self.resolved
                                .push(Term::AddOrRetract(op, n1, a, TypedValue::Ref(n2.0)))
                        }
                        (None, Some(&n2)) => self.allocations.push(Term::AddOrRetract(
                            op,
                            Right(t1),
                            a,
                            Left(TypedValue::Ref(n2.0)),
                        )),
                        (Some(&n1), None) => {
                            self.allocations
                                .push(Term::AddOrRetract(op, Left(n1), a, Right(t2)))
                        }
                        (None, None) => {
                            self.allocations
                                .push(Term::AddOrRetract(op, Right(t1), a, Right(t2)))
                        }
                    }
                }
                Term::AddOrRetract(op, Right(t), a, Left(v)) => match upserted.get(&*t) {
                    Some(&n) => self.resolved.push(Term::AddOrRetract(op, n, a, v)),
                    None => self
                        .allocations
                        .push(Term::AddOrRetract(op, Right(t), a, Left(v))),
                },
                Term::AddOrRetract(op, Left(e), a, Right(t)) => match upserted.get(&*t) {
                    Some(&n) => {
                        self.resolved
                            .push(Term::AddOrRetract(op, e, a, TypedValue::Ref(n.0)))
                    }
                    None => self
                        .allocations
                        .push(Term::AddOrRetract(op, Left(e), a, Right(t))),
                },
                Term::AddOrRetract(_, Left(_), _, Left(_)) => unreachable!(),
            }
        }
    }

    /// After evolution is complete, yield the set of tempids that require entid allocation.
    ///
    /// Some of the tempids may be identified, so we also provide a map from tempid to a dense set
    /// of contiguous integer labels.
    pub(crate) fn temp_ids_in_allocations(
        &self,
        same: &OneEntity,
    ) -> Result<BTreeMap<TempIdHandle, usize>> {
        assert!(self.upserts_e.is_empty(), "All upserts should have been upserted, resolved, or moved to the allocated population!");
        assert!(self.upserts_ev.is_empty(), "All upserts should have been upserted, resolved, or moved to the allocated population!");

        let mut temp_ids: BTreeSet<TempIdHandle> = BTreeSet::default();
        // Tempids in entity position: each is the entity of a datom this transaction asserts.
        let mut entity_temp_ids: BTreeSet<TempIdHandle> = BTreeSet::default();

        for term in self.allocations.iter() {
            match term {
                Term::AddOrRetract(OpType::Add, Right(ref t1), _, Right(ref t2)) => {
                    temp_ids.insert(t1.clone());
                    temp_ids.insert(t2.clone());
                    entity_temp_ids.insert(t1.clone());
                }
                Term::AddOrRetract(OpType::Add, Right(ref t), _, Left(_)) => {
                    temp_ids.insert(t.clone());
                    entity_temp_ids.insert(t.clone());
                }
                Term::AddOrRetract(OpType::Add, Left(_), _, Right(ref t)) => {
                    temp_ids.insert(t.clone());
                }
                Term::AddOrRetract(OpType::Add, Left(_), _, Left(_)) => unreachable!(),
                Term::AddOrRetract(OpType::Retract, _, _, _) => {
                    // [:db/retract ...] entities never allocate entids; they have to resolve due to
                    // other upserts (or they fail the transaction).
                }
            }
        }

        // A tempid that didn't upsert and is only ever a value would be a new entity with no
        // datoms: Datomic's :db.error/tempid-not-an-entity (#384).
        if let Some(t) = temp_ids.difference(&entity_temp_ids).next() {
            bail!(DbErrorKind::TempIdNotAnEntity((**t).clone()));
        }

        // Label the tempids with the smallest number of contiguous labels possible.
        let mut tempid_map: BTreeMap<TempIdHandle, usize> = BTreeMap::default();

        let mut dense_labels: indexmap::IndexSet<TempIdHandle> = indexmap::IndexSet::default();

        // We want to produce results that are as deterministic as possible, so we allocate labels
        // for tempids in sorted order.  This has the effect of making "a" allocate before "b",
        // which is pleasant for testing.
        for tempid in temp_ids {
            let rep = same.one_of(&tempid).clone();
            let (dense_index, _) = dense_labels.insert_full(rep);
            tempid_map.insert(tempid, dense_index);
        }

        debug!(
            "labeled tempids using {} labels: {:?}",
            dense_labels.len(),
            tempid_map
        );

        Ok(tempid_map)
    }

    /// After evolution is complete, use the provided allocated entids to segment `self` into
    /// populations, each with no references to tempids.
    pub(crate) fn into_final_populations(
        self,
        temp_id_map: &TempIdMap,
    ) -> Result<FinalPopulations> {
        assert!(self.upserts_e.is_empty());
        assert!(self.upserts_ev.is_empty());

        let mut populations = FinalPopulations {
            resolved: self.resolved,
            ..Default::default()
        };

        for term in self.allocations {
            let allocated = match term {
                // TODO: consider require implementing require on temp_id_map.
                Term::AddOrRetract(op, Right(t1), a, Right(t2)) => {
                    match (op, temp_id_map.get(&*t1), temp_id_map.get(&*t2)) {
                        (op, Some(&n1), Some(&n2)) => Term::AddOrRetract(op, n1, a, TypedValue::Ref(n2.0)),
                        (OpType::Add, _, _) => unreachable!(), // This is a coding error -- every tempid in a :db/add entity should resolve or be allocated.
                        (OpType::Retract, _, _) => bail!(DbErrorKind::NotYetImplemented(format!("[:db/retract ...] entity referenced tempid that did not upsert: one of {}, {}", t1, t2))),
                    }
                }
                Term::AddOrRetract(op, Right(t), a, Left(v)) => {
                    match (op, temp_id_map.get(&*t)) {
                        (op, Some(&n)) => Term::AddOrRetract(op, n, a, v),
                        (OpType::Add, _) => unreachable!(), // This is a coding error.
                        (OpType::Retract, _) => bail!(DbErrorKind::NotYetImplemented(format!(
                            "[:db/retract ...] entity referenced tempid that did not upsert: {}",
                            t
                        ))),
                    }
                }
                Term::AddOrRetract(op, Left(e), a, Right(t)) => {
                    match (op, temp_id_map.get(&*t)) {
                        (op, Some(&n)) => Term::AddOrRetract(op, e, a, TypedValue::Ref(n.0)),
                        (OpType::Add, _) => unreachable!(), // This is a coding error.
                        (OpType::Retract, _) => bail!(DbErrorKind::NotYetImplemented(format!(
                            "[:db/retract ...] entity referenced tempid that did not upsert: {}",
                            t
                        ))),
                    }
                }
                Term::AddOrRetract(_, Left(_), _, Left(_)) => unreachable!(), // This is a coding error -- these should not be in allocations.
            };
            populations.allocated.push(allocated);
        }

        Ok(populations)
    }
}
