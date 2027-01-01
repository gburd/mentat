#!/usr/bin/env python3
"""Fail if SQL that runs as the caller names something without its schema.

PostgreSQL looks up a name without a schema along the caller's search_path, and
an exact match of the argument types wins over its own function that needs a
cast. So a role that may create objects in one of those schemas (every role in
`public`, in a database from before PostgreSQL 15) can add a function that fits
better, and whoever calls mentat runs it. check-script-search-path.py covers
what runs while the extension is installed; this covers what runs later:

  * the body of each function in the install SQL and in the upgrade script to
    the next version, and the SQL in the string literals of those bodies;
  * views and index expressions there, which keep what the names meant when
    they were made;
  * SQL in string literals of Rust code, tests and comments left out.

It reports calls of functions, catalog tables (pg_class) and casts to built-in
types (::text) without a schema. A function with
`SET search_path = pg_catalog, pg_temp`, or one that sets that path itself, is
safe, and so is not reported. It can't see operators: cast the operands to
types that PostgreSQL has an operator for. The tests in
crates/pg/pg_mentat/src/security_tests.rs check those.

Usage: scripts/pg/check-sql-names.py [file or directory...]
(default: crates/pg/pg_mentat and crates/pg/mentatd)
"""
import glob
import os
import re
import sys

# Every function, aggregate and window function in pg_catalog of PostgreSQL 13
# to 19 that SQL calls by name (not the support functions of types, indexes and
# operators), as prefixes or whole names.
BUILTIN = re.compile(
    r"""(?:
    abs|acldefault|aclexplode|age|any_value|array_(?:agg|append|cat|dims|fill|length|lower|ndims|position|positions|prepend|remove|replace|reverse|sample|shuffle|sort|to_json|to_string|to_tsvector|upper)|ascii|avg|bit_(?:and|or|length|count)|bool_(?:and|or)|btrim
    |cardinality|cbrt|ceil|ceiling|char_length|character_length|chr|clock_timestamp|col_description|concat|concat_ws
    |convert|convert_from|convert_to|corr|count|cume_dist|current_database|current_schemas?|current_setting|currval
    |date_bin|date_part|date_trunc|decode|degrees|dense_rank|div|encode|every|exp|first_value|float8send|floor|format
    |format_type|gen_random_uuid|generate_series|generate_subscripts|get_bit|get_byte|has_\w+_privilege
    |initcap|isfinite|jsonb?_(?:agg|array\w*|build_\w+|each\w*|extract_\w+|insert|object\w*|path_\w+|populate_\w+|pretty|set|strip_nulls|to_record\w*|typeof)|justify_\w+|lag|last_value|lastval|lead|left|length|ln|log|log10|lower|lpad
    |ltrim|make_(?:date|interval|time|timestamp|timestamptz)|max|md5|min|mod|mode|nextval|now|nth_value|ntile|num_nonnulls|num_nulls|numnode|obj_description
    |octet_length|percent_rank|percentile_\w+|pg_(?!temp|mentat|tre|trgm|fts|gaps|infer|turbovec|cron|partman)\w+|phraseto_tsquery|pi|plainto_tsquery|power|querytree|quote_ident
    |quote_literal|quote_nullable|radians|random|rank|regexp_\w+|repeat|replace|reverse|right|round
    |row_number|row_to_json|rpad|rtrim|scale|set_bit|set_byte|set_config|setseed|setval|setweight|sha(?:224|256|384|512)
    |shobj_description|sign|split_part|sqrt|starts_with|statement_timestamp|stddev(?:_pop|_samp)?|string_agg|string_to_array
    |string_to_table|strip|strpos|substr|sum|timeofday|to_(?:ascii|char|date|hex|json|jsonb|number|reg\w+|timestamp|tsquery|tsvector)|transaction_timestamp|translate|trunc|ts_(?:debug|delete|filter|headline|lexize|parse|rank|rank_cd|rewrite|stat|token_type)|tsvector_\w+
    |txid_\w+|unistr|unnest|upper|var_(?:pop|samp)|variance|version|websearch_to_tsquery|width_bucket
    )""", re.X | re.I)
