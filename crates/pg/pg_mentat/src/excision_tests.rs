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

    /// Up to 1.22.0 an excision could miss what another transaction was writing: the log
    /// kept it, and the current state didn't. A rebuild and a repair don't bring it back.
    /// They delete what is older than the excision, and leave alone what may be newer.
    #[pg_test]
    fn a_rebuild_brings_back_nothing_excised() {
        crate::ensure_extension_loaded();
        for (store, repair) in [
            (
                "exl_a",
                "SELECT mentat.rebuild_current_projection(store_id) FROM mentat.stores \
                  WHERE store_name = 'exl_a'",
            ),
            (
                "exl_b",
                "SELECT mentat.repair_tx_order('exl_b', false, 'log')",
            ),
        ] {
            let sql = |sql: &str| {
                let schema = format!("mentat_{store}");
                sql.replace("{s}", &schema).replace("{store}", store)
            };
            let run = |stmt: &str| Spi::run(&sql(stmt)).unwrap_or_else(|e| panic!("{stmt}: {e}"));
            let get = |query: &str| text(&sql(query));
            run("SELECT create_store('{store}')");
            run("UPDATE {s}.partitions SET allow_excision = true");
            run(
                "SELECT t('{store}', '[{:db/ident :x/ssn :db/valueType :db.type/string \
                                        :db/cardinality :db.cardinality/one :db/fulltext true}]')",
            );
            for name in [
                "before",
                "retracted",
                "retired",
                "during",
                "again",
                "import",
            ] {
                run(&format!("SELECT t('{{store}}', '[{{:x/ssn \"{name}\"}}]')"));
                if name.starts_with("ret") {
                    run("SELECT t('{store}', format('[[:db/retract %s :x/ssn %s]]', e, to_json(v))) \
                           FROM {s}.current_text WHERE v LIKE 'ret%'");
                }
            }
            run(
                "CREATE TEMP TABLE ids ON COMMIT DROP AS SELECT e, v FROM {s}.datoms_text_new \
                  WHERE added AND a = (SELECT entid FROM {s}.schema WHERE ident = ':x/ssn')",
            );
            // Another store's, which is gone.
            run("INSERT INTO mentat.excision_log (store_name, entity_ids) \
                 SELECT 'exl_gone', array_agg(e) FROM ids WHERE v = 'retired'");
            // The rows of the transactions that the excision will miss.
            run(
                "CREATE TEMP TABLE kept ON COMMIT DROP AS SELECT * FROM {s}.datoms_text_new \
                  WHERE v IN ('before', 'during') OR v = 'retracted' AND NOT added",
            );
            // The excision counts under the store's new name.
            run("SELECT rename_store('{store}', 'exl')");
            run("SELECT mentat_excise(array_agg(e), 'exl') FROM ids WHERE v <> 'retired'");
            run("SELECT rename_store('exl', '{store}')");
            run("INSERT INTO {s}.datoms_text_new SELECT * FROM kept");
            run("INSERT INTO {s}.fulltext (text_value) VALUES ('before')");
            run(
                "UPDATE {s}.transactions SET tx_instant = tx_instant - interval '1 min' \
                  WHERE tx <> (SELECT tx FROM kept WHERE v = 'during')",
            );
            run(
                "UPDATE {s}.transactions SET tx_instant = now() + interval '1 s' \
                  WHERE tx = (SELECT tx FROM kept WHERE v = 'during')",
            );
            // Written since then, the first with a date of its own, and then lost from the
            // current state.
            run(
                "SELECT t('{store}', format('[[:db/add %s :x/ssn \"imported\"] \
                    [:db/add \"datomic.tx\" :db/txInstant #inst \"2001-01-01T00:00:00Z\"]]', e)) \
                   FROM ids WHERE v = 'import'",
            );
            run("DELETE FROM {s}.current_text WHERE v = 'imported'");
            run(
                "SELECT t('{store}', format('[[:db/add %s :x/ssn \"on purpose\"]]', e)) \
                   FROM ids WHERE v = 'again'",
            );

            let current = "SELECT string_agg(v, ',' ORDER BY v) FROM {s}.current_text \
                            WHERE a = (SELECT entid FROM {s}.schema WHERE ident = ':x/ssn')";
            let log = current.replace("current_text", "datoms_text_new");
            let listed =
                "SELECT string_agg(v || ': ' || split_part(action, ':', 1), ', ' ORDER BY v) \
                            FROM mentat.repair_tx_order('{store}') JOIN ids ON e = entity";
            assert_eq!(get(listed), "during: excised, import: excised", "{store}");
            assert_eq!(
                get(&log),
                "before,during,imported,on purpose,retired,retired,retracted",
                "a dry run"
            );

            for _ in 0..2 {
                run(repair);
                assert_eq!(get(current), "on purpose", "{store}");
                assert_eq!(
                    get(&log),
                    "during,imported,on purpose,retired,retired",
                    "{store}"
                );
            }
            let copies = "SELECT count(*)::text FROM {s}.fulltext WHERE text_value = 'before'";
            assert_eq!(get(copies), "0", "{store}");
            assert_eq!(
                get("SELECT string_agg(v, ',' ORDER BY l.id, v) \
                       FROM mentat.excision_log l JOIN ids ON e = ANY (l.entity_ids) \
                      WHERE store_name = '{store}'"),
                "again,before,during,import,retracted,before,retracted",
                "{store}: the log of the excisions"
            );
            let named = "SELECT string_agg(v, ',' ORDER BY v) FROM ids WHERE e = ANY \
                (mentat._start_rebuild((SELECT store_id FROM mentat.stores WHERE store_name = '{store}')))";
            assert_eq!(get(named), "during,import", "{store}: in the WARNING");
            // What it says to do about them.
            run("SELECT mentat_excise(ARRAY[e], '{store}') FROM ids WHERE v = 'during'");
            run(
                "SELECT t('{store}', format('[[:db/add %s :x/ssn \"imported\"]]', e)) \
                   FROM ids WHERE v = 'import'",
            );
            run(repair);
            assert_eq!(get(current), "imported,on purpose", "{store}");
            assert!(!get(&log).contains("during"), "{store}");
            // The table is shared by all tests.
            run("DELETE FROM mentat.excision_log WHERE store_name IN ('{store}', 'exl_gone')");
            run("DROP TABLE ids, kept");
        }
    }
}
