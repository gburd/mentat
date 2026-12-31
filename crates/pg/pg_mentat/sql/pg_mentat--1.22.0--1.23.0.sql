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

-- `=` and `<>` for mentat.edn, so that `WHERE doc = '{:a 1}'` works.
--
-- pgrx creates mentat.= and mentat.<>, which name their commutators and
-- negators without a schema. PostgreSQL then made undefined "shell" operators
-- in the extension's schema, linked to those two, and that is where an
-- unqualified `=` looks. This defines them, with the links they already have.
CREATE OPERATOR @extschema@.= (
    LEFTARG = mentat.edn,
    RIGHTARG = mentat.edn,
    FUNCTION = mentat.edn_eq,
    COMMUTATOR = OPERATOR(mentat.=),
    NEGATOR = OPERATOR(mentat.<>),
    RESTRICT = pg_catalog.eqsel,
    JOIN = pg_catalog.eqjoinsel,
    HASHES
);

CREATE OPERATOR @extschema@.<> (
    LEFTARG = mentat.edn,
    RIGHTARG = mentat.edn,
    FUNCTION = mentat.edn_ne,
    COMMUTATOR = OPERATOR(mentat.<>),
    NEGATOR = OPERATOR(mentat.=),
    RESTRICT = pg_catalog.neqsel,
    JOIN = pg_catalog.neqjoinsel
);

-- For hash joins. Each `=` is the other's commutator, and the planner may use
-- either in a join, so both need a class; a class has room for one `=`.
--
-- Neither is the DEFAULT class of the type. With one, ANALYZE counts distinct
-- values, and each comparison parses two documents: it took a minute for 40,000
-- rows of 270 bytes. DISTINCT and GROUP BY need a default class, so they don't
-- work on this type.
CREATE OPERATOR CLASS mentat.edn_hash_ops FOR TYPE mentat.edn USING hash AS
    OPERATOR 1 mentat.= (mentat.edn, mentat.edn),
    FUNCTION 1 mentat.edn_hash(mentat.edn);

CREATE OPERATOR CLASS @extschema@.edn_hash_ops FOR TYPE mentat.edn USING hash AS
    OPERATOR 1 @extschema@.= (mentat.edn, mentat.edn),
    FUNCTION 1 mentat.edn_hash(mentat.edn);
