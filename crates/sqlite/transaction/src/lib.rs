// Copyright 2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

/// Return early with an error, converting via `From`. Replaces `failure::bail!`.
macro_rules! bail {
    ($e:expr) => {
        return ::std::result::Result::Err(::std::convert::From::from($e))
    };
}

extern crate rusqlite;

extern crate core_traits;
extern crate db_traits;
extern crate edn;
extern crate mentat_core;
extern crate mentat_db;
extern crate mentat_query_algebrizer;
extern crate mentat_query_projector;
extern crate mentat_query_pull;
extern crate mentat_sql;
extern crate public_traits;

use std::sync::{Arc, Mutex};

use std::io::Read;

use std::borrow::Borrow;

use std::collections::BTreeMap;

use std::fs::File;

use std::path::Path;

use edn::entities::{OpType, TempId};
use edn::{InternSet, Keyword};

use core_traits::{Attribute, Entid, KnownEntid, StructuredMap, TypedValue, ValueType};

use public_traits::errors::{MentatError, Result};

use mentat_core::{HasSchema, Schema, TxReport, ValueRc};

use mentat_query_pull::{pull_attributes_for_entities, pull_attributes_for_entity};

use mentat_db::{
    transact, transact_terms, InProgressObserverTransactWatcher, NullWatcher, PartitionMap,
    TransactWatcher, TransactableValue, TxObservationService,
};

use mentat_db::internal_types::TermWithTempIds;

use mentat_db::cache::{InProgressCacheTransactWatcher, InProgressSQLiteAttributeCache};

pub mod entity_builder;
pub mod metadata;
pub mod options;
pub mod query;

pub use crate::entity_builder::{InProgressBuilder, TermBuilder};

pub use crate::metadata::Metadata;

use crate::query::{
    lookup_value_for_attribute, lookup_values_for_attribute, q_explain, q_once, q_prepare,
    q_uncached, Known, PreparedResult, QueryExplanation, QueryInputs, QueryOutput,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheDirection {
    Forward,
    Reverse,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheAction {
    Register,
    Deregister,
}

/// Represents an in-progress, not yet committed, set of changes to the store.
/// Call `commit` to commit your changes, or `rollback` to discard them.
/// A transaction is held open until you do so.
/// Your changes will be implicitly dropped along with this struct.
pub struct InProgress<'a, 'c> {
    pub transaction: rusqlite::Transaction<'c>,
    pub mutex: &'a Mutex<Metadata>,
    pub generation: u64,
    pub partition_map: PartitionMap,
    /// The one `Metadata` has, until a transaction changes it.
    pub schema: Arc<Schema>,
    pub cache: InProgressSQLiteAttributeCache,
    pub use_caching: bool,
    pub tx_observer: &'a Mutex<TxObservationService>,
    pub tx_observer_watcher: InProgressObserverTransactWatcher,
}

/// The savepoint one transaction of an `InProgress` runs in: rolled back when dropped, unless
/// committed.
fn begin_savepoint<'t>(
    transaction: &'t mut rusqlite::Transaction<'_>,
) -> Result<rusqlite::Savepoint<'t>> {
    // Outside a transaction SAVEPOINT would begin one, and releasing it would commit.
    if transaction.is_autocommit() {
        bail!(MentatError::TransactionRolledBack);
    }
    Ok(transaction.savepoint_with_name("mentat_transact")?)
}

/// Represents an in-progress set of reads to the store. Just like `InProgress`,
/// which is read-write, but only allows for reads.
pub struct InProgressRead<'a, 'c> {
    pub in_progress: InProgress<'a, 'c>,
}

pub trait Queryable {
    fn q_explain<T>(&self, query: &str, inputs: T) -> Result<QueryExplanation>
    where
        T: Into<Option<QueryInputs>>;
    fn q_once<T>(&self, query: &str, inputs: T) -> Result<QueryOutput>
    where
        T: Into<Option<QueryInputs>>;
    fn q_prepare<T>(&self, query: &str, inputs: T) -> PreparedResult<'_>
    where
        T: Into<Option<QueryInputs>>;
    fn lookup_values_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Vec<TypedValue>>
    where
        E: Into<Entid>;
    fn lookup_value_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Option<TypedValue>>
    where
        E: Into<Entid>;
}

