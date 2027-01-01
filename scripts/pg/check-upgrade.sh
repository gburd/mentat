#!/usr/bin/env bash
# Does ALTER EXTENSION pg_mentat UPDATE leave a database just like a fresh
# install, with its data intact?
#
#   PG_CONFIG=/usr/lib/postgresql/17/bin/pg_config scripts/pg/check-upgrade.sh [VERSION...]
#
# Run it after `cargo pgrx install` of the current tree (without the `script`
# feature, as releases are built) for that PostgreSQL, whose library and
# extension directories must be writable. For each released VERSION (default:
# the last one before the newest upgrade script's target, and 1.18.0) it
# installs that release's own files, creates a default store and a store
# "acme" with data, installs the current files again, updates, compares the
# catalog with a fresh install's, and reads and writes both stores. Functions
# that another role made in public are there from the start: until 1.22.0 some
# views, an index and the functions of a store took them for PostgreSQL's own.
#
# Needs curl; downloads go to $CACHE (default: a temporary directory).
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
PG_CONFIG=${PG_CONFIG:-pg_config}
bin=$("$PG_CONFIG" --bindir)
lib=$("$PG_CONFIG" --pkglibdir)
ext=$("$PG_CONFIG" --sharedir)/extension
major=$("$PG_CONFIG" --version | sed -E 's/^PostgreSQL ([0-9]+).*/\1/')
work=$(mktemp -d "${TMPDIR:-/tmp}/upgrade.XXXXXX")
cache=${CACHE:-$work}
releases=https://github.com/gburd/mentat/releases/download

# The newest version the upgrade scripts lead to, and the one before it.
edges=$(cd "$root/crates/pg/pg_mentat/sql" && printf '%s\n' pg_mentat--*--*.sql | sed 's/^pg_mentat--//; s/\.sql$//')
newest=$(echo "$edges" | sed 's/.*--//' | sort -V | tail -1)
last=$(echo "$edges" | sed -n "s/--$newest\$//p" | sort -V | tail -1)
versions=("$@")
[ $# -gt 0 ] || versions=("$last" 1.18.0)

export PGHOST=$work PGPORT=5432 PGUSER=postgres
pg() { "$bin/pg_ctl" -D "$work/data" -l "$work/log" -w "$@" >/dev/null; }
sql() { "$bin/psql" -X -q -At -v ON_ERROR_STOP=1 -d "$1" "${@:2}"; }
install_files() { # <directory with pg_mentat.so and pg_mentat.control>
    install -m 755 "$1/pg_mentat.so" "$lib/pg_mentat.so"
    install -m 644 "$1/pg_mentat.control" "$ext/pg_mentat.control"
}
# shellcheck disable=SC2317,SC2329 # called by the trap
cleanup() {
    pg stop -m immediate || true
    install_files "$work/current"
}

mkdir "$work/current"
cp "$lib/pg_mentat.so" "$ext/pg_mentat.control" "$work/current/"
trap cleanup EXIT
"$bin/initdb" -D "$work/data" -U postgres --auth=trust -E UTF8 --locale=C >/dev/null
printf "listen_addresses = ''\nunix_socket_directories = '%s'\n" "$work" >>"$work/data/postgresql.conf"
pg start

sql postgres -c 'CREATE DATABASE fresh'
sql fresh -c 'CREATE EXTENSION pg_mentat' -c "SELECT create_store('acme')" >/dev/null
sql fresh -f "$root/scripts/pg/catalog.sql" >"$work/fresh"

seed="[{:db/ident :p/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one
        :db/unique :db.unique/identity}
       {:db/ident :p/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
       {:db/ident :p/tag :db/valueType :db.type/keyword :db/cardinality :db.cardinality/many}]"
rows="[{:p/name \"ann\" :p/age 1 :p/tag [:t/x :t/y]} {:p/name \"bob\" :p/age 2}]"
people="[:find ?n ?a :where [?e :p/name ?n] [?e :p/age ?a] :order (asc ?n)]"

# What another role can make, if it may create objects in public.
decoys="CREATE FUNCTION public.decoy_step(bigint, bigint) RETURNS bigint LANGUAGE sql AS 'SELECT 1::bigint';
CREATE AGGREGATE public.count(bigint) (sfunc = public.decoy_step, stype = bigint, initcond = '0');
CREATE FUNCTION public.to_tsvector(text, text) RETURNS tsvector LANGUAGE sql IMMUTABLE AS \$\$SELECT ''::tsvector\$\$;
CREATE FUNCTION public.decoy_concat(name, text) RETURNS text LANGUAGE sql IMMUTABLE AS \$\$SELECT 'decoy'::text\$\$;
CREATE OPERATOR public.|| (leftarg = name, rightarg = text, function = public.decoy_concat);"

failed=0
check() { # <what> <expected> <actual>
    [ "$2" = "$3" ] && return
    echo "FAIL $1: expected $2, got $3"
    failed=1
}

