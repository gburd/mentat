use pgrx::prelude::*;
use pgrx::spi::Spi;
use serde_json::json;
use std::collections::HashSet;

use crate::functions::store_management::get_schema_for_store;
use crate::functions::write_locks::{lock_store, StoreUse};

/// Permanently excise (delete) entities from the database.
///
/// Unlike retraction, which marks datoms as `added = false` for temporal
/// queries, excision physically removes all traces of the entity from
/// the typed storage tables and (optionally) the transaction log.
///
/// Safeguards:
/// - Partition must have `allow_excision = true`
/// - Schema entities (partition db.part/db, entid < 10000) cannot be excised
/// - Entities referenced by other entities (via ref attributes) are rejected
///   unless those references are also being excised in the same call
/// - It waits for the store's open transactions, and new ones wait for it, so
///   nothing they write on the entities outlives it. READ COMMITTED only.
///
/// Returns a JSON summary of the operation.
#[pg_extern]
pub fn mentat_excise(
    entity_ids: Vec<i64>,
    store: default!(&str, "'default'"),
    reason: default!(Option<&str>, "NULL"),
) -> String {
    match excise_internal(store, &entity_ids, reason) {
        Ok(result) => result,
        Err(e) => {
            let err_json = json!({
                "error": format!("{}", e),
                "entity_ids": entity_ids,
            });
            pgrx::error!("{}", err_json);
        }
    }
}

fn excise_internal(
    store: &str,
    entity_ids: &[i64],
    reason: Option<&str>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    if entity_ids.is_empty() {
        return Ok(json!({"excised": 0, "datoms_removed": 0, "tx_entries_removed": 0}).to_string());
    }

    let schema_name = crate::functions::store_management::quote_ident(&get_schema_for_store(store));
    let schema_prefix = format!("{}.", schema_name);
    let store_id = crate::functions::transact::get_store_id_from_schema(&schema_name)?;
    // A snapshot older than the wait below would miss what the writers it waits
    // for wrote, and leave it in the store.
    let isolation =
        Spi::get_one::<String>("SELECT pg_catalog.current_setting('transaction_isolation')")?
            .unwrap_or_default();
    if isolation != "read committed" {
        return Err(format!(
            ":db.error/excision-isolation mentat_excise must run under READ COMMITTED, not {}",
            isolation.to_uppercase()
        )
        .into());
    }
    // Wait for every open writer of the store and hold off new ones: what one of
    // them wrote on an excised entity must be deleted too.
    lock_store(store_id, StoreUse::Whole);

    // Check each entity: reject schema entities and verify partition allows excision
    for &eid in entity_ids {
        // Reject schema entities (db.part/db partition: entid < 10000)
        if (0..10000).contains(&eid) {
            return Err(format!(
                ":db.error/excision-denied Cannot excise schema entity {}. \
                 Schema entities (entid < 10000) are protected from excision.",
                eid
            )
            .into());
        }

        // Verify partition allows excision for this entity. A negative entid (up to
        // 1.22.0 a transaction could write one) is in none, and counts as the user's.
        let allowed = Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT COALESCE( \
                    (SELECT allow_excision FROM {schema_prefix}partitions \
                     WHERE (start_entid <= $1 AND end_entid > $1) \
                        OR ($1 < 0 AND name = 'db.part/user')), FALSE)"
            ),
            &[pgrx::datum::DatumWithOid::from(eid)],
        )
        .ok()
        .flatten()
        .unwrap_or(false);

        if !allowed {
            return Err(format!(
                ":db.error/excision-denied Excision not allowed for entity {}. \
                 The partition containing this entity has allow_excision = false. \
                 Use: UPDATE mentat.partitions SET allow_excision = true WHERE ...",
                eid
            )
            .into());
        }
    }

    // Check for dangling references: other entities that reference the excised
    // entities now (the projection; a reference retracted since is not one).
    let eid_list: String = entity_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");

    let ref_count = Spi::get_one::<i64>(&format!(
        "SELECT pg_catalog.count(*) FROM {schema_prefix}current_ref \
         WHERE store_id = {store_id} AND v = ANY(ARRAY[{eid_list}]::BIGINT[]) \
         AND e != ALL(ARRAY[{eid_list}]::BIGINT[])"
    ))
    .ok()
    .flatten()
    .unwrap_or(0);

    if ref_count > 0 {
        // Collect referencing entities for the error message
        let referrers = Spi::get_one::<String>(&format!(
            "SELECT pg_catalog.array_agg(DISTINCT e)::TEXT FROM {schema_prefix}current_ref \
             WHERE store_id = {store_id} AND v = ANY(ARRAY[{eid_list}]::BIGINT[]) \
             AND e != ALL(ARRAY[{eid_list}]::BIGINT[]) \
             LIMIT 10"
        ))
        .ok()
        .flatten()
        .unwrap_or_else(|| "[]".to_string());

        return Err(format!(
            ":db.error/excision-dangling-refs Cannot excise: {} other entities reference the target entities. \
             Referencing entity IDs (first 10): {}. \
             Either excise the referencing entities too, or retract the references first.",
            ref_count, referrers
        ).into());
    }

    // An installed attribute is schema: other entities' datoms name it.
    let attr = Spi::get_one::<i64>(&format!(
        "SELECT pg_catalog.min(entid) FROM {schema_prefix}schema \
         WHERE entid = ANY(ARRAY[{eid_list}]::BIGINT[])"
    ))?;
    if let Some(a) = attr {
        return Err(format!(
            ":db.error/excision-denied Cannot excise entity {a}: it is an installed attribute."
        )
        .into());
    }

    let total_datoms_removed = erase(store, store_id, &schema_name, &eid_list)?;
    // Other materialized views than on_write ones keep their rows until REFRESH;
    // docs/src/sql-functions.md says so.
    crate::functions::subscriptions::fire_datoms_triggers(&schema_name)?;

    // Remove transaction log entries that ONLY contain datoms for excised entities.
    // (We preserve transactions that also contain datoms for non-excised entities.)
    // For simplicity, we remove entries from the datoms view where e is in the list.
    // The transactions table row itself remains (it has tx_instant which is auditable).
    let tx_entries_removed: i64 = 0; // Transactions rows are preserved for audit trail

    log_excision(
        store,
        &eid_list,
        total_datoms_removed,
        tx_entries_removed,
        reason,
    )?;

    let result = json!({
        "excised": entity_ids.len(),
        "datoms_removed": total_datoms_removed,
        "tx_entries_removed": tx_entries_removed,
    });

    Ok(result.to_string())
}

