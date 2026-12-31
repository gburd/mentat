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

use thiserror::Error;

use std::collections::{BTreeMap, BTreeSet};

use rusqlite;

use edn::entities::TempId;

use core_traits::{Entid, KnownEntid, TypedValue, ValueType};

pub type Result<T> = ::std::result::Result<T, DbError>;

/// Return early with an error, converting the given error value into the
/// function's error type via `From`. Replacement for `failure::bail!`.
#[macro_export]
macro_rules! bail {
    ($e:expr) => {
        return ::std::result::Result::Err(::std::convert::From::from($e))
    };
}

/// Attach a `DbErrorKind` context to a `Result`, discarding the original
/// error's payload (matching the prior `failure`-based behavior, which only
/// surfaced the context kind). Replacement for `failure::ResultExt`.
pub trait ResultExt<T> {
    fn context(self, kind: DbErrorKind) -> Result<T>;
}

impl<T, E> ResultExt<T> for ::std::result::Result<T, E> {
    fn context(self, kind: DbErrorKind) -> Result<T> {
        self.map_err(|_| DbError::from(kind))
    }
}

/// Say what a failed SQL statement was for, keeping SQLite's reason (a read-only file, a full disk).
pub trait SqlResultExt<T> {
    fn sql_context(self, kind: DbErrorKind) -> Result<T>;
}

impl<T> SqlResultExt<T> for ::std::result::Result<T, rusqlite::Error> {
    fn sql_context(self, kind: DbErrorKind) -> Result<T> {
        self.map_err(|e| DbErrorKind::RusqliteError(format!("{kind}: {e}")).into())
    }
}

// TODO Error/ErrorKind pair
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CardinalityConflict {
    /// A cardinality one attribute has multiple assertions `[e a v1], [e a v2], ...`.
    CardinalityOneAddConflict {
        e: Entid,
        a: Entid,
        vs: BTreeSet<TypedValue>,
    },

    /// A datom has been both asserted and retracted, like `[:db/add e a v]` and `[:db/retract e a v]`.
    AddRetractConflict {
        e: Entid,
        a: Entid,
        vs: BTreeSet<TypedValue>,
    },
}

// TODO Error/ErrorKind pair
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SchemaConstraintViolation {
    /// A transaction tried to assert datoms where one tempid upserts to two (or more) distinct
    /// entids.
    ConflictingUpserts {
        /// A map from tempid to the entids it would upsert to.
        ///
        /// In the future, we might even be able to attribute the upserts to particular (reduced)
        /// datoms, i.e., to particular `[e a v]` triples that caused the constraint violation.
        /// Attributing constraint violations to input data is more difficult to the multiple
        /// rewriting passes the input undergoes.
        conflicting_upserts: BTreeMap<TempId, BTreeSet<KnownEntid>>,
    },

    /// A transaction tried to assert a datom or datoms with the wrong value `v` type(s).
    TypeDisagreements {
        /// The key (`[e a v]`) has an invalid value `v`: it is not of the expected value type.
        conflicting_datoms: BTreeMap<(Entid, Entid, TypedValue), ValueType>,
    },

    /// A transaction tried to assert datoms that don't observe the schema's cardinality constraints.
    CardinalityConflicts { conflicts: Vec<CardinalityConflict> },
}

