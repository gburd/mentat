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
