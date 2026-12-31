// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

#![allow(clippy::single_match)]

use core_traits::{Entid, TypedValue, ValueType, ValueTypeSet};

use mentat_core::{Cloned, HasSchema};

use edn::query::{
    NonIntegerConstant, Pattern, PatternNonValuePlace, PatternValuePlace, SrcVar, Variable,
};

use crate::clauses::ConjoiningClauses;

use query_algebrizer_traits::errors::{AlgebrizerError, Result};

use crate::types::{
    ColumnConstraint, DatomsColumn, DatomsTable, EmptyBecause, EvolvedNonValuePlace,
    EvolvedPattern, EvolvedValuePlace, PlaceOrEmpty, QualifiedAlias, SourceAlias,
};

use crate::Known;

pub fn into_typed_value(nic: NonIntegerConstant) -> TypedValue {
    match nic {
        // Bigint value constants are rejected before evolution by
        // `reject_unsupported_pattern` (#280), so this arm is never reached.
        NonIntegerConstant::BigInteger(_) => {
            unreachable!("bigint pattern value constants are rejected before evolution (#280)")
        }
        NonIntegerConstant::Boolean(v) => TypedValue::Boolean(v),
        NonIntegerConstant::Float(v) => TypedValue::Double(v),
        NonIntegerConstant::Text(v) => v.into(),
        NonIntegerConstant::Instant(v) => TypedValue::Instant(v),
        NonIntegerConstant::Uuid(v) => TypedValue::Uuid(v),
    }
}

/// Application of patterns.
impl ConjoiningClauses {
    /// Apply the constraints in the provided pattern to this CC.
    ///
    /// This is a single-pass process, which means it is naturally incomplete, failing to take into
    /// account all information spread across two patterns.
    ///
    /// If the constraints cannot be satisfied -- for example, if this pattern includes a numeric
    /// attribute and a string value -- then the `empty_because` field on the CC is flipped and
    /// the function returns.
    ///
    /// A pattern being impossible to satisfy isn't necessarily a bad thing -- this query might
    /// have branched clauses that apply to different knowledge bases, and might refer to
    /// vocabulary that isn't (yet) used in this one.
    ///
    /// Most of the work done by this function depends on the schema and ident maps in the DB. If
    /// these change, then any work done is invalid.
    ///
    /// There's a lot more we can do here and later by examining the
    /// attribute:
    ///
    /// - If it's unique, and we have patterns like
    ///
    ///     [?x :foo/unique 5] [?x :foo/unique ?y]
    ///
    ///   then we can either prove impossibility (the two objects must
    ///   be equal) or deduce identity and simplify the query.
    ///
    /// - The same, if it's cardinality-one and the entity is known.
    ///
    /// - If there's a value index on this attribute, we might want to
    ///   run this pattern early in the query.
    ///
    /// - A unique-valued attribute can sometimes be rewritten into an
    ///   existence subquery instead of a join.
    ///
    /// This method is only public for use from `or.rs`.
    pub(crate) fn apply_pattern_clause_for_alias(
        &mut self,
        known: Known,
        pattern: &EvolvedPattern,
        alias: &SourceAlias,
    ) {
        if self.is_known_empty() {
            return;
        }

        // Process each place in turn, applying constraints.
        // Both `e` and `a` must be entities, which is equivalent here
        // to being typed as Ref.
        // Sorry for the duplication; Rust makes it a pain to abstract this.

        // The transaction part of a pattern must be an entid, variable, or placeholder.
        self.constrain_to_tx(&pattern.tx);
        self.constrain_to_ref(&pattern.entity);
        self.constrain_to_ref(&pattern.attribute);

        let col = &alias.1;

        let schema = known.schema;
        match pattern.entity {
            EvolvedNonValuePlace::Placeholder =>
                // Placeholders don't contribute any column bindings, nor do
            // they constrain the query -- there's no need to produce
            // IS NOT NULL, because we don't store nulls in our schema.
                {}
            EvolvedNonValuePlace::Variable(ref v) => {
                self.bind_column_to_var(schema, col.clone(), DatomsColumn::Entity, v.clone())
            }
            EvolvedNonValuePlace::Entid(entid) => {
                self.constrain_column_to_entity(col.clone(), DatomsColumn::Entity, entid)
            }
        }

        match pattern.attribute {
            EvolvedNonValuePlace::Placeholder => (),
            EvolvedNonValuePlace::Variable(ref v) => {
                self.bind_column_to_var(schema, col.clone(), DatomsColumn::Attribute, v.clone())
            }
            EvolvedNonValuePlace::Entid(entid) => {
                if !schema.is_attribute(entid) {
                    // Furthermore, that entid must resolve to an attribute. If it doesn't, this
                    // query is meaningless.
                    self.mark_known_empty(EmptyBecause::InvalidAttributeEntid(entid));
                    return;
                }
                self.constrain_attribute(col.clone(), entid)
            }
        }

        // Determine if the pattern's value type is known.
        // We do so by examining the value place and the attribute.
        // At this point it's possible that the type of the value is
        // inconsistent with the attribute; in that case this pattern
        // cannot return results, and we short-circuit.
        let value_type = self.get_value_type(schema, pattern);

        if let (DatomsTable::Datoms, EvolvedNonValuePlace::Entid(a)) =
            (&alias.0, &pattern.attribute)
        {
            if !matches!(
                pattern.value,
                EvolvedValuePlace::Placeholder | EvolvedValuePlace::Variable(_)
            ) {
                self.value_filtered_attributes.insert(*a);
            }
        }

        match pattern.value {
            EvolvedValuePlace::Placeholder => (),

            EvolvedValuePlace::Variable(ref v) => {
                if let Some(this_type) = value_type {
                    // Wouldn't it be nice if we didn't need to clone in the found case?
                    // It doesn't matter too much: collisons won't be too frequent.
                    self.constrain_var_to_type(v.clone(), this_type);
                    if self.is_known_empty() {
                        return;
                    }
                } else {
                    self.untyped_columns
                        .push(QualifiedAlias::new(col.clone(), DatomsColumn::Value));
                }

                self.bind_column_to_var(schema, col.clone(), DatomsColumn::Value, v.clone());
            }
            EvolvedValuePlace::Entid(i) => match value_type {
                Some(ValueType::Ref) => {
                    self.constrain_column_to_entity(col.clone(), DatomsColumn::Value, i);
                }
                None => {
                    self.constrain_column_to_entity(col.clone(), DatomsColumn::Value, i);
                    self.wheres
                        .add_intersection(ColumnConstraint::has_unit_type(
                            QualifiedAlias::new(col.clone(), DatomsColumn::Value),
                            ValueType::Ref,
                        ));
                }
                Some(value_type) => {
                    self.mark_known_empty(EmptyBecause::ValueTypeMismatch(
                        value_type,
                        TypedValue::Ref(i),
                    ));
                }
            },

            EvolvedValuePlace::EntidOrInteger(i) =>
            // If we know the valueType, then we can determine whether this is an entid or an
            // integer. If we don't, then we must generate a more general query with a
            // value_type_tag.
            {
                if let Some(ValueType::Ref) = value_type {
                    self.constrain_column_to_entity(col.clone(), DatomsColumn::Value, i);
                } else {
                    self.constrain_value_to_integer(
                        QualifiedAlias::new(col.clone(), DatomsColumn::Value),
                        i,
                    );
                }
            }
            EvolvedValuePlace::IdentOrKeyword(ref kw) => {
                // If we know the valueType, then we can determine whether this is an ident or a
                // keyword. If we don't, then we must generate a more general query with a
                // value_type_tag.
                // We can also speculatively try to resolve it as an ident; if we fail, then we
                // know it can only return results if treated as a keyword, and we can treat it as
                // such.
                if let Some(ValueType::Ref) = value_type {
                    if let Some(entid) = self.entid_for_ident(schema, kw) {
                        self.constrain_column_to_entity(
                            col.clone(),
                            DatomsColumn::Value,
                            entid.into(),
                        )
                    } else {
                        // A resolution failure means we're done here: this attribute must have an
                        // entity value.
                        self.mark_known_empty(EmptyBecause::UnresolvedIdent(kw.cloned()));
                        return;
                    }
                } else {
                    // It must be a keyword.
                    self.constrain_column_to_constant(
                        col.clone(),
                        DatomsColumn::Value,
                        TypedValue::Keyword(kw.clone()),
                    );
                    self.wheres
                        .add_intersection(ColumnConstraint::has_unit_type(
                            QualifiedAlias::new(col.clone(), DatomsColumn::Value),
                            ValueType::Keyword,
                        ));
                };
            }
            EvolvedValuePlace::Value(ref c) => {
                // TODO: don't allocate.
                let typed_value = c.clone();
                if !typed_value.is_congruent_with(value_type) {
                    // If the attribute and its value don't match, the pattern must fail.
                    // We can never have a congruence failure if `value_type` is `None`, so we
                    // forcibly unwrap here.
                    let value_type = value_type.expect("Congruence failure but couldn't unwrap");
                    let why = EmptyBecause::ValueTypeMismatch(value_type, typed_value);
                    self.mark_known_empty(why);
                    return;
                }

                // TODO: if we don't know the type of the attribute because we don't know the
                // attribute, we can actually work backwards to the set of appropriate attributes
                // from the type of the value itself! #292.
                let typed_value_type = typed_value.value_type();
                self.constrain_column_to_constant(col.clone(), DatomsColumn::Value, typed_value);

                // If we can't already determine the range of values in the DB from the attribute,
                // then we must also constrain the type tag.
                //
                // Input values might be:
                //
                // - A long. This is handled by EntidOrInteger.
                // - A boolean. This is unambiguous.
                // - A double. This is currently unambiguous, though note that SQLite will equate 5.0 with 5.
                // - A string. This is unambiguous.
                // - A keyword. This is unambiguous.
                //
                // Because everything we handle here is unambiguous, we generate a single type
                // restriction from the value type of the typed value.
                if value_type.is_none() {
                    self.wheres
                        .add_intersection(ColumnConstraint::has_unit_type(
                            QualifiedAlias::new(col.clone(), DatomsColumn::Value),
                            typed_value_type,
                        ));
                }
            }
        }

        match pattern.tx {
            EvolvedNonValuePlace::Placeholder => (),
            EvolvedNonValuePlace::Variable(ref v) => {
                self.bind_column_to_var(schema, col.clone(), DatomsColumn::Tx, v.clone());
            }
            EvolvedNonValuePlace::Entid(entid) => {
                self.constrain_column_to_entity(col.clone(), DatomsColumn::Tx, entid);
            }
        }
    }

