-- pg_mentat 1.22.0 -> 1.23.0 upgrade.
--
-- Each section below belongs to one change; add yours as a new section under a
-- line `-- === <name> ===`. Script-time rules: pg_catalog-qualify every call,
-- pin search_path per DO block with pg_catalog.set_config and restore it, and
-- never SET LOCAL search_path (scripts/pg/check-script-search-path.py).

-- === front ===

CREATE FUNCTION mentat."edn_hash"("value" mentat.edn) RETURNS INT
IMMUTABLE STRICT PARALLEL SAFE LANGUAGE c
AS 'MODULE_PATHNAME', 'edn_hash_wrapper';

CREATE FUNCTION mentat."edn_is_uncertain"("value" mentat.edn) RETURNS bool
IMMUTABLE STRICT PARALLEL SAFE LANGUAGE c
AS 'MODULE_PATHNAME', 'edn_is_uncertain_wrapper';

-- `=` and `<>` for mentat.edn, so that `WHERE doc = '{:a 1}'` works.
--
-- pgrx creates mentat.= and mentat.<>, which name their commutators and
-- negators without a schema. PostgreSQL then made undefined "shell" operators
-- in the extension's schema, linked to those two, and that is where an
-- unqualified `=` looks. This defines them, with the links they already have.
--
-- A database owner may have filled in one of the shell operators before. It
-- stays as it is, because views can depend on it and its function may differ.
-- PostgreSQL made it a member of the extension at that time, so a dump leaves
-- it out. The hash classes need an `=` that compares as mentat.= does. With
-- another function they are left out, and a hash join on mentat.= fails, as it
-- does in 1.22.0.
DO $ops$
DECLARE
    has_eq BOOLEAN;
    has_ne BOOLEAN;
    other_eq BOOLEAN;
    kept TEXT;
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    SELECT pg_catalog.count(*) FILTER (WHERE oprname = '=') > 0,
           pg_catalog.count(*) FILTER (WHERE oprname = '<>') > 0,
           pg_catalog.count(*) FILTER (WHERE oprname = '=' AND oprcode <> 'mentat.edn_eq'::regproc) > 0,
           pg_catalog.string_agg(oid::pg_catalog.regoperator::text, ', ')
      INTO has_eq, has_ne, other_eq, kept
      FROM pg_catalog.pg_operator
     WHERE oid IN (pg_catalog.to_regoperator('@extschema@.=(mentat.edn,mentat.edn)'),
                   pg_catalog.to_regoperator('@extschema@.<>(mentat.edn,mentat.edn)'))
       AND oprcode <> 0;
    IF NOT has_eq THEN
        EXECUTE $sql$
CREATE OPERATOR @extschema@.= (
    LEFTARG = mentat.edn,
    RIGHTARG = mentat.edn,
    FUNCTION = mentat.edn_eq,
    COMMUTATOR = OPERATOR(mentat.=),
    NEGATOR = OPERATOR(mentat.<>),
    RESTRICT = pg_catalog.eqsel,
    JOIN = pg_catalog.eqjoinsel,
    HASHES
)
        $sql$;
    END IF;
    IF NOT has_ne THEN
        EXECUTE $sql$
CREATE OPERATOR @extschema@.<> (
    LEFTARG = mentat.edn,
    RIGHTARG = mentat.edn,
    FUNCTION = mentat.edn_ne,
    COMMUTATOR = OPERATOR(mentat.<>),
    NEGATOR = OPERATOR(mentat.=),
    RESTRICT = pg_catalog.neqsel,
    JOIN = pg_catalog.neqjoinsel
)
        $sql$;
    END IF;

    -- For hash joins. Each `=` is the other's commutator, and the planner may use
    -- either in a join, so both need a class; a class has room for one `=`.
    --
    -- Neither is the DEFAULT class of the type. With one, ANALYZE counts distinct
    -- values, and each comparison parses two documents: it took a minute for 40,000
    -- rows of 270 bytes. DISTINCT and GROUP BY need a default class, so they don't
    -- work on this type.
    IF NOT other_eq THEN
        EXECUTE $sql$
CREATE OPERATOR CLASS mentat.edn_hash_ops FOR TYPE mentat.edn USING hash AS
    OPERATOR 1 mentat.= (mentat.edn, mentat.edn),
    FUNCTION 1 mentat.edn_hash(mentat.edn)
        $sql$;
        EXECUTE $sql$
CREATE OPERATOR CLASS @extschema@.edn_hash_ops FOR TYPE mentat.edn USING hash AS
    OPERATOR 1 @extschema@.= (mentat.edn, mentat.edn),
    FUNCTION 1 mentat.edn_hash(mentat.edn)
        $sql$;
    END IF;
    IF kept IS NOT NULL THEN
        RAISE WARNING 'kept as you made it: operator %', kept
            USING HINT = 'pg_mentat 1.23.0 has its own. To get that, dump the database and '
                'restore it into one where the extension is created at 1.23.0.';
    END IF;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$ops$;