pub trait Pullable {
    fn pull_attributes_for_entities<E, A>(
        &self,
        entities: E,
        attributes: A,
    ) -> Result<BTreeMap<Entid, ValueRc<StructuredMap>>>
    where
        E: IntoIterator<Item = Entid>,
        A: IntoIterator<Item = Entid>;
    fn pull_attributes_for_entity<A>(&self, entity: Entid, attributes: A) -> Result<StructuredMap>
    where
        A: IntoIterator<Item = Entid>;
}

impl<'a, 'c> InProgress<'a, 'c> {
    pub fn builder(self) -> InProgressBuilder<'a, 'c> {
        InProgressBuilder::new(self)
    }

    /// Choose whether to use in-memory caches for running queries.
    pub fn use_caching(&mut self, yesno: bool) {
        self.use_caching = yesno;
    }

    /// If you only have a reference to an `InProgress`, you can't use the easy builder.
    /// This exists so you can make your own.
    pub fn transact_builder(&mut self, builder: TermBuilder) -> Result<TxReport> {
        builder
            .build()
            .and_then(|(terms, _tempid_set)| self.transact_entities(terms))
    }

    pub fn transact_terms<I>(&mut self, terms: I, tempid_set: InternSet<TempId>) -> Result<TxReport>
    where
        I: IntoIterator<Item = TermWithTempIds>,
    {
        let savepoint = begin_savepoint(&mut self.transaction)?;
        let w = InProgressTransactWatcher::new(
            &mut self.tx_observer_watcher,
            self.cache.transact_watcher(),
            self.tx_observer,
        );
        let (report, next_partition_map, next_schema, _watcher) = transact_terms(
            &*savepoint,
            self.partition_map.clone(),
            &self.schema,
            &self.schema,
            w,
            terms,
            tempid_set,
        )?;
        savepoint.commit()?;
        self.did_transact(next_partition_map, next_schema);
        Ok(report)
    }

    /// Transact `entities`.  A transaction that fails leaves nothing behind: its writes are
    /// rolled back, and this `InProgress` is as it was before the call, so the caller can go on
    /// (and `commit` the transactions that succeeded) or give up.
    ///
    /// The exception is an error on which SQLite ends the whole transaction (a full disk, an I/O
    /// error, an interrupted write).  Every later `transact`, and `commit`, then fails too.
    pub fn transact_entities<I, V: TransactableValue>(&mut self, entities: I) -> Result<TxReport>
    where
        I: IntoIterator<Item = edn::entities::Entity<V>>,
    {
        let savepoint = begin_savepoint(&mut self.transaction)?;
        // We clone the partition map here, rather than trying to use a Cell or using a mutable
        // reference, for two reasons:
        // 1. `transact` allocates new IDs in partitions before and while doing work that might
        //    fail! We don't want to mutate this map on failure, so we can't just use &mut.
        // 2. Even if we could roll that back, we end up putting this `PartitionMap` into our
        //    `Metadata` on return. If we used `Cell` or other mechanisms, we'd be using
        //    `Default::default` in those situations to extract the partition map, and so there
        //    would still be some cost.
        let w = InProgressTransactWatcher::new(
            &mut self.tx_observer_watcher,
            self.cache.transact_watcher(),
            self.tx_observer,
        );
        let (report, next_partition_map, next_schema, _watcher) = transact(
            &*savepoint,
            self.partition_map.clone(),
            &self.schema,
            &self.schema,
            w,
            entities,
        )?;
        savepoint.commit()?;
        self.did_transact(next_partition_map, next_schema);
        Ok(report)
    }

