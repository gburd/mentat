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

-- === sweep: what an object uses ===
-- A view or an index keeps the functions and operators that it was made with.  Until 1.22.0
-- a few were made with names looked up through the search_path, so they can hold one that
-- another role made (see "sweep: functions" below).  This lists the views and indexes of all
-- stores that use a function, operator or type which belongs neither to PostgreSQL nor to an
-- extension, with the first such object.  PostgreSQL doesn't record the use of its own.
-- Dropped again below.
CREATE FUNCTION mentat._upgrade_foreign()
RETURNS TABLE (rel OID, uses TEXT)
LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp
AS $$
    SELECT c.oid, min(pg_describe_object(d.refclassid, d.refobjid, 0))
      FROM mentat.stores s
      JOIN pg_namespace n ON n.nspname = s.schema_name
      JOIN pg_class c ON c.relnamespace = n.oid AND c.relkind IN ('v', 'i')
      LEFT JOIN pg_rewrite r ON r.ev_class = c.oid
      JOIN pg_depend d ON (d.classid, d.objid) = (CASE c.relkind WHEN 'v' THEN 'pg_rewrite'::regclass ELSE 'pg_class'::regclass END,
                                                  CASE c.relkind WHEN 'v' THEN r.oid ELSE c.oid END)
     WHERE (s.schema_name = 'mentat' OR s.schema_name = 'mentat_' || s.store_name)
       AND d.refclassid IN ('pg_proc'::regclass, 'pg_operator'::regclass, 'pg_type'::regclass)
       AND NOT EXISTS (SELECT 1 FROM pg_depend m
                        WHERE m.classid = d.refclassid AND m.objid = d.refobjid AND m.deptype = 'e')
     GROUP BY c.oid;
$$;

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
-- nothing after this may lock a store's tables or views.  Add such locks to this block
-- instead.  ALTER VIEW ... OWNER TO its own owner changes nothing and locks just the view.
DO $txseq$
DECLARE
    stmt TEXT;
    stmts TEXT[];
    foreign_ OID[];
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
            foreign_ := ARRAY(SELECT rel FROM mentat._upgrade_foreign());
            SELECT pg_catalog.array_agg(CASE c.relkind
                       WHEN 'S' THEN pg_catalog.format('ALTER SEQUENCE %s CACHE 1', c.oid::regclass)
                       WHEN 'v' THEN pg_catalog.format('ALTER VIEW %s OWNER TO %s', c.oid::regclass, c.relowner::regrole)
                       ELSE pg_catalog.format('LOCK TABLE %s IN ACCESS EXCLUSIVE MODE', c.oid::regclass)
                       END ORDER BY c.relkind, s.store_id, c.oid) INTO stmts
              FROM mentat.stores s
              JOIN pg_namespace n ON n.nspname = s.schema_name
              JOIN pg_class c ON c.relnamespace = n.oid
             WHERE (s.schema_name = 'mentat' OR s.schema_name = 'mentat_' || s.store_name)
               AND (c.relkind = 'S' AND c.relname = 'partition_tx_seq'
                    OR c.relkind = 'v' AND s.schema_name = 'mentat'
                       AND c.relname IN ('index_health', 'table_health', 'store_overview')
                    OR c.relkind = 'v' AND c.oid = ANY (foreign_)
                    OR c.relkind = 'r' AND c.oid IN (SELECT i.indrelid FROM pg_index i
                                                      WHERE i.indexrelid = ANY (foreign_)));
            FOREACH stmt IN ARRAY stmts LOOP
                -- What is left of this try.
                PERFORM pg_catalog.set_config('lock_timeout', greatest(1, patience - pg_catalog.date_part(
                    'epoch', pg_catalog.clock_timestamp() - started) * 1000)::INT || 'ms', true);
                EXECUTE stmt;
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
    v_type pg_catalog.text;
    v_out  pg_catalog.text;
BEGIN
    SELECT value_type::pg_catalog.text INTO v_type FROM mentat.schema WHERE entid = p_a;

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
        SELECT v::pg_catalog.text INTO v_out FROM mentat.current_long
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'ref' THEN
        SELECT v::pg_catalog.text INTO v_out FROM mentat.current_ref
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'double' THEN
        SELECT v::pg_catalog.text INTO v_out FROM mentat.current_double
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'boolean' THEN
        SELECT v::pg_catalog.text INTO v_out FROM mentat.current_boolean
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'instant' THEN
        SELECT pg_catalog.to_char(v AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') INTO v_out
            FROM mentat.current_instant
            WHERE store_id = p_store AND e = p_e AND a = p_a
            ORDER BY tx DESC LIMIT 1;
    ELSIF v_type = 'uuid' THEN
        SELECT v::pg_catalog.text INTO v_out FROM mentat.current_uuid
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
            UNION ALL SELECT v::pg_catalog.text, tx FROM mentat.current_long    WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::pg_catalog.text, tx FROM mentat.current_ref     WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::pg_catalog.text, tx FROM mentat.current_double  WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::pg_catalog.text, tx FROM mentat.current_boolean WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT pg_catalog.to_char(v AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"'), tx FROM mentat.current_instant WHERE store_id=p_store AND e=p_e AND a=p_a
            UNION ALL SELECT v::pg_catalog.text, tx FROM mentat.current_uuid    WHERE store_id=p_store AND e=p_e AND a=p_a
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
                         'If they were right, roll back: to be able to, run the rebuild after BEGIN and read this before COMMIT.';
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
    v_table  pg_catalog.text;
    idx_name pg_catalog.text;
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

    v_table  := 'attr_' || v_entid::pg_catalog.text || '_tvec';
    idx_name := 'mentat_tvec_' || v_entid::pg_catalog.text;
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
    v_partman pg_catalog.text := mentat._extension_schema('pg_partman');
    v_existing pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_partman() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_partman is not installed in this database. CREATE EXTENSION pg_partman SCHEMA partman;';
    END IF;

    -- Detect whether already partman-managed.
    EXECUTE pg_catalog.format(
        'SELECT parent_table::pg_catalog.text FROM %s.part_config WHERE parent_table = %L',
        v_partman, 'mentat.transactions') INTO v_existing;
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
        SELECT 1 FROM pg_catalog.pg_partitioned_table pt
        JOIN pg_catalog.pg_class c ON pt.partrelid = c.oid
        JOIN pg_catalog.pg_namespace n ON c.relnamespace = n.oid
        WHERE n.nspname = 'mentat' AND c.relname = 'transactions'
    ) THEN
        RAISE EXCEPTION ':db.error/manual-step mentat.transactions is not a partitioned table. Convert it manually first by recreating it as PARTITION BY RANGE (tx_instant) and migrating rows; then re-run partman_attach_transactions. See docs/src/pg_partman.md.';
    END IF;

    -- pg_partman 5 partitions natively only and names the kind ('range');
    -- pg_partman 4 calls the same thing 'native'.
    PERFORM mentat._extension_call('pg_partman', pg_catalog.format(
        '%s.create_parent(p_parent_table := %L, p_control := %L, p_type := %L, '
        'p_interval := %L, p_premake := %L)',
        v_partman, 'mentat.transactions', 'tx_instant',
        CASE WHEN (SELECT extversion FROM pg_catalog.pg_extension
                   WHERE extname = 'pg_partman') LIKE '4.%'
             THEN 'native' ELSE 'range' END,
        interval_str, premake
    ));
    RETURN 'mentat.transactions';
END;
$$;

-- === sweep: functions ===
-- Until 1.22.0 these functions called PostgreSQL's functions and operators without a schema.
-- A role that may create objects in a schema on the caller's search_path could add one that
-- fits the arguments better, and the caller ran it.  Each is now as in a fresh install: it
-- names the schema of everything it uses, or pins its own search_path.

-- sql/07_function_aliases.sql
CREATE OR REPLACE FUNCTION mentat.q(query TEXT, inputs JSONB DEFAULT '{}'::JSONB)
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.edn_q(query, inputs); $$;

CREATE OR REPLACE FUNCTION mentat.t(edn_tx TEXT)
RETURNS TEXT
LANGUAGE SQL VOLATILE
AS $$ SELECT @extschema@.edn_t(edn_tx); $$;

CREATE OR REPLACE FUNCTION mentat.pull(pattern TEXT, entity_id BIGINT)
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.edn_pull(pattern, entity_id); $$;

CREATE OR REPLACE FUNCTION mentat.pull_many(pattern TEXT, entity_ids BIGINT[])
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_pull_many(pattern, entity_ids); $$;

CREATE OR REPLACE FUNCTION mentat.entity(entity_id BIGINT)
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_entity(entity_id); $$;

CREATE OR REPLACE FUNCTION mentat.schema()
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_schema(); $$;

CREATE OR REPLACE FUNCTION mentat.explain(query TEXT, inputs JSONB DEFAULT '{}'::JSONB)
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_explain(query, inputs); $$;

CREATE OR REPLACE FUNCTION mentat.stats()
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_query_stats(); $$;

CREATE OR REPLACE FUNCTION mentat.slow_queries(threshold_ms FLOAT8 DEFAULT 100.0)
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_slow_queries(threshold_ms); $$;

CREATE OR REPLACE FUNCTION mentat.storage()
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_storage_stats(); $$;

CREATE OR REPLACE FUNCTION mentat.cache_stats()
RETURNS JSONB
LANGUAGE SQL STABLE
AS $$ SELECT @extschema@.mentat_stmt_cache_stats(); $$;

CREATE OR REPLACE FUNCTION mentat.cache_clear()
RETURNS TEXT
LANGUAGE SQL VOLATILE
AS $$ SELECT @extschema@.mentat_stmt_cache_clear(); $$;

CREATE OR REPLACE FUNCTION mentat.edn_pretty(edn_input TEXT, width INT DEFAULT NULL)
RETURNS TEXT
LANGUAGE SQL IMMUTABLE PARALLEL SAFE
AS $$ SELECT @extschema@.edn_pretty(edn_input, width); $$;

-- sql/10_narrow_storage.sql
CREATE OR REPLACE FUNCTION mentat.current_store_id()
RETURNS BIGINT AS $$
BEGIN
    RETURN pg_catalog.current_setting('mentat.current_store_id', true)::BIGINT;
EXCEPTION
    WHEN OTHERS THEN
        -- Setting unset, empty, or non-integer -> default store.
        RETURN 0;
END;
$$ LANGUAGE plpgsql STABLE;

CREATE OR REPLACE FUNCTION mentat.enable_multi_tenant_rls(enable BOOLEAN)
RETURNS INT AS $$
DECLARE
    t TEXT;
    n INT := 0;
    forced BOOLEAN;
    narrow_tables TEXT[] := ARRAY[
        'datoms_ref_new', 'datoms_long_new', 'datoms_text_new',
        'datoms_double_new', 'datoms_instant_new', 'datoms_keyword_new',
        'datoms_uuid_new', 'datoms_bytes_new', 'datoms_boolean_new',
        'current_ref', 'current_long', 'current_text',
        'current_double', 'current_instant', 'current_keyword',
        'current_uuid', 'current_bytes', 'current_boolean'
    ];
BEGIN
    FOREACH t IN ARRAY narrow_tables LOOP
        IF enable THEN
            EXECUTE format('ALTER TABLE mentat.%I ENABLE ROW LEVEL SECURITY', t);
        ELSE
            EXECUTE format('ALTER TABLE mentat.%I DISABLE ROW LEVEL SECURITY', t);
        END IF;
        -- A projection is forced (FORCE ROW LEVEL SECURITY: the table's
        -- owner is filtered too) when its log table is.
        IF t LIKE 'current\_%' THEN
            forced := (SELECT c.relforcerowsecurity FROM pg_catalog.pg_class c
                        WHERE c.oid = format('mentat.%I', 'datoms_' || substr(t, 9) || '_new')::regclass);
            IF forced IS DISTINCT FROM (SELECT c.relforcerowsecurity FROM pg_catalog.pg_class c
                                         WHERE c.oid = format('mentat.%I', t)::regclass) THEN
                EXECUTE format('ALTER TABLE mentat.%I %s ROW LEVEL SECURITY', t,
                               CASE WHEN forced THEN 'FORCE' ELSE 'NO FORCE' END);
            END IF;
        END IF;
        n := n + 1;
    END LOOP;
    RETURN n;
END;
$$ LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp;

-- sql/11_pg_tre_helpers.sql
CREATE OR REPLACE FUNCTION mentat._extension_schema(ext TEXT)
RETURNS TEXT
LANGUAGE sql STABLE
AS $$
    SELECT COALESCE((SELECT pg_catalog.quote_ident(n.nspname::pg_catalog.text)
                       FROM pg_catalog.pg_extension e
                       JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
                      WHERE e.extname = ext), 'pg_catalog');
$$;

CREATE OR REPLACE FUNCTION mentat._extension_call(ext TEXT, call TEXT)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    other pg_catalog.text;
    result pg_catalog.text;
BEGIN
    EXECUTE pg_catalog.format('CREATE TEMPORARY VIEW mentat_extension_call AS SELECT %s AS result', call);
    SELECT pg_catalog.pg_describe_object(d.refclassid, d.refobjid, 0) INTO other
      FROM pg_catalog.pg_rewrite r
      JOIN pg_catalog.pg_depend d ON d.objid = r.oid
       AND d.classid = 'pg_catalog.pg_rewrite'::pg_catalog.regclass::pg_catalog.oid
     WHERE r.ev_class = 'pg_temp.mentat_extension_call'::pg_catalog.regclass::pg_catalog.oid
       AND d.refclassid <> 'pg_catalog.pg_class'::pg_catalog.regclass::pg_catalog.oid
       AND NOT EXISTS (
           SELECT 1 FROM pg_catalog.pg_depend m
             JOIN pg_catalog.pg_extension e ON e.oid = m.refobjid
            WHERE m.classid = d.refclassid AND m.objid = d.refobjid
              AND m.refclassid = 'pg_catalog.pg_extension'::pg_catalog.regclass::pg_catalog.oid
              AND m.deptype = 'e' AND e.extname = ext)
     LIMIT 1;
    IF other IS NOT NULL THEN
        RAISE EXCEPTION 'pg_mentat: % is not part of extension %, and a call of that extension would run it. Drop it, or move it to another schema.',
            other, ext USING ERRCODE = 'insufficient_privilege';
    END IF;
    EXECUTE 'SELECT result::pg_catalog.text FROM pg_temp.mentat_extension_call' INTO result;
    DROP VIEW pg_temp.mentat_extension_call;
    RETURN result;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.has_pg_tre()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_tre'
    );
