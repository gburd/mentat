// mentat_excise (#396): excision removed an entity's rows from the datom log
// only. The current-state projection, which every current-time read serves
// from, kept them, so edn_q, pull and entity() still returned the excised
// values. The fulltext copy table kept its text.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn text(sql: &str) -> String {
        Spi::get_one::<String>(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_default()
    }

    fn json(sql: &str) -> serde_json::Value {
        Spi::get_one::<pgrx::JsonB>(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .map(|j| j.0)
            .unwrap_or_default()
    }

    /// After mentat_excise(X), nothing reads X's values: q (current, as-of
    /// and a [?e ?a ?v ?tx ?added] history pattern), pull, entity, export,
    /// fulltext search, the projection and the fulltext copy table. Another
    /// entity's data stays. On the default store and on a named store.
    #[pg_test]
    fn excised_entity_is_gone_everywhere() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema");
        Spi::run("UPDATE mentat.partitions SET allow_excision = true").expect("allow");
        Spi::run("SELECT create_store('exc_s')").expect("create_store");
        Spi::run("UPDATE mentat_exc_s.partitions SET allow_excision = true").expect("allow");
        for store in ["default", "exc_s"] {
            let sch = if store == "default" {
                "mentat".to_string()
            } else {
                format!("mentat_{store}")
            };
            let t = |edn: &str| -> serde_json::Value {
                let out = text(&format!(
                    "SELECT t('{store}', '{}')",
                    edn.replace('\'', "''")
                ));
                serde_json::from_str(&out).expect("tx report")
            };
            let q = |query: &str, inputs: &str| -> serde_json::Value {
                json(&format!(
                    "SELECT q('{store}', '{}', '{inputs}'::jsonb)",
                    query.replace('\'', "''")
                ))["result"]
                    .clone()
            };
            t("[{:db/ident :x/name :db/valueType :db.type/string \
                 :db/cardinality :db.cardinality/one :db/unique :db.unique/identity} \
                {:db/ident :x/bio :db/valueType :db.type/string \
                 :db/cardinality :db.cardinality/one :db/fulltext true} \
                {:db/ident :x/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
                {:db/ident :x/tag :db/valueType :db.type/keyword :db/cardinality :db.cardinality/many}]");
            let r = t(
                "[{:db/id \"x\" :x/name \"Xavier\" :x/bio \"secret zebra memoir\" \
                         :x/n 1 :x/tag [:k/a :k/b]} \
                        {:db/id \"y\" :x/name \"Yolanda\" :x/bio \"public giraffe notes\" :x/n 2}]",
            );
            let (x, y) = (
                r["tempids"]["x"].as_i64().expect("x"),
                r["tempids"]["y"].as_i64().expect("y"),
            );
            let t_x = r["db-after"]["basis-t"].as_i64().expect("basis-t");
            t(&format!(
                "[[:db/add {x} :x/n 3] [:db/retract {x} :x/tag :k/b]]"
            ));

            let out = text(&format!(
                "SELECT mentat_excise(ARRAY[{x}]::BIGINT[], '{store}')"
            ));
            assert!(out.contains("\"excised\":1"), "{store}: {out}");

            let none = serde_json::json!([]);
            let by_e = format!("[:find ?a ?v :where [{x} ?a ?v]]");
            assert_eq!(q(&by_e, "{}"), none, "{store}: q");
            assert_eq!(
                q(&by_e, &format!("{{\"asOf\": {t_x}}}")),
                none,
                "{store}: as-of"
            );
            let hist = format!("[:find ?a ?v ?tx ?op :where [{x} ?a ?v ?tx ?op]]");
            assert_eq!(q(&hist, "{}"), none, "{store}: history pattern");
            assert_eq!(
                q("[:find ?e :where [?e :x/name \"Xavier\"]]", "{}"),
                none,
                "{store}: by value"
            );
            assert_eq!(
                q(
                    "[:find ?e :where [(fulltext $ :x/bio \"zebra\") [[?e ?v]]]]",
                    "{}"
                ),
                none,
                "{store}: fulltext"
            );
            let p = json(&format!("SELECT pull('{store}', '[*]', {x})"));
            assert!(
                p.get(":x/name").is_none() && p.get(":x/n").is_none(),
                "{store}: {p}"
            );
            let ent = json(&format!("SELECT entity('{store}', {x})"));
            assert_eq!(ent, serde_json::json!({":db/id": x}), "{store}: {ent}");
            if store == "default" {
                let export = text(&format!("SELECT mentat.export_edn(ARRAY[{x}])"));
                assert!(!export.contains("Xavier"), "{export}");
                assert!(!text("SELECT mentat.export_all_edn()").contains("zebra"));
            }
            let leftover = Spi::get_one::<i64>(&format!(
                "SELECT (SELECT count(*) FROM {sch}.current_datoms WHERE e = {x}) \
                      + (SELECT count(*) FROM {sch}.datoms WHERE e = {x}) \
                      + (SELECT count(*) FROM {sch}.fulltext WHERE text_value LIKE '%zebra%')"
            ))
            .unwrap()
            .unwrap();
            assert_eq!(leftover, 0, "{store}: rows left for the excised entity");

            // The other entity is untouched.
            assert_eq!(
                q(
                    "[:find ?e . :where [(fulltext $ :x/bio \"giraffe\") [[?e ?v]]]]",
                    "{}"
                ),
                serde_json::json!(y),
                "{store}"
            );
            let p = json(&format!("SELECT pull('{store}', '[:x/name :x/n]', {y})"));
            assert_eq!(p[":x/name"], "Yolanda", "{store}: {p}");

            // An enum entity's ident goes with it.
            let r = t("[{:db/id \"k\" :db/ident :color/mauve}]");
            let k = r["tempids"]["k"].as_i64().expect("k");
            text(&format!(
                "SELECT mentat_excise(ARRAY[{k}]::BIGINT[], '{store}')"
            ));
            assert_eq!(
                q("[:find ?e . :where [?e :db/ident :color/mauve]]", "{}"),
                serde_json::Value::Null,
                "{store}: ident"
            );
            let idents = Spi::get_one::<i64>(&format!(
                "SELECT count(*) FROM {sch}.idents WHERE ident = ':color/mauve'"
            ))
            .unwrap()
            .unwrap();
            assert_eq!(idents, 0, "{store}");
        }
        assert_eq!(
            Spi::get_one::<i64>("SELECT mentat.verify_current_projection(0)")
                .unwrap()
                .unwrap(),
            0
        );
        Spi::run("SELECT drop_store('exc_s')").expect("drop_store");
    }

    /// The values of the entities in `ids` that a rebuild and a repair name in a WARNING, and
    /// the names under which mentat.excision_log has them.
    fn named(store: &str) -> (String, String) {
        let schema = if store == "default" {
            "mentat".to_string()
        } else {
            format!("mentat_{store}")
        };
        let id = "SELECT store_id FROM mentat.stores WHERE store_name = $1";
        let id = Spi::get_one_with_args::<i64>(id, &[store.into()])
            .expect("store_id")
            .expect("store_id");
        let (ids, names) =
            crate::functions::excision::excised_contradictions(id, &schema).expect("named");
        let ids: Vec<i64> = ids.into_iter().collect();
        let values = Spi::get_one_with_args::<String>(
            "SELECT string_agg(v, ',' ORDER BY v) FROM ids WHERE e = ANY ($1)",
            &[ids.into()],
        );
        let names: Vec<String> = names.into_iter().collect();
        (values.expect("values").unwrap_or_default(), names.join(","))
    }

    /// Up to 1.22.0 an excision could miss what another transaction was writing: the log
    /// kept it, and the current state didn't. A rebuild and a repair name the entities and
    /// delete nothing. In the default store they don't bring it back. In a named store the
    /// excision may have been another's, so they do.
    #[pg_test]
    fn a_rebuild_deletes_nothing_that_an_excision_left() {
        crate::ensure_extension_loaded();
        // The default store's key first: a transaction that writes and then asks for it can
        // deadlock with another test's.
        Spi::run("SELECT mentat._start_rebuild(0)").expect("lock");
        Spi::run("SELECT create_store('exl')").expect("create_store");
        Spi::run("UPDATE mentat_exl.partitions SET allow_excision = true").expect("allow");
        for (n, store, repair) in [
            (1, "default", "SELECT mentat.rebuild_current_projection(0)"),
            (
                2,
                "default",
                "SELECT mentat.repair_tx_order('default', false, 'log')",
            ),
            (
                3,
                "exl",
                "SELECT mentat.rebuild_current_projection(store_id) FROM mentat.stores \
                  WHERE store_name = 'exl'",
            ),
            (
                4,
                "exl",
                "SELECT mentat.repair_tx_order('exl', false, 'log')",
            ),
        ] {
            let sql = |sql: &str| {
                let schema = if store == "default" {
                    "mentat"
                } else {
                    "mentat_exl"
                };
                sql.replace("{s}", schema)
                    .replace("{store}", store)
                    .replace("{a}", &format!(":x/ssn{n}"))
            };
            let run = |stmt: &str| Spi::run(&sql(stmt)).unwrap_or_else(|e| panic!("{stmt}: {e}"));
            let get = |query: &str| text(&sql(query));
            run(
                "SELECT t('{store}', '[{:db/ident {a} :db/valueType :db.type/string \
                                        :db/cardinality :db.cardinality/one :db/fulltext true}]')",
            );
            for name in ["before", "retracted", "retired", "again", "import"] {
                run(&format!("SELECT t('{{store}}', '[{{{{a}} \"{name}\"}}]')"));
                if name.starts_with("ret") {
                    run(
                        "SELECT t('{store}', format('[[:db/retract %s {a} %s]]', e, to_json(v))) \
                           FROM {s}.current_text WHERE v LIKE 'ret%'",
                    );
                }
            }
            run(
                "CREATE TEMP TABLE ids ON COMMIT DROP AS SELECT e, v FROM {s}.datoms_text_new \
                  WHERE added AND a = (SELECT entid FROM {s}.schema WHERE ident = '{a}')",
            );
            // An excision by 1.22.0 that missed two open transactions: one had asserted
            // "before", the other had retracted "retracted".
            run("INSERT INTO mentat.excision_log (store_name, entity_ids) \
                 SELECT '{store}', array_agg(e) FROM ids WHERE v <> 'retired'");
            run(
                "DELETE FROM {s}.datoms_text_new d USING ids WHERE d.e = ids.e \
                    AND NOT (d.v IN ('before', 'retired') OR d.v = 'retracted' AND NOT d.added)",
            );
            run("DELETE FROM {s}.current_text WHERE e IN (SELECT e FROM ids)");
            // Written since then, and then lost from the current state.
            run(
                "SELECT t('{store}', format('[[:db/add %s {a} \"imported\"]]', e)) \
                   FROM ids WHERE v = 'import'",
            );
            run("DELETE FROM {s}.current_text WHERE v = 'imported' AND e IN (SELECT e FROM ids)");
            run(
                "SELECT t('{store}', format('[[:db/add %s {a} \"on purpose\"]]', e)) \
                   FROM ids WHERE v = 'again'",
            );

            let current = "SELECT string_agg(v, ',' ORDER BY v) FROM {s}.current_text \
                            WHERE a = (SELECT entid FROM {s}.schema WHERE ident = '{a}')";
            let log = current.replace("current_text", "datoms_text_new");
            let logged = "before,imported,on purpose,retired,retired,retracted";
            assert_eq!(get(current), "on purpose", "{n}");
            assert_eq!(get(&log), logged, "{n}");
            assert_eq!(
                named(store),
                ("before,import,retracted".to_string(), store.to_string()),
                "{n}"
            );
            let actions = "SELECT string_agg(split_part(action, ':', 1), ',' ORDER BY v) \
                             FROM mentat.repair_tx_order('{store}') JOIN ids ON e = entity";
            let (listed, live) = if store == "default" {
                ("excised,excised", "on purpose")
            } else {
                ("ambiguous,ambiguous", "before,imported,on purpose")
            };
            assert_eq!(get(actions), listed, "{n}");

            run(repair);
            assert_eq!(get(current), live, "{n}");
            assert_eq!(get(&log), logged, "{n}: it deletes nothing");

            if store == "default" {
                run("DROP TABLE ids");
                continue;
            }
            // What the WARNING says to do about them.
            run("SELECT mentat_excise(array_agg(e), '{store}') FROM ids \
                  WHERE v IN ('before', 'retracted')");
            run(
                "SELECT t('{store}', format('[[:db/add %s {a} \"imported\"]]', e)) \
                   FROM ids WHERE v = 'import'",
            );
            run(repair);
            assert_eq!(get(current), "imported,on purpose", "{n}");
            assert_eq!(named(store).0, "", "{n}");
            assert!(!get(&log).contains("before"), "{n}");
            let copies = "SELECT count(*)::text FROM {s}.fulltext WHERE text_value = 'before'";
            assert_eq!(get(copies), "0", "{n}");
            run("DROP TABLE ids");
        }
    }

    /// Up to 1.18.0 an excision left the current values of an entity, and a value asserted
    /// again while the entity still showed it wasn't logged.  So a rebuild keeps current
    /// values that the log lacks, and names them, if an excision ever had that entity id: up
    /// to 1.17.2 one of a named store deleted log rows of the default store.  Without an
    /// excision such a value is damage, and goes.
    #[pg_test]
    fn a_rebuild_keeps_what_was_asserted_again_after_an_excision() {
        crate::ensure_extension_loaded();
        // The default store's key first, as in a_rebuild_deletes_nothing_that_an_excision_left.
        Spi::run("SELECT mentat._start_rebuild(0)").expect("lock");
        Spi::run("SELECT create_store('exa')").expect("create_store");
        // The rebuild as it is, but its WARNINGs are errors.
        Spi::run(
            "DO $d$ BEGIN EXECUTE replace(replace( \
               pg_get_functiondef('mentat.rebuild_current_projection(bigint)'::regprocedure), \
               'FUNCTION mentat.', 'FUNCTION pg_temp.'), 'RAISE WARNING', 'RAISE EXCEPTION'); END $d$; \
             CREATE FUNCTION pg_temp.warning(store BIGINT) RETURNS TEXT LANGUAGE plpgsql AS $$ BEGIN \
               PERFORM pg_temp.rebuild_current_projection(store); RETURN ''; \
               EXCEPTION WHEN raise_exception THEN RETURN SQLERRM; END $$",
        )
        .expect("helpers");
        for (store, sch) in [("default", "mentat"), ("exa", "mentat_exa")] {
            Spi::run(&format!(
                "SELECT t('{store}', '[{{:db/ident :x/plan :db/valueType :db.type/string \
                                        :db/cardinality :db.cardinality/one}}]'); \
                 SELECT t('{store}', '[{{:x/plan \"gold\"}}]'), t('{store}', '[{{:x/plan \"damage\"}}]'); \
                 DELETE FROM {sch}.datoms_text_new WHERE v IN ('gold', 'damage'); \
                 INSERT INTO mentat.excision_log (store_name, entity_ids) \
                 SELECT 'exa', ARRAY[e] FROM {sch}.current_text WHERE v = 'gold'"
            ))
            .expect(store);
            let id = text(&format!(
                "SELECT store_id::text FROM mentat.stores WHERE store_name = '{store}'"
            ));
            let gold = text(&format!(
                "SELECT e::text FROM {sch}.current_text WHERE v = 'gold'"
            ));
            let named = text(&format!("SELECT pg_temp.warning({id})"));
            assert_eq!(
                named,
                format!("pg_mentat: 1 entities have current values that the log lacks, which stay: {gold}")
            );
            Spi::run(&format!("SELECT mentat.rebuild_current_projection({id})")).expect("rebuild");
            let left = text(&format!(
                "SELECT string_agg(v, ',') FROM {sch}.current_text WHERE v IN ('gold', 'damage')"
            ));
            assert_eq!(left, "gold", "{store}");

            // What the WARNING's hint says to do to keep it for good.
            Spi::run(&format!(
                "SELECT t('{store}', '[[:db/retract {gold} :x/plan \"gold\"]]'); \
                 SELECT t('{store}', '[[:db/add {gold} :x/plan \"gold\"]]')"
            ))
            .expect("log it");
            assert_eq!(
                text(&format!("SELECT pg_temp.warning({id})")),
                "",
                "{store}"
            );

            // A value whose log rows are gone without an excision isn't deleted silently.
            Spi::run(&format!(
                "SELECT t('{store}', '[{{:x/plan \"pruned\"}}]'); \
                 DELETE FROM {sch}.datoms_text_new WHERE v = 'pruned'"
            ))
            .expect("prune the log");
            let pruned = text(&format!(
                "SELECT e::text FROM {sch}.current_text WHERE v = 'pruned'"
            ));
            assert_eq!(
                text(&format!("SELECT pg_temp.warning({id})")),
                format!("pg_mentat: deleted current values of 1 entities that the log never asserted: {pruned}")
            );
            Spi::run(&format!("SELECT mentat.rebuild_current_projection({id})")).expect("rebuild");
        }

        // What an excision left in the log of the default store stays out of the current
        // state. The WARNING about excised entities says so, and the one about facts to
        // settle with repair_tx_order doesn't name it as well.
        Spi::run(
            "SELECT t('default', '[{:x/plan \"left\"}]'); \
             INSERT INTO mentat.excision_log (entity_ids) \
             SELECT ARRAY[e] FROM mentat.current_text WHERE v = 'left'; \
             DELETE FROM mentat.current_text WHERE v = 'left'",
        )
        .expect("left");
        assert_eq!(text("SELECT pg_temp.warning(0)"), "");
    }

    /// A store can have the name of another one that is gone, and the same entity ids. A
    /// rebuild and a repair neither delete nor hide a fact of it because of the other's
    /// excisions, and an excision older than the store isn't even named. The log of
    /// excisions keeps the names that the stores had.
    #[pg_test]
    fn a_store_that_took_a_name_keeps_its_facts() {
        crate::ensure_extension_loaded();
        for store in ["exn_live", "exn_next"] {
            Spi::run(&format!(
                "SELECT create_store('{store}'); \
                 UPDATE mentat_{store}.partitions SET allow_excision = true; \
                 SELECT t('{store}', '[{{:db/ident :x/n :db/valueType :db.type/string \
                                        :db/cardinality :db.cardinality/one}}]'); \
                 SELECT t('{store}', '[{{:x/n \"retired\"}}]'); \
                 SELECT t('{store}', '[{{:x/n \"lost\"}}]')"
            ))
            .expect(store);
        }
        Spi::run(
            "CREATE TEMP TABLE ids ON COMMIT DROP AS SELECT e, v FROM mentat_exn_next.current_text \
              WHERE v IN ('retired', 'lost'); \
             SELECT t('exn_next', format('[[:db/retractEntity %s]]', e)) FROM ids WHERE v = 'retired'; \
             UPDATE mentat_exn_next.transactions SET tx_instant = tx_instant - interval '1 min'; \
             SELECT mentat_excise(array_agg(e), 'exn_live') FROM mentat_exn_live.current_text \
              WHERE v IN ('retired', 'lost'); \
             SELECT t('exn_next', '[{:x/n \"excised\"}]'); \
             SELECT mentat_excise(array_agg(e), 'exn_next') FROM mentat_exn_next.current_text \
              WHERE v = 'excised'; \
             SELECT drop_store('exn_live'); SELECT rename_store('exn_next', 'exn_live')",
        )
        .expect("the store takes the name");
        let log = "SELECT string_agg(store_name, ',' ORDER BY id) FROM mentat.excision_log \
                    WHERE store_name LIKE 'exn%'";
        assert_eq!(text(log), "exn_live,exn_next");
        let rows = || {
            text(
                "SELECT string_agg(v || ' ' || n, ',' ORDER BY v) FROM (SELECT v, count(*) AS n \
                   FROM mentat_exn_live.datoms_text_new WHERE v IN ('retired', 'lost') GROUP BY v) d",
            )
        };
        let logged = rows();
        for repair in [
            "SELECT mentat.rebuild_current_projection(store_id) FROM mentat.stores \
              WHERE store_name = 'exn_live'",
            "SELECT mentat.repair_tx_order('exn_live', false, 'log')",
        ] {
            Spi::run("DELETE FROM mentat_exn_live.current_text WHERE v = 'lost'").expect("damage");
            assert_eq!(
                named("exn_live"),
                ("lost".to_string(), "exn_live".to_string())
            );
            Spi::run(repair).expect(repair);
            assert_eq!(rows(), logged, "{repair}");
            let live = text(
                "SELECT string_agg(v, ',') FROM mentat_exn_live.current_text \
                  WHERE v IN ('retired', 'lost')",
            );
            assert_eq!(live, "lost", "{repair}");
        }
        Spi::run(
            "DELETE FROM mentat_exn_live.current_text WHERE v = 'lost'; \
             UPDATE mentat.excision_log SET excised_at = excised_at - interval '1 s' \
              WHERE store_name = 'exn_live'",
        )
        .expect("an excision before the store was made");
        assert_eq!(named("exn_live"), (String::new(), String::new()));

        // One that happened since, under a name that the store can have had then. The default
        // store always had its own.
        Spi::run(
            "SELECT t('default', '[{:db/ident :x/n :db/valueType :db.type/string \
                                   :db/cardinality :db.cardinality/one}]'); \
             SELECT t('default', '[{:x/n \"lost in default\"}]'); \
             DELETE FROM mentat.current_text WHERE v = 'lost in default'; \
             INSERT INTO mentat.excision_log (store_name, entity_ids) \
             SELECT 'exn_then', array_agg(e) FROM (SELECT e FROM ids UNION ALL \
                    SELECT e FROM mentat.datoms_text_new WHERE v = 'lost in default') x",
        )
        .expect("another name");
        assert_eq!(
            named("exn_live"),
            ("lost".to_string(), "exn_then".to_string())
        );
        assert_eq!(named("default"), (String::new(), String::new()));
    }

    /// A rebuild that waited for an open transaction knows what that one wrote on an
    /// excised entity, and keeps it out of the current state. In a database of its own: this
    /// has to be committed in the default store.
    #[pg_test]
    fn a_rebuild_sees_what_the_writers_it_waited_for_left() {
        use crate::upgrade_lock_tests::tests::{finish, get, on, setup};
        const DB: &str = "mentat_exc_wait";
        if !setup(DB) {
            return;
        }
        get(
            "up",
            "t('default', '[{:db/ident :x/n :db/valueType :db.type/long \
                             :db/cardinality :db.cardinality/one}]')",
        );
        on("rd", "BEGIN");
        get("rd", "t('default', '[{:x/n 7}]')");
        on(
            "rd",
            "INSERT INTO mentat.excision_log (entity_ids) \
             SELECT ARRAY[e] FROM mentat.current_long WHERE v = 7",
        );
        on("rd", "DELETE FROM mentat.current_long WHERE v = 7");
        Spi::run(
            "SELECT dblink_send_query('up', 'SELECT mentat.rebuild_current_projection(0)::text')",
        )
        .expect("send");
        let waits = format!(
            "SELECT count(*)::text FROM pg_locks WHERE NOT granted AND locktype = 'advisory' \
              AND database = (SELECT oid FROM pg_database WHERE datname = '{DB}')"
        );
        for _ in 0..200 {
            if text(&waits) == "1" {
                break;
            }
            Spi::run("SELECT pg_sleep(0.05)").expect("sleep");
        }
        let waited = text(&waits);
        on("rd", "COMMIT");
        for _ in 0..2 {
            Spi::run("SELECT count(*) FROM dblink_get_result('up') AS t(r TEXT)").expect("rebuild");
        }
        let left = get(
            "up",
            "(SELECT count(*) FROM mentat.current_long WHERE v = 7) || ' ' || \
             (SELECT count(*) FROM mentat.datoms_long_new WHERE v = 7)",
        );
        finish(DB);
        assert_eq!((waited.as_str(), left.as_str()), ("1", "0 1"));
    }
}
