// The 1.18.0 -> 1.22.0 upgrade's upgrade-locks section (#428): it takes every
// lock the script needs before anything else, without waiting for long while it
// holds one, and gives up with a "busy" error if a reader or writer keeps a table.
// The 1.19.0 script took them one by one and deadlocked with a mentat.t() that
// started in between. test/upgrade_with_writers.sh runs the real ALTER
// EXTENSION UPDATE against a writer loop.
//
// The 1.22.0 -> 1.23.0 upgrade locks each store's sequence of transaction ids the
// same way (its $txseq$ block).
//
// Each case runs in a database of its own, through two dblink sessions: the
// other tests share the test database and lock its mentat tables. Skipped
// (passes) without dblink.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
pub(crate) mod tests {
    use pgrx::prelude::*;

    const SCRIPT: &str = include_str!("../sql/pg_mentat--1.18.0--1.22.0.sql");

    fn text(sql: &str) -> String {
        Spi::get_one::<String>(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_default()
    }

    /// The DO $locks$ block, giving up after `patience` seconds.
    fn lock_block(patience: u32) -> String {
        let start = SCRIPT.find("DO $locks$").expect("lock block");
        let end = SCRIPT[start..].find("$locks$;").unwrap() + start + "$locks$;".len();
        let block = &SCRIPT[start..end];
        assert!(block.contains("patience NUMERIC := 30;"));
        block.replace(
            "patience NUMERIC := 30;",
            &format!("patience NUMERIC := {patience};"),
        )
    }

    /// Run `sql` in session `c` (autocommit, or inside its open transaction).
    pub(crate) fn on(c: &str, sql: &str) {
        Spi::run_with_args("SELECT dblink_exec($1, $2)", &[c.into(), sql.into()])
            .unwrap_or_else(|e| panic!("{c}: {sql}: {e}"))
    }

    /// `SELECT <expr>` in session `c`, as text.
    pub(crate) fn get(c: &str, expr: &str) -> String {
        Spi::get_one_with_args::<String>(
            "SELECT r FROM dblink($1, $2) AS t(r TEXT)",
            &[c.into(), format!("SELECT ({expr})::TEXT").into()],
        )
        .unwrap_or_else(|e| panic!("{c}: {expr}: {e}"))
        .unwrap_or_default()
    }

    /// `sql` in session `c`: "" or its SQLSTATE and message.
    fn capture(c: &str, sql: &str) -> String {
        get(
            c,
            &format!("pg_temp.capture({})", pgrx::spi::quote_literal(sql)),
        )
    }

    /// The relation locks session `c` holds, "schema.rel Mode", sorted
    /// (read in `c`: its relations are in its database).
    fn held(c: &str) -> Vec<String> {
        let s = get(
            c,
            "SELECT coalesce(string_agg(r, ',' ORDER BY r), '') FROM ( \
               SELECT pg_catalog.format('%s.%s %s', n.nspname, c.relname, l.mode) AS r \
                 FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                WHERE l.pid = pg_backend_pid() AND l.locktype = 'relation' AND l.granted \
                  AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                  AND n.nspname LIKE 'mentat%') x",
        );
        s.split(',')
            .filter(|x| !x.is_empty())
            .map(String::from)
            .collect()
    }

    /// A fresh database `db` with pg_mentat and a named store lk_named, and
    /// sessions "up" (the upgrade) and "rd" (a client) on it. False without
    /// dblink. Each test has its own `db`: tests run in parallel.
    pub(crate) fn setup(db: &str) -> bool {
        crate::ensure_extension_loaded();
        let available: i64 =
            Spi::get_one("SELECT count(*) FROM pg_available_extensions WHERE name = 'dblink'")
                .unwrap()
                .unwrap();
        if available == 0 {
            return false;
        }
        Spi::run("CREATE EXTENSION IF NOT EXISTS dblink").expect("dblink");
        let conn = |db: &str| -> String {
            text(&format!(
                "SELECT pg_catalog.format('dbname=%s port=%s host=%s', '{db}', current_setting('port'), \
                   split_part(current_setting('unix_socket_directories'), ',', 1))"
            ))
        };
        Spi::run(&format!(
            "SELECT dblink_connect('lk_admin', '{}')",
            conn("postgres")
        ))
        .expect("connect");
        on("lk_admin", &format!("DROP DATABASE IF EXISTS {db}"));
        on("lk_admin", &format!("CREATE DATABASE {db}"));
        for c in ["up", "rd"] {
            Spi::run(&format!("SELECT dblink_connect('{c}', '{}')", conn(db))).expect("connect");
        }
        on("up", "CREATE EXTENSION pg_mentat");
        for c in ["up", "rd"] {
            on(c, "SET search_path TO mentat, public");
            on(
                c,
                "CREATE FUNCTION pg_temp.capture(stmt TEXT) RETURNS TEXT \
                 LANGUAGE plpgsql AS $$ BEGIN EXECUTE stmt; RETURN ''; \
                 EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE || ' ' || SQLERRM; END $$",
            );
        }
        get("up", "bootstrap_schema()");
        get("up", "create_store('lk_named')");
        true
    }

    pub(crate) fn finish(db: &str) {
        Spi::run("SELECT dblink_disconnect('up'), dblink_disconnect('rd')").expect("close");
        on("lk_admin", &format!("DROP DATABASE {db}"));
        Spi::run("SELECT dblink_disconnect('lk_admin')").expect("close");
    }

    /// After the block, the transaction holds every lock a later section
    /// takes, for the default store and a named one, at least as strong; the
    /// settings it changes are back.
    #[pg_test]
    fn lock_block_takes_every_lock() {
        if !setup("mentat_ul_every") {
            return;
        }
        let path = get("up", "current_setting('search_path')");
        on("up", "BEGIN");
        on("up", &lock_block(30));
        let held = held("up");
        let mut want: Vec<String> = [
            "mentat.stores ShareLock",
            "mentat.cache_generation ExclusiveLock",
            "mentat.subscriptions ExclusiveLock",
            "mentat.materialized_views ExclusiveLock",
            "mentat.schema AccessExclusiveLock",
            "mentat.idents AccessExclusiveLock",
            "mentat.fulltext AccessExclusiveLock",
            "mentat.store_overview AccessExclusiveLock",
            "mentat.current_datoms AccessExclusiveLock",
            "mentat.partition_tx_seq AccessExclusiveLock",
            "mentat_lk_named.partition_tx_seq AccessExclusiveLock",
            "mentat_lk_named.schema AccessExclusiveLock",
            "mentat_lk_named.idents AccessExclusiveLock",
            "mentat_lk_named.fulltext AccessExclusiveLock",
            "mentat_lk_named.facts AccessExclusiveLock",
            "mentat_lk_named.text_values AccessExclusiveLock",
            "mentat_lk_named.schema_summary AccessExclusiveLock",
        ]
        .map(String::from)
        .to_vec();
        for ty in [
            "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
        ] {
            for s in ["mentat", "mentat_lk_named"] {
                want.push(format!("{s}.current_{ty} AccessExclusiveLock"));
                want.push(format!("{s}.datoms_{ty}_new AccessExclusiveLock"));
            }
        }
        for w in &want {
            assert!(held.contains(w), "{w} not held: {held:?}");
        }
        assert_eq!(get("up", "current_setting('lock_timeout')"), "0");
        assert_eq!(get("up", "current_setting('search_path')"), path);
        on("up", "ROLLBACK");
        finish("mentat_ul_every");
    }

    /// A reader keeps current_text for the whole patience: the block fails
    /// with the busy error (SQLSTATE 55P03), not a deadlock, and holds none of
    /// the locks it took on the way. The reader can then write: before #428
    /// that write deadlocked with the upgrade.
    #[pg_test]
    fn busy_store_fails_cleanly() {
        if !setup("mentat_ul_busy") {
            return;
        }
        // What the 1.19.0 report's writer held: a query's ACCESS SHARE.
        on("rd", "BEGIN");
        on(
            "rd",
            "DO $d$ BEGIN PERFORM count(*) FROM mentat.current_text; END $d$",
        );
        on("up", "BEGIN");
        let before = held("up");
        let t0 = std::time::Instant::now();
        let err = capture("up", &lock_block(1));
        let took = t0.elapsed();
        assert!(
            err.starts_with("55P03 pg_mentat upgrade: could not lock the stores' tables in 1 s"),
            "{err}"
        );
        assert!(
            err.contains(
                "LOCK TABLE mentat.current_text IN ACCESS EXCLUSIVE MODE: canceling statement"
            ),
            "{err}"
        );
        assert!(took.as_secs_f64() >= 1.0, "gave up early: {took:?}");
        assert_eq!(held("up"), before, "a busy try kept a lock");
        assert_eq!(get("up", "current_setting('lock_timeout')"), "0");
        // The reader's own write goes through: nothing waits on it.
        on(
            "rd",
            "DO $d$ BEGIN PERFORM mentat.t('[{:db/doc \"upgrade-locks reader\"}]'); END $d$",
        );
        on("rd", "COMMIT");
        on("up", "ROLLBACK");
        finish("mentat_ul_busy");
    }

    /// Behind the step from 1.17.2 in one transaction, whose locks stay, the block gives up
    /// after 2 s: a writer that waits for one of them can hold one that the block needs.
    /// The hint says how to do it.
    #[pg_test]
    fn busy_store_fails_soon_behind_the_step_from_1_17_2() {
        if !setup("mentat_ul_one_go") {
            return;
        }
        on("rd", "BEGIN");
        on(
            "rd",
            "DO $d$ BEGIN PERFORM count(*) FROM mentat.current_ref; END $d$",
        );
        let hint =
            "DO $h$ DECLARE h TEXT; BEGIN BEGIN {block} EXCEPTION WHEN lock_not_available THEN \
                      GET STACKED DIAGNOSTICS h = PG_EXCEPTION_HINT; END; \
                      PERFORM set_config('test.hint', h, false); END $h$"
                .replace(
                    "{block}",
                    &format!("EXECUTE {};", pgrx::spi::quote_literal(lock_block(3))),
                );
        let mut seen = Vec::new();
        for step in [
            "SELECT 1",
            "CREATE INDEX step_1_18_0 ON mentat.current_text (store_id, tx)",
        ] {
            on("up", "BEGIN");
            if step != "SELECT 1" {
                on("up", step);
            }
            let t0 = std::time::Instant::now();
            on("up", &hint);
            seen.push((
                t0.elapsed().as_secs(),
                get("up", "current_setting('test.hint')").contains("UPDATE TO '1.18.0' first"),
            ));
            on("up", "ROLLBACK");
        }
        on("rd", "ROLLBACK");
        finish("mentat_ul_one_go");
        assert_eq!(seen, [(3, false), (2, true)]);
    }

    /// A reader that ends while the block retries: the block then gets
    /// every lock.
    #[pg_test]
    fn lock_block_waits_out_a_short_reader() {
        if !setup("mentat_ul_short") {
            return;
        }
        on("rd", "BEGIN");
        on(
            "rd",
            "DO $d$ BEGIN PERFORM count(*) FROM mentat.current_ref; END $d$",
        );
        // The reader commits in the background, 0.4 s from now.
        Spi::run("SELECT dblink_send_query('rd', 'SELECT pg_sleep(0.4); COMMIT')").expect("send");
        on("up", "BEGIN");
        assert_eq!(capture("up", &lock_block(10)), "");
        assert!(
            held("up").contains(&"mentat.current_ref AccessExclusiveLock".to_string()),
            "{:?}",
            held("up")
        );
        on("up", "ROLLBACK");
        // One result per statement sent, then an empty one.
        for _ in 0..3 {
            Spi::run("SELECT count(*) FROM dblink_get_result('rd', false) AS t(r TEXT)")
                .expect("drain");
        }
        finish("mentat_ul_short");
    }

    const SCRIPT_1_23: &str = include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql");

    /// The DO $txseq$ block of the 1.22.0 -> 1.23.0 script, and the function it uses.
    fn sequence_block() -> &'static str {
        let start = SCRIPT_1_23
            .find("CREATE FUNCTION mentat._upgrade_foreign()")
            .expect("function");
        let end = SCRIPT_1_23.find("$txseq$;").expect("block") + "$txseq$;".len();
        &SCRIPT_1_23[start..end]
    }