    /// Take over the metadata a transaction left.
    fn did_transact(&mut self, partition_map: PartitionMap, schema: Option<Schema>) {
        self.partition_map = partition_map;
        if let Some(schema) = schema {
            self.cache
                .schema_changed(&self.schema, &schema, &self.transaction);
            self.schema = Arc::new(schema);
        }
    }

    pub fn transact<B>(&mut self, transaction: B) -> Result<TxReport>
    where
        B: Borrow<str>,
    {
        let entities = edn::parse::entities(transaction.borrow())?;
        self.transact_entities(entities)
    }

    /// Speculatively apply an EDN transaction and return its `TxReport` WITHOUT
    /// persisting any changes -- the equivalent of Datomic's `d/with` and
    /// pg_mentat's `mentat.with`. Runs the transaction through the exact same
    /// code path as a real transact (so tempid resolution, constraint checking
    /// and cardinality handling are identical), inside a savepoint that is then
    /// rolled back. The `InProgress`, its attribute cache included, is left
    /// exactly as it was, and observers don't hear of the transaction.
    ///
    /// The returned report's `tx_id`, `tempids` and datoms reflect what *would*
    /// have happened; a subsequent real transact will allocate fresh ids.
    pub fn transact_speculative<B>(&mut self, transaction: B) -> Result<TxReport>
    where
        B: Borrow<str>,
    {
        let entities = edn::parse::entities(transaction.borrow())?;
        self.transact_entities_speculative(entities)
    }

    /// Entity-level speculative transact. See [`transact_speculative`].
    pub fn transact_entities_speculative<I, V: TransactableValue>(
        &mut self,
        entities: I,
    ) -> Result<TxReport>
    where
        I: IntoIterator<Item = edn::entities::Entity<V>>,
    {
        let savepoint = begin_savepoint(&mut self.transaction)?;
        let (report, ..) = transact(
            &*savepoint,
            self.partition_map.clone(),
            &self.schema,
            &self.schema,
            NullWatcher(),
            entities,
        )?;
        // Rolls back.
        savepoint.finish()?;
        Ok(report)
    }

    pub fn import<P>(&mut self, path: P) -> Result<TxReport>
    where
        P: AsRef<Path>,
    {
        let mut file = File::open(path)?;
        let mut text: String = String::new();
        file.read_to_string(&mut text)?;
        self.transact(text.as_str())
    }

    pub fn rollback(self) -> Result<()> {
        self.transaction.rollback().map_err(|e| e.into())
    }

    pub fn commit(self) -> Result<()> {
        // The mutex is taken during this entire method.
        let mut metadata = self
            .mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if self.transaction.is_autocommit() {
            bail!(MentatError::TransactionRolledBack);
        }

        if self.generation != metadata.generation {
            // Somebody else wrote!
            // Retrying is tracked by https://github.com/mozilla/mentat/issues/357.
            // This should not occur -- an attempt to take a competing IMMEDIATE transaction
            // will fail with `SQLITE_BUSY`, causing this function to abort.
            bail!(MentatError::UnexpectedLostTransactRace);
        }

        // Commit the SQLite transaction while we hold the mutex.
        // `commit` consumes the transaction but not the connection it borrows;
        // keep a non-owning handle so we can restart an oversized WAL after.
        // Safety: the connection outlives `self` ('c) and is not used
        // concurrently (we hold `&mut` to it through the transaction).
        let conn = unsafe { rusqlite::Connection::from_handle(self.transaction.handle()) }?;
        // Read before COMMIT, while we still hold the write lock: our own
        // commit doesn't move data_version, and after COMMIT another writer
        // could commit before we read it, which we would then never reload.
        let data_version = self
            .transaction
            .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
            .ok()
            // Safety: only the address is used, as an identity (as Conn does).
            .map(|v| (unsafe { self.transaction.handle() } as usize, v));
        self.transaction.commit()?;
        mentat_db::db::restart_wal_if_large(&conn);
        drop(conn);

        metadata.generation += 1;
        metadata.data_version = data_version;
        metadata.partition_map = self.partition_map;

        // Update the conn's cache if we made any changes.
        self.cache.commit_to(&mut metadata.attribute_cache)?;

        if !Arc::ptr_eq(&self.schema, &metadata.schema) {
            metadata.schema = self.schema;

            // TODO: rebuild vocabularies and notify consumers that they've changed -- it's possible
            // that a change has arrived over the wire and invalidated some local module.
            // TODO: consider making vocabulary lookup lazy -- we won't need it much of the time.
        }

        let txes = self.tx_observer_watcher.txes;
        self.tx_observer
            .lock()
            .unwrap()
            .in_progress_did_commit(txes);

        Ok(())
    }

