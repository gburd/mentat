-- Include pg_mentat's data in pg_dump.
--
-- Every mentat table is an extension member, and pg_dump dumps the data of an
-- extension member only when the table is registered with
-- pg_extension_config_dump(). None were, so a logical backup (pg_dump) of a
-- database using pg_mentat restored the schema with EMPTY stores: every datom,
-- transaction, attribute and ident that users had transacted was silently
-- missing. Found on a production database whose nightly dump carried data for
-- 0 of 28 mentat tables (2026-09-27).
--
-- Tables CREATE EXTENSION seeds (stores, idents, schema, partitions,
-- transactions, cache_generation) get a filter that excludes exactly the seed
-- rows, so pg_restore does not collide with the rows CREATE EXTENSION already
-- inserted into the restored database. Everything else is dumped whole.
--
-- The partition/tx sequences are dumped too: without them a restored store
-- would re-issue entids that its datoms already use.
--
-- pg_extension_config_dump() may only be called from an extension script, so
-- this lives here and in the upgrade edge pg_mentat--1.9.0--1.9.1.sql. The
-- DO block registers every member table the running install actually has, so
-- tables added by later releases are covered by adding them here, and a table
-- that an older store lacks is skipped rather than erroring.

DO $dump$
DECLARE
    seed_filter CONSTANT jsonb := pg_catalog.jsonb_build_object(
        'stores',           $f$WHERE store_name <> 'default'$f$,
        'idents',           'WHERE entid >= 100',
        'schema',           'WHERE entid >= 100',
        'partitions',       $f$WHERE name NOT IN ('db.part/db', 'db.part/user', 'db.part/tx')$f$,
        'transactions',     'WHERE tx <> 1000000',
        'cache_generation', $f$WHERE store_name <> 'default'$f$
    );
    r record;
    -- Runs as the bootstrap superuser: pin the search path so no operator or
    -- function below resolves to an object a database owner created in public
    -- (see sql/10_narrow_storage.sql); restored at the end.
    old_path TEXT := pg_catalog.current_setting('search_path');
BEGIN
    PERFORM pg_catalog.set_config('search_path', 'pg_catalog, pg_temp', true);
    FOR r IN
        SELECT c.oid, c.relname, c.relkind
          FROM pg_depend d
          JOIN pg_class c ON c.oid = d.objid
          JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE d.classid = 'pg_class'::regclass
           AND d.refclassid = 'pg_extension'::regclass
           AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_mentat')
           AND d.deptype = 'e'
           AND n.nspname = 'mentat'
           AND c.relkind IN ('r', 'S')
           AND NOT c.relispartition
    LOOP
        PERFORM pg_catalog.pg_extension_config_dump(
            r.oid::regclass,
            COALESCE(seed_filter ->> r.relname::text, ''));
    END LOOP;
    PERFORM pg_catalog.set_config('search_path', old_path, true);
END
$dump$;

-- Privileges for the installing role (issue #331). pg_mentat is a trusted
-- extension (`superuser = true` + `trusted = true` in the control file): a
-- role with CREATE on the database can run CREATE EXTENSION. The script then
-- runs as the bootstrap superuser, which owns every object, so without these
-- grants the installer could not use what it installed ("permission denied
-- for schema mentat"). PostgreSQL replaces @extowner@ with the role running
-- CREATE/ALTER EXTENSION (for a superuser install these are no-ops). WITH
-- GRANT OPTION lets the installer grant the same to application/tenant roles
-- (docs/src/multi-tenancy.md). Nothing is granted to PUBLIC.
GRANT USAGE ON SCHEMA mentat TO @extowner@ WITH GRANT OPTION;
GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER
    ON ALL TABLES IN SCHEMA mentat TO @extowner@ WITH GRANT OPTION;
GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA mentat TO @extowner@ WITH GRANT OPTION;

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
