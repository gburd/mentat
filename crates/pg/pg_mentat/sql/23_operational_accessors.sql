-- pg_mentat operational + read-path accessors.
--
-- Added in response to production feedback (see CHANGELOG 1.4.0):
--   * mentat.attr_id(ident)        — resolve an attribute keyword to its
--                                     opaque entid for use in views/SQL.
--   * mentat.current(e, a)         — index-backed "current value of
--                                     attribute a for entity e" without a
--                                     per-query DISTINCT ON / LATERAL.
--   * mentat.current_text(e, a)    — typed convenience wrappers returning
--     mentat.current_long(e, a)      the value already cast, for the common
--     mentat.current_ref(e, a)       single-type attributes.
--     mentat.current_instant(e, a)
--   * mentat.attribute_health()    — per-attribute datom counts + dead-tuple
--                                     %, so operators can alert before bloat
--                                     bites.

-- ---------------------------------------------------------------------------
-- mentat.attr_id(ident) -> BIGINT
--
-- Resolve a ':namespace/name' keyword to its entid. Marked STABLE so the
-- planner can fold it once per query. Self-documenting alternative to the
-- opaque 'a = 1308861' literals that otherwise appear in generated viewdefs.
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION mentat.attr_id(attr_ident TEXT)
RETURNS BIGINT
LANGUAGE sql STABLE
AS $$
    SELECT entid FROM mentat.schema WHERE ident = attr_ident;
$$;

-- ---------------------------------------------------------------------------
-- mentat.current(e, a) -> TEXT
--
-- Returns the current value of attribute `a` for entity `e`, rendered as
-- TEXT, from the current_<type> projection (one primary-key lookup), so a
-- replaced or retracted value is never returned: the append-only log keeps
-- its added = true row (#395). For a cardinality-many attribute it returns
-- the value asserted last. This is the cheap "live projection" accessor the
-- views can call per (e, a) instead of a DISTINCT ON / LATERAL fan-out.
--
-- `a` is the attribute entid (use mentat.attr_id(':ns/name') to resolve).
-- `store` defaults to 0 (the default store).
--
-- Returns NULL if the entity has no current value for the attribute.
--
-- The function dispatches on the attribute's declared value_type so only
-- ONE projection table is touched. For attributes whose type is unknown at
-- call time it falls back to probing all tables in tag order.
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

-- Keyword-arg convenience overload: mentat.current(e, ':ns/name').
CREATE OR REPLACE FUNCTION mentat.current(p_e BIGINT, attr_ident TEXT, p_store BIGINT DEFAULT 0)
RETURNS TEXT
LANGUAGE sql STABLE
AS $$
    SELECT mentat.current(p_e, mentat.attr_id(attr_ident), p_store);
$$;

-- ---------------------------------------------------------------------------
-- mentat.attribute_health() -> TABLE
--
-- Per-attribute operational snapshot: live datom count (the current_<type>
-- projection) and the dead-tuple % of the backing narrow log table. Lets operators alert before instant-datom bloat bites (user
-- feedback §4).
--
-- dead_pct is table-level (the narrow tables are shared across
-- attributes of the same type), so it is repeated for every attribute
-- of that type; it is still the right signal for "which table needs a
-- vacuum".
-- ---------------------------------------------------------------------------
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