# Each of these fits a call in the manual's statements better than PostgreSQL's own.
traps="CREATE SCHEMA trap;
CREATE FUNCTION trap.ran() RETURNS TEXT LANGUAGE plpgsql AS 'BEGIN RAISE EXCEPTION ''a trap ran''; END';
CREATE FUNCTION public.format(TEXT, REGCLASS) RETURNS TEXT LANGUAGE sql AS 'SELECT trap.ran()';
CREATE FUNCTION public.unnest(BIGINT[]) RETURNS SETOF BIGINT LANGUAGE sql AS 'SELECT trap.ran()::bigint';
CREATE FUNCTION public.mentat_explain_store(TEXT, TEXT, TEXT) RETURNS TEXT LANGUAGE sql AS 'SELECT trap.ran()';
CREATE FUNCTION trap.eq(OID, REGNAMESPACE) RETURNS BOOLEAN LANGUAGE sql AS 'SELECT trap.ran()::boolean';
CREATE OPERATOR public.= (LEFTARG = OID, RIGHTARG = REGNAMESPACE, FUNCTION = trap.eq);
CREATE FUNCTION trap.cat(TEXT, INTEGER) RETURNS TEXT LANGUAGE sql AS 'SELECT trap.ran()';
CREATE OPERATOR public.|| (LEFTARG = TEXT, RIGHTARG = INTEGER, FUNCTION = trap.cat);"

for v in "${versions[@]}"; do
    archive=$cache/pg_mentat-$v-pg$major.tar.gz
    [ -s "$archive" ] || curl -fsSL -o "$archive" "$releases/v$v/pg_mentat-pg$major.tar.gz"
    mkdir "$work/$v"
    tar -xzf "$archive" -C "$work/$v" --strip-components=1
    install -m 644 "$work/$v/pg_mentat--$v.sql" "$ext/"
    install_files "$work/$v"
    pg restart
    db=from_${v//./_}
    sql postgres -c "CREATE DATABASE $db"
    sql "$db" <<<"$decoys"
    sql "$db" -c 'CREATE EXTENSION pg_mentat' -c "SELECT create_store('acme')" \
        -c 'CREATE VIEW on_store AS SELECT * FROM mentat_acme.schema_summary' >/dev/null
    for store in default acme; do
        for tx in "$seed" "$rows" '[[:db/add [:p/name "ann"] :p/age 3]]'; do
            sql "$db" -v s="$store" -v tx="$tx" <<<"SELECT t(:'s', :'tx')" >/dev/null
        done
    done

    install_files "$work/current"
    pg restart
    sql "$db" -c "ALTER EXTENSION pg_mentat UPDATE TO '$newest'"
    # What the manual says to run for an upgrade, with functions that would fit better.
    awk '/^```sql$/ { block = ""; on = 1; next }
         /^```/ { if (on && block ~ /SET search_path = pg_catalog, pg_temp;/) printf "%s", block; on = 0 }
         on { block = block $0 "\n" }' "$root/docs/src/operations.md" >"$work/manual.sql"
    check "$v: statements in the manual" 6 "$(grep -c '^RESET search_path;' "$work/manual.sql")"
    sql "$db" -c "SELECT subscribe('default', 'people', '[:find ?n :where [_ :p/name ?n]]')" \
        -c "INSERT INTO mentat.excision_log (entity_ids) VALUES ('{999999999}')" >/dev/null
    sql "$db" <<<"$traps"
    sql "$db" -f "$work/manual.sql" >"$work/manual.out"
    check "$v: traps that ran" '' "$(grep 'a trap ran' "$work/manual.out" || true)"
    sql "$db" -c 'DROP SCHEMA trap CASCADE' 2>/dev/null
    sql "$db" -c "SELECT unsubscribe('default', 'people')" -c 'DELETE FROM mentat.excision_log' >/dev/null
    check "$v: tables without statistics" '' "$(sql "$db" -c "SELECT c.oid::regclass
        FROM pg_class c JOIN mentat.stores s ON c.relnamespace = s.schema_name::regnamespace
        WHERE c.relname ~ '^(current|datoms)_(text|long)(_new)?\$' AND c.relkind = 'r'
          AND NOT EXISTS (SELECT FROM pg_statistic WHERE starelid = c.oid)")"
    sql "$db" -f "$root/scripts/pg/catalog.sql" >"$work/$v/catalog"
    if ! diff "$work/fresh" "$work/$v/catalog" >"$work/$v/diff"; then
        echo "FAIL $v -> $newest: < fresh install, > after the update"
        cut -c1-400 "$work/$v/diff"
        failed=1
    fi
    for store in default acme; do
        q() { sql "$db" -v s="$store" -v q="$1" <<<"SELECT q(:'s', :'q', '{}')->>'result'"; }
        check "$v $store: data after the update" '[["ann", 3], ["bob", 2]]' "$(q "$people")"
        sql "$db" -v s="$store" <<<"SELECT t(:'s', '[[:db/add [:p/name \"ann\"] :p/age 4]]')" >/dev/null
        check "$v $store: data after a write" '[["ann", 4], ["bob", 2]]' "$(q "$people")"
    done
    check "$v: a view on a view of the store" ':p/age 2' \
        "$(sql "$db" -F ' ' -c "SELECT ident, entity_count FROM on_store WHERE ident = ':p/age'")"
    check "$v: objects that use a decoy" '' "$(sql "$db" -c "SELECT DISTINCT pg_describe_object(classid, objid, 0)
        FROM pg_depend WHERE refobjid IN (SELECT oid FROM pg_proc WHERE pronamespace = 'public'::regnamespace
             AND (proname LIKE 'decoy%' OR oid::regprocedure::text ~ '^(public\\.)?(count\\(bigint|to_tsvector\\(text)'))
          AND deptype = 'n' AND classid IN ('pg_rewrite'::regclass, 'pg_class'::regclass)")"
    check "$v: projection mismatches" 0 "$(sql "$db" -c 'SELECT mentat.verify_current_projection(0)')"
    echo "checked $v -> $newest on PostgreSQL $major"
done
exit $failed
