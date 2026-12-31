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

use petgraph::unionfind;

use crate::internal_types::{
    Population, TempIdHandle, TempIdMap, Term, TermWithTempIds, TermWithoutTempIds, TypedValueOr,
};
use crate::types::AVPair;
use db_traits::errors::{DbErrorKind, Result};

use mentat_core::util::Either::*;

use core_traits::{attribute, Attribute, Entid, TypedValue};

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

/// Tempids that assert the same identity value are one entity.  Returns one of them for each, the
/// same for all that are one, given the tempids that have resolved so far.
///
/// Two values that are tempids are the same if those are one entity, so every pass over the
/// values can lead to another.
// shortcut: a pass per link of a chain of such values in the worst order (2,000 take 0.9 s); keep
// a list of the values each tempid is in if transactions like that turn up.
pub(crate) fn tempids_of_one_entity(
    asserted: &[AssertedIdentity],
    resolved: &TempIdMap,
) -> HashMap<TempIdHandle, TempIdHandle> {
    let mut tempids: indexmap::IndexSet<&TempIdHandle> = asserted.iter().map(|(t, ..)| t).collect();
    tempids.extend(asserted.iter().filter_map(|(_, _, v)| match v {
        Right(t) => Some(t),
        Left(_) => None,
    }));
    let index = |t| tempids.get_index_of(t).expect("every tempid");

    #[derive(Eq, Hash, PartialEq)]
    enum Value<'a> {
        Entity(Entid),
        NewEntity(usize),
        Other(&'a TypedValue),
    }
    let mut uf = unionfind::UnionFind::new(tempids.len());
    loop {
        let mut changed = false;
        let mut first: HashMap<(Entid, Value), usize> = HashMap::with_capacity(asserted.len());
        for (t, a, v) in asserted {
            let v = match v {
                Left(TypedValue::Ref(e)) => Value::Entity(*e),
                Left(v) => Value::Other(v),
                Right(v) => match resolved.get(v) {
                    Some(e) => Value::Entity(e.0),
                    None => Value::NewEntity(uf.find_mut(index(v))),
                },
            };
            let t = index(t);
            changed |= uf.union(*first.entry((*a, v)).or_insert(t), t);
        }
        if !changed {
            break;
        }
    }
    let same = tempids.iter().enumerate();
    same.map(|(i, &t)| (t.clone(), tempids[uf.find_mut(i)].clone()))
        .collect()
}

/// A generation collects entities into populations at a single evolutionary step in the upsert
/// resolution evolution process.
///
/// The upsert resolution process is only concerned with [:db/add ...] entities until the final
/// entid allocations.  That's why we separate into special simple and complex upsert types
/// immediately, and then collect the more general term types for final resolution.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialOrd, PartialEq)]
pub(crate) struct Generation {
    /// "Simple upserts" that look like [:db/add TEMPID a v], where a is :db.unique/identity.
    upserts_e: Vec<UpsertE>,

    /// "Complex upserts" that look like [:db/add TEMPID a OTHERID], where a is :db.unique/identity
    upserts_ev: Vec<UpsertEV>,

