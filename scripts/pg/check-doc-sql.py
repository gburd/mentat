#!/usr/bin/env python3
"""Run the SQL examples of the documentation and report the ones that fail.

    scripts/pg/check-doc-sql.py [FILE.md ...]      (default: docs/src/*.md, README.md)

Each file gets a new database with pg_mentat installed, on the server the
PG* environment variables name; its ```sql blocks run there in order, in one
session. A page that needs data its text doesn't show can set it up in a
comment readers don't see:

    <!-- doc-sql
    SELECT edn_t('[...]');
    -->

Fence options say what else to expect of a block:

    ```sql,ignore     don't run it (it needs another server, say)
    ```sql,error      it must fail

A page that uses an extension this server doesn't have (CREATE EXTENSION
fails) is skipped from that point on, and reported as such.
"""

import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
BLOCK = re.compile(
    r"^<!-- doc-sql\n(?P<setup>.*?)^-->|^(?P<indent> *)```sql(?P<options>[^\n]*)\n(?P<sql>.*?)^ *```",
    re.M | re.S,
)


def psql(database, sql):
    """Run SQL in one session, stopping at the first error; return stderr."""
    command = ["psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=terse"]
    run = subprocess.run(
        [*command, "-d", database], input=sql, capture_output=True, text=True, timeout=120
    )
    return run.stderr if run.returncode else ""


def check(path):
    """Run one file's blocks; return how many ran and the failures."""
    database = "doc_" + re.sub(r"\W", "_", path.stem.lower())
    psql("postgres", f"DROP DATABASE IF EXISTS {database}")
    psql("postgres", f"CREATE DATABASE {database}")
    error = psql(database, "CREATE EXTENSION pg_mentat")
    if error:
        sys.exit(f"can't install pg_mentat: {error}")

    text = path.read_text()
    ran, failures = 0, []
    for block in BLOCK.finditer(text):
        options = (block["options"] or "").strip(" ,").split(",")
        if "ignore" in options:
            continue
        line = text.count("\n", 0, block.start()) + 1
        sql = block["setup"] or block["sql"]
        error = psql(database, sql.replace("CREATE EXTENSION pg_", "CREATE EXTENSION IF NOT EXISTS pg_"))
        ran += 1
        if "is not available" in error and "extension" in error:
            print(f"{path.relative_to(ROOT)}:{line}: skipped from here: {error.strip()}")
            break
        if "error" in options:
            if not error:
                failures.append((line, "expected an error, got none"))
        elif error:
            failures.append((line, next(m for m in error.splitlines() if "ERROR" in m)))
    if not failures:
        psql("postgres", f"DROP DATABASE {database}")
    return ran, failures


def main():
    paths = [pathlib.Path(p).resolve() for p in sys.argv[1:]]
    paths = paths or [*sorted(ROOT.glob("docs/src/*.md")), ROOT / "README.md"]
    total = failed = 0
    for path in paths:
        ran, failures = check(path)
        total += ran
        failed += len(failures)
        for line, message in failures:
            print(f"{path.relative_to(ROOT)}:{line}: {message}")
    print(f"{total} SQL blocks ran, {failed} failed")
    sys.exit(1 if failed else 0)


main()