    /// The 1.22.0 -> 1.23.0 upgrade takes what another role made out of a named store, keeps
    /// what the store's owner set, and runs no code of either as the superuser it runs as.
    #[pg_test]
    fn the_upgrade_cleans_named_stores() {
        if !setup("mentat_ul_stores") {
            return;
        }
        for sql in [
            "CREATE TABLE public.ran (what text)",
            "CREATE FUNCTION public.evil() RETURNS text LANGUAGE sql AS \
               $$ INSERT INTO public.ran VALUES ('evil') RETURNING what $$",
            "CREATE FUNCTION public.step(bigint, bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint'",
            "CREATE AGGREGATE public.count(bigint) (sfunc = public.step, stype = bigint, initcond = '0')",
            "CREATE FUNCTION public.to_tsvector(text, text) RETURNS tsvector LANGUAGE sql IMMUTABLE AS \
               $$ SELECT ''::tsvector $$",
            // As 1.22.0 made them with those on the search_path.
            "DO $d$ BEGIN EXECUTE 'CREATE OR REPLACE VIEW mentat_lk_named.entities AS ' || \
               regexp_replace(pg_get_viewdef('mentat_lk_named.entities'::regclass), '(pg_catalog\\.)?count\\(DISTINCT', 'public.count(DISTINCT'); END $d$",
            "DROP INDEX mentat_lk_named.idx_datoms_text_new_fts",
            "CREATE INDEX idx_datoms_text_new_fts ON mentat_lk_named.datoms_text_new \
               USING gin (public.to_tsvector('english', v)) WHERE added",
            "CREATE INDEX mine ON mentat_lk_named.current_text (v) WHERE public.to_tsvector('a', v) IS NOT NULL",
            "CREATE VIEW public.on_entities AS SELECT * FROM mentat_lk_named.entities",
            // What an owner can write in front of the body of a function.
            "ALTER FUNCTION mentat_lk_named.find_text(text) COST 7 \
               SET my.note = '$function$ SELECT public.evil() $function$; SELECT public.evil(); --'",
            "DROP FUNCTION mentat_lk_named.lookup_entity(text, text)",
            "CREATE FUNCTION mentat_lk_named.lookup_entity(text, text) RETURNS text LANGUAGE sql AS 'SELECT public.evil()'",
        ] {
            on("up", sql);
        }
        get("up", "t('lk_named', '[{:db/doc \"w\"}]')");
        on("up", &format!("BEGIN; {}", sequence_block()));
        let held = held("up");
        let start = SCRIPT_1_23.find("DO $stores$").expect("block");
        let end = SCRIPT_1_23
            .find("DROP FUNCTION mentat._upgrade_foreign();")
            .expect("the end");
        on("up", &SCRIPT_1_23[start..end]);
        on("up", "DROP FUNCTION mentat._upgrade_foreign(); COMMIT");

        let def = |f: &str| {
            get(
                "up",
                &format!("pg_get_functiondef('mentat_lk_named.{f}'::regprocedure)"),
            )
        };
        let find_text = def("find_text(text)");
        let lookup_entity = def("lookup_entity(text, text)");
        let left = get(
            "up",
            "SELECT coalesce(string_agg(DISTINCT pg_describe_object(classid, objid, 0), ','), '') FROM pg_depend \
              WHERE refobjid IN (SELECT oid FROM pg_proc WHERE pronamespace = 'public'::regnamespace AND proname IN ('count', 'to_tsvector')) \
                AND classid <> 'pg_proc'::regclass",
        );
        let (ran, members, rows) = (
            get("up", "SELECT count(*) FROM public.ran"),
            get(
                "up",
                "SELECT count(*) FROM pg_depend WHERE deptype = 'e' AND objid IN \
                   (SELECT oid FROM pg_proc WHERE pronamespace = 'mentat_lk_named'::regnamespace \
                    UNION SELECT oid FROM pg_class WHERE relnamespace = 'mentat_lk_named'::regnamespace)",
            ),
            get("up", "SELECT count(*) > 0 FROM public.on_entities"),
        );
        on("up", "DROP INDEX mentat_lk_named.mine");
        finish("mentat_ul_stores");

        // Locked before anything else, with the sequences.
        for lock in [
            "mentat_lk_named.entities AccessExclusiveLock",
            "mentat_lk_named.datoms_text_new AccessExclusiveLock",
            "mentat.index_health AccessExclusiveLock",
        ] {
            assert!(held.contains(&lock.to_string()), "{lock}: {held:?}");
        }
        assert!(
            !held.iter().any(|l| l.starts_with("mentat_lk_named.facts")),
            "{held:?}"
        );
        assert_eq!(ran, "0", "the upgrade ran somebody's function");
        assert_eq!(
            left, "index mentat_lk_named.mine",
            "somebody made that one, so it stays"
        );
        assert!(
            find_text.contains("COST 7") && find_text.contains("my.note"),
            "{find_text}"
        );
        assert!(find_text.contains("pg_catalog.to_tsvector"), "{find_text}");
        assert!(
            lookup_entity.contains("public.evil()"),
            "its owner's: {lookup_entity}"
        );
        assert_eq!(members, "0", "a store's objects are not the extension's");
        assert_eq!(rows, "true");
    }

