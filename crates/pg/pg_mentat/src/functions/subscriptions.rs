use crate::error::MentatError;
use crate::functions::materialized_views::{
    create_datoms_trigger, create_refresh_function, create_refresh_trigger, validate_view_name,
    validate_view_store, IS_QUERY_ERROR,
};
use crate::functions::store_management::{get_schema_for_store, lock_store_by_name, quote_ident};
use crate::functions::transact::with_settings;
use crate::functions::write_locks::{lock_store, StoreUse};
use edn::query::{Element, FindSpec, FnArg, OrWhereClause, PatternNonValuePlace, WhereClause};
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::json;
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

/// Maximum length for a subscription name: its trigger, mentat_sub_trg_<name>,
/// fits the 63-character identifier limit. Longer names were cut, so two of
/// them on one store shared one trigger; a 57-character one made every
/// write fail (its channel, mentat_<name>, is 64).
const MAX_SUBSCRIPTION_NAME_LEN: usize = 63 - "mentat_sub_trg_".len();

/// Validate a subscription name.
///
/// Rules:
/// - Must not be empty
/// - Must be <= 48 characters (see [`MAX_SUBSCRIPTION_NAME_LEN`])
/// - Must start with a letter or underscore
/// - Must contain only letters, digits, and underscores
fn validate_subscription_name(name: &str) -> Result<(), MentatError> {
    if name.len() > MAX_SUBSCRIPTION_NAME_LEN {
        return Err(MentatError::InvalidQuery {
            message: format!(
                "Subscription name '{}' is {} characters; the limit is {}, so that its \
                 trigger name (mentat_sub_trg_<name>) fits PostgreSQL's 63.",
                name,
                name.len(),
                MAX_SUBSCRIPTION_NAME_LEN
            ),
            suggestion: Some("Choose a shorter subscription name.".to_string()),
        });
    }
    validate_subscription_name_chars(name)
}

/// The character rules alone. unsubscribe() uses these, so a subscription
/// made before 1.18.0 with a longer name can still be removed.
fn validate_subscription_name_chars(name: &str) -> Result<(), MentatError> {
    if name.is_empty() {
        return Err(MentatError::InvalidQuery {
            message: "Subscription name cannot be empty.".to_string(),
            suggestion: None,
        });
    }

    let first = name
        .chars()
        .next()
        .ok_or_else(|| MentatError::InvalidQuery {
            message: "Subscription name cannot be empty.".to_string(),
            suggestion: None,
        })?;

    if !first.is_ascii_alphabetic() && first != '_' {
        return Err(MentatError::InvalidQuery {
            message: "Subscription name must start with a letter or underscore.".to_string(),
            suggestion: None,
        });
    }

    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(MentatError::InvalidQuery {
            message: "Subscription name must contain only letters, digits, and underscores."
                .to_string(),
            suggestion: None,
        });
    }

    Ok(())
}

/// Derive the LISTEN/NOTIFY channel name for a subscription.
fn channel_name(subscription_name: &str) -> String {
    format!("mentat_{}", subscription_name)
}

// ---------------------------------------------------------------------------
// Helper: check if subscription exists
// ---------------------------------------------------------------------------

fn subscription_exists(
    store_name: &str,
    subscription_name: &str,
) -> Result<bool, pgrx::spi::SpiError> {
    Spi::connect(|client| {
        let exists = client
            .select(
                "SELECT 1 FROM mentat.subscriptions WHERE store_name = $1 AND name = $2",
                None,
                &[
                    DatumWithOid::from(store_name),
                    DatumWithOid::from(subscription_name),
                ],
            )?
            .next()
            .is_some();
        Ok(exists)
    })
}

/// The error for a subscription name already in use (ignoring case) by this
/// store or another, or None if it is free.
fn name_taken(
    store_name: &str,
    subscription_name: &str,
) -> Result<Option<Box<dyn std::error::Error + Send + Sync>>, pgrx::spi::SpiError> {
    // One row always (LEFT JOIN): NULLs when the name is free. The exact
    // (store, name) row first, for the "already exists" message.
    let (store, name): (Option<String>, Option<String>) = Spi::get_two_with_args(
        "SELECT s.store_name, s.name FROM (SELECT 1) one LEFT JOIN LATERAL \
           (SELECT store_name, name FROM mentat.subscriptions \
             WHERE pg_catalog.lower(name) = pg_catalog.lower($1) \
             ORDER BY (store_name = $2 AND name = $1) DESC, id LIMIT 1) s ON true",
        &[
            DatumWithOid::from(subscription_name),
            DatumWithOid::from(store_name),
        ],
    )?;
    let (Some(store), Some(name)) = (store, name) else {
        return Ok(None);
    };
    if store == store_name && name == subscription_name {
        return Ok(Some(Box::new(MentatError::InvalidQuery {
            message: format!(
                "Subscription '{}' already exists for store '{}'.",
                subscription_name, store_name
            ),
            suggestion: Some(format!(
                "Use mentat_unsubscribe('{}', '{}') first to remove the existing subscription.",
                store_name, subscription_name
            )),
        })));
    }
    let as_name = if name == subscription_name {
        String::new()
    } else {
        format!(" as '{}'", name)
    };
    Ok(Some(Box::new(MentatError::InvalidQuery {
        message: format!(
            "Subscription name '{}' is already used by store '{}'{}. Subscription names are \
             shared by all stores and ignore case (the channel is {}).",
            subscription_name,
            store,
            as_name,
            channel_name(subscription_name)
        ),
        suggestion: Some("Choose another subscription name.".to_string()),
    })))
}