# A call: not after a dot, a quote, a sigil or a letter.
CALL = re.compile(r"(?<![\w.$:@!>\"%])([a-z_]\w*)\s*\(", re.I)
CATALOG = re.compile(r"\b(?:FROM|JOIN|UPDATE|INTO)\s+(?:ONLY\s+)?(pg_(?!temp\b)\w+)\b(?!\s*[.(])", re.I)
CAST = re.compile(
    r"::\s*(text|jsonb?|name|oid|reg(?:class|proc|procedure|type|namespace|config|role|operator)|uuid|bytea"
    r"|timestamptz|float[48]|int[248]|tsvector|tsquery|cstring)\b", re.I)
# Any other function, in the one place where it can't be anything else. Its schema is its
# extension's: mentatd finds pg_mentat's in pg_extension.
OTHER = re.compile(r"\bSELECT\s+(\"?[a-z_]\w*\"?)\s*\(", re.I)
SYNTAX = {"all", "array", "case", "cast", "coalesce", "distinct", "exists", "extract", "greatest", "least", "not",
          "nullif", "overlay", "position", "row", "substring", "trim"}
# The parser makes something else of `unnest(a, b)` in FROM, so it has no schema.
FROM_UNNEST = re.compile(r"(?:\b(?:FROM|JOIN|USING|LATERAL)|,)\s*$", re.I)
# A name that is defined, not called.
DEFINES = re.compile(r"\b(?:FUNCTION|PROCEDURE|TABLE|VIEW|INTO|INDEX|ON|EXISTS|TRIGGER|AGGREGATE|AS|WITH|,)\s+(?:\w+\s+)?$", re.I)
SQL = re.compile(
    r"\b(?:SELECT|INSERT INTO|UPDATE|DELETE FROM|CREATE|ALTER|DROP|WITH|WHERE|FROM|JOIN|VALUES|ORDER BY|GROUP BY"
    r"|PERFORM|CASE WHEN|THEN|COALESCE|AS|AND|OR|LIKE|IS NOT NULL|INTERVAL|COLLATE)\b|\$\d|::")
# Comments and character literals come first: a quote in one opens no string.
RUST = re.compile(
    r"""//[^\n]*|/\*.*?\*/|'(?:\\[^\n]+?|[^\\'\n])'|\bb?r(?P<h>#*)"(?P<raw>.*?)"(?P=h)|"(?P<text>(?:\\.|[^"\\])*)\"""", re.S)
FUNCTION = re.compile(
    r"CREATE\s+(?:OR\s+REPLACE\s+)?(?:FUNCTION|PROCEDURE)\s+([\w.\"{}@]+)\s*\((?P<head>.*?)\bAS\s+(?P<q>\$\w*\$)"
    r"(?P<body>.*?)(?P=q)(?P<tail>[^;]*)", re.S | re.I)
VIEW_OR_INDEX = re.compile(
    r"CREATE\s+(?:OR\s+REPLACE\s+)?(?:(?:MATERIALIZED\s+)?VIEW|(?:UNIQUE\s+)?INDEX)\b[^;]*", re.I)
PINNED = re.compile(r"search_path\s*(?:=|TO)\s*'?pg_catalog\s*,\s*pg_temp", re.I)
PINS_ITSELF = re.compile(r"set_config\('search_path',\s*'pg_catalog, pg_temp'", re.I)


def blank(text):
    """Spaces in place of `text`, so that positions stay."""
    return re.sub(r"[^\n]", " ", text)


def no_comments(sql):
    return re.sub(r"--[^\n]*|/\*.*?\*/", lambda m: blank(m[0]), sql, flags=re.S)