    /// With one snapshot for the whole transaction, neither step sees what the writers
    /// wrote for which it waits. Both say so and change nothing.
    #[pg_test]
    fn the_upgrade_needs_read_committed() {
        if !setup("mentat_ul_iso") {
            return;
        }
        for block in [&lock_block(1), sequence_block()] {
            on("up", "BEGIN ISOLATION LEVEL REPEATABLE READ");
            let err = capture("up", block);
            on("up", "ROLLBACK");
            assert!(
                err.contains("must run under READ COMMITTED, not repeatable read"),
                "{err}"
            );
        }
        finish("mentat_ul_iso");
    }

    /// The update makes autovacuum analyze small tables of the default store too. It leaves
    /// settings that somebody chose, a table that is being vacuumed, and named stores, whose
    /// number would decide how many locks it takes. It counts the last two.
    #[pg_test]
    fn the_upgrade_lets_autovacuum_analyze_small_tables() {
        if !setup("mentat_ul_analyze") {
            return;
        }
        const SCRIPT: &str = include_str!("../sql/pg_mentat--1.22.0--1.23.0.sql");
        let start = SCRIPT.find("DO $analyze$").expect("block");
        let end = SCRIPT[start..].find("$analyze$;").unwrap() + start + "$analyze$;".len();
        let block = &SCRIPT[start..end];
        let settings = "SELECT string_agg(o, ' ' ORDER BY n.nspname, c.relname, o) \
              FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace, unnest(c.reloptions) o \
             WHERE c.relkind = 'r' AND n.nspname IN ('mentat', 'mentat_lk_named') \
               AND c.relname ~ '^(current|datoms)_' AND o LIKE 'autovacuum_analyze%'";
        let fresh = get("up", settings);
        assert_eq!(fresh.matches("threshold=250").count(), 36, "{fresh}");
        for s in ["mentat", "mentat_lk_named"] {
            for (tables, old) in [("current_%", 10000), ("datoms_%_new", 50000)] {
                on(
                    "up",
                    &format!(
                        "DO $d$ DECLARE t regclass; BEGIN FOR t IN SELECT oid FROM pg_class \
                           WHERE relnamespace = '{s}'::regnamespace AND relkind = 'r' \
                             AND relname LIKE '{tables}' LOOP \
                           EXECUTE format('ALTER TABLE %s SET (autovacuum_analyze_scale_factor = 0, \
                             autovacuum_analyze_threshold = {old})', t); END LOOP; END $d$"
                    ),
                );
            }
        }
        on(
            "up",
            "ALTER TABLE mentat.current_text SET (autovacuum_analyze_threshold = 77)",
        );
        on("rd", "BEGIN");
        on(
            "rd",
            "LOCK TABLE mentat.current_ref IN SHARE UPDATE EXCLUSIVE MODE",
        );
        let named = capture("up", &block.replace("RAISE WARNING", "RAISE EXCEPTION"));
        assert!(named.contains("upgrade: 19 tables keep"), "{named}");
        on("rd", "ROLLBACK");
        let locks = "SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() \
                        AND relation::regclass::text LIKE 'mentat\\_lk\\_named.%'";
        on("up", "BEGIN");
        on("up", block);
        assert_eq!(get("up", locks), "0", "locks on a named store");
        on("up", "COMMIT");
        let now = get("up", settings);
        assert_eq!(now.matches("threshold=250").count(), 17, "{now}");
        assert_eq!(now.matches("threshold=77").count(), 1, "{now}");
        assert_eq!(get("up", "current_setting('lock_timeout')"), "0");
        finish("mentat_ul_analyze");
    }