fn log_excision(
    store: &str,
    eid_list: &str,
    datoms_removed: i64,
    tx_entries_removed: i64,
    reason: Option<&str>,
) -> Result<(), pgrx::spi::SpiError> {
    Spi::run(&format!(
        "INSERT INTO mentat.excision_log (store_name, entity_ids, datoms_removed, tx_log_entries_removed, reason) \
         VALUES ('{}', ARRAY[{}]::BIGINT[], {}, {}, {})",
        store.replace('\'', "''"),
        eid_list,
        datoms_removed,
        tx_entries_removed,
        reason.map_or("NULL".to_string(), |r| format!("'{}'", r.replace('\'', "''")))
    ))
}

/// Delete every copy of what the store has on the entities in `eid_list` (entids with
/// commas between them), whose writers the caller holds off. Returns the number of log
/// rows.
fn erase(
    store: &str,
    store_id: i64,
    schema_name: &str,
    eid_list: &str,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    let schema_prefix = format!("{schema_name}.");
    // The excised entities' text on :db/fulltext attributes, for the
    // fulltext copy table below (read before the log rows go).
    let fulltext_texts: Vec<String> = Spi::connect(|client| {
        let rows = client.select(
            &format!(
                "SELECT DISTINCT d.v FROM {schema_prefix}datoms_text_new d \
                 JOIN {schema_prefix}schema s ON s.entid = d.a AND s.fulltext \
                 WHERE d.store_id = {store_id} AND d.e = ANY(ARRAY[{eid_list}]::BIGINT[])"
            ),
            None,
            &[],
        )?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(v) = row.get::<String>(1)? {
                out.push(v);
            }
        }
        Ok::<_, pgrx::spi::SpiError>(out)
    })?;

    // Perform the excision: DELETE from all 9 typed tables
    let tables = [
        "datoms_ref_new",
        "datoms_boolean_new",
        "datoms_long_new",
        "datoms_double_new",
        "datoms_instant_new",
        "datoms_text_new",
        "datoms_keyword_new",
        "datoms_uuid_new",
        "datoms_bytes_new",
    ];

    let mut total_datoms_removed: i64 = 0;

    for table in &tables {
        // Count existing datoms for these entities in this table
        let count = Spi::get_one::<i64>(&format!(
            "SELECT pg_catalog.count(*) FROM {schema_prefix}{table} \
             WHERE store_id = {store_id} AND e = ANY(ARRAY[{eid_list}]::BIGINT[])"
        ))
        .ok()
        .flatten()
        .unwrap_or(0);

        if count > 0 {
            Spi::run(&format!(
                "DELETE FROM {schema_prefix}{table} \
                 WHERE store_id = {store_id} AND e = ANY(ARRAY[{eid_list}]::BIGINT[])"
            ))?;
            total_datoms_removed += count;
        }
    }

    // Every other copy of the entities' values goes in the same transaction
    // (#396): the current-state projection, which every current-time read
    // serves from; ...
    for ty in [
        "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
    ] {
        Spi::run(&format!(
            "DELETE FROM {schema_prefix}current_{ty} \
             WHERE store_id = {store_id} AND e = ANY(ARRAY[{eid_list}]::BIGINT[])"
        ))?;
    }
    // ... the fulltext copy table, which has no entity column: the text no
    // other entity has asserted on a fulltext attribute; ...
    if !fulltext_texts.is_empty() {
        Spi::run_with_args(
            &format!(
                "DELETE FROM {schema_prefix}fulltext f WHERE f.text_value = ANY($1) \
                 AND NOT EXISTS (SELECT 1 FROM {schema_prefix}datoms_text_new d \
                   JOIN {schema_prefix}schema s ON s.entid = d.a AND s.fulltext \
                   WHERE d.store_id = {store_id} AND d.v = f.text_value)"
            ),
            &[pgrx::datum::DatumWithOid::from(fulltext_texts)],
        )?;
    }
    // ... the default store's per-attribute vector / geometry tables
    // (mentat.attach_vector_attribute and friends), keyed by entity; ...
    if store_id == 0 {
        let aux: Vec<String> = Spi::connect(|client| {
            let mut out = Vec::new();
            for row in client.select(
                "SELECT c.relname::TEXT FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = 'mentat' AND c.relkind = 'r' \
                   AND c.relname::pg_catalog.text ~ '^attr_[0-9]+_(vector|geom|tvec)$'",
                None,
                &[],
            )? {
                if let Some(t) = row.get::<String>(1)? {
                    out.push(t);
                }
            }
            Ok::<_, pgrx::spi::SpiError>(out)
        })?;
        for t in aux {
            // relname matched ^attr_[0-9]+_(vector|geom|tvec)$: no quoting needed.
            Spi::run(&format!(
                "DELETE FROM mentat.{t} WHERE e = ANY(ARRAY[{eid_list}]::BIGINT[])"
            ))?;
        }
    }
    // ... and an enum entity's :db/ident, here and in every backend's cache.
    let idents_removed = Spi::get_one::<i64>(&format!(
        "WITH d AS (DELETE FROM {schema_prefix}idents \
         WHERE entid = ANY(ARRAY[{eid_list}]::BIGINT[]) RETURNING 1) SELECT pg_catalog.count(*) FROM d"
    ))?
    .unwrap_or(0);
    if idents_removed > 0 {
        crate::cache::invalidate_store_cache(store);
        crate::cache::bump_store_generation(store);
    }
    Ok(total_datoms_removed)
}

