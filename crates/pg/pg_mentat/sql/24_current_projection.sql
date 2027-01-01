-- pg_mentat current-state projection (item 3 of the 1.5.0 append-only work).
--
-- Nine mentat.current_<type> tables hold ONLY the live datoms -- the
-- "current value" of each (e, a) for cardinality-one attributes, and each
-- live (e, a, v) for cardinality-many. They mirror the nine
-- datoms_<type>_new narrow tables but carry no history: a retraction
-- DELETEs the projection row, an assertion upserts it.
--
-- Purpose:
--   * Cheap current-time reads: a current-time Datalog query reads the
--     projection (a small, cache-dense table) instead of resolving
--     latest-tx-wins over the full append-only log.
--   * Makes append-only safe: once current values live here, the
--     datoms_<type>_new tables are pure history and (in 1.6.0) old
--     history partitions can be dropped wholesale.
--
-- Maintenance is done by the transact path (functions/transact.rs), not by
-- triggers, so it participates in the same transaction and the same
-- store_id / cardinality logic that produces the datoms.
--
-- PK is (store_id, e, a, v): unique per value. Cardinality-one attributes
-- never have more than one v per (e, a) because the transact path retracts
-- the prior value first; cardinality-many legitimately has several.
--
-- fillfactor = 75: these tables take in-place upserts (cardinality-one
-- replace updates the row's v + tx in place), so reserved page space keeps
-- updates HOT and avoids index churn -- the opposite tuning from the
-- append-only history tables (which are fillfactor 100).

CREATE TABLE IF NOT EXISTS mentat.current_ref (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v BIGINT NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_long (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v BIGINT NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_text (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v TEXT NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_double (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v DOUBLE PRECISION NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_instant (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v TIMESTAMPTZ NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_keyword (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v TEXT NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_uuid (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v UUID NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_bytes (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v BYTEA NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

CREATE TABLE IF NOT EXISTS mentat.current_boolean (
    store_id BIGINT NOT NULL DEFAULT 0,
    e BIGINT NOT NULL, a BIGINT NOT NULL, v BOOLEAN NOT NULL, tx BIGINT NOT NULL,
    PRIMARY KEY (store_id, e, a, v)
) WITH (fillfactor = 75);

-- AEVT lookup index per projection table: current-time Datalog patterns
-- of the form [?e :attr ?v] scan by (store_id, a) and return (e, v). The PK
-- already covers (store_id, e, a, v); add (store_id, a, e) INCLUDE (v) so
-- attribute-leading scans are index-only too.
CREATE INDEX IF NOT EXISTS idx_current_ref_aev     ON mentat.current_ref     (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_long_aev    ON mentat.current_long    (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_text_aev    ON mentat.current_text    (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_double_aev  ON mentat.current_double  (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_instant_aev ON mentat.current_instant (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_keyword_aev ON mentat.current_keyword (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_uuid_aev    ON mentat.current_uuid    (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_bytes_aev   ON mentat.current_bytes   (store_id, a, e) INCLUDE (v, tx);
CREATE INDEX IF NOT EXISTS idx_current_boolean_aev ON mentat.current_boolean (store_id, a, e) INCLUDE (v, tx);

-- Full-text GIN index on the text projection: a store's searchable_text
-- view and find_text() filter on to_tsvector('english', v), and so does
-- q()'s (fulltext ...) for an attribute in English (the default). Named
-- stores get a copy (sql/30_store_layout.sql).
CREATE INDEX IF NOT EXISTS idx_current_text_fts
    ON mentat.current_text USING gin (pg_catalog.to_tsvector('english'::pg_catalog.regconfig, v));

-- VAET index on the ref projection: reverse-reference traversal
-- [?e :attr <target>] -> find entities pointing at target. Mirrors the
-- datoms_ref_new VAET index but over current state only.
CREATE INDEX IF NOT EXISTS idx_current_ref_vae ON mentat.current_ref (store_id, v, a, e);

-- AVET index per non-ref projection table (1.10.0): value-bound patterns
-- [?e :user/email "x"], :in bindings and value joins resolve (a, v) -> e as
-- an index probe instead of scanning every value of the attribute via the
-- AEV index with `Filter: v = ...` (O(n) in the attribute's size). One
-- shared index per type covers every attribute, so no per-attribute DDL.
-- e is a key column (not INCLUDE) so rows come out ordered by (a, v, e):
-- same size, and range scans / DISTINCT on e need no extra sort. The ref
-- table's value-leading VAE index above already serves (a, v) equality.
-- Width: v is already in the PK, so a value that fits the PK fits here.
CREATE INDEX IF NOT EXISTS idx_current_long_avet    ON mentat.current_long    (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_text_avet    ON mentat.current_text    (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_double_avet  ON mentat.current_double  (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_instant_avet ON mentat.current_instant (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_keyword_avet ON mentat.current_keyword (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_uuid_avet    ON mentat.current_uuid    (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_bytes_avet   ON mentat.current_bytes   (store_id, a, v, e);
CREATE INDEX IF NOT EXISTS idx_current_boolean_avet ON mentat.current_boolean (store_id, a, v, e);

-- TX index per projection table (1.18.0): Datomic's `since S` is the
-- projection rows with tx > S. Without it a since query that matches a few
-- rows scans every live datom of the attribute (10 ms vs 0.05 ms for 10 of
-- 200k rows). Small: (store_id, tx) and a row pointer, 1.4 MB per 200k rows.
CREATE INDEX IF NOT EXISTS idx_current_ref_tx     ON mentat.current_ref     (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_long_tx    ON mentat.current_long    (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_text_tx    ON mentat.current_text    (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_double_tx  ON mentat.current_double  (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_instant_tx ON mentat.current_instant (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_keyword_tx ON mentat.current_keyword (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_uuid_tx    ON mentat.current_uuid    (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_bytes_tx   ON mentat.current_bytes   (store_id, tx);
CREATE INDEX IF NOT EXISTS idx_current_boolean_tx ON mentat.current_boolean (store_id, tx);

-- Multi-tenant Row-Level Security, as on the nine log tables
-- (sql/10_narrow_storage.sql): the same policy on each projection table,
-- inert until mentat.enable_multi_tenant_rls(true) enables RLS on all
-- eighteen. Current-time reads (edn_q, current(), the datom_* helpers) read
-- these tables, so without it a tenant saw every store's current values.
DO $rls$
DECLARE
    ty TEXT;
    old_path TEXT := pg_catalog.current_setting('search_path');  -- see sql/10_narrow_storage.sql
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    FOREACH ty IN ARRAY ARRAY['ref', 'long', 'text', 'double', 'instant', 'keyword', 'uuid', 'bytes', 'boolean'] LOOP
        EXECUTE pg_catalog.format('DROP POLICY IF EXISTS %I ON mentat.%I', 'store_isolation_current_' || ty,
                                  'current_' || ty);
        EXECUTE pg_catalog.format(
            'CREATE POLICY %I ON mentat.%I '
            'USING (store_id = mentat.current_store_id()) '
            'WITH CHECK (store_id = mentat.current_store_id())',
            'store_isolation_current_' || ty, 'current_' || ty);
        EXECUTE pg_catalog.format('ALTER TABLE mentat.%I DISABLE ROW LEVEL SECURITY', 'current_' || ty);
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END $rls$;

-- These tables take in-place upserts; keep autovacuum aggressive so the
-- HOT-pruning + dead-tuple reclaim keeps pace with churn.
DO $$
DECLARE
    t TEXT;
    old_path TEXT := pg_catalog.current_setting('search_path');  -- see sql/10_narrow_storage.sql
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    FOREACH t IN ARRAY ARRAY[
        'current_ref', 'current_long', 'current_text', 'current_double',
        'current_instant', 'current_keyword', 'current_uuid', 'current_bytes',
        'current_boolean'
    ] LOOP
        EXECUTE pg_catalog.format(
            'ALTER TABLE mentat.%I SET ('
            || 'autovacuum_vacuum_scale_factor = 0, '
            || 'autovacuum_vacuum_threshold = 10000, '
            || 'autovacuum_analyze_scale_factor = 0.001, '  -- see sql/10_narrow_storage.sql
            || 'autovacuum_analyze_threshold = 250)',
            t
        );
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END $$;

-- ---------------------------------------------------------------------------
-- mentat.rebuild_current_projection(store BIGINT DEFAULT 0)
--
-- Repair a store's nine current_<type> tables from its append-only log, where
-- the log proves what is live:
--   * a datom (e, a, v) it asserts and never retracts is live;
--   * one it never asserts is not, and goes, unless mentat_excise once removed its
--     entity: up to 1.18.0 that left the current values, and somebody can have asserted
--     them again since, which 1.18.0 didn't log.  Then it stays.  A WARNING names the
--     entities in both cases.
--
-- For a datom the log asserts and retracts, the latest row is proof only if the
-- transaction ids are in order, no change is logged twice, and no row is gone
-- (:db/noHistory).  Before 1.23.0 none of that was certain when several sessions
-- wrote one datom (#412), and going by the latest row deleted correct values and
-- brought back replaced ones.  So such a datom keeps its current state, and if its
-- latest row says otherwise, a WARNING says what each of the two reads.
--
-- Up to 1.22.0 mentat_excise could leave log rows that another transaction was writing.
-- A WARNING names the entities of which the log may have such rows, and none of them is
-- deleted.  In the default store they don't become current.  In a named store they can:
-- mentat.excision_log doesn't say which store was excised, only the name it had.
--
-- Every write to the store waits until the calling transaction ends.  Returns
-- the number of live datoms.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION mentat.rebuild_current_projection(store BIGINT DEFAULT 0)
RETURNS BIGINT
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    s TEXT;
    total BIGINT := 0;
    n BIGINT;
    ty TEXT;
    kept TEXT[] := '{}';
    more TEXT[];
    types TEXT[] := ARRAY['ref', 'long', 'text', 'double', 'instant',
                          'keyword', 'uuid', 'bytes', 'boolean'];
    -- Entities that mentat_excise removed, whose facts in the log must not become current.
    excised BIGINT[];
    -- Entities that it removed from any store.  Up to 1.18.0 it left their current values,
    -- and nothing was logged if somebody asserted such a value again.
    listed BIGINT[];
    unlogged BIGINT[] := '{}';
    deleted BIGINT[] := '{}';
    ids BIGINT[];
    -- What the log says of each datom: asserted at all, retracted at all, live
    -- in its latest row, and its latest assertion.
    log TEXT := 'SELECT e, a, v, bool_or(added) AS asserted, bool_or(NOT added) AS retracted, '
                '(array_agg(added ORDER BY tx DESC))[1] AS latest, '
                'max(tx) FILTER (WHERE added) AS tx '
                'FROM %1$I.datoms_%2$s_new WHERE store_id = $1 GROUP BY e, a, v';
BEGIN
    SELECT schema_name INTO s FROM mentat.stores WHERE store_id = store;
    IF s IS NULL THEN
        RAISE EXCEPTION ':db.error/store-not-found No store has store_id %.', store;
    END IF;
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'pg_mentat: rebuild_current_projection must run under READ COMMITTED, not %',
            current_setting('transaction_isolation');
    END IF;
    excised := mentat._start_rebuild(store);
    listed := ARRAY(SELECT DISTINCT unnest(entity_ids) FROM mentat.excision_log);
    FOREACH ty IN ARRAY types LOOP
        EXECUTE format($q$
            WITH x AS (
                DELETE FROM %1$I.current_%2$s c
                 WHERE c.store_id = $1 AND NOT EXISTS (SELECT 1 FROM unnest($2) AS i WHERE i = c.e)
                   AND NOT EXISTS (SELECT 1 FROM ($q$ || log || $q$) l
                                    WHERE (l.e, l.a, l.v) = (c.e, c.a, c.v) AND l.asserted)
                RETURNING c.e)
            SELECT array_agg(DISTINCT e) FROM x$q$, s, ty)
            INTO ids USING store, listed;
        deleted := deleted || ids;
        EXECUTE format($q$
            SELECT array_agg(DISTINCT c.e) FROM %1$I.current_%2$s c
             WHERE c.store_id = $1 AND c.e IN (SELECT unnest($2))
               AND NOT EXISTS (SELECT 1 FROM %1$I.datoms_%2$s_new d
                                WHERE (d.store_id, d.e, d.a, d.v) = ($1, c.e, c.a, c.v) AND d.added)$q$, s, ty)
            INTO ids USING store, listed;
        unlogged := unlogged || ids;
        EXECUTE format($q$
            INSERT INTO %1$I.current_%2$s AS c (store_id, e, a, v, tx)
            SELECT $1, l.e, l.a, l.v, l.tx FROM ($q$ || log || $q$) l
             WHERE (NOT l.retracted AND l.e <> ALL ($2)) OR (l.latest AND EXISTS (
                       SELECT 1 FROM %1$I.current_%2$s o
                        WHERE (o.store_id, o.e, o.a, o.v) = ($1, l.e, l.a, l.v)))
            ON CONFLICT (store_id, e, a, v) DO UPDATE SET tx = EXCLUDED.tx
             WHERE c.tx <> EXCLUDED.tx$q$, s, ty) USING store, excised;
        EXECUTE format($q$
            SELECT array_agg(format('[%%s %%s %%s] %%s', l.e, coalesce(i.ident, l.a::text), left(l.v::text, 60),
                                    CASE WHEN l.latest THEN '(live by the log, not by the current state)'
                                         ELSE '(live by the current state, not by the log)' END)
                             ORDER BY l.e, l.a)
              FROM ($q$ || log || $q$) l
              LEFT JOIN %1$I.current_%2$s c ON (c.store_id, c.e, c.a, c.v) = ($1, l.e, l.a, l.v)
              LEFT JOIN %1$I.idents i ON i.entid = l.a
             WHERE l.latest <> (c.e IS NOT NULL)
               AND NOT (l.latest AND l.e = ANY ($2))$q$, s, ty) INTO more USING store, excised;
        kept := kept || more;
        EXECUTE format('SELECT count(*) FROM %1$I.current_%2$s WHERE store_id = $1', s, ty)
            INTO n USING store;
        total := total + n;
    END LOOP;
    -- Fires the subscriptions and on_write views.
    EXECUTE format('DELETE FROM %I.datoms WHERE false', s);
    IF cardinality(kept) > 0 THEN
        RAISE WARNING 'pg_mentat: the log and the current state contradict each other on % facts, which stay as they are: %',
            cardinality(kept),
            array_to_string(kept[1:20], ', ') || CASE WHEN cardinality(kept) > 20 THEN ', ...' ELSE '' END
            USING HINT = 'Either their transaction ids are out of order (written before 1.23.0), or the current state was damaged. '
                         'SELECT * FROM mentat.repair_tx_order(<store>) says which it can settle; its option trust settles the others.';
    END IF;
    ids := ARRAY(SELECT DISTINCT unnest(unlogged) ORDER BY 1);
    IF cardinality(ids) > 0 THEN
        RAISE WARNING 'pg_mentat: % entities have current values that the log lacks, which stay: %',
            cardinality(ids),
            array_to_string(ids[1:20], ', ') || CASE WHEN cardinality(ids) > 20 THEN ', ...' ELSE '' END
            USING HINT = 'mentat_excise removed entities with these ids. Up to 1.18.0 it left such values, and did not log it if they were asserted again. '
                         'To delete all that the store has on one of them, run mentat_excise again. To keep a value for good, retract it and assert it again, in two transactions.';
    END IF;
    ids := ARRAY(SELECT DISTINCT unnest(deleted) ORDER BY 1);
    IF cardinality(ids) > 0 THEN
        RAISE WARNING 'pg_mentat: deleted current values of % entities that the log never asserted: %',
            cardinality(ids),
            array_to_string(ids[1:20], ', ') || CASE WHEN cardinality(ids) > 20 THEN ', ...' ELSE '' END
            USING HINT = 'They were damage, or rows of the log are gone: old history that somebody deleted, or a restore without the log tables. '
                         'If they were right, roll back: to be able to, run the rebuild after BEGIN and read this before COMMIT.';
    END IF;
    RETURN total;
END;
$$;

-- ---------------------------------------------------------------------------
-- mentat.verify_current_projection(store BIGINT DEFAULT 0)
--
-- The number of datoms (e, a, v) on which a store's current_<type> tables and
-- its log disagree, taking the row with the largest tx as a datom's state, as
-- an as-of query does.  0 means they agree.
--
-- Otherwise the current state is damaged, which rebuild_current_projection
-- repairs, or the log has transaction ids out of order (#412), which
-- mentat.repair_tx_order repairs.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION mentat.verify_current_projection(store BIGINT DEFAULT 0)
RETURNS BIGINT
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    s TEXT;
    mismatches BIGINT := 0;
    n BIGINT;
    ty TEXT;
BEGIN
    SELECT schema_name INTO s FROM mentat.stores WHERE store_id = store;
    IF s IS NULL THEN
        RAISE EXCEPTION ':db.error/store-not-found No store has store_id %.', store;
    END IF;
    FOREACH ty IN ARRAY ARRAY['ref', 'long', 'text', 'double', 'instant',
                              'keyword', 'uuid', 'bytes', 'boolean'] LOOP
        -- Symmetric difference between the projection and the log's latest rows.
        EXECUTE format($q$
            WITH resolved AS (
                SELECT e, a, v
                FROM (
                    SELECT DISTINCT ON (e, a, v) e, a, v, added
                    FROM %1$I.datoms_%2$s_new
                    WHERE store_id = $1
                    ORDER BY e, a, v, tx DESC
                ) latest
                WHERE latest.added
            ),
            proj AS (
                SELECT e, a, v FROM %1$I.current_%2$s WHERE store_id = $1
            )
            SELECT count(*) FROM (
                (SELECT * FROM resolved EXCEPT SELECT * FROM proj)
                UNION ALL
                (SELECT * FROM proj EXCEPT SELECT * FROM resolved)
            ) diff
        $q$, s, ty) INTO n USING store;
        mismatches := mismatches + n;
    END LOOP;

    RETURN mismatches;
END;
$$;

-- ---------------------------------------------------------------------------
-- mentat.current_datoms VIEW
--
-- Union over the nine current_<type> projection tables in the same column
-- shape as the mentat.datoms back-compat view (added is always true, since
-- the projection holds only live datoms). Read this instead of
-- `mentat.datoms WHERE added = true` anywhere that needs the *current*
-- value of an (e, a) -- e.g. the CAS transaction function -- so the
-- append-only log's historical assertions are not mistaken for live values.
-- Filtered to the default store (store_id = 0), matching mentat.datoms.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE VIEW mentat.current_datoms AS
    SELECT e, a, 0::SMALLINT AS value_type_tag,
           v AS v_ref, NULL::BOOLEAN AS v_bool, NULL::BIGINT AS v_long,
           NULL::DOUBLE PRECISION AS v_double, NULL::pg_catalog.text AS v_text,
           NULL::pg_catalog.text AS v_keyword, NULL::pg_catalog.timestamptz AS v_instant,
           NULL::pg_catalog.uuid AS v_uuid, NULL::pg_catalog.bytea AS v_bytes, tx, true AS added
    FROM mentat.current_ref WHERE store_id = 0
    UNION ALL
    SELECT e, a, 1::SMALLINT, NULL, v, NULL, NULL, NULL, NULL, NULL, NULL, NULL, tx, true
    FROM mentat.current_boolean WHERE store_id = 0
    UNION ALL
    SELECT e, a, 2::SMALLINT, NULL, NULL, v, NULL, NULL, NULL, NULL, NULL, NULL, tx, true
    FROM mentat.current_long WHERE store_id = 0
    UNION ALL
    SELECT e, a, 3::SMALLINT, NULL, NULL, NULL, v, NULL, NULL, NULL, NULL, NULL, tx, true
    FROM mentat.current_double WHERE store_id = 0
    UNION ALL
    SELECT e, a, 4::SMALLINT, NULL, NULL, NULL, NULL, NULL, NULL, v, NULL, NULL, tx, true
    FROM mentat.current_instant WHERE store_id = 0
    UNION ALL
    SELECT e, a, 7::SMALLINT, NULL, NULL, NULL, NULL, v, NULL, NULL, NULL, NULL, tx, true
    FROM mentat.current_text WHERE store_id = 0
    UNION ALL
    SELECT e, a, 8::SMALLINT, NULL, NULL, NULL, NULL, NULL, v, NULL, NULL, NULL, tx, true
    FROM mentat.current_keyword WHERE store_id = 0
    UNION ALL
    SELECT e, a, 10::SMALLINT, NULL, NULL, NULL, NULL, NULL, NULL, NULL, v, NULL, tx, true
    FROM mentat.current_uuid WHERE store_id = 0
    UNION ALL
    SELECT e, a, 11::SMALLINT, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, v, tx, true
    FROM mentat.current_bytes WHERE store_id = 0;