    fn reverse_lookup(
        &mut self,
        known: Known,
        var: &Variable,
        attr: Entid,
        val: &TypedValue,
    ) -> bool {
        if let Some(attribute) = known.schema.attribute_for_entid(attr) {
            let unique = attribute.unique.is_some();
            if unique {
                match known.get_entid_for_value(attr, val) {
                    None => {
                        self.mark_known_empty(EmptyBecause::CachedAttributeHasNoEntity {
                            value: val.clone(),
                            attr,
                        });
                        true
                    }
                    Some(item) => {
                        self.bind_value(var, TypedValue::Ref(item));
                        true
                    }
                }
            } else {
                match known.get_entids_for_value(attr, val) {
                    None => {
                        self.mark_known_empty(EmptyBecause::CachedAttributeHasNoEntity {
                            value: val.clone(),
                            attr,
                        });
                        true
                    }
                    Some(items) => {
                        if items.len() == 1 {
                            let item = items.iter().next().cloned().unwrap();
                            self.bind_value(var, TypedValue::Ref(item));
                            true
                        } else {
                            // Oh well.
                            // TODO: handle multiple values.
                            false
                        }
                    }
                }
            }
        } else {
            self.mark_known_empty(EmptyBecause::InvalidAttributeEntid(attr));
            true
        }
    }