-- === pgw: transaction id sequences ===
-- Transaction ids must be handed out in order (#412), so every store's
-- partition_tx_seq gets CACHE 1.  ALTER SEQUENCE also throws away the ids that
-- open sessions have cached: the next id is above every id handed out or cached.
--
-- That needs a lock which conflicts with each transaction that has drawn an id and
-- is still open.  Each try waits for them a little longer than the one before, but
-- never as long as deadlock_timeout, and then lets go of everything for 50-150 ms.
-- So no write waits for more than a quarter of a second, and none is taken for a
-- deadlock with this script.
--
-- A transaction that writes to several stores can hold the sequence of one that
-- comes later here, and want one that this script has.  So every second try starts
-- with ACCESS EXCLUSIVE on mentat.stores, which each write reads first: once it is
-- granted, no such transaction is open.  The other tries get past a long query,
-- which holds that table but no sequence.
--
-- After 30 s it stops with SQLSTATE 55P03 and has changed nothing.  Once it has the
-- locks, new writes wait until the upgrade commits, holding what they have read:
-- nothing after this may lock a store's tables.  Add such locks to this block
-- instead.
DO $txseq$
DECLARE
    seq REGCLASS;
    seqs REGCLASS[];
    tries INT := 0;
    started TIMESTAMPTZ;
    patience INT := 1;  -- ms, for one try
    max_patience INT;
    -- The first step from 1.18.0 locks the stores' tables, so all their readers and
    -- writers wait for this transaction already: then there is one try.
    tables_locked BOOLEAN;
    deadline TIMESTAMPTZ := pg_catalog.clock_timestamp() + INTERVAL '30 seconds';
    old_timeout TEXT := pg_catalog.current_setting('lock_timeout');
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    -- With one snapshot for the whole transaction, a store that is made while this waits
    -- would be missed.
    IF pg_catalog.current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'pg_mentat upgrade: must run under READ COMMITTED, not %',
            pg_catalog.current_setting('transaction_isolation');
    END IF;
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    SELECT greatest(1, least(250, setting::INT / 2)) INTO max_patience
      FROM pg_settings WHERE name = 'deadlock_timeout';
    SELECT EXISTS (SELECT 1 FROM pg_locks
                    WHERE pid = pg_catalog.pg_backend_pid() AND mode = 'AccessExclusiveLock' AND granted
                      AND locktype = 'relation' AND relation = 'mentat.schema'::regclass)
      INTO tables_locked;
    IF tables_locked THEN
        patience := max_patience;
    END IF;
    LOOP
        tries := tries + 1;
        started := pg_catalog.clock_timestamp();
        BEGIN
            PERFORM pg_catalog.set_config('lock_timeout', patience || 'ms', true);
            -- No store is made, dropped or renamed meanwhile.
            IF tries % 2 = 0 THEN
                LOCK TABLE mentat.stores IN ACCESS EXCLUSIVE MODE;
            ELSE
                LOCK TABLE mentat.stores IN SHARE MODE;
            END IF;
            SELECT pg_catalog.array_agg(c.oid::regclass ORDER BY s.store_id) INTO seqs
              FROM mentat.stores s
              JOIN pg_namespace n ON n.nspname = s.schema_name
              JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = 'partition_tx_seq'
                             AND c.relkind = 'S'
             WHERE s.schema_name = 'mentat' OR s.schema_name = 'mentat_' || s.store_name;
            FOREACH seq IN ARRAY seqs LOOP
                -- What is left of this try.
                PERFORM pg_catalog.set_config('lock_timeout', greatest(1, patience - pg_catalog.date_part(
                    'epoch', pg_catalog.clock_timestamp() - started) * 1000)::INT || 'ms', true);
                EXECUTE pg_catalog.format('ALTER SEQUENCE %s CACHE 1', seq);
            END LOOP;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            IF tables_locked OR pg_catalog.clock_timestamp() > deadline THEN
                RAISE EXCEPTION USING ERRCODE = 'lock_not_available',
                    MESSAGE = 'pg_mentat upgrade: the stores stayed busy' ||
                              CASE WHEN tables_locked THEN '' ELSE ' for 30 seconds' END,
                    HINT = 'Transactions that write to a store are open, one after the other or for long. Run ALTER EXTENSION pg_mentat UPDATE again once they have ended, or stop the writers for it.';
            END IF;
        END;
        patience := least(2 * patience, max_patience);
        PERFORM pg_catalog.pg_sleep(0.05 + 0.1 * pg_catalog.random());
    END LOOP;
    PERFORM pg_catalog.set_config('lock_timeout', old_timeout, true);
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$txseq$;

-- === pgw ===
-- The write side.  Every function below is the definition a fresh install gets
-- (src/upgrade_path_tests.rs compares them); its body runs when it is called,
-- not in this script.

-- src/functions/excision.rs, as pgrx writes it for a fresh install
CREATE FUNCTION mentat."_start_rebuild"("store_id" bigint)
RETURNS bigint[]
STRICT LANGUAGE c
AS 'MODULE_PATHNAME', 'start_rebuild_wrapper';

-- src/functions/transact/tx_order.rs
CREATE FUNCTION mentat."repair_tx_order"(
    "store" TEXT DEFAULT 'default',
    "dry_run" bool DEFAULT true,
    "trust" TEXT DEFAULT 'none'
) RETURNS TABLE ("entity" bigint, "attribute" TEXT, "value" TEXT, "action" TEXT)
STRICT LANGUAGE c
AS 'MODULE_PATHNAME', 'repair_tx_order_wrapper';

-- src/functions/subscriptions.rs
CREATE FUNCTION mentat."restore_triggers"() RETURNS bigint
STRICT LANGUAGE c
AS 'MODULE_PATHNAME', 'restore_triggers_wrapper';

-- The functions of subscriptions and on_write views are the user's, not the
-- extension's, so this script can't replace them.
DO $subs$
BEGIN
    IF EXISTS (SELECT 1 FROM mentat.subscriptions)
       OR EXISTS (SELECT 1 FROM mentat.materialized_views WHERE refresh_policy = 'on_write') THEN
        RAISE WARNING 'pg_mentat upgrade: run SELECT mentat.restore_triggers() now. It renews the triggers of subscriptions and on_write views, and names those whose query fails. Until then, a subscription can miss a change when several sessions write.';
    END IF;
END
$subs$;

-- sql/23_operational_accessors.sql
CREATE OR REPLACE FUNCTION mentat.current(p_e BIGINT, p_a BIGINT, p_store BIGINT DEFAULT 0)
RETURNS TEXT
LANGUAGE plpgsql STABLE
AS $$
DECLARE
    v_type TEXT;
    v_out  TEXT;
BEGIN
    SELECT value_type::text INTO v_type FROM mentat.schema WHERE entid = p_a;

    -- Dispatch on the declared type: a single indexed lookup.
    IF v_type = 'string' THEN
        SELECT v INTO v_out FROM mentat.current_text
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'keyword' THEN
        SELECT v INTO v_out FROM mentat.current_keyword
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'long' THEN
        SELECT v::text INTO v_out FROM mentat.current_long
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'ref' THEN
        SELECT v::text INTO v_out FROM mentat.current_ref
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'double' THEN
        SELECT v::text INTO v_out FROM mentat.current_double
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'boolean' THEN
        SELECT v::text INTO v_out FROM mentat.current_boolean
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'instant' THEN
        SELECT pg_catalog.to_char(v AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') INTO v_out
            FROM mentat.current_instant
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'uuid' THEN
        SELECT v::text INTO v_out FROM mentat.current_uuid
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'bytes' THEN
        SELECT pg_catalog.encode(v, 'hex') INTO v_out FROM mentat.current_bytes
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSE
        -- Type unknown: probe all tables, newest tx wins.
        SELECT value INTO v_out FROM (
            SELECT v AS value, tx FROM mentat.current_text    WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v, tx FROM mentat.current_keyword WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::text, tx FROM mentat.current_long    WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::text, tx FROM mentat.current_ref     WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::text, tx FROM mentat.current_double  WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::text, tx FROM mentat.current_boolean WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT pg_catalog.to_char(v AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"'), tx FROM mentat.current_instant WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::text, tx FROM mentat.current_uuid    WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT pg_catalog.encode(v,'hex'), tx FROM mentat.current_bytes WHERE store_id=p_store AND e=p_e AND a=p_a
            ORDER BY tx DESC LIMIT 1
        ) probe;
    END IF;

    RETURN v_out;
END;
$$;

-- sql/24_current_projection.sql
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
                         'If they were right, roll back.';
    END IF;
    RETURN total;
END;
$$;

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

-- sql/29_pg_turbovec_helpers.sql
CREATE OR REPLACE FUNCTION mentat.create_turbovec_index(
    attr_ident TEXT,
    ops        TEXT DEFAULT 'turbovec.vec_cosine_ops'
)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE
    v_entid  BIGINT;
    v_table  TEXT;
    idx_name TEXT;
BEGIN
    -- `ops` goes into the DDL as written, so it must be a plain, optionally
    -- schema-qualified name.
    IF ops !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
        RAISE EXCEPTION USING
            ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/fn-arg ops must be an operator class name, got ' || pg_catalog.quote_literal(ops) || '.';
    END IF;

    IF NOT mentat.has_pg_turbovec() THEN
        RAISE EXCEPTION USING
            ERRCODE = 'feature_not_supported',
            MESSAGE = ':db.error/missing-extension pg_turbovec is not installed. ' ||
                      'See https://codeberg.org/gregburd/pg_turbovec.';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'undefined_object',
            MESSAGE = ':db.error/attribute-not-found Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' is not registered in mentat.schema.';
    END IF;

    v_table  := 'attr_' || v_entid || '_tvec';
    idx_name := 'mentat_tvec_' || v_entid;
    EXECUTE pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.%I USING turbovec (v %s)',
        idx_name, v_table, ops
    );
    RETURN idx_name;
END;
$$;

-- === partman ===
-- partman_attach_transactions works with pg_partman 5, which has no 'native' type.
CREATE OR REPLACE FUNCTION mentat.partman_attach_transactions(
    interval_str TEXT DEFAULT '1 month',
    premake INT DEFAULT 4
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_count BIGINT;
    v_existing TEXT;
BEGIN
    IF NOT mentat.has_pg_partman() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_partman is not installed in this database. CREATE EXTENSION pg_partman SCHEMA partman;';
    END IF;

    -- Detect whether already partman-managed.
    SELECT parent_table INTO v_existing FROM partman.part_config
        WHERE parent_table = 'mentat.transactions';
    IF v_existing IS NOT NULL THEN
        RAISE NOTICE 'mentat.transactions is already managed by pg_partman; skipping.';
        RETURN v_existing;
    END IF;

    -- Detect whether mentat.transactions is already a partitioned
    -- table (i.e. someone ran this before but registration was
    -- removed). If not, this transformation must convert plain
    -- table to partitioned root.
    -- pg_partman 5.x can manage existing native PARTITION BY
    -- tables; if mentat.transactions is plain, we need a manual
    -- conversion which is more invasive than this helper provides.
    -- Refuse with a clear message in that case.
    IF NOT EXISTS (
        SELECT 1 FROM pg_partitioned_table pt
        JOIN pg_class c ON pt.partrelid = c.oid
        JOIN pg_namespace n ON c.relnamespace = n.oid
        WHERE n.nspname = 'mentat' AND c.relname = 'transactions'
    ) THEN
        RAISE EXCEPTION ':db.error/manual-step mentat.transactions is not a partitioned table. Convert it manually first by recreating it as PARTITION BY RANGE (tx_instant) and migrating rows; then re-run partman_attach_transactions. See docs/src/pg_partman.md.';
    END IF;

    -- pg_partman 5 partitions natively only and names the kind ('range');
    -- pg_partman 4 calls the same thing 'native'.
    PERFORM partman.create_parent(
        p_parent_table := 'mentat.transactions',
        p_control      := 'tx_instant',
        p_type         := CASE WHEN (SELECT extversion FROM pg_catalog.pg_extension
                                     WHERE extname = 'pg_partman') LIKE '4.%'
                               THEN 'native' ELSE 'range' END,
        p_interval     := interval_str,
        p_premake      := premake
    );
    RETURN 'mentat.transactions';
END;
$$;

-- === pgw: symbols of the functions that write ===
-- The last block, so that it finds every function.  From sql/27_dump_config.sql.
--
-- A session keeps the library it has loaded, also when an upgrade replaces the file.  So
-- each function that writes gets a C symbol which no library before 1.23.0 has: a session
-- that still has one fails when it writes, instead of writing history out of order (#412).
-- src/functions/write_symbols.rs says which functions have such a symbol; the statement
-- fails for the others.  pg_get_functiondef() has everything that somebody may have set
-- with ALTER FUNCTION, and CREATE OR REPLACE keeps what refers to the function.
DO $write_symbols$
DECLARE
    f RECORD;
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    FOR f IN
        SELECT pg_catalog.pg_get_functiondef(p.oid) AS def, '$function$' || p.prosrc AS symbol
          FROM pg_depend d
          JOIN pg_proc p ON p.oid = d.objid
          JOIN pg_language l ON l.oid = p.prolang
         WHERE d.classid = 'pg_proc'::regclass
           AND d.refclassid = 'pg_extension'::regclass
           AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_mentat')
           AND d.deptype = 'e'
           AND l.lanname = 'c'
           AND p.prosrc LIKE '%\_wrapper'
    LOOP
        BEGIN
            EXECUTE pg_catalog.replace(f.def, f.symbol, f.symbol || '_pg_mentat_was_upgraded_reconnect');
        EXCEPTION WHEN undefined_function THEN
            NULL;
        END;
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$write_symbols$;