// ---------------------------------------------------------------------------
// Trigger function SQL generators
// ---------------------------------------------------------------------------

/// `s` as an SQL string literal, written as quote_literal() writes it: E''
/// when it has a backslash, so standard_conforming_strings doesn't matter.
fn sql_literal(s: &str) -> String {
    let doubled = s.replace('\'', "''");
    if s.contains('\\') {
        format!("E'{}'", doubled.replace('\\', "\\\\"))
    } else {
        format!("'{doubled}'")
    }
}

/// A dollar-quote tag that `body` doesn't contain, so no text in the body
/// (the subscribed query) can end it early.
fn dollar_tag(body: &str) -> String {
    (0..)
        .map(|n| format!("$mentat_sub{n}$"))
        .find(|tag| !body.contains(tag.as_str()))
        .expect("some tag is free")
}

/// What a token-only subscription's trigger function has where others have
/// "IF false". `restore_triggers` looks for it.
const TOKEN_ONLY_TEST: &str = "IF true OR pg_catalog.octet_length(payload)";

/// The attributes whose datoms `query` reads, or None if it can read others: its
/// result stays the same as long as none of these changes, and no ident or schema.
fn query_attributes(query: &str) -> Option<BTreeSet<String>> {
    let parsed = mentat_core::parse_query(query).ok()?;
    // Fails for want of an input, and has to say so.
    if !parsed.in_bindings.is_empty() {
        return None;
    }
    let finds = match &parsed.find_spec {
        FindSpec::FindRel(finds) | FindSpec::FindTuple(finds) => finds.as_slice(),
        FindSpec::FindColl(find) | FindSpec::FindScalar(find) => std::slice::from_ref(find),
    };
    // A pull can follow refs to any attribute.
    if finds.iter().any(|f| matches!(f, Element::Pull(_))) {
        return None;
    }
    let mut out = BTreeSet::new();
    let bodies = parsed
        .rules
        .iter()
        .flat_map(|r| &r.clauses)
        .map(|c| &c.body);
    for clauses in bodies.chain([&parsed.where_clauses]) {
        clause_attributes(clauses, &mut out)?;
    }
    Some(out)
}

fn clause_attributes(clauses: &[WhereClause], out: &mut BTreeSet<String>) -> Option<()> {
    for clause in clauses {
        match clause {
            WhereClause::Pattern(p) => match &p.attribute {
                PatternNonValuePlace::Ident(ident) => {
                    out.insert(ident.to_string());
                }
                _ => return None,
            },
            WhereClause::NotJoin(not) => clause_attributes(&not.clauses, out)?,
            WhereClause::OrJoin(or) => {
                for arm in &or.clauses {
                    match arm {
                        OrWhereClause::Clause(c) => {
                            clause_attributes(std::slice::from_ref(c), out)?;
                        }
                        OrWhereClause::And(cs) => clause_attributes(cs, out)?,
                    }
                }
            }
            WhereClause::Pred(p) => match p.operator.0.as_str() {
                "missing?" => match p.args.as_slice() {
                    [FnArg::SrcVar(_), _, FnArg::IdentOrKeyword(ident)] => {
                        out.insert(ident.to_string());
                    }
                    _ => return None,
                },
                "<" | ">" | "<=" | ">=" | "=" | "!=" | "like" | "ilike" | "starts-with?"
                | "ends-with?" | "includes?" => {}
                _ => return None,
            },
            WhereClause::WhereFn(f) => match f.operator.0.as_str() {
                "ground" | "+" | "-" | "*" | "/" => {}
                op => match (op, f.args.as_slice()) {
                    ("get-else", [FnArg::SrcVar(_), _, FnArg::IdentOrKeyword(ident), _]) => {
                        out.insert(ident.to_string());
                    }
                    // The attribute's :db/doc can name its language.
                    ("fulltext", [FnArg::SrcVar(_), FnArg::IdentOrKeyword(ident), _]) => {
                        out.extend([ident.to_string(), ":db/doc".to_string()]);
                    }
                    _ => return None,
                },
            },
            // The bodies of all rules are read.
            WhereClause::RuleExpr(_) | WhereClause::TypeAnnotation(_) => {}
        }
    }
    Some(())
}