    pub fn cache(
        &mut self,
        attribute: &Keyword,
        cache_direction: CacheDirection,
        cache_action: CacheAction,
    ) -> Result<()> {
        let attribute_entid: Entid = self
            .schema
            .attribute_for_ident(attribute)
            .ok_or_else(|| MentatError::UnknownAttribute(attribute.to_string()))?
            .1
            .into();

        match cache_action {
            CacheAction::Register => match cache_direction {
                CacheDirection::Both => {
                    self.cache
                        .register(&self.schema, &self.transaction, attribute_entid)
                }
                CacheDirection::Forward => {
                    self.cache
                        .register_forward(&self.schema, &self.transaction, attribute_entid)
                }
                CacheDirection::Reverse => {
                    self.cache
                        .register_reverse(&self.schema, &self.transaction, attribute_entid)
                }
            }
            .map_err(|e| e.into()),
            CacheAction::Deregister => {
                self.cache.unregister(attribute_entid);
                Ok(())
            }
        }
    }

    pub fn last_tx_id(&self) -> Entid {
        self.partition_map[":db.part/tx"].next_entid() - 1
    }

    pub fn savepoint(&self, name: &str) -> Result<()> {
        self.transaction
            .execute(&format!("SAVEPOINT {}", name), rusqlite::params![])?;
        Ok(())
    }

    /// Undo what was transacted since `savepoint(name)`, which stays open.  Attributes cached since
    /// then stay cached.  If this fails, roll back or drop the whole `InProgress`.
    pub fn rollback_savepoint(&mut self, name: &str) -> Result<()> {
        self.transaction
            .execute(&format!("ROLLBACK TO {}", name), rusqlite::params![])?;
        // What this `InProgress` holds in memory follows the store.
        let db = mentat_db::db::read_db(&self.transaction)?;
        self.partition_map = db.partition_map;
        if *self.schema != db.schema {
            self.schema = Arc::new(db.schema);
        }
        self.cache.rolled_back(&self.schema, &self.transaction);
        let last_tx = self.last_tx_id();
        self.tx_observer_watcher.txes.retain(|&tx, _| tx <= last_tx);
        Ok(())
    }

    pub fn release_savepoint(&self, name: &str) -> Result<()> {
        self.transaction
            .execute(&format!("RELEASE {}", name), rusqlite::params![])?;
        Ok(())
    }
}

impl<'a, 'c> InProgressRead<'a, 'c> {
    pub fn last_tx_id(&self) -> Entid {
        self.in_progress.last_tx_id()
    }
}

impl<'a, 'c> Queryable for InProgressRead<'a, 'c> {
    fn q_once<T>(&self, query: &str, inputs: T) -> Result<QueryOutput>
    where
        T: Into<Option<QueryInputs>>,
    {
        self.in_progress.q_once(query, inputs)
    }

    fn q_prepare<T>(&self, query: &str, inputs: T) -> PreparedResult<'_>
    where
        T: Into<Option<QueryInputs>>,
    {
        self.in_progress.q_prepare(query, inputs)
    }

    fn q_explain<T>(&self, query: &str, inputs: T) -> Result<QueryExplanation>
    where
        T: Into<Option<QueryInputs>>,
    {
        self.in_progress.q_explain(query, inputs)
    }

