-- pg_mentat 1.22.0 -> 1.23.0 upgrade.
--
-- Each section below belongs to one change; add yours as a new section under a
-- line `-- === <name> ===`. Script-time rules: pg_catalog-qualify every call,
-- pin search_path per DO block with pg_catalog.set_config and restore it, and
-- never SET LOCAL search_path (scripts/pg/check-script-search-path.py).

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