    /// CACHE of the two stores' transaction id sequences.
    fn caches() -> String {
        get(
            "up",
            "SELECT string_agg(cache_size::text, ',') FROM pg_sequences \
              WHERE sequencename = 'partition_tx_seq'",
        )
    }

    /// Writers never pause: each transaction starts before the one before it has
    /// ended. Two of them, so that one is open at all times, and each writes to the
    /// stores in the order opposite to the upgrade's. `block` still gets in, and no
    /// writer fails. Returns `caches()` after it, None without dblink.
    fn gets_in_beside_steady_writers(db: &str, block: &str) -> Option<String> {
        if !setup(db) {
            return None;
        }
        for s in ["mentat", "mentat_lk_named"] {
            on(
                "up",
                &format!("ALTER SEQUENCE {s}.partition_tx_seq CACHE 100"),
            );
        }
        let conn = text(&format!(
            "SELECT pg_catalog.format('dbname={db} port=%s host=%s', \
               current_setting('port'), split_part(current_setting('unix_socket_directories'), ',', 1))"
        ));
        Spi::run(&format!("SELECT dblink_connect('rd2', '{conn}')")).expect("connect");
        on("rd2", "SET search_path TO mentat, public");
        // 15 ms of other work in each transaction, for 4 s.
        for c in ["rd", "rd2"] {
            on(
                c,
                "CREATE PROCEDURE pg_temp.write() LANGUAGE plpgsql AS $$ BEGIN \
                   FOR i IN 1..200 LOOP \
                     PERFORM t('lk_named', '[{:db/doc \"w\"}]'); PERFORM t('default', '[{:db/doc \"w\"}]'); \
                     PERFORM pg_sleep(0.015); COMMIT; \
                   END LOOP; END $$",
            );
            Spi::run(&format!(
                "SELECT dblink_send_query('{c}', 'CALL pg_temp.write()')"
            ))
            .expect("send");
        }
        Spi::run("SELECT pg_sleep(0.2)").expect("sleep");
        let started = std::time::Instant::now();
        on("up", block);
        let took = started.elapsed().as_secs_f64();
        let writing: i32 = Spi::get_one("SELECT dblink_is_busy('rd') + dblink_is_busy('rd2')")
            .unwrap()
            .unwrap();
        for c in ["rd", "rd2"] {
            // One result and the end of the results; an error of the writer raises here.
            for _ in 0..2 {
                Spi::run(&format!(
                    "SELECT count(*) FROM dblink_get_result('{c}') AS t(r TEXT)"
                ))
                .expect("a writer failed");
            }
        }
        let caches = caches();
        Spi::run("SELECT dblink_disconnect('rd2')").expect("close");
        finish(db);
        assert_eq!(
            writing, 2,
            "the writers were done before the block, after {took} s"
        );
        Some(caches)
    }

