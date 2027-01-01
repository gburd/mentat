//! The shared Datomic-model scripting suite (`mentat_script::model_tests`) run
//! against the REAL pg_mentat engine backend as `#[pg_test]`s. Together with
//! the SQLite run (`crates/sqlite/mentat/tests/script_model.rs`) and the fake
//! run (`crates/script/tests/model.rs`), this is the one suite that keeps the
//! two backends from drifting (plan § 1.19).
//!
//! Registered from `lib.rs` behind `#[cfg(feature = "script")]`. Each test
//! builds a sandboxed interpreter over the pg engine (via `build_interpreter`,
//! which preserves the Task-1c sandbox + GUC limits + check hook) and seeds it
//! through SPI in the pg_test's transaction.
//!
//! The historical-`q` behavior is exercised implicitly: pg_mentat's `q`
//! forwards the temporal bound (§ 1.20), so unlike SQLite there is no as-of-q
//! honest-error gate here.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use crate::functions::script::{build_interpreter, build_interpreter_for};
    use mentat_script::model_tests as m;

    macro_rules! model_pg_test {
        ($name:ident) => {
            #[pgrx::pg_test]
            fn $name() {
                let mut it = build_interpreter();
                m::$name(&mut it);
            }
        };
    }

    /// The suite on a named store (issue #389): a no-argument
    /// `(mentat.store/open)` is the store, so every read, write and tx-fn
    /// goes through it. The default store stays empty of the suite's data.
    macro_rules! model_pg_test_named {
        ($($test:ident = $name:ident),* $(,)?) => {
            $(
                #[pgrx::pg_test]
                fn $test() {
                    crate::functions::store_management::create_store("model_nz", None)
                        .expect("create_store");
                    let mut it = build_interpreter_for("model_nz", false);
                    m::$name(&mut it);
                    let default_people = crate::functions::query::mentat_query(
                        "[:find (count ?e) . :where [?e :db/ident :person/name]]",
                        pgrx::JsonB(serde_json::json!({})),
                    )
                    .expect("edn_q");
                    let n = &default_people.0["result"];
                    assert!(
                        n.is_null() || n.as_i64() == Some(0),
                        "the default store got the suite's schema: {}",
                        default_people.0
                    );
                }
            )*
        };
    }

    model_pg_test!(db_is_an_immutable_value_not_the_conn);
    model_pg_test!(q_takes_a_db_value);
    model_pg_test!(pull_returns_a_map);
    model_pg_test!(entity_returns_an_entity_map);
    model_pg_test!(read_returns_the_scalar);
    model_pg_test!(datoms_returns_tuples);
    model_pg_test!(with_is_speculative_and_does_not_commit);
    model_pg_test!(as_of_and_since_reflect_the_basis);
    model_pg_test!(q_runs_against_as_of_and_since);
    model_pg_test!(pull_reads_the_as_of_and_since_basis);
    model_pg_test!(pull_nested_map_specs);
    model_pg_test!(as_of_hides_retracted_values);
    model_pg_test!(as_of_sees_a_value_reasserted_after_retraction);
    model_pg_test!(since_reads_current_datoms_added_after_t);
    model_pg_test!(as_of_and_since_together);
    model_pg_test!(missing_and_get_else_read_the_basis);
    model_pg_test!(or_reads_the_basis);
    // not_or_reads_the_basis: pg refuses `(not (or ...))` ("Only pattern
    // clauses and predicates are supported inside (not ...)") on any basis.
    model_pg_test!(pull_of_an_unknown_attribute_is_empty);
    model_pg_test!(tx_report_has_the_datomic_shape);
    model_pg_test!(q_takes_in_inputs);
    model_pg_test!(q_mixed_inputs);
    model_pg_test!(history_patterns_see_added);
    model_pg_test!(cas_and_retract_entity);
    model_pg_test!(a_lookup_ref_takes_only_a_value);
    model_pg_test!(a_lookup_ref_needs_a_unique_attribute);
    model_pg_test!(a_string_with_a_colon_is_an_input);
    model_pg_test!(a_value_of_every_type_keeps_it);
    model_pg_test!(retracting_an_absent_value_is_a_no_op);
    model_pg_test!(rename_and_retract_logs_one_retraction);
    model_pg_test!(list_form_ref_vector_is_one_lookup_ref);
    model_pg_test!(transaction_functions);
    model_pg_test!(a_transaction_function_opens_only_its_store);
    model_pg_test!(transaction_function_arguments_are_data);
    model_pg_test!(long_and_double_values_stay_distinct);
    // untyped_long_and_double_values_stay_distinct: pg's (sum ?v) over a
    // value of unknown type fails ("invalid input syntax for type numeric").

    model_pg_test_named!(
        nz_db_is_an_immutable_value_not_the_conn = db_is_an_immutable_value_not_the_conn,
        nz_q_takes_a_db_value = q_takes_a_db_value,
        nz_pull_returns_a_map = pull_returns_a_map,
        nz_entity_returns_an_entity_map = entity_returns_an_entity_map,
        nz_read_returns_the_scalar = read_returns_the_scalar,
        nz_datoms_returns_tuples = datoms_returns_tuples,
        nz_with_is_speculative_and_does_not_commit = with_is_speculative_and_does_not_commit,
        nz_as_of_and_since_reflect_the_basis = as_of_and_since_reflect_the_basis,
        nz_q_runs_against_as_of_and_since = q_runs_against_as_of_and_since,
        nz_pull_reads_the_as_of_and_since_basis = pull_reads_the_as_of_and_since_basis,
        nz_pull_nested_map_specs = pull_nested_map_specs,
        nz_as_of_hides_retracted_values = as_of_hides_retracted_values,
        nz_as_of_sees_a_value_reasserted_after_retraction =
            as_of_sees_a_value_reasserted_after_retraction,
        nz_since_reads_current_datoms_added_after_t = since_reads_current_datoms_added_after_t,
        nz_as_of_and_since_together = as_of_and_since_together,
        nz_missing_and_get_else_read_the_basis = missing_and_get_else_read_the_basis,
        nz_or_reads_the_basis = or_reads_the_basis,
        nz_pull_of_an_unknown_attribute_is_empty = pull_of_an_unknown_attribute_is_empty,
        nz_tx_report_has_the_datomic_shape = tx_report_has_the_datomic_shape,
        nz_q_takes_in_inputs = q_takes_in_inputs,
        nz_q_mixed_inputs = q_mixed_inputs,
        nz_history_patterns_see_added = history_patterns_see_added,
        nz_cas_and_retract_entity = cas_and_retract_entity,
        nz_a_lookup_ref_needs_a_unique_attribute = a_lookup_ref_needs_a_unique_attribute,
        nz_a_string_with_a_colon_is_an_input = a_string_with_a_colon_is_an_input,
        nz_a_value_of_every_type_keeps_it = a_value_of_every_type_keeps_it,
        nz_retracting_an_absent_value_is_a_no_op = retracting_an_absent_value_is_a_no_op,
        nz_rename_and_retract_logs_one_retraction = rename_and_retract_logs_one_retraction,
        nz_list_form_ref_vector_is_one_lookup_ref = list_form_ref_vector_is_one_lookup_ref,
        nz_transaction_functions = transaction_functions,
    );

    #[pgrx::pg_test]
    fn inst_and_uuid_builders_round_trip_through_the_reader() {
        m::inst_and_uuid_builders_round_trip_through_the_reader();
    }
}