/// Generate the SQL for the trigger function that re-evaluates a Datalog query
/// after a write and issues NOTIFY.
///
/// Every transaction that changed an attribute the query reads notifies, whether its
/// own result changed or not. A session can't tell: another one may have sent a
/// different result since, or may be committing a change that only together with this
/// one makes a difference. Only within one transaction is a repeated result skipped.
/// A NOTIFY has a price, too: PostgreSQL lets transactions that send one commit one
/// at a time. So those that changed nothing the query reads (`query_attributes`)
/// send none.
///
/// It runs as the writer, so its search_path is pinned and every call in it
/// is qualified: `q_fn` is pg_mentat's q, named through its schema (#383).
///
/// The payload is the query result, or with `token_only` a token,
/// `{"tx": T, "hash": H}`: the tx of the t() / edn_t() on this store in the
/// current transaction (null for a statement in a transaction with none,
/// see `mentat.current_tx` in transact.rs) and the result's md5. Anyone who
/// can LISTEN gets the payload (#379); a token tells them only that the
/// store changed, and they re-run the query with their own privileges. A result
/// over PostgreSQL's NOTIFY limit is sent as a token with `"too_large": true`, so the write doesn't fail (#400).
fn trigger_function_sql(
    schema: &str,
    subscription_name: &str,
    channel: &str,
    query: &str,
    q_fn: &str,
    token_only: bool,
) -> String {
    let func_name = format!("{}.mentat_sub_{}", schema, subscription_name);

    // Settings local to the transaction: the hash it sent last, and how many it sent.
    let var_name = format!("mentat.sub_sent_{}", subscription_name);
    let count_name = format!("mentat.sub_count_{}", subscription_name);

    let token_only_test = if token_only {
        TOKEN_ONLY_TEST.to_string()
    } else {
        TOKEN_ONLY_TEST.replace("true", "false")
    };
    // The query's attributes are looked up on each call, since an ident can move to
    // another attribute. In the schema table, as a query does: the idents row of an
    // attribute can be wrong (#415). If one doesn't exist, the query has to say so.
    let unrelated_test = query_attributes(query).map_or(String::new(), |attrs| {
        let idents: Vec<String> = attrs.iter().map(|a| sql_literal(a)).collect();
        format!(
            r"
    -- What the t() / edn_t() that fires this changed (functions/transact.rs), if it says so.
    changed := pg_catalog.string_to_array(pg_catalog.current_setting('mentat.changed_attributes', true), '/');
    IF changed[1] = pg_catalog.pg_trigger_depth()::pg_catalog.text THEN
        EXECUTE pg_catalog.format(
            'SELECT pg_catalog.count(*) = {n} FROM %I.schema WHERE ident = ANY ($1) AND entid <> ALL ($2)',
            TG_TABLE_SCHEMA) INTO unrelated USING ARRAY[{idents}]::pg_catalog.text[], changed[2]::BIGINT[];
        IF unrelated THEN
            RETURN NULL;
        END IF;
    END IF;
",
            n = attrs.len(),
            idents = idents.join(", "),
        )
    });
    let body = format!(
        r"
DECLARE
    changed TEXT[];
    unrelated BOOLEAN;
    sub_store TEXT;
    new_hash TEXT;
    sent INT;
    result_json JSONB;
    detail TEXT;
    hint TEXT;
    payload TEXT;
    cur_tx TEXT;
    tx_id BIGINT;
BEGIN{unrelated_test}
    -- The store whose datoms view fired this trigger. Looked up from the
    -- view's schema on every call, not baked in, so rename_store doesn't
    -- break it.
    SELECT s.store_name INTO sub_store FROM mentat.stores s WHERE s.schema_name = TG_TABLE_SCHEMA;
    IF sub_store IS NULL THEN
        RAISE EXCEPTION 'subscription {subscription_name}: no store has schema %', TG_TABLE_SCHEMA;
    END IF;

    -- Re-evaluate the subscribed Datalog query. If it fails, so does the write: say
    -- whose query it is.
    BEGIN
        SELECT {q_fn}(sub_store, {query_literal}, '{{}}'::pg_catalog.jsonb) INTO result_json;
    EXCEPTION WHEN query_canceled OR OTHERS THEN
        IF NOT {IS_QUERY_ERROR} THEN
            RAISE;
        END IF;
        GET STACKED DIAGNOSTICS detail = PG_EXCEPTION_DETAIL, hint = PG_EXCEPTION_HINT;
        RAISE EXCEPTION USING ERRCODE = SQLSTATE,
            MESSAGE = pg_catalog.format('%s (in the query of subscription ''{subscription_name}'', which '
                      'runs after each write; unsubscribe(''%s'', ''{subscription_name}'') removes it)',
                      SQLERRM, sub_store),
            DETAIL = COALESCE(NULLIF(detail, ''), 'The write is undone.'),
            HINT = COALESCE(NULLIF(hint, ''), 'Make the query work again, or remove the subscription.');
    END;

    -- Compute hash of current results
    new_hash := pg_catalog.md5(result_json::pg_catalog.text);

    IF pg_catalog.current_setting('{var_name}', true) IS DISTINCT FROM new_hash THEN
        sent := COALESCE(NULLIF(pg_catalog.current_setting('{count_name}', true), '')::INT, 0);
        PERFORM pg_catalog.set_config('{var_name}', new_hash, true),
                pg_catalog.set_config('{count_name}', (sent + 1)::pg_catalog.text, true);
        payload := result_json::pg_catalog.text;
        -- PostgreSQL's NOTIFY payload limit (NOTIFY_PAYLOAD_MAX_LENGTH): over
        -- it pg_notify raises, and the write would fail with it (#400).
        {token_only_test} >=
               pg_catalog.current_setting('block_size')::INT
             - pg_catalog.current_setting('max_identifier_length')::INT - 129 - 32 THEN
            -- '<schema>:<tx>' of this transaction's last t() / edn_t()
            -- (transaction-local); null unless it wrote this view's store.
            cur_tx := pg_catalog.current_setting('mentat.current_tx', true);
            BEGIN
                tx_id := CASE WHEN pg_catalog.split_part(cur_tx, ':', 1) = TG_TABLE_SCHEMA
                              THEN pg_catalog.split_part(cur_tx, ':', 2)::BIGINT END;
            EXCEPTION WHEN OTHERS THEN
                tx_id := NULL;
            END;
            payload := pg_catalog.jsonb_build_object('tx', tx_id, 'hash', new_hash)
                || CASE WHEN {token_only} THEN '{{}}'::pg_catalog.jsonb
                        ELSE pg_catalog.jsonb_build_object('too_large', true) END;
        END IF;
        -- PostgreSQL drops a payload the transaction has sent before, so after
        -- 1, 2, 1 a listener would be left with 2. The count in white space, 32
        -- characters, tells them apart, and it is still the same JSON.
        IF sent > 0 THEN
            payload := payload || pg_catalog.translate(sent::BIT(32)::pg_catalog.text, '01', E' \t');
        END IF;
        PERFORM pg_catalog.pg_notify('{channel}', payload);
    END IF;

    RETURN NULL;
END;
",
        query_literal = sql_literal(query),
    );
    let tag = dollar_tag(&body);

    format!(
        r"
CREATE OR REPLACE FUNCTION {func_name}() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS {tag}{body}{tag};
"
    )
}

/// The error of the query in `statement`, or None if it runs: a PL/pgSQL statement that a
/// trigger runs after each write. Any other error ends the call.
fn error_of(statement: &str) -> Result<Option<String>, pgrx::spi::SpiError> {
    // In PL/pgSQL, for the subtransaction: the caller goes on after an error.
    let body = format!(
        r"
BEGIN
    PERFORM pg_catalog.set_config('mentat.trigger_error', '', true);
    {statement};
EXCEPTION WHEN query_canceled OR OTHERS THEN
    IF NOT {IS_QUERY_ERROR} THEN
        RAISE;
    END IF;
    PERFORM pg_catalog.set_config('mentat.trigger_error', SQLERRM, true);
END
"
    );
    let tag = dollar_tag(&body);
    with_settings(&[(c"search_path", c"pg_catalog, pg_temp")], || {
        Spi::run(&format!("DO {tag}{body}{tag}"))
    })?;
    Spi::get_one("SELECT NULLIF(pg_catalog.current_setting('mentat.trigger_error'), '')")
}

/// The error of a subscription's query on the store, or None if it runs.
fn query_error(store_name: &str, query: &str) -> Result<Option<String>, pgrx::spi::SpiError> {
    error_of(&format!(
        "PERFORM {}({}, {}, '{{}}'::pg_catalog.jsonb)",
        crate::functions::query::ext_qualified("pg_mentat", "q"),
        sql_literal(store_name),
        sql_literal(query),
    ))
}

/// Create a subscription's trigger function, or renew it.
fn create_subscription_function(
    store_name: &str,
    subscription_name: &str,
    query: &str,
    token_only: bool,
) -> Result<(), pgrx::spi::SpiError> {
    Spi::run(&trigger_function_sql(
        &quote_ident(&get_schema_for_store(store_name)),
        subscription_name,
        &channel_name(subscription_name),
        query,
        &crate::functions::query::ext_qualified("pg_mentat", "q"),
        token_only,
    ))
}

/// Create the trigger that calls a subscription's function, unless it is there.
fn create_subscription_trigger(
    store_name: &str,
    subscription_name: &str,
) -> Result<(), pgrx::spi::SpiError> {
    create_datoms_trigger(
        &quote_ident(&get_schema_for_store(store_name)),
        &format!("mentat_sub_trg_{subscription_name}"),
        &format!("mentat_sub_{subscription_name}"),
    )
}

/// Fire the triggers on the store's `datoms` view (subscriptions, `on_write` views)
/// after a change that isn't a transaction's.
pub(crate) fn fire_datoms_triggers(quoted_schema: &str) -> Result<(), pgrx::spi::SpiError> {
    Spi::run(&format!("DELETE FROM {quoted_schema}.datoms WHERE false"))
}

/// Generate SQL to drop the trigger and function for a subscription.
fn drop_trigger_sql(schema: &str, subscription_name: &str) -> String {
    let trigger_name = format!("mentat_sub_trg_{}", subscription_name);
    let func_name = format!("{}.mentat_sub_{}", schema, subscription_name);

    format!(
        r"
DROP TRIGGER IF EXISTS {trigger_name} ON {schema}.datoms;
DROP FUNCTION IF EXISTS {func_name}();
",
        trigger_name = trigger_name,
        schema = schema,
        func_name = func_name,
    )
}

// ---------------------------------------------------------------------------
// Public API functions
// ---------------------------------------------------------------------------

/// Create a subscription that monitors Datalog query results for changes.
///
/// When data in the store's datoms table changes (INSERT, UPDATE, DELETE),
/// the subscribed query is re-evaluated, and its result is sent with a NOTIFY on
/// channel `mentat_<subscription_name>`
/// with the new query results as the payload.
///
/// Clients can listen for changes using:
/// ```sql
/// LISTEN mentat_my_subscription;
/// ```
///
/// # Arguments
/// - `store_name`: Name of the store to monitor (use "default" for the default store)
/// - `subscription_name`: Unique name for this subscription
/// - `query`: Datalog query string to evaluate on changes
///
/// # Example
/// ```sql
/// SELECT mentat_subscribe('default', 'all_people',
///     '[:find ?name :where [?e :person/name ?name]]');
/// LISTEN mentat_all_people;
/// ```
#[pg_extern]
pub fn subscribe(
    store_name: &str,
    subscription_name: &str,
    query: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    subscribe_impl(store_name, subscription_name, query, false)
}

/// `subscribe(store, name, query, token_only)`: with `token_only` true the
/// NOTIFY payload is `{"tx": T, "hash": H}` instead of the query result, so
/// a listener learns only that the store changed and re-runs the query with
/// its own privileges (any role that can connect can LISTEN, #379). An
/// overload, not a default, so the three-argument form is unchanged.
#[pg_extern(name = "subscribe")]
pub fn subscribe_token_only(
    store_name: &str,
    subscription_name: &str,
    query: &str,
    token_only: bool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    subscribe_impl(store_name, subscription_name, query, token_only)
}

fn subscribe_impl(
    store_name: &str,
    subscription_name: &str,
    query: &str,
    token_only: bool,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    validate_view_store(store_name)?;
    validate_subscription_name(subscription_name)?;

    if query.trim().is_empty() {
        return Err(Box::new(MentatError::InvalidQuery {
            message: "Subscription query cannot be empty.".to_string(),
            suggestion: None,
        }));
    }

    // CREATE TRIGGER waits for the store's writers. Wait for them here, holding nothing.
    lock_store_by_name(store_name)?;

    // The channel (mentat_<name>) and the hash setting carry no store, and
    // the trigger and function names fold to lower case, so a name is one per
    // database, ignoring case: a second store reusing it would NOTIFY the
    // first store's listeners with its results.
    if let Some(err) = name_taken(store_name, subscription_name)? {
        return Err(err);
    }
    // Register first, before any DDL. The unique index on lower(name) makes a
    // concurrent subscribe() of the same name wait for this one, then insert
    // nothing; the check above could not see its uncommitted row.
    let inserted: i64 = Spi::get_one_with_args(
        "WITH ins AS (INSERT INTO mentat.subscriptions (store_name, name, query) \
                      VALUES ($1, $2, $3) ON CONFLICT DO NOTHING RETURNING 1) \
         SELECT pg_catalog.count(*) FROM ins",
        &[
            DatumWithOid::from(store_name),
            DatumWithOid::from(subscription_name),
            DatumWithOid::from(query),
        ],
    )?
    .unwrap_or(0);
    if inserted == 0 {
        return Err(
            name_taken(store_name, subscription_name)?.unwrap_or_else(|| {
                Box::new(MentatError::InvalidQuery {
                    message: format!(
                        "Subscription name '{}' was just taken by a concurrent transaction.",
                        subscription_name
                    ),
                    suggestion: Some("Choose another subscription name.".to_string()),
                })
            }),
        );
    }

    create_subscription_function(store_name, subscription_name, query, token_only)?;
    create_subscription_trigger(store_name, subscription_name)?;
    // Each write runs the query, and fails if it does. Checked last: the trigger is
    // there now, so no other session can change the schema in between.
    if let Some(error) = query_error(store_name, query)? {
        return Err(MentatError::InvalidQuery {
            message: format!("The query fails, and every write would fail with it: {error}"),
            suggestion: Some(
                "A subscription's query has no inputs, and its attributes must exist.".to_string(),
            ),
        }
        .into());
    }

    // Quoted when it has capitals: an unquoted LISTEN folds to lower case,
    // and pg_notify's channel does not.
    Ok(format!(
        "Subscription '{}' created. LISTEN {} to receive notifications.",
        subscription_name,
        quote_ident(&channel_name(subscription_name))
    ))
}

/// Remove a subscription, dropping its trigger and function.
///
/// After unsubscribing, no further NOTIFY messages will be sent for this
/// subscription. Existing LISTEN connections on the channel are not affected
/// but will stop receiving new messages.
///
/// # Arguments
/// - `store_name`: Name of the store the subscription belongs to
/// - `subscription_name`: Name of the subscription to remove
///
/// # Example
/// ```sql
/// SELECT mentat_unsubscribe('default', 'all_people');
/// ```
#[pg_extern]
pub fn unsubscribe(
    store_name: &str,
    subscription_name: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    validate_view_store(store_name)?;
    validate_subscription_name_chars(subscription_name)?;

    // Not beside restore_triggers(), which would make the trigger again.
    lock_store_by_name(store_name)?;

    // Verify subscription exists
    if !subscription_exists(store_name, subscription_name)? {
        return Err(Box::new(MentatError::InvalidQuery {
            message: format!(
                "Subscription '{}' not found for store '{}'.",
                subscription_name, store_name
            ),
            suggestion: None,
        }));
    }

    let schema = get_schema_for_store(store_name);
    let quoted_schema = quote_ident(&schema);

    // Drop trigger and function
    let drop_sql = drop_trigger_sql(&quoted_schema, subscription_name);
    Spi::run(&drop_sql)?;

    // Remove from metadata table
    Spi::run_with_args(
        "DELETE FROM mentat.subscriptions WHERE store_name = $1 AND name = $2",
        &[
            DatumWithOid::from(store_name),
            DatumWithOid::from(subscription_name),
        ],
    )?;

    Ok(format!(
        "Subscription '{}' removed from store '{}'.",
        subscription_name, store_name
    ))
}

/// Make the triggers of every subscription and `on_write` view again, and renew
/// their functions. Returns how many subscriptions and views have theirs.
///
/// Run it after restoring a dump: the default store's triggers are on
/// `mentat.datoms`, which belongs to the extension, so pg_dump leaves them out.
/// Run it once after an upgrade too, for the functions of this version. It leaves
/// out, with a WARNING, what it can't restore.
///
/// It holds off every writer of a store with one of them until its transaction ends.
#[pg_extern(schema = "mentat")]
fn restore_triggers() -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    // Refreshing the views and making triggers takes locks that a write takes as well,
    // in another order, so there can be no writer. All stores first, by their id: while
    // this waits for the writers of one, it holds nothing that a query needs.
    let stores: Vec<i64> = Spi::connect(|client| {
        client
            .select(
                "SELECT store_id FROM mentat.stores \
                  WHERE store_name IN (SELECT store_name FROM mentat.subscriptions) \
                     OR store_name IN (SELECT store_name FROM mentat.materialized_views \
                                        WHERE refresh_policy = 'on_write') \
                  ORDER BY store_id",
                None,
                &[],
            )?
            .map(|r| Ok(r.get(1)?.unwrap_or_default()))
            .collect::<Result<_, pgrx::spi::SpiError>>()
    })?;
    for &store_id in &stores {
        lock_store(store_id, StoreUse::Whole);
    }

    // Not one of a store that got its first since then. With its function's body, the only
    // record of token_only. NULL: it has none.
    let subscriptions = rows_of(
        "SELECT s.store_name, s.name, s.query, \
                (SELECT p.prosrc FROM pg_catalog.pg_proc p \
                   JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                  WHERE n.nspname = st.schema_name AND p.pronargs = 0 \
                    AND p.proname = pg_catalog.lower('mentat_sub_' || s.name)::pg_catalog.name) \
           FROM mentat.subscriptions s LEFT JOIN mentat.stores st ON st.store_name = s.store_name \
          WHERE st.store_id IS NULL OR st.store_id = ANY ($1) ORDER BY s.id",
        &stores,
    )?;
    // With the view, NULL if it is gone, and an older view that has the same trigger.
    let views = rows_of(
        "SELECT v.store_name, v.view_name, \
                (SELECT c.relname::pg_catalog.text FROM pg_catalog.pg_class c \
                   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                  WHERE n.nspname = st.schema_name AND c.relname = v.view_name \
                    AND c.relkind = 'm'), \
                (SELECT pg_catalog.min(o.view_name) FROM mentat.materialized_views o \
                  WHERE o.store_name = v.store_name AND o.refresh_policy = 'on_write' \
                    AND o.id < v.id \
                    AND pg_catalog.lower('mentat_matview_refresh_' || o.view_name)::pg_catalog.name \
                      = pg_catalog.lower('mentat_matview_refresh_' || v.view_name)::pg_catalog.name) \
           FROM mentat.materialized_views v LEFT JOIN mentat.stores st ON st.store_name = v.store_name \
          WHERE v.refresh_policy = 'on_write' AND (st.store_id IS NULL OR st.store_id = ANY ($1)) \
          ORDER BY v.id",
        &stores,
    )?;

    let mut restored = 0;
    for [store, name, query, body] in subscriptions {
        let (store, name) = (store.unwrap_or_default(), name.unwrap_or_default());
        validate_view_store(&store)?;
        validate_subscription_name_chars(&name)?;
        // Without the body, a guess could send results to roles that must not
        // see them.
        let Some(body) = body else {
            warning!(
                "subscription '{name}' of store '{store}' has no trigger function: run \
                 unsubscribe('{store}', '{name}'), and subscribe() again"
            );
            continue;
        };
        // The query is in the body too, before the test.
        let token_only = body
            .rfind("OR pg_catalog.octet_length(payload)")
            .is_some_and(|at| body[..at].ends_with("IF true "));
        let query = query.unwrap_or_default();
        create_subscription_function(&store, &name, &query, token_only)?;
        // Up to 1.22.0 subscribe() took any query.
        if let Some(error) = query_error(&store, &query)? {
            warn_broken(
                &format!("subscription '{name}'"),
                "unsubscribe",
                &store,
                &name,
                &error,
            );
            continue;
        }
        create_subscription_trigger(&store, &name)?;
        restored += 1;
    }
    for [store, name, view, same_trigger] in views {
        let (store, name) = (store.unwrap_or_default(), name.unwrap_or_default());
        validate_view_store(&store)?;
        validate_view_name(&name)?;
        // Its trigger would make every write to the store fail.
        if view.is_none() {
            warning!(
                "materialized view '{name}' of store '{store}' does not exist: run \
                 drop_matview('{store}', '{name}'), and materialize() again"
            );
            continue;
        }
        if let Some(other) = same_trigger {
            warning!(
                "on_write views '{other}' and '{name}' of store '{store}' share one trigger, \
                 which refreshes only '{other}': run drop_matview('{store}', '{name}') and \
                 restore_triggers(), and materialize() it under another name"
            );
            continue;
        }
        let schema = quote_ident(&get_schema_for_store(&store));
        create_refresh_function(&schema, &name)?;
        // As its trigger does: a view has no limit on its rows, where a query has.
        let refresh = format!("REFRESH MATERIALIZED VIEW {schema}.{}", quote_ident(&name));
        if let Some(error) = error_of(&refresh)? {
            warn_broken(
                &format!("on_write view '{name}'"),
                "drop_matview",
                &store,
                &name,
                &error,
            );
            continue;
        }
        create_refresh_trigger(&schema, &name)?;
        restored += 1;
    }
    Ok(restored)
}