    // TODO: generalize.
    // TODO: use constant values -- extract transformation code from apply_pattern_clause_for_alias.
    // TODO: loop over all patterns until no more cache values apply?
    fn attempt_cache_lookup(&mut self, known: Known, pattern: &EvolvedPattern) -> bool {
        // Precondition: default source. If it's not default, don't call this.
        assert!(pattern.source == SrcVar::DefaultSrc);

        let schema = known.schema;

        if pattern.tx != EvolvedNonValuePlace::Placeholder {
            return false;
        }

        // See if we can use the cache.
        match pattern.attribute {
            EvolvedNonValuePlace::Entid(attr) => {
                if !schema.is_attribute(attr) {
                    // Furthermore, that entid must resolve to an attribute. If it doesn't, this
                    // query is meaningless.
                    self.mark_known_empty(EmptyBecause::InvalidAttributeEntid(attr));
                    return true;
                }

                let cached_forward = known.is_attribute_cached_forward(attr);
                let cached_reverse = known.is_attribute_cached_reverse(attr);

                if (cached_forward || cached_reverse)
                    && pattern.tx == EvolvedNonValuePlace::Placeholder
                {
                    let attribute = schema.attribute_for_entid(attr).unwrap();

                    // There are two patterns we can handle:
                    //     [?e :some/unique 123 _ _]     -- reverse lookup
                    //     [123 :some/attr ?v _ _]       -- forward lookup
                    match pattern.entity {
                        // Reverse lookup.
                        EvolvedNonValuePlace::Variable(ref var) => {
                            match pattern.value {
                                // TODO: EntidOrInteger etc.
                                EvolvedValuePlace::IdentOrKeyword(ref kw) => {
                                    match attribute.value_type {
                                        ValueType::Ref => {
                                            // It's an ident.
                                            // TODO
                                            return false;
                                        }
                                        ValueType::Keyword => {
                                            let tv: TypedValue = TypedValue::Keyword(kw.clone());
                                            return self.reverse_lookup(known, var, attr, &tv);
                                        }
                                        t => {
                                            let tv: TypedValue = TypedValue::Keyword(kw.clone());
                                            // Anything else can't match an IdentOrKeyword.
                                            self.mark_known_empty(EmptyBecause::ValueTypeMismatch(
                                                t, tv,
                                            ));
                                            return true;
                                        }
                                    }
                                }
                                EvolvedValuePlace::Value(ref val) => {
                                    if cached_reverse {
                                        return self.reverse_lookup(known, var, attr, val);
                                    }
                                }
                                _ => {} // TODO: check constant values against cache.
                            }
                        }

                        // Forward lookup.
                        EvolvedNonValuePlace::Entid(entity) => {
                            match pattern.value {
                                EvolvedValuePlace::Variable(ref var) => {
                                    // TODO: a cardinality-many attribute has several values.
                                    if cached_forward && !attribute.multival {
                                        match known.get_value_for_entid(known.schema, attr, entity)
                                        {
                                            None => {
                                                self.mark_known_empty(
                                                    EmptyBecause::CachedAttributeHasNoValues {
                                                        entity,
                                                        attr,
                                                    },
                                                );
                                                return true;
                                            }
                                            Some(item) => {
                                                self.bind_value(var, item.clone());
                                                return true;
                                            }
                                        }
                                    }
                                }
                                _ => {} // TODO: check constant values against the cache.
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        false
    }

    /// Transform a pattern place into a narrower type.
    /// If that's impossible, returns Empty.
    fn make_evolved_non_value(
        &self,
        known: &Known,
        col: DatomsColumn,
        non_value: PatternNonValuePlace,
    ) -> PlaceOrEmpty<EvolvedNonValuePlace> {
        use self::PlaceOrEmpty::*;
        match non_value {
            PatternNonValuePlace::Placeholder => Place(EvolvedNonValuePlace::Placeholder),
            PatternNonValuePlace::Entid(e) => Place(EvolvedNonValuePlace::Entid(e)),
            PatternNonValuePlace::Ident(kw) => {
                // Resolve the ident.
                if let Some(entid) = known.schema.get_entid(&kw) {
                    Place(EvolvedNonValuePlace::Entid(entid.into()))
                } else {
                    Empty(EmptyBecause::UnresolvedIdent((*kw).clone()))
                }
            }
            PatternNonValuePlace::Variable(var) => {
                // See if we have it!
                match self.bound_value(&var) {
                    None => Place(EvolvedNonValuePlace::Variable(var)),
                    Some(TypedValue::Ref(entid)) => Place(EvolvedNonValuePlace::Entid(entid)),
                    Some(TypedValue::Keyword(kw)) => {
                        // We'll allow this only if it's an ident.
                        if let Some(entid) = known.schema.get_entid(&kw) {
                            Place(EvolvedNonValuePlace::Entid(entid.into()))
                        } else {
                            Empty(EmptyBecause::UnresolvedIdent((*kw).clone()))
                        }
                    }
                    Some(v) => Empty(EmptyBecause::InvalidBinding(col.into(), v)),
                }
            }
        }
    }

    fn make_evolved_entity(
        &self,
        known: &Known,
        entity: PatternNonValuePlace,
    ) -> PlaceOrEmpty<EvolvedNonValuePlace> {
        self.make_evolved_non_value(known, DatomsColumn::Entity, entity)
    }

    fn make_evolved_tx(
        &self,
        known: &Known,
        tx: PatternNonValuePlace,
    ) -> PlaceOrEmpty<EvolvedNonValuePlace> {
        // TODO: make sure that, if it's an entid, it names a tx.
        self.make_evolved_non_value(known, DatomsColumn::Tx, tx)
    }

    /// Evolve the 5th (`added`) place. It is only meaningful as a variable (or a
    /// placeholder); a history pattern binds it to the boolean `added` column of
    /// the `transactions` source.
    fn make_evolved_added(
        &self,
        known: &Known,
        added: PatternNonValuePlace,
    ) -> PlaceOrEmpty<EvolvedNonValuePlace> {
        // A variable bound to a boolean (an `:in` value, `ground`) stays a
        // variable: `apply_history_pattern` constrains the `added` column to
        // the bound value. Treating it as an entity binding made the pattern
        // known-empty, so `(not [?e ?a ?v _ ?op])` excluded nothing.
        if let PatternNonValuePlace::Variable(ref v) = added {
            if let Some(TypedValue::Boolean(_)) = self.bound_value(v) {
                return PlaceOrEmpty::Place(EvolvedNonValuePlace::Variable(v.clone()));
            }
        }
        self.make_evolved_non_value(known, DatomsColumn::Value, added)
    }

    pub(crate) fn make_evolved_attribute(
        &self,
        known: &Known,
        attribute: PatternNonValuePlace,
    ) -> PlaceOrEmpty<(EvolvedNonValuePlace, Option<ValueType>)> {
        use self::PlaceOrEmpty::*;
        self.make_evolved_non_value(known, DatomsColumn::Attribute, attribute)
            .and_then(|a| {
                // Make sure that, if it's an entid, it names an attribute.
                if let EvolvedNonValuePlace::Entid(e) = a {
                    if let Some(attr) = known.schema.attribute_for_entid(e) {
                        Place((a, Some(attr.value_type)))
                    } else {
                        Empty(EmptyBecause::InvalidAttributeEntid(e))
                    }
                } else {
                    Place((a, None))
                }
            })
    }

    pub(crate) fn make_evolved_value(
        &self,
        known: &Known,
        value_type: Option<ValueType>,
        value: PatternValuePlace,
    ) -> PlaceOrEmpty<EvolvedValuePlace> {
        use self::PlaceOrEmpty::*;
        match value {
            PatternValuePlace::Placeholder => Place(EvolvedValuePlace::Placeholder),
            PatternValuePlace::EntidOrInteger(e) => match value_type {
                Some(ValueType::Ref) => Place(EvolvedValuePlace::Entid(e)),
                Some(ValueType::Long) => Place(EvolvedValuePlace::Value(TypedValue::Long(e))),
                Some(ValueType::Double) => Place(EvolvedValuePlace::Value((e as f64).into())),
                Some(t) => Empty(EmptyBecause::ValueTypeMismatch(t, TypedValue::Long(e))),
                None => Place(EvolvedValuePlace::EntidOrInteger(e)),
            },
            PatternValuePlace::IdentOrKeyword(kw) => {
                match value_type {
                    Some(ValueType::Ref) => {
                        // Resolve the ident.
                        if let Some(entid) = known.schema.get_entid(&kw) {
                            Place(EvolvedValuePlace::Entid(entid.into()))
                        } else {
                            Empty(EmptyBecause::UnresolvedIdent((*kw).clone()))
                        }
                    }
                    Some(ValueType::Keyword) => {
                        Place(EvolvedValuePlace::Value(TypedValue::Keyword(kw)))
                    }
                    Some(t) => Empty(EmptyBecause::ValueTypeMismatch(t, TypedValue::Keyword(kw))),
                    None => Place(EvolvedValuePlace::IdentOrKeyword(kw)),
                }
            }
            PatternValuePlace::Variable(var) => {
                // See if we have it!
                match self.bound_value(&var) {
                    None => Place(EvolvedValuePlace::Variable(var)),
                    Some(TypedValue::Ref(entid)) => {
                        if let Some(empty) = self.can_constrain_var_to_type(&var, ValueType::Ref) {
                            Empty(empty)
                        } else {
                            Place(EvolvedValuePlace::Entid(entid))
                        }
                    }
                    Some(val) => {
                        if let Some(empty) = self.can_constrain_var_to_type(&var, val.value_type())
                        {
                            Empty(empty)
                        } else {
                            Place(EvolvedValuePlace::Value(val))
                        }
                    }
                }
            }
            PatternValuePlace::Constant(nic) => {
                Place(EvolvedValuePlace::Value(into_typed_value(nic)))
            }
        }
    }

    pub(crate) fn make_evolved_pattern(
        &self,
        known: Known,
        pattern: Pattern,
    ) -> PlaceOrEmpty<EvolvedPattern> {
        let (e, a, v, tx, added, source) = (
            pattern.entity,
            pattern.attribute,
            pattern.value,
            pattern.tx,
            pattern.added,
            pattern.source,
        );
        use self::PlaceOrEmpty::*;
        match self.make_evolved_entity(&known, e) {
            Empty(because) => Empty(because),
            Place(e) => match self.make_evolved_attribute(&known, a) {
                Empty(because) => Empty(because),
                Place((a, value_type)) => match self.make_evolved_value(&known, value_type, v) {
                    Empty(because) => Empty(because),
                    Place(v) => match self.make_evolved_tx(&known, tx) {
                        Empty(because) => Empty(because),
                        Place(tx) => match self.make_evolved_added(&known, added) {
                            Empty(because) => Empty(because),
                            Place(added) => PlaceOrEmpty::Place(EvolvedPattern {
                                source: source.unwrap_or(SrcVar::DefaultSrc),
                                entity: e,
                                attribute: a,
                                value: v,
                                tx,
                                added,
                            }),
                        },
                    },
                },
            },
        }
    }

    /// Re-examine the pattern to see if it can be specialized or is now known to fail.
    #[allow(unused_variables)]
    pub(crate) fn evolve_pattern(
        &mut self,
        known: Known,
        mut pattern: EvolvedPattern,
    ) -> PlaceOrEmpty<EvolvedPattern> {
        use self::PlaceOrEmpty::*;

        let mut new_entity: Option<EvolvedNonValuePlace> = None;
        let mut new_value: Option<EvolvedValuePlace> = None;

        match &pattern.entity {
            EvolvedNonValuePlace::Variable(ref var) => {
                // See if we have it yet!
                match self.bound_value(var) {
                    None => (),
                    Some(TypedValue::Ref(entid)) => {
                        new_entity = Some(EvolvedNonValuePlace::Entid(entid));
                    }
                    Some(v) => {
                        return Empty(EmptyBecause::TypeMismatch {
                            var: var.clone(),
                            existing: self.known_type_set(var),
                            desired: ValueTypeSet::of_one(ValueType::Ref),
                        });
                    }
                };
            }
            _ => (),
        }
        match &pattern.value {
            EvolvedValuePlace::Variable(ref var) => {
                // See if we have it yet!
                match self.bound_value(var) {
                    None => (),
                    Some(tv) => {
                        new_value = Some(EvolvedValuePlace::Value(tv));
                    }
                };
            }
            _ => (),
        }

        if let Some(e) = new_entity {
            pattern.entity = e;
        }
        if let Some(v) = new_value {
            pattern.value = v;
        }
        Place(pattern)
    }

    #[cfg(test)]
    pub(crate) fn apply_parsed_pattern(&mut self, known: Known, pattern: Pattern) {
        use self::PlaceOrEmpty::*;
        match self.make_evolved_pattern(known, pattern) {
            Empty(e) => self.mark_known_empty(e),
            Place(p) => self
                .apply_pattern(known, p)
                .expect("apply_pattern in test helper"),
        };
    }

    pub(crate) fn apply_pattern(&mut self, known: Known, pattern: EvolvedPattern) -> Result<()> {
        // For now we only support the default source.
        if pattern.source != SrcVar::DefaultSrc {
            let name = match pattern.source {
                SrcVar::NamedSrc(ref n) => n.clone(),
                SrcVar::DefaultSrc => "$".to_string(),
            };
            bail!(AlgebrizerError::UnsupportedSource(name));
        }

        // A history pattern (`[?e ?a ?v ?tx ?added]`, i.e. a non-placeholder 5th
        // place) has no home in the current-state `datoms` table -- it needs
        // retractions and the `added` flag -- so route it to the `transactions`
        // source instead. The current-state `datoms` pattern path (cache
        // lookups, `all_datoms`, fulltext) does not apply here.
        //
        // A temporal bound (as-of/since) also forces the transactions source: a
        // plain current-state pattern under `as-of T` reconstructs the state at
        // T, and under `since T` sees only later datoms.
        if pattern.added != EvolvedNonValuePlace::Placeholder || self.temporal.is_some() {
            return self.apply_history_pattern(known, pattern);
        }

        if self.attempt_cache_lookup(known, &pattern) {
            return Ok(());
        }

        if let Some(alias) = self.alias_table(known.schema, &pattern) {
            self.apply_pattern_clause_for_alias(known, &pattern, &alias);
            self.from.push(alias);
        } else {
            // We didn't determine a table, likely because there was a mismatch
            // between an attribute and a value.
            // We know we cannot return a result, so we short-circuit here.
            self.mark_known_empty(EmptyBecause::AttributeLookupFailed);
        }
        Ok(())
    }

    /// Apply a history pattern (`[?e ?a ?v ?tx ?added]`) by joining against the
    /// `transactions` source, which carries retractions and the `added` flag.
    /// Unlike the current-state `datoms` path, every place binds directly to a
    /// `TransactionsColumn`; there is no attribute-directed table selection
    /// (fulltext/all_datoms) and no cache lookup.
    fn apply_history_pattern(&mut self, known: Known, pattern: EvolvedPattern) -> Result<()> {
        use crate::types::TransactionsColumn;

        let schema = known.schema;
        let attribute = self.get_attribute(schema, &pattern);
        let value_type = attribute.map(|a| a.value_type);
        let table = self.history_table(schema, attribute, &pattern.value);
        let col = self.next_alias_for_table(table);

        self.constrain_to_ref(&pattern.entity);
        self.constrain_to_ref(&pattern.attribute);
        self.constrain_to_tx(&pattern.tx);

        // e, a, tx are refs; added is boolean; v takes whatever the attribute
        // (if known) says, extracting a type tag otherwise.
        match pattern.entity {
            EvolvedNonValuePlace::Placeholder => {}
            EvolvedNonValuePlace::Variable(ref v) => {
                self.bind_column_to_var(schema, col.clone(), TransactionsColumn::Entity, v.clone())
            }
            EvolvedNonValuePlace::Entid(entid) => {
                self.constrain_column_to_entity(col.clone(), TransactionsColumn::Entity, entid)
            }
        }

        match pattern.attribute {
            EvolvedNonValuePlace::Placeholder => {}
            EvolvedNonValuePlace::Variable(ref v) => self.bind_column_to_var(
                schema,
                col.clone(),
                TransactionsColumn::Attribute,
                v.clone(),
            ),
            EvolvedNonValuePlace::Entid(entid) => {
                self.constrain_column_to_entity(col.clone(), TransactionsColumn::Attribute, entid)
            }
        }

        // A value of the wrong type for the attribute matches nothing, as in the current state.
        let value = QualifiedAlias::new(col.clone(), TransactionsColumn::Value);
        let is_a = |cc: &mut Self, constant: TypedValue| match value_type {
            Some(expected) if expected != constant.value_type() => {
                cc.mark_known_empty(EmptyBecause::ValueTypeMismatch(expected, constant));
            }
            Some(_) => {}
            None => cc.wheres.add_intersection(ColumnConstraint::has_unit_type(
                value.clone(),
                constant.value_type(),
            )),
        };
        match pattern.value {
            EvolvedValuePlace::Placeholder => {}
            EvolvedValuePlace::Variable(ref v) => {
                if let Some(this_type) = value_type {
                    self.constrain_var_to_type(v.clone(), this_type);
                    if self.is_known_empty() {
                        return Ok(());
                    }
                } else {
                    self.untyped_columns.push(value.clone());
                }
                self.bind_column_to_var(schema, col.clone(), TransactionsColumn::Value, v.clone());
            }
            EvolvedValuePlace::Entid(i) => {
                is_a(self, TypedValue::Ref(i));
                self.constrain_column_to_entity(col.clone(), TransactionsColumn::Value, i);
            }
            EvolvedValuePlace::EntidOrInteger(i) => {
                if let Some(ValueType::Ref) = value_type {
                    self.constrain_column_to_entity(col.clone(), TransactionsColumn::Value, i);
                } else {
                    self.constrain_value_to_integer(value.clone(), i);
                }
            }
            EvolvedValuePlace::IdentOrKeyword(ref kw) => {
                if let Some(ValueType::Ref) = value_type {
                    if let Some(entid) = self.entid_for_ident(schema, kw) {
                        self.constrain_column_to_entity(
                            col.clone(),
                            TransactionsColumn::Value,
                            entid.into(),
                        );
                    } else {
                        self.mark_known_empty(EmptyBecause::UnresolvedIdent(kw.cloned()));
                        return Ok(());
                    }
                } else {
                    let constant = TypedValue::Keyword(kw.clone());
                    is_a(self, constant.clone());
                    self.constrain_column_to_constant(
                        col.clone(),
                        TransactionsColumn::Value,
                        constant,
                    );
                }
            }
            EvolvedValuePlace::Value(ref c) => {
                is_a(self, c.clone());
                self.constrain_column_to_constant(
                    col.clone(),
                    TransactionsColumn::Value,
                    c.clone(),
                );
            }
        }

        match pattern.tx {
            EvolvedNonValuePlace::Placeholder => {}
            EvolvedNonValuePlace::Variable(ref v) => {
                self.bind_column_to_var(schema, col.clone(), TransactionsColumn::Tx, v.clone());
            }
            EvolvedNonValuePlace::Entid(entid) => {
                self.constrain_column_to_entity(col.clone(), TransactionsColumn::Tx, entid);
            }
        }

        match pattern.added {
            EvolvedNonValuePlace::Placeholder => {}
            EvolvedNonValuePlace::Variable(ref v) => {
                self.constrain_var_to_type(v.clone(), ValueType::Boolean);
                if self.is_known_empty() {
                    return Ok(());
                }
                self.bind_column_to_var(schema, col.clone(), TransactionsColumn::Added, v.clone());
            }
            EvolvedNonValuePlace::Entid(_) => {
                // `added` is a boolean flag, never an entid; a resolved-entity
                // 5th place means the query cannot match.
                self.mark_known_empty(EmptyBecause::AttributeLookupFailed);
                return Ok(());
            }
        }

        // Apply any whole-query temporal bound to this transactions alias.
        if let Some(temporal) = self.temporal {
            let history = pattern.added != EvolvedNonValuePlace::Placeholder;
            self.apply_temporal_bound(temporal, table, &col, history);
            if self.is_known_empty() {
                return Ok(());
            }
        }

        self.from.push(SourceAlias(table, col));
        Ok(())
    }

    /// Constrain a `transactions` alias according to a whole-query temporal bound
    /// (Datomic's as-of / since; see `TemporalBound`).
    ///
    ///   * Every pattern: `tx > since` and `tx <= as_of`, for whichever is set.
    ///   * A *current-state* pattern (`added` is a placeholder) also needs the
    ///     row to be an assertion (`added = 1`) with no retraction of the same
    ///     (e, a, v) after it (and at or before `as_of`, if set): a correlated
    ///     `NOT EXISTS` on `transactions`. So `since S` is the current datoms
    ///     added after S, not the log after S.
    ///   * A *history* pattern (an explicit `added`) gets only the tx bounds:
    ///     the log in that window, retractions included.
    pub(crate) fn apply_temporal_bound(
        &mut self,
        temporal: crate::clauses::TemporalBound,
        table: DatomsTable,
        col: &crate::types::TableAlias,
        history: bool,
    ) {
        use crate::types::{Column, ComputedTable, Inequality, QueryValue, TransactionsColumn};
        use core_traits::TypedValue;

        let tx_col = |alias: &crate::types::TableAlias| {
            QueryValue::Column(QualifiedAlias(
                alias.clone(),
                Column::Transactions(TransactionsColumn::Tx),
            ))
        };
        let (as_of, since) = (temporal.as_of(), temporal.since());

        if let Some(s) = since {
            // s < tx
            self.wheres.add_intersection(ColumnConstraint::Inequality {
                operator: Inequality::LessThan,
                left: QueryValue::TypedValue(TypedValue::Ref(s)),
                right: tx_col(col),
            });
        }
        if let Some(t) = as_of {
            // tx <= t
            self.wheres.add_intersection(ColumnConstraint::Inequality {
                operator: Inequality::LessThanOrEquals,
                left: tx_col(col),
                right: QueryValue::TypedValue(TypedValue::Ref(t)),
            });
        }
        if history {
            return;
        }

        // Current-state reconstruction: this row must be an assertion
        // (added = 1)...
        self.wheres.add_intersection(ColumnConstraint::Equals(
            QualifiedAlias(col.clone(), Column::Transactions(TransactionsColumn::Added)),
            QueryValue::TypedValue(TypedValue::Boolean(true)),
        ));

        // ...with no later retraction (added = 0) of the same (e, a, v), at a tx
        // after this one (and still at or before `as_of`, if set).
        let inner_alias = self.next_alias_for_table(DatomsTable::Transactions);
        let mut sub = ConjoiningClauses::default();
        sub.from
            .push(SourceAlias(DatomsTable::Transactions, inner_alias.clone()));

        let inner =
            |c: TransactionsColumn| QualifiedAlias(inner_alias.clone(), Column::Transactions(c));
        let outer = |c: TransactionsColumn| {
            QueryValue::Column(QualifiedAlias(col.clone(), Column::Transactions(c)))
        };

        // Correlate e, a, v with the outer row, by the value as stored.
        for c in [
            TransactionsColumn::Entity,
            TransactionsColumn::Attribute,
            TransactionsColumn::ValueTypeTag,
        ] {
            sub.wheres
                .add_intersection(ColumnConstraint::Equals(inner(c.clone()), outer(c)));
        }
        let stored = match table {
            DatomsTable::AllTransactions => TransactionsColumn::RawValue,
            _ => TransactionsColumn::Value,
        };
        sub.wheres.add_intersection(ColumnConstraint::Equals(
            inner(TransactionsColumn::Value),
            outer(stored),
        ));
        // The later row is a retraction (added = 0).
        sub.wheres.add_intersection(ColumnConstraint::Equals(
            inner(TransactionsColumn::Added),
            QueryValue::TypedValue(TypedValue::Boolean(false)),
        ));
        // ...transacted after this row's tx.
        sub.wheres.add_intersection(ColumnConstraint::Inequality {
            operator: Inequality::LessThan,
            left: outer(TransactionsColumn::Tx),
            right: tx_col(&inner_alias),
        });
        if let Some(t) = as_of {
            // ...and still at or before t.
            sub.wheres.add_intersection(ColumnConstraint::Inequality {
                operator: Inequality::LessThanOrEquals,
                left: tx_col(&inner_alias),
                right: QueryValue::TypedValue(TypedValue::Ref(t)),
            });
        }

        self.wheres
            .add_intersection(ColumnConstraint::NotExists(ComputedTable::Subquery(
                Box::new(sub),
            )));
    }
}

#[cfg(test)]
mod testing {
    use super::*;

    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use core_traits::attribute::Unique;
    use core_traits::{Attribute, ValueTypeSet};
    use mentat_core::Schema;

    use edn::query::{Keyword, Variable};

    use crate::clauses::{add_attribute, associate_ident, ident, QueryInputs};

    use crate::types::{
        Column, ColumnConstraint, DatomsTable, QualifiedAlias, QueryValue, SourceAlias,
    };

    use crate::{algebrize, parse_find_string};

    fn alg(schema: &Schema, input: &str) -> ConjoiningClauses {
        let parsed = parse_find_string(input).expect("parse failed");
        let known = Known::for_schema(schema);
        algebrize(known, parsed).expect("algebrize failed").cc
    }

    #[test]
    fn test_unknown_ident() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();
        let known = Known::for_schema(&schema);

        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(Variable::from_valid_name("?x")),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Constant(NonIntegerConstant::Boolean(true)),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        assert!(cc.is_known_empty());
    }

    #[test]
    fn test_unknown_attribute() {
        let mut cc = ConjoiningClauses::default();
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);

        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(Variable::from_valid_name("?x")),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Constant(NonIntegerConstant::Boolean(true)),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        assert!(cc.is_known_empty());
    }

    #[test]
    fn test_apply_simple_pattern() {
        let mut cc = ConjoiningClauses::default();
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Constant(NonIntegerConstant::Boolean(true)),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // println!("{:#?}", cc);

        let d0_e = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Entity);
        let d0_a = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Attribute);
        let d0_v = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Value);

        // After this, we know a lot of things:
        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![SourceAlias(DatomsTable::Datoms, "datoms00".to_string())]
        );

        // ?x must be a ref.
        assert_eq!(cc.known_type(&x).unwrap(), ValueType::Ref);

        // ?x is bound to datoms0.e.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);

        // Our 'where' clauses are two:
        // - datoms0.a = 99
        // - datoms0.v = true
        // No need for a type tag constraint, because the attribute is known.
        assert_eq!(
            cc.wheres,
            vec![
                ColumnConstraint::Equals(d0_a, QueryValue::Entid(99)),
                ColumnConstraint::Equals(d0_v, QueryValue::TypedValue(TypedValue::Boolean(true))),
            ]
            .into()
        );
    }