    fn lookup_values_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Vec<TypedValue>>
    where
        E: Into<Entid>,
    {
        self.in_progress
            .lookup_values_for_attribute(entity, attribute)
    }

    fn lookup_value_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Option<TypedValue>>
    where
        E: Into<Entid>,
    {
        self.in_progress
            .lookup_value_for_attribute(entity, attribute)
    }
}

impl<'a, 'c> Pullable for InProgressRead<'a, 'c> {
    fn pull_attributes_for_entities<E, A>(
        &self,
        entities: E,
        attributes: A,
    ) -> Result<BTreeMap<Entid, ValueRc<StructuredMap>>>
    where
        E: IntoIterator<Item = Entid>,
        A: IntoIterator<Item = Entid>,
    {
        self.in_progress
            .pull_attributes_for_entities(entities, attributes)
    }

    fn pull_attributes_for_entity<A>(&self, entity: Entid, attributes: A) -> Result<StructuredMap>
    where
        A: IntoIterator<Item = Entid>,
    {
        self.in_progress
            .pull_attributes_for_entity(entity, attributes)
    }
}

impl<'a, 'c> Queryable for InProgress<'a, 'c> {
    fn q_once<T>(&self, query: &str, inputs: T) -> Result<QueryOutput>
    where
        T: Into<Option<QueryInputs>>,
    {
        if self.use_caching {
            let known = Known::new(&self.schema, Some(&self.cache));
            q_once(&(self.transaction), known, query, inputs)
        } else {
            q_uncached(&(self.transaction), &self.schema, query, inputs)
        }
    }

    fn q_prepare<T>(&self, query: &str, inputs: T) -> PreparedResult<'_>
    where
        T: Into<Option<QueryInputs>>,
    {
        let known = Known::new(&self.schema, Some(&self.cache));
        q_prepare(&(self.transaction), known, query, inputs)
    }

    fn q_explain<T>(&self, query: &str, inputs: T) -> Result<QueryExplanation>
    where
        T: Into<Option<QueryInputs>>,
    {
        let known = Known::new(&self.schema, Some(&self.cache));
        q_explain(&(self.transaction), known, query, inputs)
    }

    fn lookup_values_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Vec<TypedValue>>
    where
        E: Into<Entid>,
    {
        let known = Known::new(&self.schema, Some(&self.cache));
        lookup_values_for_attribute(&(self.transaction), known, entity, attribute)
    }

    fn lookup_value_for_attribute<E>(
        &self,
        entity: E,
        attribute: &edn::Keyword,
    ) -> Result<Option<TypedValue>>
    where
        E: Into<Entid>,
    {
        let known = Known::new(&self.schema, Some(&self.cache));
        lookup_value_for_attribute(&(self.transaction), known, entity, attribute)
    }
}

impl<'a, 'c> Pullable for InProgress<'a, 'c> {
    fn pull_attributes_for_entities<E, A>(
        &self,
        entities: E,
        attributes: A,
    ) -> Result<BTreeMap<Entid, ValueRc<StructuredMap>>>
    where
        E: IntoIterator<Item = Entid>,
        A: IntoIterator<Item = Entid>,
    {
        pull_attributes_for_entities(
            &self.schema,
            &mentat_sql::sqlite(&self.transaction),
            entities,
            attributes,
        )
        .map_err(|e| e.into())
    }

    fn pull_attributes_for_entity<A>(&self, entity: Entid, attributes: A) -> Result<StructuredMap>
    where
        A: IntoIterator<Item = Entid>,
    {
        pull_attributes_for_entity(
            &self.schema,
            &mentat_sql::sqlite(&self.transaction),
            entity,
            attributes,
        )
        .map_err(|e| e.into())
    }
}

impl<'a, 'c> HasSchema for InProgressRead<'a, 'c> {
    fn entid_for_type(&self, t: ValueType) -> Option<KnownEntid> {
        self.in_progress.entid_for_type(t)
    }

    fn get_ident<T>(&self, x: T) -> Option<&Keyword>
    where
        T: Into<Entid>,
    {
        self.in_progress.get_ident(x)
    }