/// Entities that `mentat_excise` removed and the store's log still has facts of. Up to
/// 1.22.0 an excision could miss what another transaction was writing: its log rows
/// stayed, and the current state shows nothing of them.
pub(crate) struct Leftovers {
    /// All that the log has on them is older than their excision.
    pub(crate) old: HashSet<i64>,
    /// Some of it can be newer, and so written on purpose.
    pub(crate) unclear: HashSet<i64>,
}

/// Finish the excision of the entities in `Leftovers::old`, or only name them in a dry run,
/// and warn of the others. The caller must not make a fact of these current. For a real
/// run it holds off the store's writers.
pub(crate) fn finish_excisions(
    store: &str,
    store_id: i64,
    schema_name: &str,
    dry_run: bool,
) -> Result<Leftovers, Box<dyn std::error::Error + Send + Sync>> {
    let facts: Vec<String> = [
        "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
    ]
    .iter()
    .map(|ty| {
        format!(
            "SELECT x.e, x.excised_at IS NOT NULL AS sure, c.e IS NULL AS hidden, \
                    pg_catalog.bool_or(d.added) AS asserted, \
                    (pg_catalog.array_agg(d.added ORDER BY d.tx DESC))[1] AS latest, \
                    pg_catalog.bool_and(COALESCE(t.at < x.excised_at, false)) AS old \
               FROM excised x \
               JOIN {schema_name}.datoms_{ty}_new d ON d.store_id = $1 AND d.e = x.e \
               LEFT JOIN txs t ON t.tx = d.tx \
               LEFT JOIN {schema_name}.current_{ty} c \
                 ON c.store_id = $1 AND c.e = d.e AND c.a = d.a AND c.v = d.v \
              GROUP BY x.e, x.excised_at, d.a, d.v, c.e"
        )
    })
    .collect();
    // `at` is NULL if a smaller id has a later date: users can date a transaction back.
    // An excision whose store_name names no store of its time can be this store's, which
    // 1.22.0 has renamed since, or that of a store that is gone, whose entities had the same
    // ids. It has no date here, and counts only if the log contradicts the current state.
    let sql = format!(
        "WITH txs AS ( \
           SELECT tx, CASE WHEN tx_instant = pg_catalog.max(tx_instant) OVER (ORDER BY tx) \
                           THEN tx_instant END AS at \
             FROM {schema_name}.transactions), \
         excised AS ( \
           SELECT x.e, pg_catalog.max(l.excised_at) FILTER (WHERE s.store_id IS NOT NULL) AS excised_at \
             FROM mentat.stores me \
             JOIN mentat.excision_log l ON me.store_id = 0::bigint OR me.created_at <= l.excised_at \
             LEFT JOIN mentat.stores s ON s.store_name = l.store_name \
                                      AND (s.store_id = 0::bigint OR s.created_at <= l.excised_at) \
            CROSS JOIN LATERAL pg_catalog.unnest(l.entity_ids) AS x (e) \
            WHERE me.store_id = $1 AND x.e NOT IN (SELECT entid FROM {schema_name}.schema) \
              AND (s.store_id = $1 OR s.store_id IS NULL AND $1 <> 0::bigint) GROUP BY x.e), \
         facts AS ({}) \
         SELECT e, pg_catalog.bool_and(old AND hidden) FROM facts GROUP BY e \
         HAVING pg_catalog.bool_and(hidden AND sure) \
             OR pg_catalog.bool_or(hidden AND (latest OR NOT asserted))",
        facts.join(" UNION ALL ")
    );
    let (mut old, mut unclear) = (HashSet::new(), HashSet::new());
    // Not select(): its snapshot can be older than the wait for the store's writers.
    Spi::connect_mut(|client| {
        for row in client.update(&sql, None, &[store_id.into()])? {
            if let (Some(e), Some(is_old)) = (row.get::<i64>(1)?, row.get::<bool>(2)?) {
                if is_old { &mut old } else { &mut unclear }.insert(e);
            }
        }
        Ok::<_, pgrx::spi::SpiError>(())
    })?;
    if !old.is_empty() {
        let ids = id_list(&old);
        if !dry_run {
            let removed = erase(store, store_id, schema_name, &ids)?;
            let reason = "the rest of an earlier excision";
            log_excision(store, &ids, removed, 0, Some(reason))?;
        }
        pgrx::notice!(
            "pg_mentat: {} what the log of store '{store}' still had, from before \
             mentat_excise removed them, of the entities {ids}",
            if dry_run {
                "a real run deletes"
            } else {
                "deleted"
            }
        );
    }
    if !unclear.is_empty() {
        let ids = id_list(&unclear);
        warning!(
            "pg_mentat: the log of store '{store}' has facts of entities that mentat_excise \
             removed: {ids}. They stay out of the current state, but as-of and history \
             queries show them. If they are left from before the excision, run SELECT \
             mentat_excise(ARRAY[{ids}], '{store}'), which deletes all that the store has on \
             these entities. If you wrote them later, assert again what should be live"
        );
    }
    Ok(Leftovers { old, unclear })
}

/// The ids in ascending order, with commas between them.
fn id_list(ids: &HashSet<i64>) -> String {
    let mut ids: Vec<i64> = ids.iter().copied().collect();
    ids.sort_unstable();
    let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
    ids.join(",")
}

/// The start of `mentat.rebuild_current_projection`: hold off every write to the store until
/// the transaction ends, once the open ones have ended, and finish earlier excisions.
/// Returns the entities it must make no fact current of.
#[pg_extern(schema = "mentat", name = "_start_rebuild")]
fn start_rebuild(store_id: i64) -> Result<Vec<i64>, Box<dyn std::error::Error + Send + Sync>> {
    lock_store(store_id, StoreUse::Whole);
    let store = Spi::get_one_with_args::<String>(
        "SELECT pg_catalog.min(store_name) FROM mentat.stores WHERE store_id = $1",
        &[store_id.into()],
    )?
    .ok_or("the store was dropped")?;
    let schema_name =
        crate::functions::store_management::quote_ident(&get_schema_for_store(&store));
    let left = finish_excisions(&store, store_id, &schema_name, false)?;
    Ok(left.unclear.into_iter().collect())
}