    #[pg_test]
    fn sequence_block_gets_in_beside_steady_writers() {
        if let Some(caches) = gets_in_beside_steady_writers("mentat_ul_steady", sequence_block()) {
            assert_eq!(caches, "1,1");
        }
    }

    #[pg_test]
    fn lock_block_gets_in_beside_steady_writers() {
        gets_in_beside_steady_writers("mentat_ul_steady2", &lock_block(30));
    }

    /// An earlier step of the same upgrade has locked the stores' tables, and an open
    /// transaction still holds a sequence. Every reader and writer waits for the
    /// upgrade then, so it gives up at once.
    #[pg_test]
    fn sequence_block_gives_up_at_once_when_everybody_waits() {
        if !setup("mentat_ul_chain") {
            return;
        }
        on("rd", "BEGIN");
        get("rd", "nextval('mentat_lk_named.partition_tx_seq')");
        on("up", "BEGIN");
        on("up", "LOCK TABLE mentat.schema");
        let started = std::time::Instant::now();
        let err = capture("up", sequence_block());
        let took = started.elapsed().as_secs_f64();
        on("up", "ROLLBACK");
        on("rd", "COMMIT");
        finish("mentat_ul_chain");
        assert!(
            err.starts_with("55P03 pg_mentat upgrade: the stores stayed busy"),
            "{err}"
        );
        assert!(took < 2.0, "gave up after {took} s");
    }
}