/// Say that a subscription or an `on_write` view is broken. It gets no trigger, so that
/// it stops no write, if it has none; one that is there stays.
fn warn_broken(what: &str, remove: &str, store: &str, name: &str, error: &str) {
    warning!(
        "the query of {what} of store '{store}' fails: {error} If it has a trigger, writes \
         fail with it. Run {remove}('{store}', '{name}'), or restore_triggers() again once the \
         query works"
    );
}

/// The rows of a query with four text columns.
fn rows_of(sql: &str, stores: &[i64]) -> Result<Vec<[Option<String>; 4]>, pgrx::spi::SpiError> {
    // Not select(), which can use the snapshot of the calling statement: that is older
    // than the wait for the stores' writers.
    Spi::connect_mut(|client| {
        client
            .update(sql, None, &[stores.to_vec().into()])?
            .map(|r| Ok([r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]))
            .collect()
    })
}

/// List all active subscriptions, optionally filtered by store.
///
/// Returns a JSON array of subscription objects with store name, subscription
/// name, query, and creation time.
///
/// # Example
/// ```sql
/// SELECT mentat_list_subscriptions();
/// SELECT mentat_list_subscriptions('default');
/// ```
#[pg_extern]
pub fn list_subscriptions(
    store_name: default!(Option<&str>, "NULL"),
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    let subscriptions = Spi::connect(|client| {
        let mut result = Vec::new();

        let rows = match store_name {
            Some(name) => client.select(
                "SELECT store_name, name, query, created_at::pg_catalog.text \
                 FROM mentat.subscriptions WHERE store_name = $1 ORDER BY created_at",
                None,
                &[DatumWithOid::from(name)],
            )?,
            None => client.select(
                "SELECT store_name, name, query, created_at::pg_catalog.text \
                 FROM mentat.subscriptions ORDER BY created_at",
                None,
                &[],
            )?,
        };

        for row in rows {
            let sname: String = row.get::<String>(1)?.unwrap_or_default();
            let sub_name: String = row.get::<String>(2)?.unwrap_or_default();
            let query_str: String = row.get::<String>(3)?.unwrap_or_default();
            let created: String = row.get::<String>(4)?.unwrap_or_default();

            result.push(json!({
                "store_name": sname,
                "name": sub_name,
                "query": query_str,
                "channel": channel_name(&sub_name),
                "created_at": created,
            }));
        }

        Ok::<_, pgrx::spi::SpiError>(result)
    })?;

    Ok(JsonB(json!(subscriptions)))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_subscription_name_valid() {
        assert!(validate_subscription_name("my_sub").is_ok());
        assert!(validate_subscription_name("sub1").is_ok());
        assert!(validate_subscription_name("_private").is_ok());
        assert!(validate_subscription_name("a").is_ok());
    }

    #[test]
    fn test_validate_subscription_name_empty() {
        assert!(validate_subscription_name("").is_err());
    }

    #[test]
    fn test_validate_subscription_name_too_long() {
        assert_eq!(MAX_SUBSCRIPTION_NAME_LEN, 48);
        assert!(validate_subscription_name(&"a".repeat(48)).is_ok());
        assert_eq!(format!("mentat_sub_trg_{}", "a".repeat(48)).len(), 63);
        for n in [49, 57, 58, 59] {
            let e = validate_subscription_name(&"a".repeat(n)).unwrap_err();
            assert!(e.to_string().contains("the limit is 48"), "{n}: {e}");
        }
    }

    #[test]
    fn test_validate_subscription_name_starts_with_digit() {
        assert!(validate_subscription_name("1sub").is_err());
    }

    #[test]
    fn test_validate_subscription_name_invalid_chars() {
        assert!(validate_subscription_name("my-sub").is_err());
        assert!(validate_subscription_name("my sub").is_err());
        assert!(validate_subscription_name("sub!").is_err());
    }

    #[test]
    fn test_channel_name() {
        assert_eq!(channel_name("all_people"), "mentat_all_people");
        assert_eq!(channel_name("my_sub"), "mentat_my_sub");
    }

    #[test]
    fn test_trigger_function_sql_contains_key_elements() {
        let sql = trigger_function_sql(
            "mentat",
            "test_sub",
            "mentat_test_sub",
            "[:find ?e :where [?e :person/name]]",
            "public.q",
            false,
        );
        assert!(sql.contains("mentat.mentat_sub_test_sub"));
        assert!(sql.contains("q(sub_store, '[:find"));
        assert!(sql.contains("pg_notify"));
        assert!(sql.contains("mentat_test_sub"));
        assert!(sql.contains("[:find ?e :where [?e :person/name]]"));
    }

    #[test]
    fn test_trigger_function_sql_escapes_quotes() {
        let sql = trigger_function_sql(
            "mentat",
            "test_sub",
            "mentat_test_sub",
            "[:find ?name :where [?e :person/name ?name] [(= ?name \"O'Brien\")]]",
            "public.q",
            false,
        );
        // Single quotes are doubled once for the q('...') string
        // literal embedded inside the $$-quoted function body. The function
        // body is dollar-quoted, so the quotes inside it are literal -- there
        // is no second nesting level, hence one level of doubling (O''Brien),
        // not two (O''''Brien).
        assert!(sql.contains("O''Brien"));
    }

    // The trigger fires on the subscribed store's datoms view; it must query
    // that store, not the default one (edn_q), and find it by the view's
    // schema at run time: a store name baked in breaks on rename_store.
    #[test]
    fn test_trigger_function_sql_queries_its_store() {
        let sql = trigger_function_sql(
            "mentat_acme",
            "s",
            "mentat_s",
            "[:find ?n :where [_ :p/name ?n]]",
            "public.q",
            false,
        );
        assert!(sql.contains("q(sub_store, '[:find ?n"), "{sql}");
        assert!(sql.contains("schema_name = TG_TABLE_SCHEMA"), "{sql}");
        assert!(!sql.contains("acme'"), "{sql}");
        assert!(!sql.contains("edn_q"), "{sql}");
    }

    // The function runs as the writer: a pinned path, every call qualified,
    // so a function of the same name earlier on the writer's path isn't the
    // one called (#383).
    #[test]
    fn test_trigger_function_sql_pins_the_path() {
        let sql = trigger_function_sql(
            "mentat",
            "s",
            "mentat_s",
            "[:find ?e]",
            "\"my ext\".q",
            false,
        );
        assert!(
            sql.contains("SET search_path = pg_catalog, pg_temp"),
            "{sql}"
        );
        assert!(
            sql.contains("\"my ext\".q(sub_store, '[:find ?e]'"),
            "{sql}"
        );
        for f in ["md5", "current_setting", "set_config", "pg_notify"] {
            assert!(sql.contains(&format!("pg_catalog.{f}(")), "{f}: {sql}");
            assert!(!sql.contains(&format!(" {f}(")), "{f}: {sql}");
        }
    }

    // The body was $$-quoted with only ' doubled: a query containing $$
    // ended it early (#383).
    #[test]
    fn test_trigger_function_sql_quotes_any_query() {
        let query = "[:find ?e :where [?e :p/name \"$$ $mentat_sub0$ \\ '\"]]";
        let sql = trigger_function_sql("mentat", "s", "mentat_s", query, "public.q", false);
        assert!(sql.contains("AS $mentat_sub1$"), "{sql}");
        assert_eq!(sql.matches("$mentat_sub1$").count(), 2, "{sql}");
        assert!(
            sql.contains("E'[:find ?e :where [?e :p/name \"$$ $mentat_sub0$ \\\\ ''\"]]'"),
            "{sql}"
        );
        assert_eq!(sql_literal("it's"), "'it''s'");
        assert_eq!(sql_literal("a\\b"), "E'a\\\\b'");
    }

    // Token mode, and the too-large fallback in result mode (#379, #400).
    #[test]
    fn test_trigger_function_sql_token_payload() {
        let res = trigger_function_sql("mentat", "s", "mentat_s", "[:find ?e]", "public.q", false);
        let tok = trigger_function_sql("mentat", "s", "mentat_s", "[:find ?e]", "public.q", true);
        assert!(
            res.contains("IF false OR pg_catalog.octet_length(payload) >="),
            "{res}"
        );
        assert!(
            tok.contains("IF true OR pg_catalog.octet_length(payload) >="),
            "{tok}"
        );
        for sql in [&res, &tok] {
            assert!(
                sql.contains("jsonb_build_object('tx', tx_id, 'hash', new_hash)"),
                "{sql}"
            );
            assert!(
                sql.contains("jsonb_build_object('too_large', true)"),
                "{sql}"
            );
            assert!(
                sql.contains("pg_catalog.pg_notify('mentat_s', payload)"),
                "{sql}"
            );
        }
    }

    #[test]
    fn query_attributes_are_what_the_query_reads() {
        let of = |query: &str| {
            let attrs = query_attributes(query)?;
            Some(attrs.into_iter().collect::<Vec<_>>().join(" "))
        };
        let some = |attrs: &str| Some(attrs.to_string());
        assert_eq!(
            of("[:find (count ?e) . :where [?e :a/x ?v] [(> ?v 1)]]"),
            some(":a/x")
        );
        assert_eq!(
            of("[:find ?e ?l :where [?e :a/x] (not [?e :a/y 1]) (or [?e :a/z 1] (and [?e :a/u ?r] [?r :a/v])) \
                 [(get-else $ ?e :a/w 0) ?l] [(missing? $ ?e :a/m)]]"),
            some(":a/m :a/u :a/v :a/w :a/x :a/y :a/z")
        );
        assert_eq!(
            of("[:find ?a :with [[(up ?x ?y) [?x :a/p ?y]] [(up ?x ?y) [?x :a/p ?z] [?q :a/r ?z] (up ?z ?y)]] \
                 :where (up ?a 5)]"),
            some(":a/p :a/r")
        );
        assert_eq!(
            of("[:find ?e :where [(fulltext $ :a/t \"w\") [[?e ?v]]]]"),
            some(":a/t :db/doc")
        );
        assert_eq!(
            of("[:find ?e :where [?e :a/x] (not [?e :a/r ?x] (not-join [?x] [?x :a/n ?y] (or [?y :a/o] [?y :a/p])))]"),
            some(":a/n :a/o :a/p :a/r :a/x")
        );
        for unknown in [
            "[:find ?a :where [?e ?a 1]]",
            "[:find ?a :where [?e 65 1]]",
            "[:find ?a :where [?e :a/x] (not [?e ?a 1])]",
            "[:find (pull ?e [:a/x]) :where [?e :a/x]]",
            "[:find ?e :where [(some-search $ :a/t \"w\") [[?e ?v]]]]",
            "[:find ?e :in $ ?a :where [?e ?a 1]]",
            "[:find ?v :in $ ?e :where [?e :a/x ?v]]",
            "not a query",
        ] {
            assert_eq!(of(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn test_drop_trigger_sql_format() {
        let sql = drop_trigger_sql("mentat", "test_sub");
        assert!(sql.contains("DROP TRIGGER IF EXISTS mentat_sub_trg_test_sub"));
        assert!(sql.contains("DROP FUNCTION IF EXISTS mentat.mentat_sub_test_sub"));
    }
}
