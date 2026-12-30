-- pg_mentat 1.22.0 -> 1.23.0 upgrade.
--
-- Each section below belongs to one change; add yours as a new section under a
-- line `-- === <name> ===`. Script-time rules: pg_catalog-qualify every call,
-- pin search_path per DO block with pg_catalog.set_config and restore it, and
-- never SET LOCAL search_path (scripts/pg/check-script-search-path.py).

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