def unqualified(sql):
    """(position, what) for each name without a schema in `sql`."""
    for m in CALL.finditer(sql):
        name = m[1].lower()
        if not BUILTIN.fullmatch(name):
            continue
        before = sql[max(0, m.start() - 60):m.start()]
        if name == "unnest" and FROM_UNNEST.search(before) and several_arguments(sql, m.end()):
            continue
        if DEFINES.search(before) and name in ("format", "version", "mode", "rank"):
            continue
        yield m.start(), f"calls {m[1]}(), write pg_catalog.{m[1]}()"
    for m in OTHER.finditer(sql):
        # "run SELECT f()" tells the user what to do.
        advice = re.search(r"\b[Rr]un\s+$", sql[:m.start()])
        if not advice and m[1].lower() not in SYNTAX and not BUILTIN.fullmatch(m[1]):
            yield m.start(1), f"calls {m[1]}() without a schema"
    for m in CATALOG.finditer(sql):
        yield m.start(1), f"reads {m[1]}, write pg_catalog.{m[1]}"
    for m in CAST.finditer(sql):
        yield m.start(), f"casts to {m[1]}, write ::pg_catalog.{m[1].lower()}"


def several_arguments(sql, at):
    depth = 1
    for c in sql[at:]:
        depth += (c in "([") - (c in ")]")
        if depth == 0:
            return False
        if c == "," and depth == 1:
            return True
    return False


def check_sql(text):
    """A script: bodies of functions that don't pin the path, views, indexes."""
    text = no_comments(text)
    for m in FUNCTION.finditer(text):
        if PINNED.search(m["head"]) or PINNED.search(m["tail"]):
            continue
        body = m["body"]
        pinned = PINS_ITSELF.search(body)
        end = pinned.start() if pinned else len(body)
        for at, what in unqualified(body[:end]):
            # RAISE writes a message, not SQL.
            line = body[body.rfind("\n", 0, at) + 1:at]
            if not re.search(r"\bRAISE\b.*'", line):
                yield m.start("body") + at, f"{m[1]} {what}"
    rest = FUNCTION.sub(lambda m: blank(m[0]), text)
    rest = re.sub(r"\bDO\s+(\$\w*\$).*?\1", lambda m: blank(m[0]), rest, flags=re.S | re.I)
    for m in VIEW_OR_INDEX.finditer(rest):
        for at, what in unqualified(m[0]):
            yield m.start() + at, what


def check_rust(text):
    """String literals that look like SQL, outside tests and comments."""
    test = re.search(r"^#\[cfg\((?:test|any\(test[^\n]*)\)\]\n(?:#\[[^\n]*\]\n)*"
                     r"(?:pub(?:\(crate\))? )?mod \w*tests?\s*\{", text, re.M)
    if test:
        text = text[:test.start()]
    for m in RUST.finditer(text):
        kind = "raw" if m["raw"] is not None else "text"
        sql = m[kind]
        if sql is None or not SQL.search(sql):
            continue
        # The SQL of extension_sql! is a script.
        script = re.search(r"CREATE (?:OR REPLACE )?FUNCTION|CREATE TABLE IF NOT EXISTS mentat\.", sql)
        for at, what in check_sql(sql) if script else unqualified(no_comments(sql)):
            yield m.start(kind) + at, what


def files_of(paths):
    for path in paths:
        if os.path.isfile(path):
            yield path
            continue
        sql = glob.glob(f"{path}/sql/[0-9]*.sql") + glob.glob(f"{path}/sql/monitoring_views.sql")
        edges = glob.glob(f"{path}/sql/pg_mentat--*--*.sql")
        # Released scripts stay as they are; the last one replaces their functions.
        sql += sorted(edges, key=lambda p: [int(n) for n in re.findall(r"\d+", os.path.basename(p))[3:]])[-1:]
        yield from sorted(sql)
        for rs in sorted(glob.glob(f"{path}/**/*.rs", recursive=True)):
            inside = os.path.relpath(rs, path)
            if not re.search(r"(^|/)(tests|benches|target)/|_tests?\.rs$", inside):
                yield rs


def main(argv):
    bad = files = 0
    for path in files_of(argv[1:] or ["crates/pg/pg_mentat", "crates/pg/mentatd"]):
        files += 1
        with open(path, encoding="utf-8") as f:
            text = f.read()
        for at, what in sorted(set((check_rust if path.endswith(".rs") else check_sql)(text))):
            print(f"{path}:{text.count(chr(10), 0, at) + 1}: {what}")
            bad += 1
    if bad:
        sys.exit(f"{bad} names without a schema")
    if not files:
        sys.exit("no files")
    print(f"ok: {files} files, every function, catalog and type has its schema")


if __name__ == "__main__":
    main(sys.argv)
