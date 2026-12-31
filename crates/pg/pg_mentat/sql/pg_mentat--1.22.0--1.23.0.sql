-- pg_mentat 1.22.0 -> 1.23.0 upgrade.
--
-- Each section below belongs to one change; add yours as a new section under a
-- line `-- === <name> ===`. Script-time rules: pg_catalog-qualify every call,
-- pin search_path per DO block with pg_catalog.set_config and restore it, and
-- never SET LOCAL search_path (scripts/pg/check-script-search-path.py).

-- === pgw: transaction id sequences ===
-- Transaction ids must be handed out in order (#412), so every store's
-- partition_tx_seq gets CACHE 1.  ALTER SEQUENCE also throws away the ids that
-- open sessions have cached: the next id is above every id handed out or cached.
--
-- It needs a lock that conflicts with each transaction that has drawn an id and
-- is still open.  Each try takes all of them under a 1 ms lock_timeout, or lets
-- go of what it got and tries again 50-150 ms later, so the upgrade never waits
-- for a writer while it holds a lock another writer wants.  After 30 s it stops
-- with SQLSTATE 55P03 and has changed nothing.  Once it has them, new writes wait
-- until the upgrade commits, holding what they have read: nothing after this may
-- lock a store's tables.  Add such locks to this block instead.
DO $txseq$
DECLARE
    seq REGCLASS;
    seqs REGCLASS[];
    deadline TIMESTAMPTZ := pg_catalog.clock_timestamp() + INTERVAL '30 seconds';
    old_timeout TEXT := pg_catalog.current_setting('lock_timeout');
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    LOOP
        BEGIN
            PERFORM pg_catalog.set_config('lock_timeout', '1ms', true);
            -- No store is made, dropped or renamed meanwhile.
            LOCK TABLE mentat.stores IN SHARE MODE;
            SELECT pg_catalog.array_agg(c.oid::regclass ORDER BY s.store_id) INTO seqs
              FROM mentat.stores s
              JOIN pg_namespace n ON n.nspname = s.schema_name
              JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = 'partition_tx_seq'
                             AND c.relkind = 'S'
             WHERE s.schema_name = 'mentat' OR s.schema_name = 'mentat_' || s.store_name;
            FOREACH seq IN ARRAY seqs LOOP
                EXECUTE pg_catalog.format('ALTER SEQUENCE %s CACHE 1', seq);
            END LOOP;
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            IF pg_catalog.clock_timestamp() > deadline THEN
                RAISE EXCEPTION USING ERRCODE = 'lock_not_available',
                    MESSAGE = 'pg_mentat upgrade: the stores stayed busy for 30 seconds',
                    HINT = 'A transaction that wrote to a store is still open. Run ALTER EXTENSION pg_mentat UPDATE again once it has ended.';
            END IF;
        END;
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
            MESSAGE = ':db.error/fn-arg ops must be an operator class name, got ' || quote_literal(ops) || '.';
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
            MESSAGE = ':db.error/attribute-not-found Attribute ' || quote_literal(attr_ident) ||
                      ' is not registered in mentat.schema.';
    END IF;

    v_table  := 'attr_' || v_entid || '_tvec';
    idx_name := 'mentat_tvec_' || v_entid;
    EXECUTE format(
        'CREATE INDEX IF NOT EXISTS %I ON mentat.%I USING turbovec (v %s)',
        idx_name, v_table, ops
    );
    RETURN idx_name;
END;
$$;