impl ::std::fmt::Display for SchemaConstraintViolation {
    fn fmt(&self, f: &mut ::std::fmt::Formatter) -> ::std::fmt::Result {
        use self::SchemaConstraintViolation::*;
        match self {
            ConflictingUpserts {
                ref conflicting_upserts,
            } => {
                writeln!(f, "conflicting upserts:")?;
                for (tempid, entids) in conflicting_upserts {
                    writeln!(f, "  tempid {:?} upserts to {:?}", tempid, entids)?;
                }
                Ok(())
            }
            TypeDisagreements {
                ref conflicting_datoms,
            } => {
                writeln!(f, "type disagreements:")?;
                for (datom, expected_type) in conflicting_datoms {
                    writeln!(
                        f,
                        "  expected value of type {} but got datom [{} {} {:?}]",
                        expected_type, datom.0, datom.1, datom.2
                    )?;
                }
                Ok(())
            }
            CardinalityConflicts { ref conflicts } => {
                writeln!(f, "cardinality conflicts:")?;
                for conflict in conflicts {
                    writeln!(f, "  {:?}", conflict)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum InputError {
    /// Map notation included a bad `:db/id` value.
    BadDbId,

    /// A value place cannot be interpreted as an entity place (for example, in nested map
    /// notation).
    BadEntityPlace,
}

impl ::std::fmt::Display for InputError {
    fn fmt(&self, f: &mut ::std::fmt::Formatter) -> ::std::fmt::Result {
        use self::InputError::*;
        match self {
            BadDbId => {
                writeln!(f, ":db/id in map notation must either not be present or be an entid, an ident, or a tempid")
            }
            BadEntityPlace => {
                writeln!(f, "cannot convert value place into entity place")
            }
        }
    }
}

fn tempid_not_an_entity(t: &TempId) -> String {
    match t {
        TempId::External(s) => {
            format!(
                ":db.error/tempid-not-an-entity tempid \"{s}\" used only as value in transaction"
            )
        }
        // An entity map without :db/id gets an internal tempid.
        TempId::Internal(_) => ":db.error/tempid-not-an-entity an entity map without :db/id \
                                asserts nothing about its own entity, which is used only as value \
                                in transaction"
            .to_string(),
    }
}

#[derive(Clone, Debug, Error)]
#[error(transparent)]
pub struct DbError {
    inner: DbErrorKind,
}

impl DbError {
    pub fn kind(&self) -> DbErrorKind {
        self.inner.clone()
    }
}

impl From<DbErrorKind> for DbError {
    fn from(kind: DbErrorKind) -> Self {
        DbError { inner: kind }
    }
}

impl From<sql_traits::conn::SqlError> for DbError {
    fn from(error: sql_traits::conn::SqlError) -> Self {
        DbError {
            inner: DbErrorKind::RusqliteError(error.message),
        }
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(error: rusqlite::Error) -> Self {
        DbError {
            inner: DbErrorKind::RusqliteError(error.to_string()),
        }
    }
}

#[derive(Clone, PartialEq, Debug, Error)]
pub enum DbErrorKind {
    /// We're just not done yet.  Recognized a feature that is not yet implemented.
    #[error("not yet implemented: {0}")]
    NotYetImplemented(String),

    /// We've been given a value that isn't the correct Mentat type.
    #[error("value '{0}' is not the expected Mentat value type {1:?}")]
    BadValuePair(String, ValueType),

    /// We've got corrupt data in the SQL store: a value and value_type_tag don't line up.
    /// TODO _1.data_type()
    #[error("bad SQL (value_type_tag, value) pair: ({0:?}, {1:?})")]
    BadSQLValuePair(sql_traits::conn::SqlValue, i32),

    /// The SQLite file isn't a store, or not one this version can read.
    #[error("not a mentat store: {0}")]
    NotAStore(String),

    /// A bootstrap definition couldn't be parsed or installed.  This is a programmer error, not
    /// a runtime error.
    #[error("bad bootstrap definition: {0}")]
    BadBootstrapDefinition(String),

    /// A schema assertion couldn't be parsed.
    #[error("bad schema assertion: {0}")]
    BadSchemaAssertion(String),

    /// An ident->entid mapping failed.
    #[error("no entid found for ident: {0}")]
    UnrecognizedIdent(String),

    /// An entid->ident mapping failed.
    #[error("no ident found for entid: {0}")]
    UnrecognizedEntid(Entid),

    /// Tried to transact an entid that isn't allocated.
    #[error("entid not allocated: {0}")]
    UnallocatedEntid(Entid),

    #[error("unknown attribute for entid: {0}")]
    UnknownAttribute(Entid),

    #[error("cannot reverse-cache non-unique attribute: {0}")]
    CannotCacheNonUniqueAttributeInReverse(Entid),

    #[error("the value of {1} on entity {0} is NaN, which can't be stored")]
    NotANumber(Entid, String),

    #[error("schema alteration failed: {0}")]
    SchemaAlterationFailed(String),

    /// A transaction tried to violate a constraint of the schema of the Mentat store.
    #[error("schema constraint violation: {0}")]
    SchemaConstraintViolation(SchemaConstraintViolation),

    /// The transaction was malformed in some way (that was not recognized at parse time; for
    /// example, in a way that is schema-dependent).
    #[error("transaction input error: {0}")]
    InputError(InputError),

    #[error(
        "Cannot transact a fulltext assertion with a typed value that is not :db/valueType :db.type/string"
    )]
    WrongTypeValueForFtsAssertion,

    // SQL errors.
    #[error("could not update a cache")]
    CacheUpdateFailed,

    #[error("Could not set_user_version")]
    CouldNotSetVersionPragma,

    #[error("Could not get_user_version")]
    CouldNotGetVersionPragma,

    #[error("Could not search!")]
    CouldNotSearch,

    #[error("Could not insert transaction: failed to add datoms not already present")]
    TxInsertFailedToAddMissingDatoms,

    #[error("Could not insert transaction: failed to retract datoms already present")]
    TxInsertFailedToRetractDatoms,

    #[error("Could not update datoms: failed to retract datoms already present")]
    DatomsUpdateFailedToRetract,

    #[error("Could not update datoms: failed to add datoms not already present")]
    DatomsUpdateFailedToAdd,

    #[error("Failed to create temporary tables")]
    FailedToCreateTempTables,

    #[error("Could not insert non-fts one statements into temporary search table!")]
    NonFtsInsertionIntoTempSearchTableFailed,

    #[error("Could not insert fts values into fts table!")]
    FtsInsertionFailed,

    #[error("Could not insert FTS statements into temporary search table!")]
    FtsInsertionIntoTempSearchTableFailed,

    #[error("Could not drop FTS search ids!")]
    FtsFailedToDropSearchIds,

    #[error("Could not update partition map")]
    FailedToUpdatePartitionMap,

    #[error("Can't operate over mixed timelines")]
    TimelinesMixed,

    #[error("Can't move transactions to a non-empty timeline")]
    TimelinesMoveToNonEmpty,

    #[error("Supplied an invalid transaction range")]
    TimelinesInvalidRange,

    /// A `:db.fn/cas` (compare-and-swap) found the current value of `[e a]`
    /// did not match the expected `old` value, so the swap was rejected and the
    /// whole transaction aborts. `expected`/`actual` are `None` when the value
    /// is nil/absent.
    #[error("compare-and-swap failed for [{e} {a}]: expected {}, got {}", .expected.as_deref().unwrap_or("nil"), .actual.as_deref().unwrap_or("nil"))]
    CasMismatch {
        e: i64,
        a: i64,
        expected: Option<String>,
        actual: Option<String>,
    },

    /// A tempid is the value of a ref but the entity of no datom, and doesn't upsert, so it
    /// would name a new entity with no datoms (Datomic's `:db.error/tempid-not-an-entity`).
    #[error("{}", tempid_not_an_entity(.0))]
    TempIdNotAnEntity(TempId),

    /// A `:db/unique` value asserted for entity `e` that entity `holder` already has
    /// (pg_mentat's message, word for word).
    #[error(
        ":db.error/unique-conflict Unique constraint violation for attribute '{attr}' \
         (unique type: :db.unique/{unique}). The asserted value {value} already exists on \
         entity {holder} but is being asserted for entity {e}. To reassign the value, first \
         retract it from entity {holder}."
    )]
    UniqueConflict {
        attr: String,
        unique: &'static str,
        value: String,
        holder: Entid,
        e: Entid,
    },

    // It would be better to capture the underlying `rusqlite::Error`, but that type doesn't
    // implement many useful traits, including `Clone`, `Eq`, and `PartialEq`.
    #[error("SQL error: {0}")]
    RusqliteError(String),
}
