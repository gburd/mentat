-- Print everything pg_mentat's install or upgrade creates, one object a line,
-- in a stable order and without OIDs, so that two databases can be diffed:
-- the schemas mentat and mentat_acme, and the extension's objects in public.
\pset format unaligned
\pset tuples_only on
SET search_path = pg_catalog;
CREATE TEMP VIEW members AS
    SELECT classid, objid FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid
    WHERE d.deptype = 'e' AND d.refclassid = 'pg_extension'::regclass AND e.extname = 'pg_mentat';
CREATE TEMP VIEW rels AS
    SELECT c.*, format('%I.%I', n.nspname, c.relname) AS name
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname IN ('mentat', 'mentat_acme')
       OR c.oid IN (SELECT objid FROM members WHERE classid = 'pg_class'::regclass);
CREATE TEMP VIEW procs AS
    SELECT p.*, p.oid::regprocedure::text AS name
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.nspname IN ('mentat', 'mentat_acme')
       OR p.oid IN (SELECT objid FROM members WHERE classid = 'pg_proc'::regclass);
-- Released scripts indent some function bodies differently.
SELECT regexp_replace(line, '\s+', ' ', 'g') FROM (
    SELECT 'member ' || pg_describe_object(classid, objid, 0) FROM members
    UNION ALL
    SELECT format('schema %s acl=%s', nspname, nspacl) FROM pg_namespace WHERE nspname LIKE 'mentat%'
    UNION ALL
    SELECT format('relation %s kind=%s options=%s acl=%s comment=%s', name, relkind, reloptions, relacl,
                  obj_description(oid, 'pg_class')) FROM rels WHERE relkind <> 'i'
    UNION ALL
    SELECT format('column %s.%s %s notnull=%s default=%s', r.name, a.attname,
                  format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid))
    FROM rels r JOIN pg_attribute a ON a.attrelid = r.oid AND a.attnum > 0 AND NOT a.attisdropped
    LEFT JOIN pg_attrdef d ON d.adrelid = r.oid AND d.adnum = a.attnum
    WHERE r.relkind IN ('r', 'p', 'v', 'm', 'c')
    UNION ALL
    SELECT format('view %s %s', name, pg_get_viewdef(oid)) FROM rels WHERE relkind IN ('v', 'm')
    UNION ALL
    SELECT format('index %s', pg_get_indexdef(oid)) FROM rels WHERE relkind = 'i'
    UNION ALL
    SELECT format('constraint %s %s %s', r.name, c.conname, pg_get_constraintdef(c.oid))
    FROM rels r JOIN pg_constraint c ON c.conrelid = r.oid
    UNION ALL
    SELECT format('trigger %s enabled=%s', pg_get_triggerdef(t.oid), t.tgenabled)
    FROM rels r JOIN pg_trigger t ON t.tgrelid = r.oid AND NOT t.tgisinternal
    UNION ALL
    SELECT format('sequence %s start=%s min=%s max=%s inc=%s cache=%s cycle=%s', r.name, s.seqstart,
                  s.seqmin, s.seqmax, s.seqincrement, s.seqcache, s.seqcycle)
    FROM rels r JOIN pg_sequence s ON s.seqrelid = r.oid
    UNION ALL
    SELECT format('function %s acl=%s comment=%s %s', name, proacl, obj_description(oid, 'pg_proc'),
                  CASE WHEN prokind <> 'a' THEN pg_get_functiondef(oid) END) FROM procs
    UNION ALL
    SELECT format('config %s %s', c::regclass, w)
    FROM pg_extension, unnest(extconfig, extcondition) u(c, w) WHERE extname = 'pg_mentat'
) t(line) ORDER BY line COLLATE "C";
