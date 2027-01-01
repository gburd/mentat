-- The schema an optional extension is installed in, quoted, for the SQL that the helpers
-- below (and in the files after this one) build.  Without the extension it is pg_catalog, so
-- that the name isn't found: looked up through the search path, it could be anybody's.
CREATE OR REPLACE FUNCTION mentat._extension_schema(ext TEXT)
RETURNS TEXT
LANGUAGE sql STABLE
AS $$
    SELECT COALESCE((SELECT pg_catalog.quote_ident(n.nspname::pg_catalog.text)
                       FROM pg_catalog.pg_extension e
                       JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
                      WHERE e.extname = ext), 'pg_catalog');
$$;

-- Run `call`, a function call in which every function belongs to extension `ext`, and return
-- its result as text.  For functions that can't be called with exactly the types they are
-- declared with: one has an argument of any type, or arguments that depend on its version.
-- An overload that somebody added in the extension's schema could fit better then.  The call is
-- made a view first, because PostgreSQL records what functions and operators a view uses.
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

-- pg_mentat <-> pg_tre integration helpers.
--
-- pg_tre is a PostgreSQL 18+ extension that adds a native index access
-- method for approximate-regex matching with edit-distance semantics.
-- pg_mentat treats it as a SOFT dependency: nothing in this file forces
-- pg_tre to be installed. The helpers below check at call time and emit
-- a clear error message pointing at the install instructions if it isn't.
--
-- Reference: https://codeberg.org/gregburd/pg_tre

-- mentat.has_pg_tre(): true if the pg_tre extension is installed in this
-- database AND its tre_pattern type is creatable. Used as the gate by the
-- create_tre_index() helper below; clients can call it directly to decide
-- whether to use (fuzzy-match ...) where-fns in their Datalog queries.
CREATE OR REPLACE FUNCTION mentat.has_pg_tre()
RETURNS boolean
LANGUAGE sql STABLE
AS $$
    SELECT EXISTS (
        SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'pg_tre'
    );
$$;

-- mentat.create_tre_index(attr_ident text)
--
-- Creates a partial pg_tre index on mentat.datoms_text_new for the given
-- :db.type/string attribute, scoped to the default store (store_id = 0)
-- and live datoms (added = TRUE). Once the index exists, queries of the
-- form
--
--     [(fuzzy-match $ :issue/title "databse" 1) [[?e ?val]]]
--
-- can use it to find values matching the regex with up to k edits per
-- sub-expression in sub-millisecond time.
--
-- Idempotent: re-running with the same attr_ident is a no-op (the
-- underlying CREATE INDEX uses IF NOT EXISTS).
--
-- Errors with a specific :db.error/* code if:
--   - pg_tre is not installed (suggests CREATE EXTENSION)
--   - the attribute is not :db.type/string (TRE only indexes text)
--   - the attribute does not exist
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

-- mentat.drop_tre_index(attr_ident text)
--
-- Drops the TRE index for the given attribute. Idempotent.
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