    fn get_entid(&self, x: &Keyword) -> Option<KnownEntid> {
        self.in_progress.get_entid(x)
    }

    fn attribute_for_entid<T>(&self, x: T) -> Option<&Attribute>
    where
        T: Into<Entid>,
    {
        self.in_progress.attribute_for_entid(x)
    }

    fn attribute_for_ident(&self, ident: &Keyword) -> Option<(&Attribute, KnownEntid)> {
        self.in_progress.attribute_for_ident(ident)
    }

    /// Return true if the provided entid identifies an attribute in this schema.
    fn is_attribute<T>(&self, x: T) -> bool
    where
        T: Into<Entid>,
    {
        self.in_progress.is_attribute(x)
    }

    /// Return true if the provided ident identifies an attribute in this schema.
    fn identifies_attribute(&self, x: &Keyword) -> bool {
        self.in_progress.identifies_attribute(x)
    }

    fn component_attributes(&self) -> &[Entid] {
        self.in_progress.component_attributes()
    }
}

impl<'a, 'c> HasSchema for InProgress<'a, 'c> {
    fn entid_for_type(&self, t: ValueType) -> Option<KnownEntid> {
        self.schema.entid_for_type(t)
    }

    fn get_ident<T>(&self, x: T) -> Option<&Keyword>
    where
        T: Into<Entid>,
    {
        self.schema.get_ident(x)
    }

    fn get_entid(&self, x: &Keyword) -> Option<KnownEntid> {
        self.schema.get_entid(x)
    }

    fn attribute_for_entid<T>(&self, x: T) -> Option<&Attribute>
    where
        T: Into<Entid>,
    {
        self.schema.attribute_for_entid(x)
    }

    fn attribute_for_ident(&self, ident: &Keyword) -> Option<(&Attribute, KnownEntid)> {
        self.schema.attribute_for_ident(ident)
    }

    /// Return true if the provided entid identifies an attribute in this schema.
    fn is_attribute<T>(&self, x: T) -> bool
    where
        T: Into<Entid>,
    {
        self.schema.is_attribute(x)
    }

    /// Return true if the provided ident identifies an attribute in this schema.
    fn identifies_attribute(&self, x: &Keyword) -> bool {
        self.schema.identifies_attribute(x)
    }

    fn component_attributes(&self) -> &[Entid] {
        self.schema.component_attributes()
    }
}

struct InProgressTransactWatcher<'a, 'o> {
    cache_watcher: InProgressCacheTransactWatcher<'a>,
    observer_watcher: &'o mut InProgressObserverTransactWatcher,
    /// Nobody can register an observer while the `InProgress` borrows the `Conn`.
    has_observers: bool,
    tx_id: Option<Entid>,
}

impl<'a, 'o> InProgressTransactWatcher<'a, 'o> {
    fn new(
        observer_watcher: &'o mut InProgressObserverTransactWatcher,
        cache_watcher: InProgressCacheTransactWatcher<'a>,
        observers: &Mutex<TxObservationService>,
    ) -> Self {
        InProgressTransactWatcher {
            cache_watcher,
            observer_watcher,
            has_observers: observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .has_observers(),
            tx_id: None,
        }
    }
}

impl<'a, 'o> TransactWatcher for InProgressTransactWatcher<'a, 'o> {
    fn is_active(&self) -> bool {
        self.has_observers || self.cache_watcher.is_active()
    }

    fn datom(&mut self, op: OpType, e: Entid, a: Entid, v: &TypedValue) {
        self.cache_watcher.datom(op, e, a, v);
        self.observer_watcher.datom(op, e, a, v);
    }

    fn done(&mut self, t: &Entid, schema: &Schema) -> ::db_traits::errors::Result<()> {
        self.cache_watcher.done(t, schema)?;
        self.observer_watcher.done(t, schema)?;
        self.tx_id = Some(*t);
        Ok(())
    }
}