    /// Entities that look like:
    /// - [:db/add TEMPID b OTHERID].  b may be :db.unique/identity if it has failed to upsert.
    /// - [:db/add TEMPID b v].  b may be :db.unique/identity if it has failed to upsert.
    /// - [:db/add e b OTHERID].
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
                        generation.upserts_ev.push(UpsertEV(e, a, v));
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
    /// given temporary IDs: every tempid resolved so far, not only those of this step, since an
    /// `UpsertEV` can turn into an `UpsertE` of a tempid that resolved earlier.
    ///
    /// TODO: Considering doing this in place; the function already consumes `self`.
    pub(crate) fn evolve_one_step(self, temp_id_map: &TempIdMap) -> Generation {
        // We'll iterate our own allocations to resolve more things, but terms that have already
        // resolved stay resolved.
        let mut next = Generation {
            resolved: self.resolved,
            ..Default::default()
        };

        for UpsertE(t, a, v) in self.upserts_e {
            match temp_id_map.get(&*t) {
                Some(&n) => next.resolved.push(Term::AddOrRetract(OpType::Add, n, a, v)),
                None => {
                    next.allocations
                        .push(Term::AddOrRetract(OpType::Add, Right(t), a, Left(v)))
                }
            }
        }

        for UpsertEV(t1, a, t2) in self.upserts_ev {
            match (temp_id_map.get(&*t1), temp_id_map.get(&*t2)) {
                (Some(_), Some(&n2)) => {
                    // Even though we can resolve entirely, it's possible that the remaining upsert
                    // could conflict.  Moving straight to resolved doesn't give us a chance to
                    // search the store for the conflict.
                    next.upserts_e.push(UpsertE(t1, a, TypedValue::Ref(n2.0)))
                }
                (None, Some(&n2)) => next.upserts_e.push(UpsertE(t1, a, TypedValue::Ref(n2.0))),
                (Some(&n1), None) => {
                    next.allocations
                        .push(Term::AddOrRetract(OpType::Add, Left(n1), a, Right(t2)))
                }
                (None, None) => next.upserts_ev.push(UpsertEV(t1, a, t2)),
            }
        }

        // There's no particular need to separate resolved from allocations right here and right
        // now, although it is convenient.
        for term in self.allocations {
            // TODO: find an expression that destructures less?  I still expect this to be efficient
            // but it's a little verbose.
            match term {
                Term::AddOrRetract(op, Right(t1), a, Right(t2)) => {
                    match (temp_id_map.get(&*t1), temp_id_map.get(&*t2)) {
                        (Some(&n1), Some(&n2)) => {
                            next.resolved
                                .push(Term::AddOrRetract(op, n1, a, TypedValue::Ref(n2.0)))
                        }
                        (None, Some(&n2)) => next.allocations.push(Term::AddOrRetract(
                            op,
                            Right(t1),
                            a,
                            Left(TypedValue::Ref(n2.0)),
                        )),
                        (Some(&n1), None) => {
                            next.allocations
                                .push(Term::AddOrRetract(op, Left(n1), a, Right(t2)))
                        }
                        (None, None) => {
                            next.allocations
                                .push(Term::AddOrRetract(op, Right(t1), a, Right(t2)))
                        }
                    }
                }
                Term::AddOrRetract(op, Right(t), a, Left(v)) => match temp_id_map.get(&*t) {
                    Some(&n) => next.resolved.push(Term::AddOrRetract(op, n, a, v)),
                    None => next
                        .allocations
                        .push(Term::AddOrRetract(op, Right(t), a, Left(v))),
                },
                Term::AddOrRetract(op, Left(e), a, Right(t)) => match temp_id_map.get(&*t) {
                    Some(&n) => {
                        next.resolved
                            .push(Term::AddOrRetract(op, e, a, TypedValue::Ref(n.0)))
                    }
                    None => next
                        .allocations
                        .push(Term::AddOrRetract(op, Left(e), a, Right(t))),
                },
                Term::AddOrRetract(_, Left(_), _, Left(_)) => unreachable!(),
            }
        }

        next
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
        let upserts_ev = self.upserts_ev.iter();
        upserts_e
            .map(|UpsertE(t, a, v)| (t.clone(), *a, Left(v.clone())))
            .chain(upserts_ev.map(|UpsertEV(t, a, v)| (t.clone(), *a, Right(v.clone()))))
            .collect()
    }

    /// Evolve potential upserts that haven't resolved into allocations.
    pub(crate) fn allocate_unresolved_upserts(&mut self) -> Result<()> {
        let mut upserts_ev = vec![];
        ::std::mem::swap(&mut self.upserts_ev, &mut upserts_ev);

        self.allocations.extend(
            upserts_ev.into_iter().map(|UpsertEV(t1, a, t2)| {
                Term::AddOrRetract(OpType::Add, Right(t1), a, Right(t2))
            }),
        );

        Ok(())
    }

    /// After evolution is complete, yield the set of tempids that require entid allocation.
    ///
    /// Some of the tempids may be identified, so we also provide a map from tempid to a dense set
    /// of contiguous integer labels.
    pub(crate) fn temp_ids_in_allocations(
        &self,
        same: &HashMap<TempIdHandle, TempIdHandle>,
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
            let rep = same.get(&tempid).unwrap_or(&tempid).clone();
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
