//! A second C symbol for each function that writes.
//!
//! A session keeps the library it has loaded until it ends, also when an upgrade replaces
//! the file. The library of 1.22.0 and before draws transaction ids too early, so two such
//! sessions write history out of order (#412). So the catalog of 1.23.0 calls the functions
//! that write by a symbol that no earlier library has: in a session that still has one, a
//! write fails with PostgreSQL's `could not find function "..._reconnect" in file "..."`.
//!
//! The first symbols stay, for a database whose catalog is still that of an earlier
//! version. `DO $write_symbols$` in sql/27_dump_config.sql and in the upgrade script moves
//! the functions over to the ones below.

#[cfg(feature = "script")]
use super::script::*;
use super::{
    bootstrap::*, edn_helpers::*, excision::*, helpers::*, materialized_views::*,
    recursive_queries::*, store_management::*, subscriptions::*, transact::*, virtual_tables::*,
};
use crate::auto_index::*;

macro_rules! write_symbols {
    ($($(#[$cfg:meta])? $wrapper:ident)+) => {
        $($(#[$cfg])?
        const _: () = {
            use pgrx::pg_sys::{Datum, FunctionCallInfo, Pg_finfo_record};

            #[export_name = concat!(stringify!($wrapper), "_pg_mentat_was_upgraded_reconnect")]
            unsafe extern "C-unwind" fn call(fcinfo: FunctionCallInfo) -> Datum {
                // SAFETY: called by PostgreSQL, as the function it stands for is.
                unsafe { $wrapper(fcinfo) }
            }

            #[export_name = concat!(
                "pg_finfo_", stringify!($wrapper), "_pg_mentat_was_upgraded_reconnect"
            )]
            extern "C" fn info() -> &'static Pg_finfo_record {
                &Pg_finfo_record { api_version: 1 }
            }
        };)+
    };
}

// Every function that changes facts, a store, or an object that belongs to one. Also
// batch() and edn_eval(), which read too, but call the transactor directly. Not those that
// are new in 1.23.0: earlier libraries have no symbol for them.
write_symbols! {
    batch_wrapper
    bootstrap_schema_wrapper
    create_store_wrapper
    create_virtual_tables_wrapper
    drop_matview_wrapper
    drop_recursive_wrapper
    drop_store_wrapper
    import_edn_wrapper
    materialize_wrapper
    #[cfg(feature = "script")]
    mentat_eval_wrapper
    mentat_excise_wrapper
    mentat_transact_wrapper
    mentat_tune_indexes_wrapper
    mentat_with_store_wrapper
    mentat_with_wrapper
    recursive_wrapper
    refresh_wrapper
    rename_store_wrapper
    retract_entity_wrapper
    subscribe_token_only_wrapper
    subscribe_wrapper
    t_wrapper
    unsubscribe_wrapper
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// The functions that write, by name.
    const WRITERS: &str = "batch bootstrap_schema create_store create_virtual_tables drop_matview \
        drop_recursive drop_store edn_eval edn_t import_edn materialize mentat_excise \
        mentat_tune_indexes mentat_with recursive refresh rename_store retract_entity subscribe \
        subscribe t unsubscribe with";

    /// The catalog calls every function that writes by its second symbol, and the library
    /// has the first one as well, for a database that isn't upgraded yet.
    #[pg_test]
    fn functions_that_write_have_two_symbols() {
        crate::ensure_extension_loaded();
        let moved: Vec<String> = Spi::connect_mut(|client| {
            client.update(
                "CREATE FUNCTION pg_temp.first_symbols() RETURNS SETOF text LANGUAGE plpgsql AS $$ \
                 DECLARE f RECORD; BEGIN \
                   FOR f IN SELECT p.oid, p.proname AS s \
                              FROM pg_proc p JOIN pg_depend d ON d.objid = p.oid AND d.deptype = 'e' \
                             WHERE d.classid = 'pg_proc'::regclass AND prosrc LIKE '%reconnect' LOOP \
                     EXECUTE replace(pg_get_functiondef(f.oid), '_pg_mentat_was_upgraded_reconnect', ''); \
                     RETURN NEXT f.s; \
                   END LOOP; END $$",
                None,
                &[],
            )?;
            client
                .update("SELECT s FROM pg_temp.first_symbols() s ORDER BY s COLLATE \"C\"", None, &[])?
                .map(|r| Ok(r.get(1)?.unwrap_or_default()))
                .collect::<Result<_, pgrx::spi::SpiError>>()
        })
        .expect("first symbols");
        let writers = WRITERS.split_whitespace();
        let writers: Vec<&str> = writers
            .filter(|&f| cfg!(feature = "script") || f != "edn_eval")
            .collect();
        assert_eq!(moved, writers);
        Spi::run("SELECT edn_t('[{:db/doc \"by the first symbol\"}]')").expect("edn_t");
    }
}