    #[test]
    fn test_apply_unattributed_pattern() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();

        let x = Variable::from_valid_name("?x");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: PatternNonValuePlace::Placeholder,
                value: PatternValuePlace::Constant(NonIntegerConstant::Boolean(true)),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // println!("{:#?}", cc);

        let d0_e = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Entity);
        let d0_v = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Value);

        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![SourceAlias(DatomsTable::Datoms, "datoms00".to_string())]
        );

        // ?x must be a ref.
        assert_eq!(cc.known_type(&x).unwrap(), ValueType::Ref);

        // ?x is bound to datoms0.e.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);

        // Our 'where' clauses are two:
        // - datoms0.v = true
        // - datoms0.value_type_tag = boolean
        // TODO: implement expand_type_tags.
        assert_eq!(
            cc.wheres,
            vec![
                ColumnConstraint::Equals(d0_v, QueryValue::TypedValue(TypedValue::Boolean(true))),
                ColumnConstraint::has_unit_type(
                    QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Value),
                    ValueType::Boolean
                ),
            ]
            .into()
        );
    }

    /// This test ensures that we do less work if we know the attribute thanks to a var lookup.
    #[test]
    fn test_apply_unattributed_but_bound_pattern_with_returned() {
        let mut cc = ConjoiningClauses::default();
        let mut schema = Schema::default();
        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let a = Variable::from_valid_name("?a");
        let v = Variable::from_valid_name("?v");

        cc.input_variables.insert(a.clone());
        cc.value_bindings
            .insert(a.clone(), TypedValue::typed_ns_keyword("foo", "bar"));
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: PatternNonValuePlace::Variable(a),
                value: PatternValuePlace::Variable(v.clone()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // println!("{:#?}", cc);

        let d0_e = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Entity);
        let d0_a = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Attribute);

        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![SourceAlias(DatomsTable::Datoms, "datoms00".to_string())]
        );

        // ?x must be a ref, and ?v a boolean.
        assert_eq!(cc.known_type(&x), Some(ValueType::Ref));

        // We don't need to extract a type for ?v, because the attribute is known.
        assert!(!cc.extracted_types.contains_key(&v));
        assert_eq!(cc.known_type(&v), Some(ValueType::Boolean));

        // ?x is bound to datoms0.e.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);
        assert_eq!(
            cc.wheres,
            vec![ColumnConstraint::Equals(d0_a, QueryValue::Entid(99)),].into()
        );
    }

    /// Queries that bind non-entity values to entity places can't return results.
    #[test]
    fn test_bind_the_wrong_thing() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();

        let x = Variable::from_valid_name("?x");
        let a = Variable::from_valid_name("?a");
        let v = Variable::from_valid_name("?v");
        let hello = TypedValue::typed_string("hello");

        cc.input_variables.insert(a.clone());
        cc.value_bindings.insert(a.clone(), hello.clone());
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x),
                attribute: PatternNonValuePlace::Variable(a),
                value: PatternValuePlace::Variable(v),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        assert!(cc.is_known_empty());
        assert_eq!(
            cc.empty_because.unwrap(),
            EmptyBecause::InvalidBinding(Column::Fixed(DatomsColumn::Attribute), hello)
        );
    }

    /// This test ensures that we query all_datoms if we're possibly retrieving a string.
    #[test]
    fn test_apply_unattributed_pattern_with_returned() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();

        let x = Variable::from_valid_name("?x");
        let a = Variable::from_valid_name("?a");
        let v = Variable::from_valid_name("?v");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: PatternNonValuePlace::Variable(a),
                value: PatternValuePlace::Variable(v),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // println!("{:#?}", cc);

        let d0_e = QualifiedAlias::new("all_datoms00".to_string(), DatomsColumn::Entity);

        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![SourceAlias(
                DatomsTable::AllDatoms,
                "all_datoms00".to_string()
            )]
        );

        // ?x must be a ref.
        assert_eq!(cc.known_type(&x).unwrap(), ValueType::Ref);

        // ?x is bound to datoms0.e.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);
        assert_eq!(cc.wheres, vec![].into());
    }

    /// This test ensures that we query all_datoms if we're looking for a string.
    #[test]
    fn test_apply_unattributed_pattern_with_string_value() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();

        let x = Variable::from_valid_name("?x");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: PatternNonValuePlace::Placeholder,
                value: PatternValuePlace::Constant("hello".into()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // println!("{:#?}", cc);

        let d0_e = QualifiedAlias::new("all_datoms00".to_string(), DatomsColumn::Entity);
        let d0_v = QualifiedAlias::new("all_datoms00".to_string(), DatomsColumn::Value);

        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![SourceAlias(
                DatomsTable::AllDatoms,
                "all_datoms00".to_string()
            )]
        );

        // ?x must be a ref.
        assert_eq!(cc.known_type(&x).unwrap(), ValueType::Ref);

        // ?x is bound to datoms0.e.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);

        // Our 'where' clauses are two:
        // - datoms0.v = 'hello'
        // - datoms0.value_type_tag = string
        // TODO: implement expand_type_tags.
        assert_eq!(
            cc.wheres,
            vec![
                ColumnConstraint::Equals(
                    d0_v,
                    QueryValue::TypedValue(TypedValue::typed_string("hello"))
                ),
                ColumnConstraint::has_unit_type(
                    QualifiedAlias::new("all_datoms00".to_string(), DatomsColumn::Value),
                    ValueType::String
                ),
            ]
            .into()
        );
    }

    #[test]
    fn test_apply_two_patterns() {
        let mut cc = ConjoiningClauses::default();
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        associate_ident(&mut schema, Keyword::namespaced("foo", "roz"), 98);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );
        add_attribute(
            &mut schema,
            98,
            Attribute {
                value_type: ValueType::String,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: ident("foo", "roz"),
                value: PatternValuePlace::Constant("idgoeshere".into()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Variable(y),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // Finally, expand column bindings to get the overlaps for ?x.
        cc.expand_column_bindings();

        let d0_e = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Entity);
        let d0_a = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Attribute);
        let d0_v = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Value);
        let d1_e = QualifiedAlias::new("datoms01".to_string(), DatomsColumn::Entity);
        let d1_a = QualifiedAlias::new("datoms01".to_string(), DatomsColumn::Attribute);

        assert!(!cc.is_known_empty());
        assert_eq!(
            cc.from,
            vec![
                SourceAlias(DatomsTable::Datoms, "datoms00".to_string()),
                SourceAlias(DatomsTable::Datoms, "datoms01".to_string()),
            ]
        );

        // ?x must be a ref.
        assert_eq!(cc.known_type(&x).unwrap(), ValueType::Ref);

        // ?x is bound to datoms0.e and datoms1.e.
        assert_eq!(
            cc.column_bindings.get(&x).unwrap(),
            &vec![d0_e.clone(), d1_e.clone(),]
        );

        // Our 'where' clauses are four:
        // - datoms0.a = 98 (:foo/roz)
        // - datoms0.v = "idgoeshere"
        // - datoms1.a = 99 (:foo/bar)
        // - datoms1.e = datoms0.e
        assert_eq!(
            cc.wheres,
            vec![
                ColumnConstraint::Equals(d0_a, QueryValue::Entid(98)),
                ColumnConstraint::Equals(
                    d0_v,
                    QueryValue::TypedValue(TypedValue::typed_string("idgoeshere"))
                ),
                ColumnConstraint::Equals(d1_a, QueryValue::Entid(99)),
                ColumnConstraint::Equals(d0_e, QueryValue::Column(d1_e)),
            ]
            .into()
        );
    }

    #[test]
    fn test_value_bindings() {
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");

        let b: BTreeMap<Variable, TypedValue> = vec![(y.clone(), TypedValue::Boolean(true))]
            .into_iter()
            .collect();
        let inputs = QueryInputs::with_values(b);
        let variables: BTreeSet<Variable> =
            vec![Variable::from_valid_name("?y")].into_iter().collect();
        let mut cc = ConjoiningClauses::with_inputs(variables, inputs);

        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Variable(y.clone()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        let d0_e = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Entity);
        let d0_a = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Attribute);
        let d0_v = QualifiedAlias::new("datoms00".to_string(), DatomsColumn::Value);

        // ?y has been expanded into `true`.
        assert_eq!(
            cc.wheres,
            vec![
                ColumnConstraint::Equals(d0_a, QueryValue::Entid(99)),
                ColumnConstraint::Equals(d0_v, QueryValue::TypedValue(TypedValue::Boolean(true))),
            ]
            .into()
        );

        // There is no binding for ?y.
        assert!(!cc.column_bindings.contains_key(&y));

        // ?x is bound to the entity.
        assert_eq!(cc.column_bindings.get(&x).unwrap(), &vec![d0_e]);
    }

    #[test]
    /// Bind a value to a variable in a query where the type of the value disagrees with the type of
    /// the variable inferred from known attributes.
    fn test_value_bindings_type_disagreement() {
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");

        let b: BTreeMap<Variable, TypedValue> = vec![(y.clone(), TypedValue::Long(42))]
            .into_iter()
            .collect();
        let inputs = QueryInputs::with_values(b);
        let variables: BTreeSet<Variable> =
            vec![Variable::from_valid_name("?y")].into_iter().collect();
        let mut cc = ConjoiningClauses::with_inputs(variables, inputs);

        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Variable(y),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // The type of the provided binding doesn't match the type of the attribute.
        assert!(cc.is_known_empty());
    }

    #[test]
    /// Bind a non-textual value to a variable in a query where the variable is used as the value
    /// of a fulltext-valued attribute.
    fn test_fulltext_type_disagreement() {
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::String,
                index: true,
                fulltext: true,
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");

        let b: BTreeMap<Variable, TypedValue> = vec![(y.clone(), TypedValue::Long(42))]
            .into_iter()
            .collect();
        let inputs = QueryInputs::with_values(b);
        let variables: BTreeSet<Variable> =
            vec![Variable::from_valid_name("?y")].into_iter().collect();
        let mut cc = ConjoiningClauses::with_inputs(variables, inputs);

        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Variable(y),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // The type of the provided binding doesn't match the type of the attribute.
        assert!(cc.is_known_empty());
    }

    #[test]
    /// Apply two patterns with differently typed attributes, but sharing a variable in the value
    /// place. No value can bind to a variable and match both types, so the CC is known to return
    /// no results.
    fn test_apply_two_conflicting_known_patterns() {
        let mut cc = ConjoiningClauses::default();
        let mut schema = Schema::default();

        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        associate_ident(&mut schema, Keyword::namespaced("foo", "roz"), 98);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );
        add_attribute(
            &mut schema,
            98,
            Attribute {
                value_type: ValueType::String,
                unique: Some(Unique::Identity),
                ..Default::default()
            },
        );

        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: ident("foo", "roz"),
                value: PatternValuePlace::Variable(y.clone()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x),
                attribute: ident("foo", "bar"),
                value: PatternValuePlace::Variable(y.clone()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // Finally, expand column bindings to get the overlaps for ?x.
        cc.expand_column_bindings();

        assert!(cc.is_known_empty());
        assert_eq!(
            cc.empty_because.unwrap(),
            EmptyBecause::TypeMismatch {
                var: y,
                existing: ValueTypeSet::of_one(ValueType::String),
                desired: ValueTypeSet::of_one(ValueType::Boolean),
            }
        );
    }

    #[test]
    #[should_panic(expected = "assertion failed: cc.is_known_empty()")]
    /// This test needs range inference in order to succeed: we must deduce that ?y must
    /// simultaneously be a boolean-valued attribute and a ref-valued attribute, and thus
    /// the CC can never return results.
    fn test_apply_two_implicitly_conflicting_patterns() {
        let mut cc = ConjoiningClauses::default();
        let schema = Schema::default();

        // [:find ?x :where
        //  [?x ?y true]
        //  [?z ?y ?x]]
        let x = Variable::from_valid_name("?x");
        let y = Variable::from_valid_name("?y");
        let z = Variable::from_valid_name("?z");
        let known = Known::for_schema(&schema);
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(x.clone()),
                attribute: PatternNonValuePlace::Variable(y.clone()),
                value: PatternValuePlace::Constant(NonIntegerConstant::Boolean(true)),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );
        cc.apply_parsed_pattern(
            known,
            Pattern {
                source: None,
                entity: PatternNonValuePlace::Variable(z),
                attribute: PatternNonValuePlace::Variable(y),
                value: PatternValuePlace::Variable(x.clone()),
                tx: PatternNonValuePlace::Placeholder,
                added: PatternNonValuePlace::Placeholder,
            },
        );

        // Finally, expand column bindings to get the overlaps for ?x.
        cc.expand_column_bindings();

        assert!(cc.is_known_empty());
        assert_eq!(
            cc.empty_because.unwrap(),
            EmptyBecause::TypeMismatch {
                var: x,
                existing: ValueTypeSet::of_one(ValueType::Ref),
                desired: ValueTypeSet::of_one(ValueType::Boolean),
            }
        );
    }

    #[test]
    fn ensure_extracted_types_is_cleared() {
        let query = r#"[:find ?e ?v :where [_ _ ?v] [?e :foo/bar ?v]]"#;
        let mut schema = Schema::default();
        associate_ident(&mut schema, Keyword::namespaced("foo", "bar"), 99);
        add_attribute(
            &mut schema,
            99,
            Attribute {
                value_type: ValueType::Boolean,
                ..Default::default()
            },
        );
        let e = Variable::from_valid_name("?e");
        let v = Variable::from_valid_name("?v");
        let cc = alg(&schema, query);
        assert_eq!(
            cc.known_types.get(&e),
            Some(&ValueTypeSet::of_one(ValueType::Ref))
        );
        assert_eq!(
            cc.known_types.get(&v),
            Some(&ValueTypeSet::of_one(ValueType::Boolean))
        );
        assert!(!cc.extracted_types.contains_key(&e));
        assert!(!cc.extracted_types.contains_key(&v));
    }
}
