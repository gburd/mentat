-- Entity-id partition-collision diagnostics and repair.
--
-- Background: before the partition sequences were bounded (< 1.5.6), a
-- long-lived write-heavy store could run partition_tx_seq / partition_user_seq
-- past their intended bands (old tx band [1e6,2e6), user band [1e4,1e6)) into
-- one another's id space. Because the sequences were unbounded to bigint max,
-- this never failed loud; it silently produced entids that are used as BOTH a
-- transaction id and a user/schema entity id -- one integer, two logical
-- entities. mentat.entity(E) / mentat.q then return the UNION of both.
--
-- These functions let an operator (a) measure the damage and (b) repair it by
-- renumbering the colliding NON-tx entities into a fresh high id band. tx
-- entities keep their ids (their id is woven through every datom's tx column
-- and anchors basis-t / :as-of monotonicity; renumbering them is not safe).
-- The non-tx side is contained: an entity id appears as `e` (all datom
-- tables), as `a` when it is an attribute, and as `v` in the ref tables.
--
-- The repair is DESTRUCTIVE and OPT-IN. It defaults to a dry run.

-- ---------------------------------------------------------------------------
-- mentat.entid_collision_report(store BIGINT DEFAULT 0)
--
-- One row per colliding entid: an entid that is a transaction (present in
-- mentat.transactions), that a non-tx sequence could also have issued (it is
-- at most partition_user_seq's or partition_db_seq's last_value), AND that
-- carries at least one non-txInstant datom as an entity. Reports how many
-- non-tx datoms it carries and whether it is an attribute (appears as `a`) or
-- referenced (appears as ref `v`).
--
-- A transaction's own annotations ("datomic.tx", 1.19.0) are datoms on its
-- entid, so the sequence bound is what keeps them out of the report: on a
-- store whose sequences stayed in their bands every tx entid is above both
-- sequences. On a store whose user sequence overflowed past a tx entid, the
-- data can't tell a collision from an annotation, and both are reported.
-- ---------------------------------------------------------------------------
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

-- ---------------------------------------------------------------------------
-- mentat.entid_collision_count(store BIGINT DEFAULT 0) -> BIGINT
-- Convenience: number of colliding entids (0 == healthy).
-- ---------------------------------------------------------------------------
CREATE OR REPLACE FUNCTION mentat.entid_collision_count(store BIGINT DEFAULT 0)
RETURNS BIGINT
LANGUAGE sql STABLE
AS $$
    SELECT pg_catalog.count(*) FROM mentat.entid_collision_report(store)
$$;

-- ---------------------------------------------------------------------------
-- mentat.repair_entid_collisions(dry_run BOOLEAN DEFAULT true,
--                                store BIGINT DEFAULT 0)
--
-- Renumber the colliding NON-tx entities into a fresh block at the top of the
-- user partition (allocated from partition_user_seq), rewriting every
-- reference: `e` and `a` in all nine datoms_<type>_new + nine current_<type>
-- tables, and ref `v` (value_type_tag=0) in datoms_ref_new + current_ref.
-- The transaction id keeps its value, so the tx column and basis-t are
-- untouched; only the user/schema entity moves off the shared integer.
--
-- Returns the number of colliding entids remapped. With dry_run=true (default)
-- it makes NO changes and just returns the count that WOULD be remapped.
--
-- SAFETY: run inside your own transaction, take a backup first, and expect a
-- full rewrite of every datom belonging to a colliding entity. Verify with
-- mentat.entid_collision_count() = 0 afterwards.
-- ---------------------------------------------------------------------------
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