$$;

CREATE OR REPLACE FUNCTION mentat.create_tre_index(attr_ident text)
RETURNS text
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE
    attr_entid bigint;
    attr_type  pg_catalog.text;
    idx_name   pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_tre() THEN
        RAISE EXCEPTION USING
            ERRCODE = 'feature_not_supported',
            MESSAGE = ':db.error/missing-extension pg_tre is not installed in this database. ' ||
                      'pg_tre is an OPTIONAL approximate-regex index for pg_mentat. To enable: ' ||
                      'install pg_tre (PostgreSQL 18+) per https://codeberg.org/gregburd/pg_tre, ' ||
                      'add ''pg_tre'' to shared_preload_libraries in postgresql.conf, restart, ' ||
                      'then run CREATE EXTENSION pg_tre; before retrying.';
    END IF;

    SELECT s.entid, s.value_type::pg_catalog.text
      INTO attr_entid, attr_type
      FROM mentat.schema s
     WHERE s.ident = attr_ident;

    IF attr_entid IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'undefined_object',
            MESSAGE = ':db.error/attribute-not-found Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' is not defined in mentat.schema. Define it first via mentat_transact ' ||
                      'with :db/valueType :db.type/string and :db/cardinality :db.cardinality/one.';
    END IF;

    IF attr_type <> 'string' THEN
        RAISE EXCEPTION USING
            ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/wrong-type-for-tre-index Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' has value type ''' || attr_type || ''' but pg_tre indexes only :db.type/string. ' ||
                      'For other types use the existing AVET / AEVT covering indexes ' ||
                      '(automatically maintained on every datoms_<type>_new table).';
    END IF;

    -- One TRE index per attribute on the current-state projection, partial on
    -- (store_id=0, a=attr_entid). Built on mentat.current_text so
    -- (fuzzy-match ...) matches only LIVE values (a replaced/retracted string
    -- is not in the projection). Index name derives from the attribute entid
    -- so it is stable across ident renames and DROP+CREATE cycles. The
    -- projection has no `added` column.
    idx_name := pg_catalog.format('idx_current_text_tre_a%s', attr_entid);

    EXECUTE pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.current_text USING tre (v) ' ||
        'WHERE store_id = 0 AND a = %s',
        idx_name, attr_entid
    );

    RETURN pg_catalog.format(
        'TRE index %s created on mentat.current_text for attribute %s (entid %s). ' ||
        'Use (fuzzy-match $ %s "pattern" k) to query.',
        idx_name, attr_ident, attr_entid, attr_ident
    );
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_tre_index(attr_ident text)
RETURNS text
LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    attr_entid bigint;
    idx_name   text;
BEGIN
    SELECT entid INTO attr_entid FROM mentat.schema WHERE ident = attr_ident;
    IF attr_entid IS NULL THEN
        RETURN format('Attribute %s not found; nothing to drop.', attr_ident);
    END IF;
    idx_name := format('idx_current_text_tre_a%s', attr_entid);
    EXECUTE format('DROP INDEX IF EXISTS mentat.%I', idx_name);
    RETURN format('TRE index %s dropped (was for attribute %s).', idx_name, attr_ident);
END;
$$;

-- sql/12_fuzzystrmatch_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_fuzzystrmatch()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'fuzzystrmatch'
    );
$$;

-- sql/13_pg_trgm_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_trgm()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_trgm'
    );
$$;

CREATE OR REPLACE FUNCTION mentat.create_trgm_index(attr_ident TEXT)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name pg_catalog.text;
    v_sql pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_trgm() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_trgm is not installed in this database. Run CREATE EXTENSION pg_trgm;';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;

    -- Index name is deterministic so re-runs are idempotent.
    v_idx_name := 'current_text_trgm_' || v_entid::pg_catalog.text;

    -- Built on the current-state projection (mentat.current_text), so the
    -- (similar-to ...) where-fn searches only LIVE values -- a replaced/
    -- retracted string is not in current_text. The projection holds one row
    -- per live (e,a,v) and has no `added` column.
    v_sql := pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.current_text ' ||
        'USING GIN (v %s.gin_trgm_ops) WHERE a = %s',
        v_idx_name, mentat._extension_schema('pg_trgm'), v_entid
    );
    EXECUTE v_sql;

    RETURN v_idx_name;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_trgm_index(attr_ident TEXT)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name TEXT;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;
    v_idx_name := 'current_text_trgm_' || v_entid;

    SELECT EXISTS (
        SELECT 1 FROM pg_indexes
        WHERE schemaname = 'mentat' AND indexname = v_idx_name
    ) INTO v_existed;

    EXECUTE format('DROP INDEX IF EXISTS mentat.%I', v_idx_name);
    RETURN v_existed;
END;
$$;

-- sql/14_rum_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_rum()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'rum');
$$;

CREATE OR REPLACE FUNCTION mentat.create_rum_fulltext_index(
    attr_ident TEXT,
    lang TEXT DEFAULT 'english'
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name pg_catalog.text;
    v_sql pg_catalog.text;
BEGIN
    IF NOT mentat.has_rum() THEN
        RAISE EXCEPTION ':db.error/missing-extension rum is not installed in this database. Build from https://github.com/postgrespro/rum and run CREATE EXTENSION rum;';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;

    -- Deterministic name so re-runs are idempotent. Includes language
    -- because the same attribute could plausibly want indexes for
    -- multiple stemming configurations.
    v_idx_name := 'current_text_rum_' || v_entid::pg_catalog.text || '_' || lang;

    -- Built on the current-state projection so (rum-fulltext ...) ranks only
    -- LIVE values; a replaced string is not in current_text. No `added`
    -- column on the projection.
    v_sql := pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.current_text ' ||
        'USING rum (pg_catalog.to_tsvector(%L::pg_catalog.regconfig, v) %s.rum_tsvector_ops) ' ||
        'WHERE a = %s',
        v_idx_name, lang, mentat._extension_schema('rum'), v_entid
    );
    EXECUTE v_sql;

    RETURN v_idx_name;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_rum_fulltext_index(
    attr_ident TEXT,
    lang TEXT DEFAULT 'english'
)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name TEXT;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;
    v_idx_name := 'current_text_rum_' || v_entid || '_' || lang;
    SELECT EXISTS (
        SELECT 1 FROM pg_indexes
        WHERE schemaname = 'mentat' AND indexname = v_idx_name
    ) INTO v_existed;
    EXECUTE format('DROP INDEX IF EXISTS mentat.%I', v_idx_name);
    RETURN v_existed;
END;
$$;

-- sql/15_pgvector_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pgvector()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'vector');
$$;

CREATE OR REPLACE FUNCTION mentat.attach_vector_attribute(
    attr_ident TEXT,
    dim INT
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
BEGIN
    IF NOT mentat.has_pgvector() THEN
        RAISE EXCEPTION ':db.error/missing-extension pgvector is not installed in this database. Build pgvector and run CREATE EXTENSION vector;';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;

    IF dim <= 0 OR dim > 16000 THEN
        RAISE EXCEPTION ':db.error/fn-arg vector dimensionality must be in (0, 16000], got %.', dim;
    END IF;

    v_table := pg_catalog.format('attr_%s_vector', v_entid);
    EXECUTE pg_catalog.format(
        'CREATE TABLE IF NOT EXISTS mentat.%I (' ||
        '    e BIGINT PRIMARY KEY,' ||
        '    v %s.vector(%s) NOT NULL' ||
        ')',
        v_table, mentat._extension_schema('vector'), dim
    );
    RETURN 'mentat.' || v_table;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.set_vector(
    e BIGINT,
    attr_ident TEXT,
    v_text TEXT
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;
    v_table := pg_catalog.format('attr_%s_vector', v_entid);
    -- The aux table must already exist; users must call attach first.
    EXECUTE pg_catalog.format(
        'INSERT INTO mentat.%I (e, v) VALUES ($1, $2::%s.vector) ' ||
        'ON CONFLICT (e) DO UPDATE SET v = EXCLUDED.v',
        v_table, mentat._extension_schema('vector')
    ) USING e, v_text;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.del_vector(
    e BIGINT,
    attr_ident TEXT
)
RETURNS boolean
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;
    v_table := pg_catalog.format('attr_%s_vector', v_entid);
    EXECUTE pg_catalog.format(
        'DELETE FROM mentat.%I WHERE e = $1 RETURNING true',
        v_table
    ) INTO v_existed USING e;
    RETURN COALESCE(v_existed, false);
END;
$$;

CREATE OR REPLACE FUNCTION mentat.create_hnsw_vector_index(
    attr_ident TEXT,
    dist_op TEXT DEFAULT 'cosine'
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
    v_idx pg_catalog.text;
    v_opclass pg_catalog.text;
BEGIN
    IF NOT mentat.has_pgvector() THEN
        RAISE EXCEPTION ':db.error/missing-extension pgvector is not installed.';
    END IF;
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;

    v_opclass := CASE dist_op
        WHEN 'cosine' THEN 'vector_cosine_ops'
        WHEN 'l2'     THEN 'vector_l2_ops'
        WHEN 'inner'  THEN 'vector_ip_ops'
        ELSE NULL
    END;
    IF v_opclass IS NULL THEN
        RAISE EXCEPTION ':db.error/fn-arg dist_op must be one of cosine, l2, inner; got %.', dist_op;
    END IF;

    v_table := pg_catalog.format('attr_%s_vector', v_entid);
    v_idx := pg_catalog.format('attr_%s_vector_hnsw_%s', v_entid, dist_op);
    EXECUTE pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.%I USING hnsw (v %s.%I)',
        v_idx, v_table, mentat._extension_schema('vector'), v_opclass
    );
    RETURN v_idx;
END;
$$;

-- sql/16_pgque_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pgque()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = 'pgque'
    ) AND EXISTS (
        SELECT 1 FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON p.pronamespace = n.oid
        WHERE n.nspname = 'pgque' AND p.proname = 'send'
    );
$$;

CREATE OR REPLACE FUNCTION mentat._pgque_build_tx_payload(tx_id BIGINT)
RETURNS jsonb
LANGUAGE sql STABLE
SET search_path = pg_catalog, pg_temp
AS $$
    WITH all_datoms AS (
        SELECT e, a, v::text AS v, 'string' AS vt, tx, added FROM mentat.datoms_text_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v, 'keyword', tx, added FROM mentat.datoms_keyword_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'long', tx, added FROM mentat.datoms_long_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'ref', tx, added FROM mentat.datoms_ref_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'double', tx, added FROM mentat.datoms_double_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'boolean', tx, added FROM mentat.datoms_boolean_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'instant', tx, added FROM mentat.datoms_instant_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, v::text, 'uuid', tx, added FROM mentat.datoms_uuid_new WHERE tx = tx_id
        UNION ALL
        SELECT e, a, encode(v, 'hex'), 'bytes', tx, added FROM mentat.datoms_bytes_new WHERE tx = tx_id
    )
    SELECT jsonb_build_object(
        'tx', tx_id,
        'tx_instant', (SELECT tx_instant FROM mentat.transactions WHERE tx = tx_id),
        'store_id', current_setting('mentat.current_store_id', true),
        'datom_count', (SELECT count(*) FROM all_datoms),
        'datoms', COALESCE(
            (SELECT jsonb_agg(
                jsonb_build_object(
                    'e', e, 'a', a, 'v', v, 'vt', vt, 'tx', tx, 'added', added
                ) ORDER BY e, a
            ) FROM all_datoms),
            '[]'::jsonb
        )
    );
$$;

CREATE OR REPLACE FUNCTION mentat._pgque_emit_tx_trigger()
RETURNS trigger
LANGUAGE plpgsql
AS $$
DECLARE
    v_queue_name pg_catalog.text := TG_ARGV[0];
    v_payload pg_catalog.jsonb;
BEGIN
    IF NOT mentat.has_pgque() THEN
        RAISE NOTICE 'mentat: PgQue is not installed; skipping emit for tx %', NEW.tx;
        RETURN NULL;
    END IF;

    v_payload := mentat._pgque_build_tx_payload(NEW.tx);

    -- pgque.insert_event takes ev_type + ev_data; keep ev_type = 'mentat.tx'
    -- so consumers can subscribe to a stable event type. The full payload
    -- goes in ev_data as the JSON text representation.
    PERFORM pgque.insert_event(v_queue_name, 'mentat.tx'::pg_catalog.text, v_payload::pg_catalog.text);
    RETURN NULL;
EXCEPTION WHEN OTHERS THEN
    -- We deliberately swallow exceptions in the deferred trigger to avoid
    -- rolling back user data because of a queue-side problem. The error
    -- is surfaced as a NOTICE so it's still visible in logs.
    RAISE NOTICE 'mentat: pgque emit for queue % tx % failed: %',
        v_queue_name, NEW.tx, SQLERRM;
    RETURN NULL;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.pgque_emit_tx(queue_name TEXT)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_trig_name pg_catalog.text;
BEGIN
    IF NOT mentat.has_pgque() THEN
        RAISE EXCEPTION ':db.error/missing-extension PgQue is not installed in this database. Run \i sql/pgque.sql from the PgQue source tree first.';
    END IF;

    -- Trigger names must be valid identifiers; sanitize the queue name.
    v_trig_name := 'mentat_pgque_emit_' ||
        pg_catalog.regexp_replace(queue_name, '[^a-zA-Z0-9_]', '_', 'g');

    -- Create the queue if missing (idempotent).
    PERFORM pgque.create_queue(queue_name);

    -- Attach the deferred constraint trigger if not already present.
    -- DEFERRABLE INITIALLY DEFERRED means it fires once per inserted
    -- row at COMMIT time, by which point the tx's datoms are visible.
    IF NOT EXISTS (
        SELECT 1 FROM pg_catalog.pg_trigger
        WHERE tgname = v_trig_name
          AND tgrelid = 'mentat.transactions'::pg_catalog.regclass::pg_catalog.oid
    ) THEN
        EXECUTE pg_catalog.format(
            'CREATE CONSTRAINT TRIGGER %I AFTER INSERT ON mentat.transactions ' ||
            'DEFERRABLE INITIALLY DEFERRED FOR EACH ROW ' ||
            'EXECUTE FUNCTION mentat._pgque_emit_tx_trigger(%L)',
            v_trig_name, queue_name
        );
    END IF;

    RETURN queue_name;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.pgque_disable_tx(queue_name TEXT)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_trig_name TEXT;
    v_existed boolean;
BEGIN
    v_trig_name := 'mentat_pgque_emit_' ||
        regexp_replace(queue_name, '[^a-zA-Z0-9_]', '_', 'g');

    SELECT EXISTS (
        SELECT 1 FROM pg_trigger
        WHERE tgname = v_trig_name
          AND tgrelid = 'mentat.transactions'::regclass
    ) INTO v_existed;

    IF v_existed THEN
        EXECUTE format(
            'DROP TRIGGER IF EXISTS %I ON mentat.transactions',
            v_trig_name
        );
    END IF;
    RETURN v_existed;
END;
$$;

-- sql/17_pg_infer_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_infer()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_infer');
$$;

CREATE OR REPLACE FUNCTION mentat.create_infer_index(
    attr_ident TEXT,
    model_name TEXT
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name pg_catalog.text;
    v_sql pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_infer() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_infer is not installed in this database. Build pg_infer (PG18+) and run CREATE EXTENSION pg_infer;';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;

    -- Sanitize model_name for inclusion in the index identifier.
    v_idx_name := 'current_text_infer_' || v_entid::pg_catalog.text || '_' ||
        pg_catalog.regexp_replace(model_name, '[^a-zA-Z0-9_]', '_', 'g');

    -- Built on the current-state projection so (infer-near ...) ranks only
    -- LIVE values. The projection has no `added` column.
    v_sql := pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.current_text ' ||
        'USING infer (v) WITH (model = %L) ' ||
        'WHERE a = %s',
        v_idx_name, model_name, v_entid
    );
    EXECUTE v_sql;
    RETURN v_idx_name;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_infer_index(
    attr_ident TEXT,
    model_name TEXT
)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_idx_name TEXT;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered in the schema.', attr_ident;
    END IF;
    v_idx_name := 'current_text_infer_' || v_entid || '_' ||
        regexp_replace(model_name, '[^a-zA-Z0-9_]', '_', 'g');
    SELECT EXISTS (
        SELECT 1 FROM pg_indexes
        WHERE schemaname = 'mentat' AND indexname = v_idx_name
    ) INTO v_existed;
    EXECUTE format('DROP INDEX IF EXISTS mentat.%I', v_idx_name);
    RETURN v_existed;
END;
$$;

-- sql/18_postgis_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_postgis()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'postgis');
$$;

CREATE OR REPLACE FUNCTION mentat.attach_geometry_attribute(
    attr_ident TEXT,
    srid INTEGER DEFAULT 4326,
    geom_type TEXT DEFAULT 'GEOMETRY'
)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
BEGIN
    IF NOT mentat.has_postgis() THEN
        RAISE EXCEPTION ':db.error/missing-extension PostGIS is not installed in this database. CREATE EXTENSION postgis;';
    END IF;

    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;

    -- PostGIS rejects unknown geom_type; whitelist common values for
    -- a clearer error than "geometry type X is unknown".
    IF pg_catalog.upper(geom_type) NOT IN (
        'GEOMETRY', 'POINT', 'LINESTRING', 'POLYGON',
        'MULTIPOINT', 'MULTILINESTRING', 'MULTIPOLYGON',
        'GEOMETRYCOLLECTION', 'CIRCULARSTRING', 'COMPOUNDCURVE',
        'CURVEPOLYGON', 'MULTICURVE', 'MULTISURFACE'
    ) THEN
        RAISE EXCEPTION ':db.error/fn-arg geom_type % is not a recognized PostGIS geometry subtype.', geom_type;
    END IF;

    v_table := pg_catalog.format('attr_%s_geom', v_entid);
    EXECUTE pg_catalog.format(
        'CREATE TABLE IF NOT EXISTS mentat.%I (' ||
        '    e BIGINT PRIMARY KEY,' ||
        '    geom %s.geometry(%s, %s) NOT NULL' ||
        ')',
        v_table, mentat._extension_schema('postgis'), pg_catalog.upper(geom_type), srid
    );
    RETURN 'mentat.' || v_table;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.set_geometry(
    e BIGINT,
    attr_ident TEXT,
    wkt_text TEXT,
    srid INTEGER DEFAULT 4326
)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    v_table := pg_catalog.format('attr_%s_geom', v_entid);
    EXECUTE pg_catalog.format(
        'INSERT INTO mentat.%I (e, geom) VALUES ($1, %s.ST_GeomFromText($2, $3)) ' ||
        'ON CONFLICT (e) DO UPDATE SET geom = EXCLUDED.geom',
        v_table, mentat._extension_schema('postgis')
    ) USING e, wkt_text, srid;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.del_geometry(
    e BIGINT,
    attr_ident TEXT
)
RETURNS boolean
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    v_table := pg_catalog.format('attr_%s_geom', v_entid);
    EXECUTE pg_catalog.format('DELETE FROM mentat.%I WHERE e = $1 RETURNING true', v_table)
        INTO v_existed USING e;
    RETURN COALESCE(v_existed, false);
END;
$$;

CREATE OR REPLACE FUNCTION mentat.create_gist_geometry_index(attr_ident TEXT)
RETURNS TEXT
LANGUAGE plpgsql
AS $$
DECLARE
    v_entid BIGINT;
    v_table pg_catalog.text;
    v_idx pg_catalog.text;
BEGIN
    IF NOT mentat.has_postgis() THEN
        RAISE EXCEPTION ':db.error/missing-extension PostGIS is not installed.';
    END IF;
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    v_table := pg_catalog.format('attr_%s_geom', v_entid);
    v_idx := pg_catalog.format('attr_%s_geom_gist', v_entid);
    EXECUTE pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.%I USING GIST (geom)',
        v_idx, v_table
    );
    RETURN v_idx;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.detach_geometry_attribute(attr_ident TEXT)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_table TEXT;
    v_existed boolean;
BEGIN
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    v_table := format('attr_%s_geom', v_entid);
    SELECT EXISTS (
        SELECT 1 FROM pg_class c
        JOIN pg_namespace n ON c.relnamespace = n.oid
        WHERE n.nspname = 'mentat' AND c.relname = v_table
    ) INTO v_existed;
    EXECUTE format('DROP TABLE IF EXISTS mentat.%I', v_table);
    RETURN v_existed;
END;
$$;

-- sql/19_pg19_graph_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg19_graph()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT pg_catalog.current_setting('server_version_num')::int >= 190000
       AND EXISTS (SELECT 1 FROM pg_catalog.pg_proc WHERE proname = 'pg_get_propertygraphdef');
$$;

CREATE OR REPLACE FUNCTION mentat._pg19_vertex_view_name(attr_ident TEXT)
RETURNS TEXT
LANGUAGE sql STABLE
AS $$
    SELECT 'v_' || pg_catalog.regexp_replace(attr_ident, '[^a-zA-Z0-9_]', '_', 'g');
$$;

CREATE OR REPLACE FUNCTION mentat._pg19_edge_view_name(attr_ident TEXT)
RETURNS TEXT
LANGUAGE sql STABLE
AS $$
    SELECT 'e_' || pg_catalog.regexp_replace(attr_ident, '[^a-zA-Z0-9_]', '_', 'g');
$$;

CREATE OR REPLACE FUNCTION mentat.create_vertex_view(attr_ident TEXT)
RETURNS TEXT
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_view TEXT;
    v_type TEXT;
    v_table TEXT;
BEGIN
    SELECT entid, value_type::text INTO v_entid, v_type
        FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    v_view := mentat._pg19_vertex_view_name(attr_ident);

    -- Map value_type to the current-state projection table.
    v_table := CASE v_type
        WHEN 'string'  THEN 'current_text'
        WHEN 'keyword' THEN 'current_keyword'
        WHEN 'long'    THEN 'current_long'
        WHEN 'ref'     THEN 'current_ref'
        WHEN 'double'  THEN 'current_double'
        WHEN 'boolean' THEN 'current_boolean'
        WHEN 'instant' THEN 'current_instant'
        WHEN 'uuid'    THEN 'current_uuid'
        WHEN 'bytes'   THEN 'current_bytes'
        ELSE NULL
    END;
    IF v_table IS NULL THEN
        RAISE EXCEPTION ':db.error/fn-arg attribute % has unsupported value_type %.',
            attr_ident, v_type;
    END IF;

    EXECUTE format(
        'CREATE OR REPLACE VIEW mentat.%I AS ' ||
        'SELECT e, v::TEXT AS label FROM mentat.%I WHERE store_id = 0 AND a = %s',
        v_view, v_table, v_entid
    );
    RETURN 'mentat.' || v_view;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.create_edge_view(attr_ident TEXT)
RETURNS TEXT
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_entid BIGINT;
    v_view TEXT;
    v_type TEXT;
BEGIN
    SELECT entid, value_type::text INTO v_entid, v_type
        FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION ':db.error/unknown-attribute Attribute % is not registered.', attr_ident;
    END IF;
    IF v_type <> 'ref' THEN
        RAISE EXCEPTION ':db.error/fn-arg attribute % must be :db.type/ref to be used as an edge (got type %).',
            attr_ident, v_type;
    END IF;
    v_view := mentat._pg19_edge_view_name(attr_ident);

    EXECUTE format(
        'CREATE OR REPLACE VIEW mentat.%I AS ' ||
        'SELECT (e * 100000 + v) AS id, e AS src, v AS dst, %L AS label ' ||
        'FROM mentat.current_ref WHERE store_id = 0 AND a = %s',
        v_view, attr_ident, v_entid
    );
    RETURN 'mentat.' || v_view;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_vertex_view(attr_ident TEXT)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_view TEXT;
    v_existed boolean;
BEGIN
    v_view := mentat._pg19_vertex_view_name(attr_ident);
    SELECT EXISTS (SELECT 1 FROM pg_views WHERE schemaname='mentat' AND viewname=v_view)
        INTO v_existed;
    EXECUTE format('DROP VIEW IF EXISTS mentat.%I', v_view);
    RETURN v_existed;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.drop_edge_view(attr_ident TEXT)
RETURNS boolean
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_view TEXT;
    v_existed boolean;
BEGIN
    v_view := mentat._pg19_edge_view_name(attr_ident);
    SELECT EXISTS (SELECT 1 FROM pg_views WHERE schemaname='mentat' AND viewname=v_view)
        INTO v_existed;
    EXECUTE format('DROP VIEW IF EXISTS mentat.%I', v_view);
    RETURN v_existed;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.create_property_graph_ddl(
    graph_name TEXT,
    vertex_attrs TEXT[],
    edge_attrs TEXT[]
)
RETURNS TEXT
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    -- Per-attribute clauses
    v_attr TEXT;
    v_vertex_clauses TEXT[] := ARRAY[]::TEXT[];
    v_edge_clauses TEXT[] := ARRAY[]::TEXT[];
    v_src_attr TEXT;
    v_dst_attr TEXT;
BEGIN
    -- DDL generation does not require SQL/PGQ to be available; the
    -- caller decides whether to EXECUTE the returned text on a
    -- PG19+ cluster. The detection helper is exposed separately as
    -- mentat.has_pg19_graph().

    FOREACH v_attr IN ARRAY vertex_attrs LOOP
        v_vertex_clauses := array_append(
            v_vertex_clauses,
            format('mentat.%I LABEL %I', mentat._pg19_vertex_view_name(v_attr),
                   regexp_replace(v_attr, '^:', ''))
        );
    END LOOP;

    FOREACH v_attr IN ARRAY edge_attrs LOOP
        -- For edges we use the first vertex_attr as src/dst label by
        -- default; users can override by hand-editing the DDL.
        v_src_attr := vertex_attrs[1];
        v_dst_attr := vertex_attrs[1];
        v_edge_clauses := array_append(
            v_edge_clauses,
            format('mentat.%I SOURCE mentat.%I DESTINATION mentat.%I LABEL %I',
                mentat._pg19_edge_view_name(v_attr),
                mentat._pg19_vertex_view_name(v_src_attr),
                mentat._pg19_vertex_view_name(v_dst_attr),
                regexp_replace(v_attr, '^:', ''))
        );
    END LOOP;

    RETURN format(
        E'CREATE PROPERTY GRAPH %I\n    VERTEX TABLES (\n        %s\n    )\n    EDGE TABLES (\n        %s\n    );',
        graph_name,
        array_to_string(v_vertex_clauses, E',\n        '),
        array_to_string(v_edge_clauses, E',\n        ')
    );
END;
$$;

-- sql/20_timescaledb_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_timescaledb()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'timescaledb');
$$;

CREATE OR REPLACE FUNCTION mentat.timescale_attach_transactions(
    chunk_time_interval INTERVAL DEFAULT INTERVAL '1 month'
)
RETURNS bigint
LANGUAGE plpgsql
AS $$
DECLARE
    v_hyper_id bigint;
    v_already boolean;
BEGIN
    IF NOT mentat.has_timescaledb() THEN
        RAISE EXCEPTION ':db.error/missing-extension TimescaleDB is not installed in this database. CREATE EXTENSION timescaledb;';
    END IF;

    -- Skip if already a hypertable.
    SELECT EXISTS (
        SELECT 1 FROM timescaledb_information.hypertables
        WHERE hypertable_schema = 'mentat' AND hypertable_name = 'transactions'
    ) INTO v_already;
    IF v_already THEN
        RAISE NOTICE 'mentat.transactions is already a hypertable; skipping.';
        SELECT id INTO v_hyper_id
            FROM _timescaledb_catalog.hypertable
            WHERE schema_name = 'mentat' AND table_name = 'transactions';
        RETURN v_hyper_id;
    END IF;

    -- create_hypertable returns a SETOF (hypertable_id, schema_name,
    -- table_name, created); call as `(create_hypertable(...)).hypertable_id`.
    v_hyper_id := mentat._extension_call('timescaledb', pg_catalog.format(
        '(%1$s.create_hypertable(%2$L, %1$s.by_range(%3$L, %4$L::INTERVAL), if_not_exists => true)).hypertable_id',
        mentat._extension_schema('timescaledb'), 'mentat.transactions', 'tx_instant', chunk_time_interval
    ));

    RETURN v_hyper_id;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.timescale_attach_instant_datoms(
    chunk_time_interval INTERVAL DEFAULT INTERVAL '1 month'
)
RETURNS bigint
LANGUAGE plpgsql
AS $$
DECLARE
    v_hyper_id bigint;
    v_already boolean;
BEGIN
    IF NOT mentat.has_timescaledb() THEN
        RAISE EXCEPTION ':db.error/missing-extension TimescaleDB is not installed.';
    END IF;
    SELECT EXISTS (
        SELECT 1 FROM timescaledb_information.hypertables
        WHERE hypertable_schema = 'mentat' AND hypertable_name = 'datoms_instant_new'
    ) INTO v_already;
    IF v_already THEN
        SELECT id INTO v_hyper_id
            FROM _timescaledb_catalog.hypertable
            WHERE schema_name = 'mentat' AND table_name = 'datoms_instant_new';
        RETURN v_hyper_id;
    END IF;
    v_hyper_id := mentat._extension_call('timescaledb', pg_catalog.format(
        '(%1$s.create_hypertable(%2$L, %1$s.by_range(%3$L, %4$L::INTERVAL), if_not_exists => true)).hypertable_id',
        mentat._extension_schema('timescaledb'), 'mentat.datoms_instant_new', 'v', chunk_time_interval
    ));
    RETURN v_hyper_id;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.timescale_set_transaction_retention(
    keep_for INTERVAL
)
RETURNS bigint
LANGUAGE plpgsql
AS $$
DECLARE
    v_job_id bigint;
BEGIN
    IF NOT mentat.has_timescaledb() THEN
        RAISE EXCEPTION ':db.error/missing-extension TimescaleDB is not installed.';
    END IF;
    v_job_id := mentat._extension_call('timescaledb', pg_catalog.format(
        '%s.add_retention_policy(%L, INTERVAL %L)',
        mentat._extension_schema('timescaledb'), 'mentat.transactions', keep_for
    ));
    RETURN v_job_id;
END;
$$;

-- sql/21_pg_partman_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_partman()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_partman');
$$;

CREATE OR REPLACE FUNCTION mentat.partman_set_transaction_retention(keep_for TEXT)
RETURNS void
LANGUAGE plpgsql
AS $$
DECLARE
    n BIGINT;
BEGIN
    IF NOT mentat.has_pg_partman() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_partman is not installed.';
    END IF;
    EXECUTE pg_catalog.format(
        'UPDATE %s.part_config SET retention = $1, retention_keep_table = false WHERE parent_table = %L',
        mentat._extension_schema('pg_partman'), 'mentat.transactions') USING keep_for;
    GET DIAGNOSTICS n = ROW_COUNT;
    IF n = 0 THEN
        RAISE EXCEPTION ':db.error/missing-config mentat.transactions is not registered with pg_partman. Run mentat.partman_attach_transactions first.';
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.partman_run_maintenance()
RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    IF NOT mentat.has_pg_partman() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_partman is not installed.';
    END IF;
    -- Limit to mentat-managed parents. The arguments are the parent table, p_analyze and
    -- p_jobmon (true is its default).
    EXECUTE pg_catalog.format(
        'SELECT %1$s.run_maintenance(pc.parent_table::pg_catalog.text, true, true) '
        'FROM %1$s.part_config pc WHERE pc.parent_table LIKE %2$L',
        mentat._extension_schema('pg_partman'), 'mentat.%');
END;
$$;

-- sql/22_pg_cron_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_cron()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_cron');
$$;

CREATE OR REPLACE FUNCTION mentat.cron_schedule(
    job_name TEXT,
    schedule TEXT,
    command TEXT
)
RETURNS bigint
LANGUAGE plpgsql
AS $$
DECLARE
    v_id bigint;
BEGIN
    IF NOT mentat.has_pg_cron() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_cron is not installed (or not in shared_preload_libraries). See docs/src/pg_cron.md.';
    END IF;
    -- cron.schedule(name, schedule, command) returns the job id.
    EXECUTE 'SELECT cron.schedule($1, $2, $3)' INTO v_id USING job_name, schedule, command;
    RETURN v_id;
END;
$$;

CREATE OR REPLACE FUNCTION mentat.cron_unschedule(job_name TEXT)
RETURNS boolean
LANGUAGE plpgsql
AS $$
DECLARE
    v_existed boolean;
BEGIN
    IF NOT mentat.has_pg_cron() THEN
        RAISE EXCEPTION ':db.error/missing-extension pg_cron is not installed.';
    END IF;
    EXECUTE 'SELECT cron.unschedule($1)' INTO v_existed USING job_name;
    RETURN v_existed;
END;
$$;

-- sql/23_operational_accessors.sql
CREATE OR REPLACE FUNCTION mentat.attribute_health()
RETURNS TABLE (
    attr_ident   TEXT,
    value_type   TEXT,
    backing_table TEXT,
    live_datoms  BIGINT,
    dead_pct     NUMERIC
)
LANGUAGE sql STABLE
AS $$
    WITH tbl AS (
        SELECT
            s.ident                                   AS attr_ident,
            s.value_type::pg_catalog.text                        AS value_type,
            'mentat.datoms_' || CASE s.value_type::pg_catalog.text
                WHEN 'string'  THEN 'text'
                WHEN 'boolean' THEN 'boolean'
                ELSE s.value_type::pg_catalog.text
            END || '_new'                             AS backing_table,
            s.entid                                   AS a
        FROM mentat.schema s
    ),
    deadstats AS (
        SELECT
            ('mentat.' || c.relname::pg_catalog.text) AS backing_table,
            n_live_tup, n_dead_tup,
            CASE WHEN (n_live_tup + n_dead_tup) > 0
                 THEN pg_catalog.round(100.0 * n_dead_tup::numeric / (n_live_tup + n_dead_tup)::numeric, 1)
                 ELSE 0 END                           AS dead_pct
        FROM pg_catalog.pg_stat_user_tables c
        WHERE c.schemaname = 'mentat' AND c.relname::pg_catalog.text LIKE 'datoms_%_new'
    )
    SELECT
        t.attr_ident,
        t.value_type,
        t.backing_table,
        (SELECT pg_catalog.count(*) FROM mentat.current_datoms WHERE a = t.a)::BIGINT AS live_datoms,
        COALESCE(d.dead_pct, 0) AS dead_pct
    FROM tbl t
    LEFT JOIN deadstats d ON d.backing_table = t.backing_table
    ORDER BY live_datoms DESC;
$$;

-- sql/25_entid_collision_repair.sql
CREATE OR REPLACE FUNCTION mentat.entid_collision_report(store BIGINT DEFAULT 0)
RETURNS TABLE (
    entid          BIGINT,
    non_tx_datoms  BIGINT,
    is_attribute   BOOLEAN,
    ref_incoming   BIGINT
)
LANGUAGE sql STABLE
AS $$
    WITH tx_entids AS (
        SELECT tx AS e FROM mentat.transactions
         WHERE tx <= GREATEST((SELECT last_value FROM mentat.partition_user_seq),
                              (SELECT last_value FROM mentat.partition_db_seq))
    ),
    non_tx AS (
        -- entids that carry a real (non-txInstant) datom as an entity
        SELECT d.e, pg_catalog.count(*) AS n
        FROM mentat.datoms d
        WHERE d.added AND d.a <> 50   -- 50 = :db/txInstant
        GROUP BY d.e
    )
    SELECT
        t.e AS entid,
        nt.n AS non_tx_datoms,
        EXISTS (SELECT 1 FROM mentat.datoms a WHERE a.a = t.e) AS is_attribute,
        (SELECT pg_catalog.count(*) FROM mentat.datoms r
          WHERE r.value_type_tag = 0 AND r.v_ref = t.e AND r.added) AS ref_incoming
    FROM tx_entids t
    JOIN non_tx nt ON nt.e = t.e
    ORDER BY t.e
$$;

CREATE OR REPLACE FUNCTION mentat.entid_collision_count(store BIGINT DEFAULT 0)
RETURNS BIGINT
LANGUAGE sql STABLE
AS $$
    SELECT pg_catalog.count(*) FROM mentat.entid_collision_report(store)
$$;

CREATE OR REPLACE FUNCTION mentat.repair_entid_collisions(
    dry_run BOOLEAN DEFAULT true,
    store   BIGINT  DEFAULT 0
)
RETURNS BIGINT
LANGUAGE plpgsql
AS $$
DECLARE
    rec        pg_catalog.record;
    new_e      BIGINT;
    remapped   BIGINT := 0;
    ty         pg_catalog.text;
    types      pg_catalog.text[] := ARRAY['ref','long','text','double','instant',
                               'keyword','uuid','bytes','boolean'];
BEGIN
    FOR rec IN SELECT entid FROM mentat.entid_collision_report(store) LOOP
        remapped := remapped + 1;
        IF dry_run THEN
            CONTINUE;
        END IF;

        -- Allocate a fresh id from the user partition for the NON-tx entity.
        new_e := pg_catalog.nextval('mentat.partition_user_seq');

        -- Rewrite `e` and `a` across all typed log tables, but ONLY the
        -- non-tx datoms (a <> 50); the txInstant datom (a = 50) belongs to the
        -- transaction and must keep e = old id.
        FOREACH ty IN ARRAY types LOOP
            EXECUTE pg_catalog.format(
                'UPDATE mentat.datoms_%s_new SET e = $1 WHERE store_id = $2 AND e = $3 AND a <> 50',
                ty) USING new_e, store, rec.entid;
            EXECUTE pg_catalog.format(
                'UPDATE mentat.datoms_%s_new SET a = $1 WHERE store_id = $2 AND a = $3',
                ty) USING new_e, store, rec.entid;
            EXECUTE pg_catalog.format(
                'UPDATE mentat.current_%s SET e = $1 WHERE store_id = $2 AND e = $3',
                ty) USING new_e, store, rec.entid;
            EXECUTE pg_catalog.format(
                'UPDATE mentat.current_%s SET a = $1 WHERE store_id = $2 AND a = $3',
                ty) USING new_e, store, rec.entid;
        END LOOP;

        -- Rewrite incoming ref values that point at the moved entity.
        UPDATE mentat.datoms_ref_new SET v = new_e
            WHERE store_id = store AND v = rec.entid AND added;
        UPDATE mentat.current_ref SET v = new_e
            WHERE store_id = store AND v = rec.entid;

        -- Keep the schema / idents catalogs in sync if the moved entity was an
        -- attribute (registered by entid).
        UPDATE mentat.schema SET entid = new_e WHERE entid = rec.entid;
        UPDATE mentat.idents  SET entid = new_e WHERE entid = rec.entid;
    END LOOP;

    RETURN remapped;
END;
$$;

-- sql/26_deprecated_names.sql
CREATE OR REPLACE FUNCTION public.mentat_transact(edn_tx TEXT)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF pg_catalog.current_setting('mentat.warned_transact', true) IS DISTINCT FROM 'on' THEN
        RAISE WARNING 'mentat_transact is deprecated since 1.9.0; use edn_t instead';
        PERFORM pg_catalog.set_config('mentat.warned_transact', 'on', false);
    END IF;
    RETURN @extschema@.edn_t(edn_tx);
END;
$$;

CREATE OR REPLACE FUNCTION public.mentat_query(query TEXT, inputs JSONB DEFAULT '{}'::JSONB)
RETURNS JSONB
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF pg_catalog.current_setting('mentat.warned_query', true) IS DISTINCT FROM 'on' THEN
        RAISE WARNING 'mentat_query is deprecated since 1.9.0; use edn_q instead';
        PERFORM pg_catalog.set_config('mentat.warned_query', 'on', false);
    END IF;
    RETURN @extschema@.edn_q(query, inputs);
END;
$$;

CREATE OR REPLACE FUNCTION public.mentat_pull(pattern TEXT, entity_id BIGINT)
RETURNS JSONB
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF pg_catalog.current_setting('mentat.warned_pull', true) IS DISTINCT FROM 'on' THEN
        RAISE WARNING 'mentat_pull is deprecated since 1.9.0; use edn_pull instead';
        PERFORM pg_catalog.set_config('mentat.warned_pull', 'on', false);
    END IF;
    RETURN @extschema@.edn_pull(pattern, entity_id);
END;
$$;

-- sql/27_auto_index.sql
CREATE OR REPLACE FUNCTION mentat._auto_index_scans(idx REGCLASS) RETURNS BIGINT
LANGUAGE sql STABLE AS $$
    SELECT pg_catalog.pg_stat_get_numscans(idx) + pg_catalog.pg_stat_get_xact_numscans(idx)
$$;

CREATE OR REPLACE FUNCTION mentat._auto_index_writes(tbl REGCLASS) RETURNS BIGINT
LANGUAGE sql STABLE AS $$
    SELECT pg_catalog.pg_stat_get_tuples_inserted(tbl) + pg_catalog.pg_stat_get_tuples_updated(tbl)
         + pg_catalog.pg_stat_get_tuples_deleted(tbl) + pg_catalog.pg_stat_get_xact_tuples_inserted(tbl)
         + pg_catalog.pg_stat_get_xact_tuples_updated(tbl) + pg_catalog.pg_stat_get_xact_tuples_deleted(tbl)
$$;

CREATE OR REPLACE FUNCTION mentat._tune_indexes(
    dry_run BOOLEAN, min_queries BIGINT, min_rows BIGINT, idle_window_s BIGINT)
RETURNS TABLE(action TEXT, index_name TEXT, table_name TEXT, reason TEXT)
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $fn$
#variable_conflict use_column
DECLARE
    ev RECORD;
    m RECORD;
    idx TEXT;
    n_rows BIGINT;
    n_scans BIGINT;
    n_writes BIGINT;
    share FLOAT8;
    why TEXT;
    idle INTERVAL := make_interval(secs => idle_window_s);
BEGIN
    -- Create: an attribute seen in >= min_queries range predicates of
    -- temporal (as-of / since / history) queries, with >= min_rows rows in
    -- its history table, gets (store_id, v, e, tx) WHERE a = <entid> AND
    -- added there. The shipped VAET index leads with v, not a, so without it
    -- such a range scans every value of the attribute (AEVT + Filter).
    -- Current-state reads are not candidates: the shipped AVET index
    -- (store_id, a, v, e) already serves their ranges.
    FOR ev IN
        SELECT e.* FROM mentat.index_evidence e
        WHERE e.hits >= min_queries
        ORDER BY e.hits DESC, e.store_id, e.attr, e.table_name
    LOOP
        idx := format('mentat_auto_%s_a%s', replace(ev.table_name, 'mentat.', ''), ev.attr);
        CONTINUE WHEN to_regclass('mentat.' || idx) IS NOT NULL;
        -- Bounded count: reads at most min_rows index entries.
        EXECUTE format('SELECT count(*) FROM (SELECT 1 FROM %s WHERE store_id = $1 AND a = $2 '
                       'LIMIT $3) s', ev.table_name)
           INTO n_rows USING ev.store_id, ev.attr, min_rows;
        CONTINUE WHEN n_rows < min_rows;
        -- An attribute holding most of its table gains nothing: the shipped
        -- VAET index (store_id, v, a, ...) is then already effectively
        -- per-attribute. Share from the planner's statistics for column a.
        SELECT u.f INTO share
          FROM pg_stats st,
               unnest(st.most_common_vals::TEXT::BIGINT[], st.most_common_freqs) AS u(v, f)
         WHERE st.schemaname = 'mentat' AND st.tablename = replace(ev.table_name, 'mentat.', '')
           AND st.attname = 'a' AND u.v = ev.attr;
        IF share >= 0.5 THEN
            action := 'skip'; index_name := idx; table_name := ev.table_name;
            reason := format('attribute %s is %s%% of %s: its VAET index already serves the range',
                             ev.attr, round(share::NUMERIC * 100), ev.table_name);
            RETURN NEXT;
            CONTINUE;
        END IF;
        why := format('%s temporal queries with a range predicate on attribute %s (store %s), '
                      '>= mentat.auto_index_min_queries = %s; >= %s rows in %s',
                      ev.hits, ev.attr, ev.store_id, min_queries, n_rows, ev.table_name);
        action := 'create'; index_name := idx; table_name := ev.table_name; reason := why;
        IF NOT dry_run THEN
            -- store_id is a bound parameter in the generated SQL, so it is a
            -- key column: only literals in the predicate, which a generic
            -- cached plan can still prove.
            EXECUTE format('CREATE INDEX %I ON %s (store_id, v, e, tx) WHERE a = %s AND added',
                           idx, ev.table_name, ev.attr);
            INSERT INTO mentat.managed_indexes
                (store_id, index_name, table_name, attr, kind, reason, writes_at_use)
            VALUES (ev.store_id, idx, ev.table_name, ev.attr, 'range', why,
                    mentat._auto_index_writes(ev.table_name::regclass));
            DELETE FROM mentat.index_evidence e
             WHERE e.store_id = ev.store_id AND e.attr = ev.attr AND e.table_name = ev.table_name;
            RAISE LOG 'mentat auto_index: created %: %', idx, why;
        END IF;
        RETURN NEXT;
    END LOOP;

    -- Drop: a managed index whose idx_scan has not grown for the idle window
    -- while its table took writes. The window also bounds the index's
    -- minimum age (hysteresis: nothing is dropped within it of creation).
    FOR m IN SELECT * FROM mentat.managed_indexes mi ORDER BY mi.index_name LOOP
        IF to_regclass('mentat.' || m.index_name) IS NULL THEN
            action := 'forget'; index_name := m.index_name; table_name := m.table_name;
            reason := 'index no longer exists';
            IF NOT dry_run THEN
                DELETE FROM mentat.managed_indexes mi WHERE mi.index_name = m.index_name;
            END IF;
            RETURN NEXT;
            CONTINUE;
        END IF;
        n_scans := mentat._auto_index_scans(('mentat.' || m.index_name)::regclass);
        n_writes := mentat._auto_index_writes(m.table_name::regclass);
        IF n_scans > m.last_scans THEN
            IF NOT dry_run THEN
                UPDATE mentat.managed_indexes mi
                   SET last_scans = n_scans, last_used = now(), writes_at_use = n_writes,
                       last_checked = now()
                 WHERE mi.index_name = m.index_name;
            END IF;
        ELSIF now() - m.last_used >= idle AND now() - m.created_at >= idle
              AND n_writes > m.writes_at_use THEN
            why := format('idx_scan unchanged at %s since %s (mentat.auto_index_idle_window = %s) '
                          'while %s took %s writes',
                          n_scans, m.last_used, idle, m.table_name, n_writes - m.writes_at_use);
            action := 'drop'; index_name := m.index_name; table_name := m.table_name; reason := why;
            IF NOT dry_run THEN
                EXECUTE format('DROP INDEX IF EXISTS mentat.%I', m.index_name);
                DELETE FROM mentat.managed_indexes mi WHERE mi.index_name = m.index_name;
                RAISE LOG 'mentat auto_index: dropped %: %', m.index_name, why;
            END IF;
            RETURN NEXT;
        ELSIF NOT dry_run THEN
            UPDATE mentat.managed_indexes mi SET last_checked = now()
             WHERE mi.index_name = m.index_name;
        END IF;
    END LOOP;
END
$fn$;

CREATE OR REPLACE FUNCTION mentat._auto_index_tick(
    stores BIGINT[], attrs BIGINT[], tables TEXT[], hits BIGINT[],
    tune BOOLEAN, min_queries BIGINT, min_rows BIGINT, idle_window_s BIGINT,
    lock_ms BIGINT)
RETURNS BOOLEAN
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $fn$
DECLARE
    r RECORD;
    old_lock_timeout TEXT := current_setting('lock_timeout');
BEGIN
    PERFORM set_config('lock_timeout', lock_ms || 'ms', true);
    BEGIN
        INSERT INTO mentat.index_evidence AS e (store_id, attr, table_name, hits)
        SELECT * FROM unnest(stores, attrs, tables, hits)
        ON CONFLICT (store_id, attr, table_name)
        DO UPDATE SET hits = e.hits + EXCLUDED.hits, last_seen = now();
    EXCEPTION WHEN OTHERS THEN
        PERFORM set_config('lock_timeout', old_lock_timeout, true);
        RAISE LOG 'mentat auto_index: evidence flush skipped (%: %)', SQLSTATE, SQLERRM;
        RETURN false;
    END;
    IF tune THEN
        BEGIN
            FOR r IN SELECT * FROM mentat._tune_indexes(false, min_queries, min_rows, idle_window_s)
            LOOP END LOOP;
        EXCEPTION WHEN OTHERS THEN
            RAISE LOG 'mentat auto_index: tuning skipped (%: %)', SQLSTATE, SQLERRM;
        END;
    END IF;
    PERFORM set_config('lock_timeout', old_lock_timeout, true);
    RETURN true;
END
$fn$;

-- sql/28_pg_fts_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_fts()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_fts');
$$;

CREATE OR REPLACE FUNCTION mentat.create_fts_index(
    attr_ident TEXT,
    regconfig  TEXT DEFAULT 'english'
)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE
    attr_entid BIGINT;
    attr_type  pg_catalog.text;
    idx_name   pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_fts() THEN
        RAISE EXCEPTION USING
            ERRCODE = 'feature_not_supported',
            MESSAGE = ':db.error/missing-extension pg_fts is not installed in this database. ' ||
                      'pg_fts is an OPTIONAL BM25 full-text index for pg_mentat (PostgreSQL 17+). ' ||
                      'To enable: install pg_fts per https://codeberg.org/gregburd/pg_fts, then ' ||
                      'run CREATE EXTENSION pg_fts; before retrying. Without it, :db/fulltext ' ||
                      'still works via the built-in tsvector/GIN path.';
    END IF;

    SELECT s.entid, s.value_type::pg_catalog.text
      INTO attr_entid, attr_type
      FROM mentat.schema s
     WHERE s.ident = attr_ident;

    IF attr_entid IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'undefined_object',
            MESSAGE = ':db.error/attribute-not-found Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' is not defined in mentat.schema. Define it first with ' ||
                      ':db/valueType :db.type/string.';
    END IF;

    IF attr_type <> 'string' THEN
        RAISE EXCEPTION USING
            ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/wrong-type-for-fts-index Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' has value type ''' || attr_type || ''' but pg_fts indexes only ' ||
                      ':db.type/string.';
    END IF;

    idx_name := 'mentat_fts_' || attr_entid::pg_catalog.text;
    EXECUTE pg_catalog.format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.current_text ' ||
        'USING fts (%s.to_ftsdoc(%L::pg_catalog.regconfig, v)) WHERE a = %s AND store_id = 0',
        idx_name, mentat._extension_schema('pg_fts'), regconfig, attr_entid
    );
    RETURN idx_name;
END;
$$;

-- sql/29_pg_turbovec_helpers.sql
CREATE OR REPLACE FUNCTION mentat.has_pg_turbovec()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_turbovec');
$$;

CREATE OR REPLACE FUNCTION mentat.attach_turbovec_attribute(attr_ident TEXT, dim INT)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE v_entid BIGINT; v_table pg_catalog.text;
BEGIN
    IF NOT mentat.has_pg_turbovec() THEN
        RAISE EXCEPTION USING ERRCODE = 'feature_not_supported',
            MESSAGE = ':db.error/missing-extension pg_turbovec is not installed in this database. ' ||
                      'pg_turbovec is an OPTIONAL vector-similarity index for pg_mentat. To enable: ' ||
                      'install it per https://codeberg.org/gregburd/pg_turbovec, then run ' ||
                      'CREATE EXTENSION pg_turbovec; before retrying. (pgvector is an alternative; ' ||
                      'see mentat.attach_vector_attribute.)';
    END IF;
    SELECT entid INTO v_entid FROM mentat.schema WHERE ident = attr_ident;
    IF v_entid IS NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'undefined_object',
            MESSAGE = ':db.error/attribute-not-found Attribute ' || pg_catalog.quote_literal(attr_ident) ||
                      ' is not registered in mentat.schema.';
    END IF;
    IF dim <= 0 OR dim > 16000 THEN
        RAISE EXCEPTION USING ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/fn-arg vector dimensionality must be in (0, 16000], got ' || dim::pg_catalog.text || '.';
    END IF;
    v_table := 'attr_' || v_entid::pg_catalog.text || '_tvec';
    EXECUTE pg_catalog.format(
        'CREATE TABLE IF NOT EXISTS mentat.%I (e BIGINT PRIMARY KEY, ' ||
        'v turbovec.vector NOT NULL CHECK (turbovec.vector_dims(v) = %s))',
        v_table, dim);
    RETURN 'mentat.' || v_table;
END;
$$;

-- sql/30_store_layout.sql
CREATE OR REPLACE FUNCTION mentat._store_datoms_view_insert()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $fn$
DECLARE
    ty pg_catalog.text;
    col pg_catalog.text;
BEGIN
    IF NEW.tx IS NULL OR NEW.added IS NULL THEN
        RAISE EXCEPTION '%.datoms INSERT requires tx and added to be non-NULL', TG_TABLE_SCHEMA;
    END IF;
    SELECT m.ty, m.col INTO ty, col
      FROM (VALUES (0, 'ref', 'v_ref'), (1, 'boolean', 'v_bool'), (2, 'long', 'v_long'),
                   (3, 'double', 'v_double'), (4, 'instant', 'v_instant'), (7, 'text', 'v_text'),
                   (8, 'keyword', 'v_keyword'), (10, 'uuid', 'v_uuid'), (11, 'bytes', 'v_bytes'))
           AS m(tag, ty, col)
     WHERE m.tag = NEW.value_type_tag;
    IF ty IS NULL THEN
        RAISE EXCEPTION '%.datoms INSERT: unknown value_type_tag %', TG_TABLE_SCHEMA, NEW.value_type_tag;
    END IF;
    EXECUTE pg_catalog.format('INSERT INTO %I.datoms_%s_new (e, a, v, tx, added) VALUES ($1, $2, ($3).%I, $4, $5) '
                   'ON CONFLICT DO NOTHING', TG_TABLE_SCHEMA, ty, col)
        USING NEW.e, NEW.a, NEW, NEW.tx, NEW.added;
    RETURN NEW;
END;
$fn$;

CREATE OR REPLACE FUNCTION mentat._store_datoms_view_delete()
RETURNS TRIGGER
LANGUAGE plpgsql
AS $fn$
DECLARE
    ty pg_catalog.text;
BEGIN
    SELECT m.ty INTO ty
      FROM (VALUES (0, 'ref'), (1, 'boolean'), (2, 'long'), (3, 'double'), (4, 'instant'),
                   (7, 'text'), (8, 'keyword'), (10, 'uuid'), (11, 'bytes')) AS m(tag, ty)
     WHERE m.tag = OLD.value_type_tag;
    IF ty IS NOT NULL THEN
        EXECUTE pg_catalog.format('DELETE FROM %I.datoms_%s_new WHERE e = $1 AND a = $2 AND tx = $3',
                       TG_TABLE_SCHEMA, ty)
            USING OLD.e, OLD.a, OLD.tx;
    END IF;
    RETURN OLD;
END;
$fn$;

-- sql/31_speculative_exec.sql
CREATE OR REPLACE FUNCTION mentat._speculative_exec(p_schema TEXT, p_edn TEXT)
RETURNS TEXT
LANGUAGE plpgsql
AS $fn$
DECLARE
    _result pg_catalog.text;
BEGIN
    IF p_schema = 'mentat' THEN
        _result := @extschema@.edn_t(p_edn);
    ELSE
        -- p_schema is mentat_<store>
        _result := @extschema@.t(pg_catalog.substr(p_schema, 8), p_edn);
    END IF;
    -- Roll the subtransaction back, carrying the report out.
    RAISE EXCEPTION 'SPECULATIVE_OK:%', _result;
EXCEPTION
    WHEN OTHERS THEN
        IF SQLERRM LIKE 'SPECULATIVE_OK:%' THEN
            RETURN pg_catalog.substr(SQLERRM, 16);
        END IF;
        RAISE;
END;
$fn$;

-- sql/33_pg_gaps_helpers.sql
CREATE OR REPLACE FUNCTION mentat.create_gaps_view(
    view_name TEXT,
    attrs     TEXT[],
    store     TEXT DEFAULT 'default',
    entities  TEXT DEFAULT NULL
)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE
AS $$
DECLARE
    -- Where an unqualified view_name goes: the caller's first schema, read
    -- before this function pins search_path below.
    v_target  pg_catalog.text := pg_catalog.current_schema();
    v_path    pg_catalog.text := pg_catalog.current_setting('search_path');
    v_view    pg_catalog.text;
    v_schema  pg_catalog.text;
    v_store   BIGINT;
    v_attr    pg_catalog.text;
    v_entid   BIGINT;
    v_type    pg_catalog.text;
    v_card    pg_catalog.text;
    v_col     pg_catalog.text;
    v_cols    pg_catalog.text[] := '{}';
    v_select  pg_catalog.text := '';
    v_pop     pg_catalog.text := '';
    v_expr    pg_catalog.text;
    v_sql     pg_catalog.text;
    v_i       INT;
BEGIN
    -- From here on names resolve in pg_catalog only, as in the other helpers;
    -- the caller's path is restored before returning, and on error the
    -- transaction (or subtransaction) that set it is rolled back. (A
    -- function-level SET would hide the caller's path, which v_target needs.)
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    -- security_invoker views are PostgreSQL 15+. Without it the view would
    -- read the store's tables as its owner, bypassing the caller's privileges
    -- and row-level security, so refuse rather than degrade.
    IF current_setting('server_version_num')::int < 150000 THEN
        RAISE EXCEPTION USING ERRCODE = 'feature_not_supported',
            MESSAGE = ':db.error/unsupported mentat.create_gaps_view needs PostgreSQL 15 or ' ||
                      'later (security_invoker views); this server is ' ||
                      current_setting('server_version') || '. pg_gaps itself needs 17+.';
    END IF;
    IF view_name IS NULL
       OR view_name !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
        RAISE EXCEPTION USING ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/fn-arg Invalid view name: ' || coalesce(view_name, 'NULL') ||
                      '. Use letters, digits and underscores, optionally schema-qualified.';
    END IF;
    IF view_name LIKE '%.%' THEN
        v_view := format('%I.%I', split_part(view_name, '.', 1), split_part(view_name, '.', 2));
    ELSIF v_target IS NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'invalid_schema_name',
            MESSAGE = ':db.error/fn-arg No schema on the search_path to create view ' ||
                      view_name || ' in. Schema-qualify the name.';
    ELSE
        v_view := format('%I.%I', v_target, view_name);
    END IF;
    IF coalesce(array_length(attrs, 1), 0) = 0 THEN
        RAISE EXCEPTION USING ERRCODE = 'invalid_parameter_value',
            MESSAGE = ':db.error/fn-arg mentat.create_gaps_view needs at least one attribute.';
    END IF;

    SELECT s.schema_name, s.store_id INTO v_schema, v_store
      FROM mentat.stores s WHERE s.store_name = store;
    IF v_schema IS NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'undefined_object',
            MESSAGE = ':db.error/store-not-found Store ' || quote_literal(store) ||
                      ' does not exist. Create it with mentat.create_store first.';
    END IF;

    FOR v_i IN 1 .. array_length(attrs, 1) LOOP
        v_attr := attrs[v_i];
        EXECUTE format(
            'SELECT s.entid, s.value_type::text, s.cardinality::text FROM %I.schema s WHERE s.ident = $1',
            v_schema)
          INTO v_entid, v_type, v_card USING v_attr;
        IF v_entid IS NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'undefined_object',
                MESSAGE = ':db.error/attribute-not-found Attribute ' || quote_literal(v_attr) ||
                          ' is not defined in store ' || quote_literal(store) || '.';
        END IF;
        IF v_card <> 'one' THEN
            RAISE EXCEPTION USING ERRCODE = 'invalid_parameter_value',
                MESSAGE = ':db.error/fn-arg ' || v_attr || ' is cardinality many. A pg_gaps ' ||
                          'attribute has one value per entity, so it must be cardinality one.';
        END IF;
        IF v_type NOT IN ('ref', 'keyword', 'boolean', 'long', 'string') THEN
            RAISE EXCEPTION USING ERRCODE = 'invalid_parameter_value',
                MESSAGE = ':db.error/fn-arg ' || v_attr || ' is :db.type/' || v_type ||
                          '. pg_gaps models discrete values: use a ref (enum), keyword, ' ||
                          'boolean, long or string attribute.';
        END IF;
        v_col := mentat.gaps_column(v_attr);
        IF octet_length(v_col) > 63 THEN
            RAISE EXCEPTION USING ERRCODE = 'name_too_long',
                MESSAGE = ':db.error/fn-arg ' || v_attr || ' gives column name ' || v_col ||
                          ', longer than PostgreSQL''s 63-byte limit. Use a shorter ident.';
        END IF;
        IF v_col = 'e' OR v_col = ANY (v_cols) THEN
            RAISE EXCEPTION USING ERRCODE = 'duplicate_column',
                MESSAGE = ':db.error/fn-arg ' || v_attr || ' maps to column ' || v_col ||
                          ', which another attribute of this view (or the entity column e) ' ||
                          'already uses.';
        END IF;
        v_cols := v_cols || v_col;

        -- The current value of this attribute for entity p.e, as text in the
        -- spelling pg_gaps domains use.
        v_expr := CASE v_type
            WHEN 'ref' THEN format(
                '(SELECT coalesce((SELECT i.ident FROM %1$I.idents i WHERE i.entid = c.v '
                'ORDER BY i.ident LIMIT 1), c.v::text) FROM %1$I.current_ref c '
                'WHERE c.store_id = %2$s AND c.e = p.e AND c.a = %3$s)', v_schema, v_store, v_entid)
            WHEN 'keyword' THEN format(
                '(SELECT '':'' || c.v FROM %1$I.current_keyword c '
                'WHERE c.store_id = %2$s AND c.e = p.e AND c.a = %3$s)', v_schema, v_store, v_entid)
            WHEN 'boolean' THEN format(
                '(SELECT c.v::text FROM %1$I.current_boolean c '
                'WHERE c.store_id = %2$s AND c.e = p.e AND c.a = %3$s)', v_schema, v_store, v_entid)
            WHEN 'long' THEN format(
                '(SELECT c.v::text FROM %1$I.current_long c '
                'WHERE c.store_id = %2$s AND c.e = p.e AND c.a = %3$s)', v_schema, v_store, v_entid)
            ELSE format(
                '(SELECT c.v FROM %1$I.current_text c '
                'WHERE c.store_id = %2$s AND c.e = p.e AND c.a = %3$s)', v_schema, v_store, v_entid)
        END;
        v_select := v_select || format(', %s AS %I', v_expr, v_col);

        IF entities IS NULL THEN
            IF v_pop <> '' THEN
                v_pop := v_pop || ' UNION ';
            END IF;
            v_pop := v_pop || format(
                'SELECT c.e FROM %I.%I c WHERE c.store_id = %s AND c.a = %s',
                v_schema,
                CASE v_type WHEN 'string' THEN 'current_text' ELSE 'current_' || v_type END,
                v_store, v_entid);
        END IF;
    END LOOP;

    IF entities IS NOT NULL THEN
        EXECUTE format(
            'SELECT s.entid, s.value_type::text FROM %I.schema s WHERE s.ident = $1', v_schema)
          INTO v_entid, v_type USING entities;
        IF v_entid IS NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'undefined_object',
                MESSAGE = ':db.error/attribute-not-found Attribute ' || quote_literal(entities) ||
                          ' (the entities argument) is not defined in store ' ||
                          quote_literal(store) || '.';
        END IF;
        v_pop := format(
            'SELECT DISTINCT c.e FROM %I.%I c WHERE c.store_id = %s AND c.a = %s',
            v_schema,
            CASE v_type WHEN 'string' THEN 'current_text' ELSE 'current_' || v_type END,
            v_store, v_entid);
    END IF;

    v_sql := format(
        'CREATE OR REPLACE VIEW %s WITH (security_invoker = true) AS SELECT p.e%s FROM (%s) p',
        v_view, v_select, v_pop);
    EXECUTE v_sql;

    EXECUTE format('COMMENT ON VIEW %s IS %L', v_view,
        'pg_mentat gaps view of store ' || store || ': one row per entity (column e), ' ||
        'one column per attribute; NULL is a missing value. See mentat.create_gaps_view.');
    FOR v_i IN 1 .. array_length(attrs, 1) LOOP
        EXECUTE format('COMMENT ON COLUMN %s.%I IS %L', v_view, v_cols[v_i], attrs[v_i]);
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', v_path, true);
    RETURN v_view;
END;
$$;

-- src/lib.rs
    CREATE OR REPLACE FUNCTION mentat.fulltext_update_trigger() RETURNS trigger AS $$
    BEGIN
        NEW.search_vector := pg_catalog.to_tsvector('english', NEW.text_value);
        RETURN NEW;
    END; $$ LANGUAGE plpgsql;

    CREATE OR REPLACE FUNCTION mentat.allocate_entid(partition_name TEXT)
    RETURNS BIGINT AS $$
    BEGIN
        CASE partition_name
            WHEN 'db.part/db' THEN RETURN pg_catalog.nextval('mentat.partition_db_seq');
            WHEN 'db.part/user' THEN RETURN pg_catalog.nextval('mentat.partition_user_seq');
            WHEN 'db.part/tx' THEN RETURN pg_catalog.nextval('mentat.partition_tx_seq');
            ELSE RAISE EXCEPTION 'Partition % not found', partition_name;
        END CASE;
    END; $$ LANGUAGE plpgsql;

    CREATE OR REPLACE FUNCTION mentat.create_datalog_view(
        view_name TEXT,
        datalog TEXT,
        inputs JSONB DEFAULT '{}'::pg_catalog.jsonb
    )
    RETURNS TEXT AS $$
    DECLARE
        query_info pg_catalog.jsonb;
        columns pg_catalog.jsonb;
        col_count INTEGER;
        col_defs pg_catalog.text;
        view_sql pg_catalog.text;
        safe_view_name pg_catalog.text;
        i INTEGER;
        col_name pg_catalog.text;
    BEGIN
        -- Validate the Datalog query by generating SQL (checks for parse errors)
        query_info := @extschema@.mentat_query_sql(datalog, inputs);
        columns := query_info->'columns'::pg_catalog.text;
        col_count := pg_catalog.jsonb_array_length(columns);

        IF col_count = 0 THEN
            RAISE EXCEPTION 'Datalog query has no :find columns';
        END IF;

        IF col_count > 8 THEN
            RAISE EXCEPTION 'Datalog queries with more than 8 columns are not supported for VIEWs. This query has % columns.', col_count;
        END IF;

        -- Sanitize the view name: only allow valid SQL identifiers
        IF view_name !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
            RAISE EXCEPTION 'Invalid view name: %. Use only alphanumeric characters and underscores.', view_name;
        END IF;
        safe_view_name := view_name;

        -- Build column selections from mentat_query_view() output
        col_defs := '';
        FOR i IN 0..col_count - 1 LOOP
            col_name := columns->>i;
            IF i > 0 THEN
                col_defs := col_defs || ', ';
            END IF;
            col_defs := col_defs || pg_catalog.format('col%s AS %I', i + 1, col_name);
        END LOOP;

        view_sql := pg_catalog.format(
            'CREATE OR REPLACE VIEW %s AS SELECT %s FROM @extschema@.mentat_query_view(%L::pg_catalog.text, %L::pg_catalog.jsonb)',
            safe_view_name,
            col_defs,
            datalog,
            inputs::pg_catalog.text
        );

        EXECUTE view_sql;

        RETURN pg_catalog.format('VIEW %s created with %s columns: %s',
            safe_view_name,
            col_count,
            pg_catalog.array_to_string(ARRAY(SELECT pg_catalog.jsonb_array_elements_text(columns)), ', ')
        );
    END;
    $$ LANGUAGE plpgsql;

    CREATE OR REPLACE FUNCTION mentat.create_datalog_materialized_view(
        view_name TEXT,
        datalog TEXT,
        inputs JSONB DEFAULT '{}'::pg_catalog.jsonb
    )
    RETURNS TEXT AS $$
    DECLARE
        query_info pg_catalog.jsonb;
        columns pg_catalog.jsonb;
        col_count INTEGER;
        col_defs pg_catalog.text;
        view_sql pg_catalog.text;
        safe_view_name pg_catalog.text;
        i INTEGER;
        col_name pg_catalog.text;
    BEGIN
        query_info := @extschema@.mentat_query_sql(datalog, inputs);
        columns := query_info->'columns'::pg_catalog.text;
        col_count := pg_catalog.jsonb_array_length(columns);

        IF col_count = 0 THEN
            RAISE EXCEPTION 'Datalog query has no :find columns';
        END IF;

        IF col_count > 8 THEN
            RAISE EXCEPTION 'Datalog queries with more than 8 columns are not supported for materialized VIEWs. This query has % columns.', col_count;
        END IF;

        IF view_name !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
            RAISE EXCEPTION 'Invalid view name: %. Use only alphanumeric characters and underscores.', view_name;
        END IF;
        safe_view_name := view_name;

        col_defs := '';
        FOR i IN 0..col_count - 1 LOOP
            col_name := columns->>i;
            IF i > 0 THEN
                col_defs := col_defs || ', ';
            END IF;
            col_defs := col_defs || pg_catalog.format('col%s AS %I', i + 1, col_name);
        END LOOP;

        view_sql := pg_catalog.format(
            'CREATE MATERIALIZED VIEW %s AS SELECT %s FROM @extschema@.mentat_query_view(%L::pg_catalog.text, %L::pg_catalog.jsonb)',
            safe_view_name,
            col_defs,
            datalog,
            inputs::pg_catalog.text
        );

        EXECUTE view_sql;

        RETURN pg_catalog.format('MATERIALIZED VIEW %s created with %s columns: %s',
            safe_view_name,
            col_count,
            pg_catalog.array_to_string(ARRAY(SELECT pg_catalog.jsonb_array_elements_text(columns)), ', ')
        );
    END;
    $$ LANGUAGE plpgsql;

    CREATE OR REPLACE FUNCTION mentat.drop_datalog_view(
        view_name TEXT,
        cascade BOOLEAN DEFAULT FALSE,
        materialized BOOLEAN DEFAULT FALSE
    )
    RETURNS TEXT AS $$
    DECLARE
        drop_sql pg_catalog.text;
        safe_view_name pg_catalog.text;
    BEGIN
        IF view_name !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
            RAISE EXCEPTION 'Invalid view name: %. Use only alphanumeric characters and underscores.', view_name;
        END IF;
        safe_view_name := view_name;

        IF materialized THEN
            drop_sql := pg_catalog.format('DROP MATERIALIZED VIEW IF EXISTS %s', safe_view_name);
        ELSE
            drop_sql := pg_catalog.format('DROP VIEW IF EXISTS %s', safe_view_name);
        END IF;

        IF cascade THEN
            drop_sql := drop_sql || ' CASCADE';
        END IF;

        EXECUTE drop_sql;

        IF materialized THEN
            RETURN pg_catalog.format('MATERIALIZED VIEW %s dropped', safe_view_name);
        ELSE
            RETURN pg_catalog.format('VIEW %s dropped', safe_view_name);
        END IF;
    END;
    $$ LANGUAGE plpgsql;

    CREATE OR REPLACE FUNCTION mentat.refresh_datalog_view(
        view_name TEXT,
        p_concurrently BOOLEAN DEFAULT FALSE
    )
    RETURNS TEXT AS $$
    DECLARE
        refresh_sql pg_catalog.text;
        safe_view_name pg_catalog.text;
    BEGIN
        IF view_name !~ '^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)?$' THEN
            RAISE EXCEPTION 'Invalid view name: %. Use only alphanumeric characters and underscores.', view_name;
        END IF;
        safe_view_name := view_name;

        IF p_concurrently THEN
            refresh_sql := pg_catalog.format('REFRESH MATERIALIZED VIEW CONCURRENTLY %s', safe_view_name);
        ELSE
            refresh_sql := pg_catalog.format('REFRESH MATERIALIZED VIEW %s', safe_view_name);
        END IF;

        EXECUTE refresh_sql;

        RETURN pg_catalog.format('MATERIALIZED VIEW %s refreshed', safe_view_name);
    END;
    $$ LANGUAGE plpgsql;
-- === sweep: end of functions ===

-- === sweep: existing stores ===
-- Each named store has 20 views and 5 functions of its own.  The functions call PostgreSQL's
-- by name each time they run, so all get their definition of 1.23.0.  A view is replaced if it
-- holds something that isn't PostgreSQL's or an extension's.  CREATE OR REPLACE keeps the
-- owner, the privileges and the views that somebody built on it.  A function also keeps what
-- its owner set with ALTER FUNCTION.  In an extension's script it refuses an object that isn't
-- the extension's (CVE-2022-2625), so each is one while it is replaced.
--
-- What can't be replaced, because its owner changed its columns or its result, stays as it is,
-- and a WARNING names it.
DO $stores$
DECLARE
    st RECORD;
    obj RECORD;
    idx RECORD;
    oid_ OID;
    ident TEXT;
    member NAME;
    foreign_ JSONB := (SELECT pg_catalog.jsonb_object_agg(rel, uses) FROM mentat._upgrade_foreign());
    found_ TEXT;
    old_def TEXT;
    old_tag TEXT;
    new_def TEXT;
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    FOR st IN
        SELECT s.store_name, n.oid AS ns, n.nspname
          FROM mentat.stores s
          JOIN pg_namespace n ON n.nspname = s.schema_name
         WHERE s.schema_name = 'mentat_' || s.store_name
           AND s.store_name ~ '^[A-Za-z_][A-Za-z0-9_]*$'
           AND pg_catalog.length(s.store_name) <= 56
           AND pg_catalog.lower(s.store_name) NOT IN ('default', 'information_schema')
           AND pg_catalog.lower(s.store_name) NOT LIKE 'pg\_%'
           -- Not a store that the upgrade to 1.18.0 couldn't convert.
           AND EXISTS (SELECT 1 FROM pg_class c WHERE c.relnamespace = n.oid AND c.relname = 'current_text')
         ORDER BY s.store_id
    LOOP
        FOR obj IN SELECT * FROM mentat._store_virtual_tables(st.store_name) LOOP
            found_ := NULL;
            IF obj.kind = 'VIEW' THEN
                oid_ := (SELECT c.oid FROM pg_class c
                          WHERE c.relnamespace = st.ns AND c.relname = obj.name AND c.relkind = 'v');
                found_ := foreign_ ->> oid_::text;
                CONTINUE WHEN found_ IS NULL;
                ident := pg_catalog.format('%I.%I', st.nspname, obj.name);
            ELSE
                oid_ := (SELECT p.oid FROM pg_proc p WHERE p.prokind = 'f' AND p.oid = pg_catalog.to_regprocedure(
                             pg_catalog.format('%I.%I(%s)', st.nspname, obj.name, obj.args)));
                CONTINUE WHEN oid_ IS NULL;
                ident := oid_::regprocedure::TEXT;
                -- All but the body, which comes last between two equal tags.  Not found by what
                -- it says: the owner can have put the same text in front of it.
                SELECT pg_catalog.left(def, pg_catalog.length(def) - pg_catalog.length(tag) - pg_catalog.length(p.prosrc)),
                       tag INTO old_def, old_tag
                  FROM pg_proc p
                  JOIN pg_language l ON l.oid = p.prolang AND l.lanname = 'plpgsql',
                       pg_catalog.pg_get_functiondef(p.oid) AS def,
                       pg_catalog.substring(def, '\$functionx*\$\n$') AS tag
                 WHERE p.oid = oid_;
            END IF;
            member := (SELECT e.extname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
                        WHERE d.objid = oid_ AND d.deptype = 'e' AND d.refclassid = 'pg_extension'::regclass
                          AND d.classid = CASE obj.kind WHEN 'VIEW' THEN 'pg_class' ELSE 'pg_proc' END::regclass);
            IF member <> 'pg_mentat' THEN
                RAISE WARNING 'pg_mentat upgrade: % % of store "%" not replaced: it belongs to extension %.',
                    pg_catalog.lower(obj.kind), ident, st.store_name, member;
                CONTINUE;
            END IF;
            BEGIN
                IF member IS NULL THEN
                    EXECUTE pg_catalog.format('ALTER EXTENSION pg_mentat ADD %s %s', obj.kind, ident);
                END IF;
                EXECUTE obj.sql;
                IF obj.kind = 'FUNCTION' THEN
                    -- The old definition with the new body, if that differs from what there is now.
                    SELECT old_def || p.prosrc || old_tag, pg_catalog.pg_get_functiondef(p.oid)
                      INTO old_def, new_def FROM pg_proc p WHERE p.oid = oid_;
                    IF old_def <> new_def THEN
                        EXECUTE old_def;
                    END IF;
                END IF;
                IF member IS NULL THEN
                    EXECUTE pg_catalog.format('ALTER EXTENSION pg_mentat DROP %s %s', obj.kind, ident);
                END IF;
                IF found_ IS NOT NULL THEN
                    RAISE WARNING 'pg_mentat upgrade: view % used %, which is neither PostgreSQL''s nor pg_mentat''s. It doesn''t any more.',
                        ident, found_ USING HINT = 'Find out who made that, and when: whoever read the view ran it.';
                END IF;
            EXCEPTION WHEN invalid_table_definition OR invalid_function_definition THEN
                RAISE WARNING 'pg_mentat upgrade: % % of store "%" not replaced (%: %). %',
                    pg_catalog.lower(obj.kind), ident, st.store_name, SQLSTATE, SQLERRM,
                    CASE WHEN found_ IS NULL THEN 'It calls functions by name only: put "SET search_path = pg_catalog, pg_temp" on it.'
                         ELSE 'It uses ' || found_ || ', which is neither PostgreSQL''s nor pg_mentat''s.' END;
            END;
        END LOOP;
    END LOOP;

    -- The full-text index that every store has on its log is made again if it holds such a
    -- function.  Others are only named: somebody made them.
    FOR idx IN
        SELECT i.indexrelid::regclass::text AS name, c.relname, i.indrelid::regclass AS tab, f.uses AS found_
          FROM mentat._upgrade_foreign() f
          JOIN pg_index i ON i.indexrelid = f.rel
          JOIN pg_class c ON c.oid = f.rel
         ORDER BY 1
    LOOP
        IF idx.relname = 'idx_datoms_text_new_fts'
           AND (SELECT pg_catalog.count(*) FROM pg_attribute a
                 WHERE a.attrelid = idx.tab AND NOT a.attisdropped
                   AND (a.attname, a.atttypid) IN (('v', 'text'::regtype), ('added', 'boolean'::regtype))) = 2 THEN
            EXECUTE pg_catalog.format('DROP INDEX %s', idx.name);
            EXECUTE pg_catalog.format('CREATE INDEX %I ON %s USING gin (pg_catalog.to_tsvector(''english''::pg_catalog.regconfig, v)) '
                                      'WHERE added', idx.relname, idx.tab);
            RAISE WARNING 'pg_mentat upgrade: index % used %, which is neither PostgreSQL''s nor pg_mentat''s. It doesn''t any more.',
                idx.name, idx.found_ USING HINT = 'Find out who made that, and when: whoever wrote a text to the store ran it.';
        ELSE
            RAISE WARNING 'pg_mentat upgrade: index % uses %, which is neither PostgreSQL''s nor an extension''s.',
                idx.name, idx.found_ USING HINT = 'Whoever writes to the table runs it. If you don''t know it, drop the index and make it again.';
        END IF;
    END LOOP;
    FOR idx IN
        SELECT f.rel::regclass::text AS name, f.uses AS found_ FROM mentat._upgrade_foreign() f
         WHERE f.rel IN ('mentat.index_health'::regclass, 'mentat.table_health'::regclass, 'mentat.store_overview'::regclass)
    LOOP
        RAISE WARNING 'pg_mentat upgrade: view % used %, which is neither PostgreSQL''s nor pg_mentat''s. It doesn''t any more.',
            idx.name, idx.found_ USING HINT = 'Find out who made that, and when: whoever read the view ran it.';
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$stores$;

DROP FUNCTION mentat._upgrade_foreign();

-- sql/monitoring_views.sql
-- mentat.index_health: Per-index statistics including bloat estimates
CREATE OR REPLACE VIEW mentat.index_health AS
SELECT
    i.schemaname::pg_catalog.text || '.' || i.relname::pg_catalog.text AS table_name,
    i.indexrelname AS index_name,
    pg_catalog.pg_size_pretty(pg_catalog.pg_relation_size(i.indexrelid)) AS index_size,
    pg_catalog.pg_size_pretty(pg_catalog.pg_relation_size(i.relid)) AS table_size,
    i.idx_scan AS index_scans,
    i.idx_tup_fetch AS rows_fetched,
    t.n_dead_tup AS dead_tuples,
    t.n_live_tup AS live_tuples,
    CASE
        WHEN t.n_live_tup + t.n_dead_tup > 0 THEN
            pg_catalog.round(
                (t.n_dead_tup::NUMERIC / (t.n_live_tup + t.n_dead_tup)::NUMERIC) * 100::NUMERIC,
                1
            )
        ELSE 0
    END AS bloat_estimate_pct,
    t.last_vacuum,
    t.last_autovacuum,
    t.last_analyze,
    t.last_autoanalyze
FROM pg_catalog.pg_stat_user_indexes i
JOIN pg_catalog.pg_stat_user_tables t ON t.relid = i.relid
WHERE i.schemaname = 'mentat'
ORDER BY pg_catalog.pg_relation_size(i.indexrelid) DESC;

-- mentat.table_health: Per-table statistics and maintenance status
CREATE OR REPLACE VIEW mentat.table_health AS
SELECT
    schemaname::pg_catalog.text || '.' || relname::pg_catalog.text AS table_name,
    n_live_tup AS live_tuples,
    n_dead_tup AS dead_tuples,
    CASE
        WHEN n_live_tup + n_dead_tup > 0 THEN
            pg_catalog.round(
                (n_dead_tup::NUMERIC / (n_live_tup + n_dead_tup)::NUMERIC) * 100::NUMERIC,
                1
            )
        ELSE 0
    END AS dead_pct,
    pg_catalog.pg_size_pretty(pg_catalog.pg_relation_size(relid)) AS table_size,
    pg_catalog.pg_size_pretty(pg_catalog.pg_total_relation_size(relid)) AS total_size,
    last_vacuum,
    last_autovacuum,
    last_analyze,
    last_autoanalyze,
    vacuum_count,
    autovacuum_count,
    analyze_count,
    autoanalyze_count
FROM pg_catalog.pg_stat_user_tables
WHERE schemaname = 'mentat'
ORDER BY pg_catalog.pg_total_relation_size(relid) DESC;

-- mentat.store_overview: Per-store datom counts by value type.
--
-- Aggregates the default store's live datoms (`mentat.current_datoms`, the
-- current_<type> projections) grouped by `value_type_tag`. Not the log: it
-- keeps a replaced or retracted value's added = true row (#395).
CREATE OR REPLACE VIEW mentat.store_overview AS
WITH counts AS (
    SELECT value_type_tag, pg_catalog.count(*) AS cnt
    FROM mentat.current_datoms
    GROUP BY value_type_tag
)
SELECT
    s.store_name,
    s.store_id,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 0), 0)::BIGINT  AS ref_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 1), 0)::BIGINT  AS boolean_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 2), 0)::BIGINT  AS long_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 3), 0)::BIGINT  AS double_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 4), 0)::BIGINT  AS instant_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 7), 0)::BIGINT  AS text_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 8), 0)::BIGINT  AS keyword_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 10), 0)::BIGINT AS uuid_datoms,
    COALESCE((SELECT cnt FROM counts WHERE value_type_tag = 11), 0)::BIGINT AS bytes_datoms,
    COALESCE((SELECT pg_catalog.sum(cnt) FROM counts), 0)::BIGINT                      AS total_datoms
FROM mentat.stores s
ORDER BY s.store_name;

-- src/functions/script.rs.  Only builds with the feature `script` have it.
DO $eval$
DECLARE
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    IF EXISTS (SELECT 1 FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
                WHERE d.classid = 'pg_proc'::regclass AND d.refclassid = 'pg_extension'::regclass
                  AND d.deptype = 'e' AND e.extname = 'pg_mentat'
                  AND d.objid = pg_catalog.to_regprocedure('public.mentat_eval(text)')) THEN
        EXECUTE $sql$
CREATE OR REPLACE FUNCTION public.mentat_eval(script TEXT)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF pg_catalog.current_setting('mentat.warned_eval', true) IS DISTINCT FROM 'on' THEN
        RAISE WARNING 'mentat_eval is deprecated since 1.9.0; use edn_eval instead';
        PERFORM pg_catalog.set_config('mentat.warned_eval', 'on', false);
    END IF;
    RETURN @extschema@.edn_eval(script);
END;
$$
        $sql$;
    END IF;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$eval$;

-- === statistics of small tables ===
-- Autovacuum analyzed a table of current values only after 10,000 changes, and one of
-- the log after 50,000, so small ones never got statistics.
--
-- Only the default store's tables are changed here.  Each one takes a lock until the end
-- of the transaction, and with hundreds of named stores the lock table would overflow and
-- the upgrade fail.  The WARNING names the step for the others.  ALTER TABLE ... SET waits
-- for no reader or writer, only for a VACUUM, ANALYZE, or CREATE INDEX of the table.  Such
-- a table is left for that step too, since this script holds up all writers.  One for which
-- somebody chose other settings stays as it is.
DO $analyze$
DECLARE
    rel REGCLASS;
    is_default BOOLEAN;
    n_left INT := 0;
    old_timeout TEXT := pg_catalog.current_setting('lock_timeout');
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    PERFORM pg_catalog.set_config('lock_timeout', '10ms', true);
    FOR rel, is_default IN
        SELECT c.oid, s.schema_name = 'mentat'
          FROM mentat.stores s
          JOIN pg_namespace n ON n.nspname = s.schema_name
          JOIN pg_class c ON c.relnamespace = n.oid AND c.relkind = 'r'
         WHERE (s.schema_name = 'mentat' OR s.schema_name = 'mentat_' || s.store_name)
           AND 'autovacuum_analyze_scale_factor=0' = ANY (c.reloptions)
           AND CASE WHEN c.relname LIKE 'current\_%' THEN 'autovacuum_analyze_threshold=10000'
                    WHEN c.relname LIKE 'datoms\_%\_new' THEN 'autovacuum_analyze_threshold=50000'
               END = ANY (c.reloptions)
         ORDER BY c.oid
    LOOP
        BEGIN
            IF is_default THEN
                EXECUTE pg_catalog.format('ALTER TABLE %s SET (autovacuum_analyze_scale_factor = 0.001, '
                                          'autovacuum_analyze_threshold = 250)', rel);
            ELSE
                n_left := n_left + 1;
            END IF;
        EXCEPTION WHEN lock_not_available THEN
            n_left := n_left + 1;
        END;
    END LOOP;
    IF n_left > 0 THEN
        RAISE WARNING 'pg_mentat upgrade: % tables keep their old settings for autovacuum, which never analyzes '
                      'small tables. Run the statements under "Statistics after the update" in '
                      'docs/src/operations.md.', n_left;
    END IF;
    PERFORM pg_catalog.set_config('lock_timeout', old_timeout, true);
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$analyze$;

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
