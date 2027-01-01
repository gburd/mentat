// Concurrent writers under READ COMMITTED (#376), with two real sessions
// (dblink). Each case: session A runs its transaction up to COMMIT, session B
// starts the competing one, the test waits until B blocks on a lock (or
// finishes), commits A, then reads the outcome. Without the transactor's
// advisory locks every case left a cardinality-one attribute with two live
// values (or a unique value on two entities), and B never waited.
//
// The sessions commit, so each case runs in its own named store, dropped at the
// end. Needs contrib's dblink; skipped (passes) if the server lacks it.
// test/concurrent_writes.sh runs the same races from psql, at every isolation
// level.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn text(sql: &str) -> String {
        Spi::get_one::<String>(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_default()
    }

    struct Race {
        store: String,
    }

    /// Run `sql` in session `c` (autocommit, or inside its open transaction).
    fn on(c: &str, sql: &str) {
        Spi::run(&format!(
            "SELECT dblink_exec('{c}', '{}')",
            sql.replace('\'', "''")
        ))
        .unwrap_or_else(|e| panic!("{c}: {sql}: {e}"))
    }

    /// `SELECT <expr>` in session `c`, as text.
    fn get(c: &str, expr: &str) -> String {
        text(&format!(
            "SELECT r FROM dblink('{c}', '{}') AS t(r text)",
            format!("SELECT ({expr})::text").replace('\'', "''")
        ))
    }

    /// Start `sql` in session `c`.
    fn send(c: &str, sql: &str) {
        Spi::run(&format!("SELECT dblink_send_query('{c}', $q${sql}$q$)")).expect("send");
    }

    /// Wait until what session `c` was sent waits for a lock, or is done: did it wait?
    fn waits(c: &str) -> bool {
        for _ in 0..100 {
            let waits = text(&format!(
                "SELECT wait_event_type FROM pg_stat_activity \
                  WHERE application_name = '{c}' || pg_backend_pid()"
            ));
            let busy = Spi::get_one::<i32>(&format!("SELECT dblink_is_busy('{c}')"));
            if waits == "Lock" || busy == Ok(Some(0)) {
                return waits == "Lock";
            }
            Spi::run("SELECT pg_sleep(0.05)").unwrap();
        }
        false
    }

    /// Wait for what session `c` was sent. Its error, or "".
    fn error_of(c: &str) -> String {
        let result = format!(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('{c}') AS t(r text)$q$)"
        );
        let err = text(&result);
        // Drain the end-of-results marker so the connection can run more.
        let _ = text(&result);
        err
    }

    impl Race {
        /// Connect two sessions, with a fresh store `name`. None without dblink.
        fn new(name: &str) -> Option<Race> {
            crate::ensure_extension_loaded();
            let available: i64 =
                Spi::get_one("SELECT count(*) FROM pg_available_extensions WHERE name = 'dblink'")
                    .unwrap()
                    .unwrap();
            if available == 0 {
                return None;
            }
            Spi::run(
                "CREATE EXTENSION IF NOT EXISTS dblink; \
                 CREATE OR REPLACE FUNCTION pg_temp.capture(stmt TEXT) RETURNS TEXT \
                 LANGUAGE plpgsql AS $$ BEGIN EXECUTE stmt; RETURN ''; \
                 EXCEPTION WHEN query_canceled OR OTHERS THEN RETURN SQLERRM; END $$",
            )
            .expect("dblink");
            let conn = text(
                "SELECT pg_catalog.format('dbname=%s port=%s host=%s', current_database(), \
                   current_setting('port'), \
                   split_part(current_setting('unix_socket_directories'), ',', 1))",
            );
            Spi::run(&format!(
                "SELECT dblink_connect(c, '{conn} application_name=' || c || pg_backend_pid()) FROM unnest(ARRAY['cw_a', 'cw_b']) c"
            ))
            .expect("connect");
            for c in ["cw_a", "cw_b"] {
                on(c, "SET search_path TO mentat, public");
                on(c, "SET default_transaction_isolation = 'read committed'");
            }
            let race = Race {
                store: name.to_string(),
            };
            race.drop_store();
            on(
                "cw_a",
                &format!("DO $d$ BEGIN PERFORM create_store('{name}'); END $d$"),
            );
            Some(race)
        }

        fn drop_store(&self) {
            on(
                "cw_a",
                &format!(
                    "DO $d$ BEGIN PERFORM drop_store('{}'); \
                     EXCEPTION WHEN OTHERS THEN NULL; END $d$",
                    self.store
                ),
            );
        }

        /// Transact `edn` in session `c` (autocommit); returns the report.
        fn t(&self, c: &str, edn: &str) -> serde_json::Value {
            let r = get(
                c,
                &format!("t('{}', '{}')", self.store, edn.replace('\'', "''")),
            );
            serde_json::from_str(&r).unwrap_or_else(|e| panic!("{edn}: {r}: {e}"))
        }

        /// A: BEGIN; t(a) -- B: t(b) in the background -- wait for B to block
        /// or finish -- A: COMMIT. Returns (B waited on a lock, B's error or "").
        fn race(&self, a: &str, b: &str) -> (bool, String) {
            let t = |edn: &str| format!("t('{}', '{edn}')", self.store);
            self.race_sql(&t(a), &t(b))
        }

        /// `race`, with any two function calls.
        fn race_sql(&self, a: &str, b: &str) -> (bool, String) {
            on("cw_a", "BEGIN");
            on("cw_a", &format!("DO $d$ BEGIN PERFORM {a}; END $d$"));
            send("cw_b", &format!("SELECT ({b})::text"));
            let waited = waits("cw_b");
            on("cw_a", "COMMIT");
            let err = error_of("cw_b");
            (waited, err)
        }

        /// The live values of (e, a) in this store, sorted, as text.
        fn live(&self, table: &str, e: i64, attr: &str) -> Vec<String> {
            let s = get(
                "cw_a",
                &format!(
                    "SELECT coalesce(string_agg(v::text, ',' ORDER BY v::text), '') \
                     FROM mentat_{st}.{table} c JOIN mentat_{st}.idents i ON i.entid = c.a \
                     WHERE c.e = {e} AND i.ident = ':{attr}'",
                    st = self.store
                ),
            );
            s.split(',')
                .filter(|v| !v.is_empty())
                .map(String::from)
                .collect()
        }

        fn finish(self) {
            self.drop_store();
            Spi::run("SELECT dblink_disconnect('cw_a'), dblink_disconnect('cw_b')").expect("close");
        }
    }

    fn tempid(report: &serde_json::Value, name: &str) -> i64 {
        report["tempids"][name].as_i64().expect("tempid")
    }

    /// Two replacements of one cardinality-one value: B waits for A, then
    /// replaces A's value. One live value, B's.
    #[pg_test]
    fn concurrent_replacements_leave_one_value() {
        let Some(r) = Race::new("cw_replace") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :rc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :rc/n 1}]"), "e");
        let (waited, err) = r.race(
            &format!("[[:db/add {e} :rc/n 2]]"),
            &format!("[[:db/add {e} :rc/n 3]]"),
        );
        let live = r.live("current_long", e, "rc/n");
        r.finish();
        assert_eq!(err, "", "B commits");
        assert_eq!(live, vec!["3"], "one live value, the last writer's");
        assert!(waited, "B waited for A");
    }

    /// Two first assertions of one cardinality-one (e, a), which has no value
    /// to retract: B waits, then replaces A's.
    #[pg_test]
    fn concurrent_first_assertions_leave_one_value() {
        let Some(r) = Race::new("cw_empty") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :rc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
              {:db/ident :rc/tag :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :rc/tag \"t\"}]"), "e");
        let (waited, err) = r.race(
            &format!("[[:db/add {e} :rc/n 2]]"),
            &format!("[[:db/add {e} :rc/n 3]]"),
        );
        let live = r.live("current_long", e, "rc/n");
        r.finish();
        assert_eq!(err, "", "B commits");
        assert_eq!(live, vec!["3"]);
        assert!(waited, "B waited for A");
    }

    /// The #286 alteration many -> one against a concurrent second value: the
    /// writer waits for the alteration, then sees the attribute is
    /// cardinality one and replaces the value.
    #[pg_test]
    fn alteration_to_cardinality_one_waits_out_writers() {
        let Some(r) = Race::new("cw_alter") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :race/t :db/valueType :db.type/string :db/cardinality :db.cardinality/many}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :race/t [\"x\"]}]"), "e");
        let (waited, err) = r.race(
            "[[:db/add :race/t :db/cardinality :db.cardinality/one]]",
            &format!("[[:db/add {e} :race/t \"y\"]]"),
        );
        let live = r.live("current_text", e, "race/t");
        let card = get(
            "cw_a",
            "SELECT cardinality FROM mentat_cw_alter.schema WHERE ident = ':race/t'",
        );
        r.finish();
        assert_eq!(err, "", "B commits");
        assert_eq!(card, "one");
        assert_eq!(live, vec!["y"], "B replaced x");
        assert!(waited, "B waited for the alteration");
    }

    /// Two cas calls from the same old value: B waits, then sees A's value and
    /// fails. One live value, A's.
    #[pg_test]
    fn concurrent_cas_from_one_old_value_fails_the_second() {
        let Some(r) = Race::new("cw_cas") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :rc/k :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :rc/k 5}]"), "e");
        let (waited, err) = r.race(
            &format!("[[:db/cas {e} :rc/k 5 7]]"),
            &format!("[[:db/cas {e} :rc/k 5 6]]"),
        );
        let live = r.live("current_long", e, "rc/k");
        r.finish();
        assert!(err.contains("cas"), "B's cas fails: {err:?}");
        assert_eq!(live, vec!["7"]);
        assert!(waited, "B waited for A");
    }

    /// A no-op cas (5 -> 5) still guards: a concurrent cas 5 -> 6 waits for it,
    /// and then goes ahead (the value is still 5).
    #[pg_test]
    fn noop_cas_holds_its_guard() {
        let Some(r) = Race::new("cw_cas_noop") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :rc/k :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :rc/k 5}]"), "e");
        let (waited, err) = r.race(
            &format!("[[:db/cas {e} :rc/k 5 5]]"),
            &format!("[[:db/cas {e} :rc/k 5 6]]"),
        );
        let live = r.live("current_long", e, "rc/k");
        r.finish();
        assert_eq!(err, "", "B commits");
        assert_eq!(live, vec!["6"]);
        assert!(waited, "B waited for A's guard");
    }

    /// Two new entities asserting one :db.unique/identity value: B waits and
    /// upserts into A's entity (the unique lock was already there; now it is
    /// taken before the upsert lookup, so B upserts instead of failing).
    #[pg_test]
    fn concurrent_identity_assertions_upsert() {
        let Some(r) = Race::new("cw_unique") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :u/email :db/valueType :db.type/string :db/cardinality :db.cardinality/one \
               :db/unique :db.unique/identity} \
              {:db/ident :u/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let (waited, err) = r.race(
            "[{:db/id \"a\" :u/email \"u\" :u/n 1}]",
            "[{:db/id \"b\" :u/email \"u\" :u/n 2}]",
        );
        let holders = get(
            "cw_a",
            "SELECT count(*) FROM mentat_cw_unique.current_text WHERE v = 'u'",
        );
        let n = get(
            "cw_a",
            "SELECT string_agg(n.v::text, ',') FROM mentat_cw_unique.current_text u \
             JOIN mentat_cw_unique.current_long n ON n.e = u.e WHERE u.v = 'u'",
        );
        r.finish();
        assert_eq!(err, "", "B commits");
        assert_eq!(holders, "1", "one entity holds the value");
        assert_eq!(n, "2", "B upserted into A's entity");
        assert!(waited, "B waited for A");
    }

    /// Two transactions that each install schema, then write (#413). A's first
    /// call takes the store's generation row before it installs anything; B's
    /// first schema call waits for it there, holding nothing A needs, so A's
    /// later install of B's ident and its data go through. Without that order
    /// B held its uncommitted ident and waited for the row at the end of its
    /// call, A waited for B's ident, and PostgreSQL aborted one (40P01).
    #[pg_test]
    fn schema_then_data_transactions_do_not_deadlock() {
        let Some(r) = Race::new("cw_schema") else {
            return;
        };
        let st = &r.store;
        let schema = |ident: &str| {
            format!(
                "[{{:db/ident :cs/{ident} :db/valueType :db.type/long \
                 :db/cardinality :db.cardinality/one}}]"
            )
        };
        // Session c's t(edn), with its error ("" if none).
        let try_t = |c: &str, edn: &str| {
            let sql = format!("DO $d$ BEGIN PERFORM t('{st}', '{edn}'); END $d$");
            text(&format!(
                "SELECT pg_temp.capture($q$SELECT dblink_exec('{c}', {}) $q$)",
                pgrx::spi::quote_literal(&sql)
            ))
        };
        on("cw_a", "BEGIN");
        on("cw_b", "BEGIN");
        let a1 = try_t("cw_a", &schema("x"));
        let pid_b = get("cw_b", "pg_backend_pid()");
        Spi::run(&format!(
            "SELECT dblink_send_query('cw_b', $q$SELECT t('{st}', '{}')::text$q$)",
            schema("y")
        ))
        .expect("send");
        let mut waited = false;
        for _ in 0..100 {
            waited = text(&format!(
                "SELECT wait_event_type FROM pg_stat_activity WHERE pid = {pid_b}"
            )) == "Lock";
            let busy: i32 = Spi::get_one("SELECT dblink_is_busy('cw_b')")
                .unwrap()
                .unwrap();
            if waited || busy == 0 {
                break;
            }
            Spi::run("SELECT pg_sleep(0.05)").unwrap();
        }
        let a2 = try_t("cw_a", &schema("y"));
        let a3 = try_t("cw_a", "[{:cs/x 1 :cs/y 2}]");
        on("cw_a", "ROLLBACK");
        let b1 = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_b') AS t(r text)$q$)",
        );
        let _ = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_b') AS t(r text)$q$)",
        );
        let b2 = try_t("cw_b", "[{:cs/y 3}]");
        on("cw_b", "ROLLBACK");
        r.finish();
        assert_eq!(
            [a1, a2, a3, b1, b2],
            ["", "", "", "", ""].map(String::from),
            "no call fails (A: schema x, schema y, data; B: schema y, data)"
        );
        assert!(waited, "B's schema call waited for A's");
    }

    /// Writers of different (e, a) don't wait for each other.
    #[pg_test]
    fn writers_of_different_values_do_not_wait() {
        let Some(r) = Race::new("cw_apart") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :rc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :rc/n 1}]"), "e");
        let f = tempid(&r.t("cw_a", "[{:db/id \"f\" :rc/n 1}]"), "f");
        let (waited, err) = r.race(
            &format!("[[:db/add {e} :rc/n 2]]"),
            &format!("[[:db/add {f} :rc/n 3]]"),
        );
        r.finish();
        assert_eq!(err, "", "B commits");
        assert!(!waited, "B did not wait");
    }

    /// A store as 1.18.0 left it after re-asserting :color/red: the idents row
    /// points at a new entity N, the data at O. Returns (O, N).
    fn move_like_118(r: &Race, ident: &str) -> (i64, i64) {
        let sch = format!("mentat_{}", r.store);
        let o: i64 = get(
            "cw_a",
            &format!("SELECT entid FROM {sch}.idents WHERE ident = '{ident}'"),
        )
        .parse()
        .unwrap();
        let n: i64 = get("cw_a", &format!("nextval('{sch}.partition_user_seq')"))
            .parse()
            .unwrap();
        on(
            "cw_a",
            &format!(
                "UPDATE {sch}.idents SET entid = {n} WHERE ident = '{ident}'; \
                 UPDATE mentat.cache_generation SET gen = gen + 1 WHERE store_name = '{}'",
                r.store
            ),
        );
        (o, n)
    }

    /// A writer racing repair_moved_idents waits for it, then writes to the
    /// entity the repair pointed the ident back at, not to N: it resolves the
    /// ident only after the repair commits. Without the store key it didn't
    /// wait, wrote a ref to N with the idents it had cached, and once the
    /// repair committed moved_idents no longer listed the ident.
    #[pg_test]
    fn write_racing_repair_moved_idents_lands_on_the_owner() {
        let Some(r) = Race::new("cw_repair") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :c/color :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
              {:db/ident :color/red}]",
        );
        let (o, n) = move_like_118(&r, ":color/red");
        // B's cache has :color/red -> N.
        let car = tempid(
            &r.t("cw_b", "[{:db/id \"car\" :c/color :color/red}]"),
            "car",
        );
        let sch = format!("mentat_{}", r.store);
        let color = |e: i64| {
            get(
                "cw_a",
                &format!("SELECT v FROM {sch}.current_ref WHERE e = {e}"),
            )
        };
        assert_eq!(color(car), n.to_string(), "the split, before the repair");
        on("cw_a", "BEGIN");
        let rep = get(
            "cw_a",
            &format!(
                "SELECT string_agg(action, ',') FROM mentat.repair_moved_idents('{}', false)",
                r.store
            ),
        );
        let pid_b = get("cw_b", "pg_backend_pid()");
        Spi::run(&format!(
            "SELECT dblink_send_query('cw_b', $q$SELECT (t('{}', '[{{:db/id \"x\" :c/color :color/red}}]')::jsonb -> 'tempids' ->> 'x')$q$)",
            r.store
        ))
        .expect("send");
        let mut waited = false;
        for _ in 0..100 {
            waited = text(&format!(
                "SELECT wait_event_type FROM pg_stat_activity WHERE pid = {pid_b}"
            )) == "Lock";
            let busy: i32 = Spi::get_one("SELECT dblink_is_busy('cw_b')")
                .unwrap()
                .unwrap();
            if waited || busy == 0 {
                break;
            }
            Spi::run("SELECT pg_sleep(0.05)").unwrap();
        }
        on("cw_a", "COMMIT");
        let x = text("SELECT * FROM dblink_get_result('cw_b') AS t(r text)");
        let _ = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_b') AS t(r text)$q$)",
        );
        let x: i64 = x.parse().unwrap_or_else(|e| panic!("{x}: {e}"));
        let (car_color, x_color) = (color(car), color(x));
        let left = get(
            "cw_a",
            &format!("SELECT count(*) FROM mentat.moved_idents('{}')", r.store),
        );
        r.finish();
        assert_eq!(rep, "repaired");
        assert!(waited, "B waited for the repair");
        assert_eq!(
            car_color,
            o.to_string(),
            "the repair moved car's ref onto O"
        );
        assert_eq!(x_color, o.to_string(), "B's write landed on O, not N");
        assert_eq!(left, "0");
    }

    /// A real repair refuses REPEATABLE READ and SERIALIZABLE: its snapshot
    /// would predate the writers it waits for, so a ref one of them wrote to
    /// N would be left there with nothing listing it.
    #[pg_test]
    fn repair_moved_idents_refuses_a_snapshot_isolation_level() {
        let Some(r) = Race::new("cw_repair_iso") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :c/color :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
              {:db/ident :color/red}]",
        );
        let _ = move_like_118(&r, ":color/red");
        on(
            "cw_a",
            "CREATE OR REPLACE FUNCTION pg_temp.capture(stmt TEXT) RETURNS TEXT \
             LANGUAGE plpgsql AS $$ BEGIN EXECUTE stmt; RETURN ''; \
             EXCEPTION WHEN OTHERS THEN RETURN SQLERRM; END $$",
        );
        let mut errs = Vec::new();
        for level in ["repeatable read", "serializable"] {
            on("cw_a", &format!("BEGIN ISOLATION LEVEL {level}"));
            errs.push(get(
                "cw_a",
                &format!(
                    "pg_temp.capture($q$SELECT * FROM mentat.repair_moved_idents('{}', false)$q$)",
                    r.store
                ),
            ));
            on("cw_a", "ROLLBACK");
        }
        // A dry run reads only, so it may run at any level.
        on("cw_a", "BEGIN ISOLATION LEVEL REPEATABLE READ");
        let dry = get(
            "cw_a",
            &format!(
                "SELECT string_agg(action, ',') FROM mentat.repair_moved_idents('{}', true)",
                r.store
            ),
        );
        on("cw_a", "ROLLBACK");
        let left = get(
            "cw_a",
            &format!("SELECT count(*) FROM mentat.moved_idents('{}')", r.store),
        );
        r.finish();
        for e in &errs {
            assert!(e.contains("must run under READ COMMITTED"), "{e}");
        }
        assert_eq!(dry, "would repair");
        assert_eq!(left, "1", "nothing repaired");
    }

    /// A schema-changing writer that holds the store key (it started first)
    /// and a repair that waits for it can't deadlock: the repair takes the key
    /// before the generation row, which the writer locks after the key.
    #[pg_test]
    fn schema_write_racing_repair_moved_idents_does_not_deadlock() {
        let Some(r) = Race::new("cw_repair2") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :c/color :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
              {:db/ident :color/red}]",
        );
        move_like_118(&r, ":color/red");
        let st = r.store.clone();
        // B: a data call (store key shared), then the repair starts in A and
        // waits for B, then B changes schema (the generation row), commits.
        on("cw_b", "BEGIN");
        on(
            "cw_b",
            &format!("DO $d$ BEGIN PERFORM t('{st}', '[{{:db/id \"y\" :db/doc \"y\"}}]'); END $d$"),
        );
        let pid_a = get("cw_a", "pg_backend_pid()");
        Spi::run(&format!(
            "SELECT dblink_send_query('cw_a', $q$SELECT string_agg(action, ',') FROM mentat.repair_moved_idents('{st}', false)$q$)"
        ))
        .expect("send");
        let mut waited = false;
        for _ in 0..100 {
            waited = text(&format!(
                "SELECT wait_event_type FROM pg_stat_activity WHERE pid = {pid_a}"
            )) == "Lock";
            if waited {
                break;
            }
            Spi::run("SELECT pg_sleep(0.05)").unwrap();
        }
        let b = text(&format!(
            "SELECT pg_temp.capture($q$SELECT dblink_exec('cw_b', {}) $q$)",
            pgrx::spi::quote_literal(&format!(
                "DO $d$ BEGIN PERFORM t('{st}', '[{{:db/ident :c/size :db/valueType :db.type/long                  :db/cardinality :db.cardinality/one}}]'); END $d$"
            ))
        ));
        on("cw_b", "COMMIT");
        let rep = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_a') AS t(r text)$q$)",
        );
        let _ = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_a') AS t(r text)$q$)",
        );
        let left = get(
            "cw_a",
            &format!("SELECT count(*) FROM mentat.moved_idents('{st}')"),
        );
        let size = get(
            "cw_a",
            &format!("SELECT count(*) FROM mentat_{st}.schema WHERE ident = ':c/size'"),
        );
        r.finish();
        assert!(waited, "the repair waited for B's store key");
        assert_eq!(b, "", "B's schema call commits");
        assert_eq!(rep, "", "the repair finishes (no deadlock)");
        assert_eq!((left.as_str(), size.as_str()), ("0", "1"));
    }

    /// mentat_excise and rename_store lock the generation row too, so they take
    /// the store key first, as edn_t does. Before, `BEGIN; mentat_excise(..)`
    /// (generation row), then a repair queued for the key, then `t()` in the
    /// same transaction (wanting the key behind the repair) deadlocked.
    #[pg_test]
    fn excise_then_write_racing_repair_moved_idents_does_not_deadlock() {
        let Some(r) = Race::new("cw_repair3") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :c/color :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
              {:db/ident :c/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one} \
              {:db/ident :color/red} {:db/ident :color/doomed}]",
        );
        move_like_118(&r, ":color/red");
        let st = r.store.clone();
        on(
            "cw_a",
            &format!(
                "UPDATE mentat_{st}.partitions SET allow_excision = true WHERE name = 'db.part/user'"
            ),
        );
        let doomed = get(
            "cw_a",
            &format!("SELECT entid FROM mentat_{st}.idents WHERE ident = ':color/doomed'"),
        );
        // B: excise an entity with an idents row (bumps the generation row).
        on("cw_b", "BEGIN");
        on(
            "cw_b",
            &format!(
                "DO $d$ BEGIN PERFORM mentat_excise(ARRAY[{doomed}]::bigint[], '{st}', 'x'); END $d$"
            ),
        );
        // A: the repair queues behind B.
        let pid_a = get("cw_a", "pg_backend_pid()");
        Spi::run(&format!(
            "SELECT dblink_send_query('cw_a', $q$SELECT string_agg(action, ',') FROM mentat.repair_moved_idents('{st}', false)$q$)"
        ))
        .expect("send");
        let mut waited = false;
        for _ in 0..100 {
            waited = text(&format!(
                "SELECT wait_event_type FROM pg_stat_activity WHERE pid = {pid_a}"
            )) == "Lock";
            if waited {
                break;
            }
            Spi::run("SELECT pg_sleep(0.05)").unwrap();
        }
        // B: a write in the same transaction, then commit.
        let b = text(&format!(
            "SELECT pg_temp.capture($q$SELECT dblink_exec('cw_b', {}) $q$)",
            pgrx::spi::quote_literal(&format!(
                "DO $d$ BEGIN PERFORM t('{st}', '[{{:c/name \"after\" :c/color :color/red}}]'); END $d$"
            ))
        ));
        // The 1.19.0 upgrade tests read the log of excisions of all stores.
        on(
            "cw_b",
            &format!("DELETE FROM mentat.excision_log WHERE store_name = '{st}'"),
        );
        let _ = text(&format!(
            "SELECT pg_temp.capture($q$SELECT dblink_exec('cw_b', {}) $q$)",
            pgrx::spi::quote_literal("COMMIT")
        ));
        let rep = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_a') AS t(r text)$q$)",
        );
        let _ = text(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink_get_result('cw_a') AS t(r text)$q$)",
        );
        let left = get(
            "cw_a",
            &format!("SELECT count(*) FROM mentat.moved_idents('{st}')"),
        );
        r.finish();
        assert!(waited, "the repair waited for B");
        assert_eq!(b, "", "B's write after the excise commits (no deadlock)");
        assert_eq!(rep, "", "the repair finishes (no deadlock)");
        assert_eq!(left, "0");
    }

    /// Excision and an open writer of the same entity, in both orders. The
    /// excision waits for the writer and deletes what it wrote; a writer that
    /// comes second waits for the excision, and then its lookup ref names no
    /// entity. Nothing of the entity is left either way.
    #[pg_test]
    fn excision_leaves_nothing_of_an_open_writer() {
        let Some(r) = Race::new("cw_excise") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :x/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one \
               :db/unique :db.unique/identity} \
              {:db/ident :x/tag :db/valueType :db.type/string :db/cardinality :db.cardinality/many}]",
        );
        let st = r.store.clone();
        on(
            "cw_a",
            &format!("UPDATE mentat_{st}.partitions SET allow_excision = true"),
        );
        // Without a trace in the log of excisions of all stores, which the 1.19.0
        // upgrade tests read.
        on(
            "cw_a",
            &format!(
                "CREATE FUNCTION mentat_{st}.excise(e bigint) RETURNS void LANGUAGE sql AS $$ \
                   SELECT mentat_excise(ARRAY[e], '{st}'); \
                   DELETE FROM mentat.excision_log WHERE store_name = '{st}' $$"
            ),
        );
        let mut seen = Vec::new();
        for writer_first in [true, false] {
            let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :x/id \"gone\"}]"), "e");
            let write = format!("t('{st}', '[{{:db/id [:x/id \"gone\"] :x/tag [\"secret\"]}}]')");
            let excise = format!("mentat_{st}.excise({e})");
            let (waited, err) = if writer_first {
                r.race_sql(&write, &excise)
            } else {
                r.race_sql(&excise, &write)
            };
            let left = get(
                "cw_a",
                &format!(
                    "SELECT (SELECT count(*) FROM mentat_{st}.datoms WHERE e = {e}) \
                          + (SELECT count(*) FROM mentat_{st}.current_datoms WHERE e = {e})"
                ),
            );
            seen.push((waited, err, left));
        }
        // A snapshot from before the wait would miss the writer's rows.
        on("cw_a", "BEGIN ISOLATION LEVEL REPEATABLE READ");
        let snapshot = text(&format!(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink('cw_a', \
               'SELECT mentat_excise(ARRAY[2000000]::bigint[], ''{st}'')') AS t(r text)$q$)"
        ));
        on("cw_a", "ROLLBACK");
        r.finish();
        assert_eq!(seen[0], (true, String::new(), "0".into()), "writer first");
        assert!(seen[1].0, "the writer waited for the excision");
        assert!(seen[1].1.contains("lookup-ref-not-found"), "{}", seen[1].1);
        assert_eq!(seen[1].2, "0", "excision first");
        assert!(snapshot.contains("excision-isolation"), "{snapshot}");
    }

    const ORDER_SCHEMA: &str = "[{:db/ident :o/id :db/valueType :db.type/string \
           :db/cardinality :db.cardinality/one :db/unique :db.unique/identity} \
          {:db/ident :o/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
          {:db/ident :o/tag :db/valueType :db.type/string :db/cardinality :db.cardinality/many}]";

    /// Two sessions take turns changing the same datoms (#412). Each change has
    /// a larger tx than the one before it, so as-of any of them shows the values
    /// at that point: one value of a cardinality-one attribute, and a tag that
    /// comes and goes. In a store whose tx sequence still has the old CACHE 100
    /// too, where each session used to hand out ids from its own block.
    #[pg_test]
    fn tx_ids_follow_the_order_of_changes() {
        for cache in [1, 100] {
            let Some(r) = Race::new("cw_txorder") else {
                return;
            };
            let st = r.store.clone();
            on(
                "cw_a",
                &format!("ALTER SEQUENCE mentat_{st}.partition_tx_seq CACHE {cache}"),
            );
            r.t("cw_a", ORDER_SCHEMA);
            let e = tempid(&r.t("cw_b", "[{:db/id \"e\" :o/n 0}]"), "e");
            let mut seen = Vec::new();
            for i in 1..=6 {
                let c = if i % 2 == 0 { "cw_a" } else { "cw_b" };
                let op = if i % 2 == 0 { "retract" } else { "add" };
                let report = r.t(
                    c,
                    &format!("[[:db/add {e} :o/n {i}] [:db/{op} {e} :o/tag \"t\"]]"),
                );
                seen.push((i, report["db-after"]["basis-t"].as_i64().expect("tx")));
            }
            let as_of = |tx: i64, attr: &str| {
                get(
                    "cw_a",
                    &format!(
                        "q('{st}', '[:find [?v ...] :where [{e} :o/{attr} ?v]]', \
                           '{{\"asOf\": {tx}}}'::jsonb) -> 'result'"
                    ),
                )
            };
            let shown: Vec<_> = seen
                .iter()
                .map(|&(i, tx)| (i, as_of(tx, "n"), as_of(tx, "tag")))
                .collect();
            r.finish();
            assert!(seen.windows(2).all(|w| w[0].1 < w[1].1), "{seen:?}");
            for (i, n, tag) in shown {
                assert_eq!(n, format!("[{i}]"), "CACHE {cache}");
                assert_eq!(
                    tag,
                    if i % 2 == 0 { "[]" } else { "[\"t\"]" },
                    "CACHE {cache}"
                );
            }
        }
    }

    /// A retraction waits for an open assertion of the same value of a
    /// cardinality-many attribute, then retracts it, with a larger tx. A second
    /// value of the attribute doesn't wait.
    #[pg_test]
    fn writers_of_one_cardinality_many_value_wait() {
        let Some(r) = Race::new("cw_many") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/n 0}]"), "e");
        let add = |v: &str| format!("[[:db/add {e} :o/tag \"{v}\"]]");
        let same = r.race(&add("x"), &format!("[[:db/retract {e} :o/tag \"x\"]]"));
        let live = r.live("current_text", e, "o/tag");
        let log = get(
            "cw_a",
            &format!(
                "SELECT string_agg(added::text, ',' ORDER BY tx) \
                   FROM mentat_{}.datoms_text_new WHERE e = {e}",
                r.store
            ),
        );
        let other = r.race(&add("y"), &add("z"));
        r.finish();
        assert_eq!(same, (true, String::new()), "the retraction waited");
        assert!(live.is_empty(), "{live:?}");
        assert_eq!(log, "true,false", "asserted, then retracted");
        assert_eq!(other, (false, String::new()), "another value doesn't wait");
    }

    /// :db/retractEntity and lookup refs are resolved under the locks (#410):
    /// a write that commits while a retractEntity waits is retracted too, and a
    /// lookup ref to an entity retracted meanwhile names nothing.
    #[pg_test]
    fn retract_entity_and_lookup_refs_see_what_they_waited_for() {
        let Some(r) = Race::new("cw_retent") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let write = "[[:db/add [:o/id \"r\"] :o/n 5] [:db/add [:o/id \"r\"] :o/tag \"t\"]]";
        let retract = "[[:db/retractEntity [:o/id \"r\"]]]";
        let mut seen = Vec::new();
        for (a, b) in [(write, retract), (retract, write)] {
            let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/id \"r\"}]"), "e");
            let (waited, err) = r.race(a, b);
            let left = get(
                "cw_a",
                &format!(
                    "SELECT count(*) FROM mentat_{}.current_datoms WHERE e = {e}",
                    r.store
                ),
            );
            seen.push((waited, err, left));
        }
        r.finish();
        assert_eq!(seen[0], (true, String::new(), "0".into()), "write first");
        assert!(seen[1].0, "the write waited for the retraction");
        assert!(seen[1].1.contains("lookup-ref-not-found"), "{}", seen[1].1);
        assert_eq!(seen[1].2, "0", "retraction first");
    }

    /// A transaction function reads what it changes with no other writer
    /// running (#410), so a read-modify-write that returns a plain assertion
    /// loses no update.
    #[cfg(feature = "script")]
    #[pg_test]
    fn transaction_functions_run_alone() {
        let Some(r) = Race::new("cw_txfn") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        r.t(
            "cw_a",
            "[{:db/ident :o/inc :db/fn \"(fn [db id] \
                (let [n (ffirst (mentat.store/q db \
                          (quote [:find ?n :in $ ?id :where [?e :o/id ?id] [?e :o/n ?n]]) id))] \
                  [[:db/add [:o/id id] :o/n (+ n 1)]]))\"}]",
        );
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/id \"c\" :o/n 0}]"), "e");
        let call = "[[:o/inc \"c\"]]";
        let two = r.race(call, call);
        let plain = r.race("[[:db/add [:o/id \"c\"] :o/n 10]]", call);
        let live = r.live("current_long", e, "o/n");
        r.finish();
        assert_eq!(two, (true, String::new()));
        assert_eq!(plain, (true, String::new()));
        assert_eq!(live, vec!["11"], "0 + 1 + 1, then 10 + 1");
    }

    /// The store key the repair computes in plpgsql is the transactor's: an
    /// edn_t call holds it ("Mnt0" = 0x4d6e7430), in a mode the repair's
    /// ExclusiveLock conflicts with.
    #[pg_test]
    fn store_key_in_sql_matches_the_transactor() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT edn_t('[{:db/id \"k\" :db/doc \"k\"}]')").unwrap();
        let held: String = Spi::get_one(
            "SELECT string_agg(to_hex(classid::int8) || ' ' || to_hex(objid::int8) || ' ' || mode, ',') \
               FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory' \
                AND objsubid = 2 AND classid = 1299084336",
        )
        .unwrap()
        .unwrap();
        let (ns, h) = crate::functions::write_locks::store_key(0);
        assert_eq!(held, format!("{ns:x} {h:x} RowExclusiveLock"));
        // The repair's computation, from the function's source.
        let src = include_str!("../sql/32_moved_idents.sql");
        let a = src.find("        h := 2166136261;").unwrap();
        let b = src[a..].find("        -- Then make").unwrap() + a;
        let block = format!(
            "DO $d$ DECLARE sid BIGINT := 0; h BIGINT; BEGIN {} END $d$",
            &src[a..b]
        );
        Spi::run(&block).unwrap();
        let mine: String = Spi::get_one(
            "SELECT string_agg(to_hex(classid::int8) || ' ' || to_hex(objid::int8), ',') \
               FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory' \
                AND objsubid = 2 AND classid = 1299084336 AND mode = 'ExclusiveLock'",
        )
        .unwrap()
        .unwrap();
        assert_eq!(mine, format!("{ns:x} {h:x}"), "the key edn_t took");
        for sid in [1_i64, 7, 1 << 40, -1] {
            let block = format!(
                "DO $d$ DECLARE sid BIGINT := {sid}; h BIGINT; BEGIN {} \
                 PERFORM set_config('pgm.h', h::text, true); END $d$",
                &src[a..src[a..]
                    .find("        PERFORM pg_advisory_xact_lock")
                    .unwrap()
                    + a]
            );
            Spi::run(&block).unwrap();
            let h: i64 = Spi::get_one("SELECT current_setting('pgm.h')::int8")
                .unwrap()
                .unwrap();
            assert_eq!(
                h,
                i64::from(crate::functions::write_locks::store_key(sid).1),
                "store_id {sid}"
            );
        }
    }

    /// A session that loaded the library of 1.22.0 before an upgrade keeps it. It
    /// holds the store's key SHARE while it writes, and takes none of the keys of
    /// this version for what it writes, so a writer waits for it.
    #[pg_test]
    fn a_writer_waits_for_a_session_with_the_old_library() {
        let Some(r) = Race::new("cw_old_lib") else {
            return;
        };
        let id: i64 = get(
            "cw_a",
            "SELECT store_id FROM mentat.stores WHERE store_name = 'cw_old_lib'",
        )
        .parse()
        .expect("store_id");
        let (ns, h) = crate::functions::write_locks::store_key(id);
        let (waited, err) = r.race_sql(
            &format!("pg_advisory_xact_lock_shared({}, {})", ns as i32, h as i32),
            "t('cw_old_lib', '[{:db/doc \"new\"}]')",
        );
        r.finish();
        assert_eq!((waited, err.as_str()), (true, ""));
    }

    /// Two transactions that add a value to one cardinality-many attribute of one
    /// entity, and then several, in a later call: they write different values, so
    /// neither waits. (Each waited for the other to give the attribute up.)
    #[pg_test]
    fn adding_one_value_and_then_several_does_not_deadlock() {
        let Some(r) = Race::new("cw_several") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/id \"e\"}]"), "e");
        for c in ["cw_a", "cw_b"] {
            on(c, "BEGIN");
            on(c, "SET LOCAL lock_timeout = '3s'");
            r.t(c, &format!("[[:db/add {e} :o/tag \"{c}1\"]]"));
        }
        for c in ["cw_a", "cw_b"] {
            r.t(
                c,
                &format!("[[:db/add {e} :o/tag \"{c}2\"] [:db/add {e} :o/tag \"{c}3\"]]"),
            );
        }
        on("cw_a", "COMMIT");
        on("cw_b", "COMMIT");
        let live = r.live("current_text", e, "o/tag").len();
        r.finish();
        assert_eq!(live, 6);
    }

    /// A retractEntity that waits for a writer of the entity retracts what that one
    /// wrote, not what it had read before it waited.
    #[pg_test]
    fn retract_entity_retracts_what_it_waited_for() {
        let Some(r) = Race::new("cw_doomed") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/n 1}]"), "e");
        let (waited, err) = r.race(
            &format!("[[:db/add {e} :o/n 2]]"),
            &format!("[[:db/retractEntity {e}]]"),
        );
        let live = r.live("current_long", e, "o/n");
        r.finish();
        assert_eq!((waited, err.as_str()), (true, ""));
        assert_eq!(live, Vec::<String>::new());
    }

    /// A transaction that retracts an ident has the store to itself: another can be
    /// about to write a ref to the entity by that name.
    #[pg_test]
    fn a_writer_waits_for_the_retraction_of_an_ident() {
        let Some(r) = Race::new("cw_ident") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :c/color :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
              {:db/ident :color/red}]",
        );
        let (waited, err) = r.race(
            "[[:db/retract :color/red :db/ident :color/red]]",
            "[{:c/color :color/red}]",
        );
        r.finish();
        assert_eq!((waited, err.as_str()), (true, ""));
    }

    /// A transaction that makes an attribute cardinality-one keeps writers of the
    /// attribute out until it ends, also if the rest of it needs so many keys that it
    /// lets go of what it has and locks whole attributes.
    #[pg_test]
    fn an_alteration_beside_much_data_keeps_its_lock() {
        let Some(r) = Race::new("cw_pin") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/tag \"x\"}]"), "e");
        let data: String = (0..100).map(|i| format!("{{:o/n {i}}} ")).collect();
        let (waited, err) = r.race(
            &format!("[{{:db/ident :o/tag :db/cardinality :db.cardinality/one}} {data}]"),
            &format!("[[:db/add {e} :o/tag \"y\"]]"),
        );
        let live = r.live("current_text", e, "o/tag");
        r.finish();
        assert_eq!((waited, err.as_str()), (true, ""));
        assert_eq!(live, vec!["y"], "one value, B's");
    }

    /// The repair functions of the log and the current state wait for the store's open
    /// writers, and a real repair refuses a snapshot from before that wait.
    #[pg_test]
    fn repairs_wait_for_open_writers() {
        let Some(r) = Race::new("cw_fix") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let id = get(
            "cw_a",
            "SELECT store_id FROM mentat.stores WHERE store_name = 'cw_fix'",
        );
        let real = "(SELECT count(*) FROM mentat.repair_tx_order('cw_fix', false))";
        let mut waited = Vec::new();
        for repair in [
            real.to_string(),
            format!("mentat.rebuild_current_projection({id})"),
        ] {
            // On a new entity: the repair would wait for a row that is being changed
            // without the store's key too.
            waited.push(r.race_sql("t('cw_fix', '[{:o/n 1}]')", &repair));
        }
        on("cw_a", "BEGIN ISOLATION LEVEL REPEATABLE READ");
        let snapshot = text(&format!(
            "SELECT pg_temp.capture($q$SELECT * FROM dblink('cw_a', \
               $s$SELECT {real}$s$) AS t(r bigint)$q$)"
        ));
        on("cw_a", "ROLLBACK");
        r.finish();
        assert_eq!(waited, vec![(true, String::new()), (true, String::new())]);
        assert!(
            snapshot.contains("must run under READ COMMITTED"),
            "{snapshot}"
        );
    }

    /// A writer that comes while its store is being dropped waits, and then hears that
    /// there is no such store.
    #[pg_test]
    fn a_writer_of_a_store_being_dropped_finds_no_store() {
        let Some(r) = Race::new("cw_drop") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        r.t("cw_b", "[{:o/n 1}]");
        let (waited, err) = r.race_sql("drop_store('cw_drop')", "t('cw_drop', '[{:o/n 2}]')");
        r.finish();
        assert!(waited, "B waited for A");
        assert!(err.contains(":db.error/store-not-found"), "{err}");
    }

    /// A writer decides by an attribute's ident whether it notifies a subscription, so
    /// it waits for a transaction that is renaming the attribute.
    #[pg_test]
    fn a_writer_waits_for_the_rename_of_its_attribute() {
        let Some(r) = Race::new("cw_rename") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let e = tempid(&r.t("cw_a", "[{:db/id \"e\" :o/n 1}]"), "e");
        let a = get(
            "cw_a",
            "SELECT entid FROM mentat_cw_rename.schema WHERE ident = ':o/n'",
        );
        let raced = r.race(
            "[{:db/id :o/n :db/ident :o/renamed}]",
            &format!("[[:db/add {e} {a} 2]]"),
        );
        let live = r.live("current_long", e, "o/renamed");
        r.finish();
        assert_eq!(raced, (true, String::new()));
        assert_eq!(live, vec!["2"]);
    }

    /// The advisory locks a transaction holds, by namespace (classid) and mode.
    fn held_locks() -> Vec<(String, String, i64)> {
        Spi::connect(|c| {
            c.select(
                "SELECT to_hex(classid::int8), mode, count(*) FROM pg_locks \
                 WHERE pid = pg_backend_pid() AND locktype = 'advisory' AND objsubid = 2 \
                 GROUP BY 1, 2 ORDER BY 1, 2",
                None,
                &[],
            )
            .unwrap()
            .map(|r| {
                (
                    r.get::<String>(1).unwrap().unwrap(),
                    r.get::<String>(2).unwrap().unwrap(),
                    r.get::<i64>(3).unwrap().unwrap(),
                )
            })
            .collect()
        })
    }

    /// Per-namespace lock counts gained since `before`.
    fn gained(before: &[(String, String, i64)]) -> Vec<String> {
        held_locks()
            .into_iter()
            .filter_map(|(ns, mode, n)| {
                let was = before
                    .iter()
                    .find(|(b, m, _)| *b == ns && *m == mode)
                    .map_or(0, |b| b.2);
                (n > was).then(|| format!("{ns} {mode} +{}", n - was))
            })
            .collect()
    }

    /// One transaction's keys, in one backend (a pgrx test is one transaction,
    /// so counts are deltas): each written attribute ROW EXCLUSIVE (which writers
    /// don't conflict on), each cardinality-one
    /// (e, a) and unique value exclusive. Over the budget (max_locks_per_transaction
    /// per-value keys) the attributes are locked exclusive instead, and the
    /// transaction still commits.
    #[pg_test]
    fn transaction_takes_value_keys_or_whole_attribute() {
        crate::ensure_extension_loaded();
        Spi::run(
            "SELECT edn_t('[{:db/ident :bl/email :db/valueType :db.type/string \
               :db/cardinality :db.cardinality/one :db/unique :db.unique/identity} \
               {:db/ident :bl/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]')",
        )
        .unwrap();
        // ATTR "Mnt1", UNIQUE "Mnt2", EA "Mnt3".
        let before = held_locks();
        Spi::run("SELECT edn_t('[{:db/id \"a\" :bl/email \"a@x\" :bl/n 1}]')").unwrap();
        assert_eq!(
            gained(&before),
            vec![
                "4d6e7430 RowExclusiveLock +1",
                "4d6e7431 RowExclusiveLock +2",
                "4d6e7432 ExclusiveLock +1",
                "4d6e7433 ExclusiveLock +2"
            ]
        );
        let budget: i64 = Spi::get_one("SELECT current_setting('max_locks_per_transaction')::int8")
            .unwrap()
            .unwrap();
        let tx: String = (0..budget)
            .map(|i| format!("{{:bl/email \"b{i}@x\" :bl/n {i}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        let before = held_locks();
        let report = Spi::get_one::<String>(&format!("SELECT edn_t('[{tx}]')"))
            .unwrap()
            .unwrap();
        assert!(
            report.contains(&format!("\"datoms_asserted\":{}", 2 * budget)),
            "{report}"
        );
        // Both attributes whole, exclusive; no per-value keys.
        assert_eq!(gained(&before), vec!["4d6e7431 ExclusiveLock +2"]);
    }

    /// A write refreshes the on_write views in the order of their triggers' names.
    /// restore_triggers() refreshed them in the order they were made: the two then
    /// waited for each other's view.
    #[pg_test]
    fn restore_triggers_does_not_deadlock_with_a_writer() {
        let Some(r) = Race::new("cw_views") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        for view in ["b", "a"] {
            get(
                "cw_a",
                &format!("materialize('cw_views', '{view}', '[:find ?v :where [_ :o/n ?v]]', 'on_write')"),
            );
        }
        // The writer stops here, between the refresh of a and that of b.
        on(
            "cw_a",
            "CREATE FUNCTION mentat_cw_views.pause() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               PERFORM pg_advisory_xact_lock_shared(4711); RETURN NULL; END $$",
        );
        on(
            "cw_a",
            "CREATE TRIGGER mentat_matview_trg_aa AFTER INSERT OR DELETE ON mentat_cw_views.datoms \
             FOR EACH STATEMENT EXECUTE FUNCTION mentat_cw_views.pause()",
        );
        Spi::run("SELECT pg_advisory_lock(4711)").expect("pause");
        // If there is a deadlock, it is the writer that fails.
        on("cw_a", "SET deadlock_timeout = '1min'");
        on("cw_b", "SET deadlock_timeout = '10ms'");
        send("cw_b", "SELECT t('cw_views', '[{:o/n 1}]')");
        assert!(waits("cw_b"), "the writer is paused");
        send("cw_a", "SELECT mentat.restore_triggers()::text");
        assert!(waits("cw_a"), "restore_triggers() waits for the writer");
        Spi::run("SELECT pg_advisory_unlock(4711)").expect("go on");
        let writer = error_of("cw_b");
        let restore = error_of("cw_a");
        r.finish();
        assert_eq!((writer.as_str(), restore.as_str()), ("", ""));
    }

    /// restore_triggers() makes nothing again that another session is removing. (It failed
    /// with "tuple concurrently updated".)
    #[pg_test]
    fn restore_triggers_waits_for_a_removal() {
        let Some(r) = Race::new("cw_gone") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let query = "[:find ?v :where [_ :o/n ?v]]";
        get(
            "cw_a",
            &format!("subscribe('cw_gone', 'cw_gone', '{query}')"),
        );
        get(
            "cw_a",
            &format!("materialize('cw_gone', 'v', '{query}', 'on_write')"),
        );
        let raced: Vec<(bool, String)> = [
            "unsubscribe('cw_gone', 'cw_gone')",
            "drop_matview('cw_gone', 'v')",
        ]
        .iter()
        .map(|remove| r.race_sql(remove, "mentat.restore_triggers()"))
        .collect();
        let left = get(
            "cw_a",
            "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'mentat_cw_gone.datoms'::regclass \
              AND tgname ~ '^mentat_(sub|matview)_trg_'",
        );
        r.finish();
        assert_eq!(raced, vec![(true, String::new()), (true, String::new())]);
        assert_eq!(left, "0");
    }

    /// An on_write view has what a transaction wrote that was open when it was made: no
    /// write gets in between its first rows and its trigger.
    #[pg_test]
    fn an_on_write_view_has_the_rows_of_an_open_writer() {
        let Some(r) = Race::new("cw_first") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let raced = r.race_sql(
            "t('cw_first', '[{:o/n 1}]')",
            "materialize('cw_first', 'v', '[:find ?v :where [_ :o/n ?v]]', 'on_write')",
        );
        let rows = get(
            "cw_a",
            "SELECT string_agg(v::text, ',') FROM mentat_cw_first.v",
        );
        r.finish();
        assert_eq!(raced, (true, String::new()));
        assert_eq!(rows, "1");
    }

    /// subscribe() holds nothing while it waits for the store's writers, so one of them can
    /// make a subscription of the same name first.
    #[pg_test]
    fn subscribe_waits_holding_nothing() {
        let Some(r) = Race::new("cw_first_sub") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let subscribe =
            "SELECT subscribe('cw_first_sub', 'cw_first', '[:find ?v :where [_ :o/n ?v]]')";
        on("cw_a", "BEGIN");
        r.t("cw_a", "[{:o/n 1}]");
        send("cw_b", subscribe);
        let waited = waits("cw_b");
        send("cw_a", subscribe);
        let writer = error_of("cw_a");
        on("cw_a", "COMMIT");
        let second = error_of("cw_b");
        r.finish();
        assert_eq!((waited, writer.as_str()), (true, ""));
        assert!(second.contains("already exists"), "{second}");
    }

    /// Only an error that the query itself makes says that the query is broken, and that
    /// removing it helps. A timeout or a cancel is reported as it is.
    #[pg_test]
    fn a_query_that_is_cancelled_is_not_called_broken() {
        let Some(r) = Race::new("cw_trial") else {
            return;
        };
        r.t("cw_a", ORDER_SCHEMA);
        let query = "[:find ?v :where [_ :o/n ?v]]";
        let mut errors = Vec::new();
        for (make, remove) in [
            (
                format!("subscribe('cw_trial', 'cw_old', '{query}')"),
                "unsubscribe('cw_trial', 'cw_old')",
            ),
            (
                format!("materialize('cw_trial', 'v', '{query}', 'on_write')"),
                "drop_matview('cw_trial', 'v')",
            ),
        ] {
            get("cw_a", &make);
            // The queries read this table, and nothing before them does.
            on("cw_a", "BEGIN");
            on("cw_a", "LOCK TABLE mentat_cw_trial.current_long");
            for setting in ["statement_timeout", "lock_timeout"] {
                on("cw_b", &format!("SET {setting} = '300ms'"));
                for sql in [
                    &format!("SELECT subscribe('cw_trial', 'cw_new', '{query}')"),
                    "SELECT mentat.restore_triggers()::text",
                    "DELETE FROM mentat_cw_trial.datoms WHERE false",
                ] {
                    send("cw_b", sql);
                    errors.push((setting, sql.to_string(), error_of("cw_b")));
                }
                on("cw_b", &format!("RESET {setting}"));
            }
            on("cw_a", "ROLLBACK");
            get("cw_a", remove);
        }
        let left = get(
            "cw_a",
            "SELECT count(*) FROM mentat.subscriptions WHERE name = 'cw_new'",
        );
        r.finish();
        for (setting, sql, error) in errors {
            let cause = setting.replace('_', " ");
            assert_eq!(
                error,
                format!("canceling statement due to {cause}"),
                "{sql}"
            );
        }
        assert_eq!(left, "0");
    }

    /// A listener ends on the current result, whichever session wrote it. Each
    /// session used to skip a result equal to the last one it sent itself, so
    /// after 1 (A), 2 (B), 1 (A) the listener was left with 2.
    #[pg_test]
    fn a_listener_ends_on_the_current_result() {
        let Some(r) = Race::new("cw_sub") else {
            return;
        };
        r.t(
            "cw_a",
            "[{:db/ident :s/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        let e = r.t("cw_a", "[{:db/id \"e\" :s/n 0}]")["tempids"]["e"].clone();
        for (name, token_only) in [("cw_sub_r", false), ("cw_sub_t", true)] {
            get(
                "cw_a",
                &format!(
                "subscribe('cw_sub', '{name}', '[:find ?n . :where [_ :s/n ?n]]', {token_only})"
            ),
            );
            on("cw_b", &format!("LISTEN mentat_{name}"));
        }
        let mut heard: Vec<(String, serde_json::Value)> = Vec::new();
        // Everything sent before `want` more messages are in, within 10 s.
        let mut listen = |want: usize| {
            let until = heard.len() + want;
            for _ in 0..200 {
                get("cw_b", "1");
                let new = Spi::get_one::<pgrx::JsonB>(
                    "SELECT coalesce(jsonb_agg(jsonb_build_array(notify_name, extra)), '[]') \
                     FROM dblink_get_notify('cw_b')",
                )
                .expect("notify")
                .expect("notify");
                for n in new.0.as_array().expect("array") {
                    let payload = n[1].as_str().expect("payload");
                    let payload = serde_json::from_str(payload).expect("JSON payload");
                    heard.push((n[0].as_str().expect("channel").to_string(), payload));
                }
                if heard.len() >= until {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let of = |channel: &str, key: &str| -> Vec<serde_json::Value> {
                let of = heard.iter().filter(|(c, _)| c == channel);
                of.map(|(_, p)| p[key].clone()).collect()
            };
            (
                of("mentat_cw_sub_r", "result"),
                of("mentat_cw_sub_t", "hash"),
            )
        };
        let set = |c: &str, n: i64| r.t(c, &format!("[[:db/add {e} :s/n {n}]]"));

        set("cw_a", 1);
        set("cw_b", 2);
        set("cw_a", 1);
        let (results, hashes) = listen(6);
        assert_eq!(results, [1, 2, 1]);
        assert!(hashes.len() == 3 && hashes[0] == hashes[2] && hashes[0] != hashes[1]);

        // Within one transaction too, where PostgreSQL drops equal payloads.
        on("cw_a", "BEGIN");
        for n in [5, 6, 5] {
            set("cw_a", n);
        }
        on("cw_a", "COMMIT");
        let (results, hashes) = listen(6);
        assert_eq!(results, [1, 2, 1, 5, 6, 5]);
        assert!(hashes.len() == 6 && hashes[3] == hashes[5] && hashes[3] != hashes[4]);

        // A change of the schema notifies, and one of an attribute that the query
        // doesn't read is silent: transactions that notify commit one at a time.
        r.t(
            "cw_a",
            "[{:db/ident :s/other :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        );
        r.t("cw_a", &format!("[[:db/add {e} :s/other 1]]"));
        r.t(
            "cw_a",
            &format!("[[:db/add {e} :s/other 2] [:db/add {e} :s/n 7]]"),
        );
        assert_eq!(listen(4).0, [1, 2, 1, 5, 6, 5, 5, 7]);
        // An old snapshot can hide what an attribute is called now, so such a transaction
        // always notifies.
        for (level, n) in [("REPEATABLE READ", 4), ("SERIALIZABLE", 5)] {
            on("cw_a", &format!("BEGIN ISOLATION LEVEL {level}"));
            r.t("cw_a", &format!("[[:db/add {e} :s/other {n}]]"));
            on("cw_a", "COMMIT");
        }
        assert_eq!(listen(4).0, [1, 2, 1, 5, 6, 5, 5, 7, 7, 7]);
        // But not if a trigger of the user's writes to the store as well.
        on(
            "cw_a",
            "CREATE FUNCTION mentat_cw_sub.also() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               IF pg_trigger_depth() = 1 THEN DELETE FROM mentat_cw_sub.datoms WHERE false; END IF; \
               RETURN NULL; END $$",
        );
        on(
            "cw_a",
            "CREATE TRIGGER also AFTER INSERT ON mentat_cw_sub.datoms \
             FOR EACH STATEMENT EXECUTE FUNCTION mentat_cw_sub.also()",
        );
        r.t("cw_a", &format!("[[:db/add {e} :s/other 3]]"));
        assert_eq!(listen(2).0, [1, 2, 1, 5, 6, 5, 5, 7, 7, 7, 7]);
        r.finish();
    }
}
