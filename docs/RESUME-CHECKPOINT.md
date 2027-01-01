# Resume checkpoint — after 1.9.0 + first scale benchmark run

## State
- v1.9.0 released (Codeberg + GitHub, auto-mirror works). master 33ae0613.
  GitHub Release v1.9.0 has: pg_mentat pg15/16/17, mentat-cli, sqlite-ext .so,
  duckdb ext (v1.5.5 linux_amd64).
- One SQL surface on all backends: edn_t / edn_q / edn_pull / edn_eval.
  PG keeps mentat_* as deprecated wrappers; 1.8.0->1.9.0 upgrade tested.
- New: crates/sqlite/ext (SQLite loadable ext), QueryInputs::merge (mixed :in).
- CI green on master (ci + installcheck). v1.9.0 tag's own CI run had one red job
  (test-duckdb curl/unzip into missing ~/.local/bin) — fixed on master 8c6c8816.
- PGXN: first publish FAILED on META.json (PostgreSQL prereq "13.0" not semver);
  fixed on master (238c7926) but v1.9.0 tag predates it -> PGXN has nothing yet.
  Secrets PGXN_USERNAME/PASSWORD ARE set on gburd/mentat.
- DuckDB registry PR https://github.com/duckdb/community-extensions/pull/2812 —
  DRAFT, ref 5f03696b (1.9.0). Root Makefile now forwards configure_ci/release/
  test_* to crates/duckdb (registry clones repo root). Their CI workflow run needs
  maintainer approval (first-time contributor); none has run a build yet.
- EC2: ALL mentat instances terminated, SGs + keys deleted.

## Scale suite: benchmarks/scale/ (results: benchmarks/results/scale-2026-09-27T010840Z/)
r6id.metal, s_b 857GiB (85%), 1M..303M datoms, DB <=28% of s_b.
Bottlenecks to fix (in priority order):
1. pg: no AVET index on current_* -> q1/q2/:in/as_of O(n). Add (store_id,a,v) INCLUDE (e).
2. sqlite-ext + duckdb: Store::open per call scans parts view -> O(history) per call,
   quadratic bulk load. Cache Store / partition map per path.
3. embedded as_of: NOT EXISTS over timelined_transactions has no (e,a,v) index.
4. embedded: tx >= 5461 datoms panics (db.rs insert_non_fts_searches off-by-one).
5. embedded: interrupted query panics in projectors/simple.rs, poisons lock.
6. embedded: many-thread readers collapse (likely SQLite global allocator mutex).
7. pg: (count ?i) -> COUNT(DISTINCT e) + full sort; edn_q JSONB 256MB result cap;
   max_result_rows / temp_file_limit defaults bite at scale (document).

## IN FLIGHT (1.10.0) — started 2026-09-27
User asked: CLI + Datomic layer updated/tested? DuckDB registry ran? Quack server +
benchmark; fix all 5 benchmark issues; auto index create/drop; optimize count.
- Answer given: CLI was NOT updated for 1.8/1.9 (no inputs/as-of/pull/eval, only
  parser unit tests); model suite lacked :in/history/cas coverage. Registry: 3 runs
  "action_required" (fork CI needs a DuckDB maintainer; we can't approve - 403).
  PR #2812 marked READY for review 2026-09-27.
- Dev boxes (c7i.8xlarge each): /tmp/mentat_dev.env  PG_ID/EMBEDDED_ID/EXT_ID + IPs,
  KEY=mentat-dev-20260927-132950-key SG=sg-0265c9d1805273c66. TERMINATE ALL 3 when done.
- Agents: PG 7e8d9f6a (auto-index, count, edn_q_rows, limits; version->1.10.0)
          EMBEDDED 9e024292 (5 engine bugs, auto-index, count, CLI, model tests, shared inputs helper)
          EXT ecb272fa (per-path Store cache in both exts, DuckDB Quack server + benchmark)

## DONE 2026-10-15 — sparsemap evaluated, not adopted (docs/design/sparsemap-evaluation.md)
(Original TODO, added 2026-09-27, kept for context:)
sparsemap = the maintainer's compressed bitmap library in C (sm.c/sm.h, MIT;
~/ws/sparsemap, codeberg.org/gregburd/sparsemap). Other projects vendor sm.c/sm.h
via contrib/*_sync.sh (e.g. pg_tre). ~/ws/sparsemap/rust/ has only packaged
crates up to 5.5.1 in target/ — no current Rust crate source, so using it from Rust
means either publishing a 5.7.0 crate or vendoring sm.c behind a -sys binding.
mentat does NOT use it yet. 5.7.0: small-set mode (<1024 bits stored as a bare uint64 array,
PostgreSQL Bitmapset layout, RLE-aware promote/demote), fixes to sm_equals/sm_hash/
sm_compare on differently-built equal maps, sm_split invalid output, sm_offset
overflow; zero-warning strict-flag build; wire format v2 unchanged.
Evaluate where it would help mentat, e.g.:
- entity-id sets in the query engine (VALUES joins for coll :in inputs, NOT EXISTS
  / as-of retraction sets, `pull` visited sets);
- the auto-index work (per-attribute usage tracking) and partition/tx high-water maps;
- pg_mentat: tx/entity bitmaps for history/as-of scans (it's PG-Bitmapset-compatible
  in small-set mode).
Deliverable: a short evaluation note (docs/) + a benchmark on a real hot path before
adding any dependency (pin by crates.io version or git tag, never a local path).

## Restart 2026-09-27 ~18:00 UTC (third wave; earlier agents timed out/stopped)
Committed so far: 60c4a966 (>=5461 tx panic), cac32747 (interrupted query), 3a1d1cd8 (pg AVET + 1.10.0 bump).
Uncommitted on floki: embedded issue-3 WIP (q_explain_temporal, scale_regressions.rs).
Agents: PG bed19273 (M2 count, M3 auto-index, M4 edn_q_rows, M5 gate)
        EXT ad3f21cd (E1 cache, E2 measure, E3 Quack packaging, E4 Quack bench, E5 gate)
        EMBEDDED 4cffaed8 (M3 as_of idx+migration+O(1) open, M4 sqlite flags+mmap, M5 auto-index,
                           M6 count, M7 shared options helper, M8 CLI, M9 model tests, M10 gate)
Decided: commit root .cargo/config.toml [env] LIBSQLITE3_FLAGS=-USQLITE_ENABLE_MEMORY_MANAGEMENT
  -DSQLITE_DEFAULT_MEMSTATUS=0 (8 clients: 20 -> 542 ops/s) + runtime mmap_size.
DuckDB registry #2812: marked ready for review; fork CI runs "action_required" (needs a
  DuckDB maintainer to approve; we got 403). Mergers are mostly sebastiaan-dev.

## 1.10.0 — DONE on master (unpushed), 2026-09-28
33 commits since origin/master (72ee3765..8583d5bf). Final gates on the committed tree:
fmt clean, clippy -D warnings 0 (workspace + both exts), 87 test binaries, mino/script/cli
features, cargo deny ok, SQLite + DuckDB smoke PASS, pg16+script 1916/0/1, pg16 1871/0,
mentatd builds. Not yet: version tag v1.10.0 / push (awaiting user), pg13-18 matrix on CI.
Registry PR #2812: ready for review; fork CI still "action_required" (DuckDB maintainer
must approve; we get 403). Its ref is 1.9.0 (5f03696b) — bump to the v1.10.0 commit when tagged.
Open follow-ups: WAL restart could also run on Store drop; process-wide ext store cache for
the Quack server; Quack backlog=5 upstream; retractEntity doesn't retract incoming refs;
cas/retractEntity lookup refs; pg 5-place pattern inside not/rules; edn_q_rows collects in
one call; sparsemap v5.7.0 evaluation (TODO above).

## 1.10.0 tagged + pushed (2026-09-28)
- Merged origin's v1.9.1 (pg_dump fix) first: upgrade edge is now
  pg_mentat--1.9.1--1.10.0.sql (also registers managed_indexes/index_evidence for
  pg_dump). EC2-verified: 1.9.0 -> 1.9.1 -> 1.10.0 in place, pg_dump/restore, 37
  dump-registered tables fresh == upgraded; pg16+script 1916/0/1; workspace green.
- v1.10.0 = 3d4e73a2. Its release run FAILED: build-sqlite-ext / build-duckdb-ext
  smoke "store not reused" (fd check assumed bash's .system exec; Ubuntu's dash
  forks). No GitHub Release, no PGXN. Fixed in 5d5b1573 (test-only; CI ext jobs
  green). Decision pending: v1.10.1 at 5d5b1573 (recommended; no tag move).
- Registry PR #2812 head 25eabfde: version 1.10.0, ref 3d4e73a2 (ext code identical
  at 5d5b1573). Workflows still await maintainer approval; comment posted.
- EC2: all mentat instances/keys/SGs deleted.

## v1.10.1 RELEASED (2026-09-28)
- Tag v1.10.1 = 3e1100e3 (1.10.0 + test-script fix 5d5b1573, empty upgrade edge
  pg_mentat--1.10.0--1.10.1.sql). CI green on it (all jobs, pg13-18).
- Release run 36429089526: attempts 1-2 failed build-duckdb-ext on a rustup
  mid-build component install ("detected conflict: bin/cargo-fmt|cargo-clippy");
  fixed in abe1f605 (release.yml installs rustfmt+clippy with the toolchain);
  attempt 3 green. GitHub Release has 6 assets; PGXN shows pg_mentat 1.10.1; the
  pg tarball ships 1.9.0->1.9.1->1.10.0->1.10.1.
- v1.10.0 stays as a tag with no release (documented in CHANGELOG 1.10.1).
- Registry PR #2812 head 8bda202a: version 1.10.1, ref 3e1100e3. Still awaits a
  maintainer to approve its build workflows. COMMUNITY_EXT_PAT is unset, so
  release.yml's registry job skips (bumps are manual on branch mentat-1.8.0).

## v1.10.3 RELEASED (2026-10-02) — DuckDB registry fixes
- PR #2812 at v1.10.2 (e5613091, cut 2026-09-30 by another session; release run
  cancelled, no pg/META bump) still failed macOS + Windows. Two causes:
  (1) crates/duckdb/Makefile `TARGET_INFO=-p mentat_duckdb` replaced ci-tools'
  macOS `--target <triple>` -> now `+=`; (2) registry DUCKDB_LATEST_STABLE moved
  to v1.5.6 and our unstable-C-API build was v1.5.5 -> duckdb-rs ~1.10506.0,
  TARGET_DUCKDB_VERSION/CI/release/docs v1.5.6.
- v1.10.3 = a835c85e. Verified BEFORE touching the PR by running the registry's
  build.yml on fork branch mentat-test-1.10.3 (deleted after): all 5 platforms
  green, osx_arm64 + windows ran SQLLogicTest (linux_amd64/arm64 and osx_amd64
  skip tests). Local ubuntu:24.04: make test_release SUCCESS (venv duckdb 1.5.6),
  smoke PASS with v1.5.6 CLI, v1.5.5 CLI refuses the binary.
- mentat CI green on a835c85e; release run green first try: GitHub Release 6
  assets, PGXN pg_mentat 1.10.3, pg edge pg_mentat--1.10.1--1.10.3.sql.
- PR #2812 head 0aaca0f0 (version 1.10.3, ref a835c85e); comment posted correcting
  the 1.10.2 claim. Its CI is "action_required" again (each push to the PR needs
  maintainer approval for fork workflows).
- Treadmill: every DuckDB patch release (registry stable bump) needs a mentat
  release while on the unstable C API. See docs/registry-publishing.md.

## IN PROGRESS: native DuckDB storage for the DuckDB extension (2026-10-05)
Design: docs/duckdb-native-storage-plan.md. User: "fix the DuckDB extension so that it uses
DuckDB storage, test, qualify and re-release it. Don't change the README and registry description."
- M0 spike done. M1 (storage seam) DONE, all on master, unpushed:
  8692a552 SqlConn/SqlValue seam + SqlValue codec; 01b8bc91 transactor via &dyn MentatStoring;
  780b0820 projector/pull/cache via the seam + run_algebrized_query_on/q_once_on + DuckDB identifier quoting.
  Gate: workspace 87/87, mino/CLI/sqlite-ext features, clippy clean.
- M2 DONE b2bc60a1/76266cf5: crates/duckdb/store (mentat_duckdb_store) + tests-harness (separate
  workspace, bundled duckdb): 7/7. M3 DONE 5a6b850b/7258fca3: extension stores in DuckDB schemas;
  SQLLogicTest SUCCESS (duckdb 1.5.6 in ubuntu docker), smoke PASS.
  Gotchas: entrypoint db handle only valid during init -> one connection made there, calls
  serialized; CREATE TYPE in non-main schema breaks WAL replay on 1.5.6 -> inline UNION type;
  `end` reserved; no partial indexes / no index on UNION; named+positional params can't mix.
- NEXT M4 qualify: mino model suite on DuckDB backend, broader Datalog cases, perf vs 1.10.3,
  registry build on fork (5 platforms). M5: release 1.11.0 + registry PR (new PR; #2812 merged).
- EC2 dev box (account 170848442262 = hotdog profile now): /tmp/mentat_duck.env
  (DEV_ID i-0d9deacbbbb1b24bd, DEV_IP 3.21.158.53, key mentat-duck-20261005-135857-key, SG sg-03e8945a1022cb82d).
  Sync with /tmp/sync.sh (never --delete, excludes submodule/target/.cargo registry).
- M4 (2026-10-05, in progress): differential test vs SQLite (60 queries x now/asOf/since)
  PASSES and is proven to catch regressions; model suite 12/12 on DuckDB. Perf A/B at xs
  (1.10.3 SQLite-in-ext vs new DuckDB storage, single client, median ms): point 0.58 vs 2.95,
  ref_traversal 2.54 vs 12.1, aggregate 2.97 vs 3.67, predicate 3.41 vs 11.4, pull 0.55 vs 3.0,
  as_of 8.7 vs 25.4, since 1.23 vs 2.33, inputs 0.90 vs 4.9; small tx 185 vs 69 tx/s;
  load 2.3 s vs 5.6 s. ROOT CAUSE: the UNION v column (q2 on typed columns 3.3 ms vs 16.4 ms
  on UNION; q1 1.5 vs 2.4). NEXT: add typed shadow columns v_i BIGINT/v_d DOUBLE/v_s VARCHAR
  next to UNION v (written on insert), render typed-constant equality, e=v joins, numeric
  compares, aggregates and known-type projections on them in the DuckDB dialect; re-run A/B
  at xs and s; then registry fork build, CHANGELOG, 1.11.0.
  Box scripts: ~/ab.sh (SC=xs|s), ~/abtab.py, /tmp/plan4.py (q2 layout probe).
- 2026-10-05 21:15Z: 1.11.0 prepared and pushed (master 89288a08, NOT tagged). EC2 release gate
  ALL GREEN (fmt, clippy ws+exts, 89 test bins, features, deny, both ext smokes, SQLLogicTest
  on ubuntu+duckdb 1.5.6, harness 21, pg16+script 1916/0/1, pg16 1871/0). Perf A/B committed
  (95bf16b4, benchmarks/results/duckdb-native-*/findings.md). BLOCKED on GitHub Actions major
  outage: mentat CI (run 37371816400) and the fork registry build (gburd/community-extensions
  branch mentat-test-1.11.0, run 37371906132) were cancelled unrun. NEXT when GitHub recovers:
  re-run both; if green tag v1.11.0 at 89288a08, watch release.yml + PGXN, open a NEW registry PR
  (version 1.11.0, ref = tag commit; #2812 already merged), delete fork test branch, terminate
  EC2 i-0d9deacbbbb1b24bd (+ key mentat-duck-20261005-135857-key, SG sg-03e8945a1022cb82d).

## v1.11.0 RELEASED (2026-10-05) — DuckDB extension stores its datoms in DuckDB
- Tag v1.11.0 = 89288a08. mentat CI green (all jobs incl. pg13-18, test-duckdb + store harness);
  release run green: GitHub Release 6 assets (duckdb ext 2.7 MB tarball), PGXN pg_mentat 1.11.0.
  Release asset verified in a clean ubuntu container: datoms land in DuckDB, no file written.
- Registry: NEW PR duckdb/community-extensions#2935 (branch gburd:mentat-1.11.0, version 1.11.0,
  ref 89288a08). Same descriptor passed the registry build on the fork (5 platforms; SQLLogicTest
  on osx_arm64 + windows). #2812 (initial listing) was merged 2026-10-05.
- README / registry description intentionally NOT updated (user instruction); they still say
  "embeds the mentat SQLite store". CHANGELOG lists this under Known gaps.
- EC2 (account 170848442262) terminated; key + SG deleted.
- Follow-ups: connection pool (calls serialized), batch per-call statements (point lookups
  ~3 ms), fulltext on DuckDB, ATTACHed-database stores, migration from 1.10.x SQLite files.
- 2026-10-05 later: README / extension README / registry description DID get updated (c3010c5c,
  user request); registry PR #2935 MERGED 2026-10-06.

## v1.11.1 RELEASED (2026-10-07) — Nix derivations named after the real version
- Report from solnix.io: `nix build github:gburd/mentat/<tag>#pg_mentat-pg18` named the
  derivation pg_mentat-pg18-1.6.2 on every tag since v1.9.1 (flake.nix hardcoded extVersion
  1.6.2 / cargoVersion 1.6.1). Fixed: 20cbe2b9 (flake reads pg_mentat.control default_version
  + Cargo.toml [workspace.package].version; checks.<sys>.version-sync), d70100f7 (CI nix-build
  builds version-sync and asserts pg16/pg18 .version == control; release.yml gate requires
  Cargo.toml, pg_mentat.control, pg_mentat/Cargo.toml, META.json == tag; README sandbox note).
- Tag v1.11.1 = 065bf94b (no-op pg_mentat--1.11.0--1.11.1.sql). EC2 gate green (same set as
  1.11.0 + 1.11.0->1.11.1 in-place upgrade + pg_dump/restore). Local `nix build
  --option sandbox relaxed` of pg_mentat-pg18-1.11.1 loads in nixpkgs PG 18.3.
  `nix eval github:gburd/mentat/v1.11.1#packages.x86_64-linux.pg_mentat-pg18.name` =
  pg_mentat-pg18-1.11.1. Release run green: 6 assets, PGXN 1.11.1.
- DuckDB extension code unchanged since 1.11.0, so no registry bump (registry stays 1.11.0).
- EC2 i-02fa4111dc910ed11 + SG + key deleted.

## v1.12.0 RELEASED (2026-10-11) — embedded engine published to crates.io
- Tag v1.12.0 = b8b72e74. 22 SQLite-engine crates published to crates.io for
  the first time, under free package names (library names unchanged, so
  `use mentat::`/`use edn::`/`use gc::` still compile):
  mentat->mentatdb(lib mentat), edn->mentat_edn(lib edn),
  vendored gc/gc_derive->mino_gc/mino_gc_derive(libs gc/gc_derive),
  core_traits/db_traits/sql_traits/public_traits/query_*_traits->mentat_*.
  All at 1.12.0 except mino_gc 0.5.1 / mino_gc_derive 0.5.0 (upstream).
  publish=false: pg_mentat, mentatd, SQLite+DuckDB extensions, mentat_ffi,
  benchmark runner.
- GitHub Release v1.12.0: 6 assets. PGXN pg_mentat 1.12.0. Registry PR opened
  by release.yml (DuckDB ext code unchanged since 1.11.0). pg upgrade edge
  pg_mentat--1.11.1--1.12.0.sql is a no-op.
- Qualified in a clean ubuntu:24.04 Docker container (AWS hotdog creds were
  gone again, so no EC2): cargo metadata (22@1.12.0), fmt, clippy -D warnings
  (ws+sqlite ext), cargo test 89 ok/0 fail, features (mino/script/mino-rs/ffi),
  cargo deny, cargo publish --dry-run, SQLite ext smoke. Verified a clean
  external consumer builds with just `mentatdb = "1.12"` and runs a query.
- Follow-up commits after the tag (included in the published crates, not the
  tag): bd84c46a add repository to 16 crates; 2bec3f0d version the mino->gc
  dep; 24b5fed9 drop version on the circular projector_traits dev-dep;
  ea242e58 add mentatdb description. See docs/crates-io-publishing.md for the
  runbook + the 5 gotchas (rate limit, dep versions, circular versioned
  dev-deps, required description, cargo-deny self-dev-dep panic).
- NO EC2 used (hotdog creds absent). Publish token: ~/.cargo/credentials.toml;
  CARGO_HOME must be unset (repo .cargo/ has no creds).

## v1.13.0 RELEASED (2026-10-14) — PostgreSQL ergonomics from a Datomic-team review
- Tag v1.13.0 = 87564a17. Came out of a Datomic/Clojure/Postgres-expert review
  of pg_mentat (report at /tmp/pg_mentat-review-2026-10-14.md). Filed 8 Codeberg
  issues #325-332 (GitHub has issues DISABLED; it's a mirror). This release
  closed #329, #331, #332; verified #327 on PG. Deferred (open, need design):
  #325 user-defined txfns, #326 retractEntity ref-cascade, #328 scripting-q over
  history, #330 explain collection :in.
- Changes (no engine/storage/semantics change):
  - #329 deprecation WARNING (one/session) on mentat_transact/query/pull/eval;
    README says edn_* is canonical.
  - #331 trusted=true injected into the PACKAGED control file by release.yml +
    flake.nix (pgrx 0.17 rejects it in source; PG accepts it). Verified in the
    shipped pg16 tarball.
  - #332 optional pg_fts (BM25) + pg_turbovec (vector) helpers sql/28,29, soft
    has_<ext>() pattern. Follow-up (open): wire (bm25-match)/(turbovec-near)
    where-fns in functions/query.rs.
  - #327 cas/retractEntity lookup refs already work on PG (resolve_entity_place);
    added test; retitled #327 to SQLite-only scope.
  - deps: rustls 0.23.45->0.23.46 (RUSTSEC-2026-0346..0349); fixed flaky
    mentatd test_touch_resets_expiry (50ms TTL race -> 500ms).
- Qualified on EC2 Debian 12 (KIWI account 830118047484, hotdog creds still
  absent): pgrx pg16 1872/0, pg16+script 1917/0/1; local SQLite 89 bins, fmt,
  clippy, deny clean; EC2 DuckDB ext build+smoke+harness 21; CI green pg13-18 +
  nix-build; release.yml green (6 assets, PGXN 1.13.0). crates.io: all 20
  changed crates published at 1.13.0 (gc crates stay 0.5.x) — NO rate limiting
  on version bumps of existing crates (unlike the 1.12.0 new-crate burst).
  DuckDB registry: skipped (no PAT; ext unchanged since 1.11.0).
- Announcement: GitHub Release v1.13.0 body (edited to a human-facing summary).
- EC2 i-058dc2f42a620ade0 + SG + key deleted.

## v1.14.0 RELEASED (2026-10-14) — rest of the Datomic-team review
- Tag v1.14.0 = caa7a0cc. Commits: ec68db6e (#332 bm25-match / turbovec-near
  where-fns + fix attach_turbovec_attribute; #330 EXPLAIN/query_sql/query_view
  honour collection :in), feaca8b9 (#326 retractEntity retracts inbound refs on
  all 3 backends + pg reads current_datoms not the log; #327 lookup refs in tx
  fns on SQLite/DuckDB; #328 scripting q on as-of/since), 9112c8fc (#325 user
  tx-functions :db/fn, pg script builds, functions/txfn.rs pre-pass,
  mentat.txfn_max_depth, bootstrap entid 20), e1cd344f (2nd flaky mentatd
  session test), af978018 (docs/design/*.md), caa7a0cc (release bump +
  pg_mentat--1.13.0--1.14.0.sql).
- Issues #325-#332 all closed on Codeberg; follow-up #333 = tx-functions on
  the embedded SQLite/DuckDB backends.
- Qualified on EC2 Debian 12 (kiwi 830118047484): pgrx PG16+PG17 1880/0,
  +script 1933/0/1 (PG17 with pg_fts 1.12.0 + pg_turbovec 2.12.1 built and
  installed), DuckDB ext build+smoke+SQLLogicTest+harness, upgrade 1.13.0->1.14.0
  == fresh (204 fns prosrc md5 + bootstrap rows), tx-fn on upgraded db,
  pg_dump/restore; local SQLite 89 bins, fmt, clippy, deny. Each intermediate
  commit compiles (no-script and script). CI + installcheck green on caa7a0cc.
- Released: GitHub Release (6 assets, trusted control, notes edited),
  PGXN 1.14.0, crates.io 1.14.0 (20 crates; gc stays 0.5.x). A clean consumer
  on mentatdb =1.14.0 verified cas-via-lookup-ref + inbound-ref retraction.
- EC2 i-02397aec9cd81a2ef + SG + key deleted.

## master after v1.14.0 (2026-10-15) — unreleased, CHANGELOG "Unreleased" is current
- fa516c92 #333: tx-functions on embedded SQLite (mino) + DuckDB, shared
  `mentat_script::txfn`; `:db/fn` defined lazily (no store migration). #333 closed.
- 7db12005 sparsemap evaluated, not adopted (docs/design/sparsemap-evaluation.md).
- a377c4d7 DuckDB: duckdb/duckdb#26828 (1.4.0-1.5.6: replayed WAL rows lost
  from secondary ART indexes at the next checkpoint, so `a = X` returns 0 and
  DELETE fails FATAL). Stores now have no secondary indexes, and `open` drops
  the 1.11-1.14 ones, which also repairs a store that was already hit.
  Verified on a store corrupted by the released 1.14.0 extension.
- 29f136fb..9fabfaf2 DuckDB perf: `MENTAT_DUCKDB_POOL` connection pool plus a
  per-store write lock. Point lookups at 8 threads went ~320 -> ~1500 ops/s.
  Single-client latency is unchanged (DuckDB scan-bound; next lead: cluster
  datoms by (a, e)). Only 3 parameterized bookkeeping statements are cached:
  in DuckDB 1.5.x, a reused plan keeps stale statistics
  (duckdb/duckdb#24696/#24182, fixed on main, not released).
  Findings: benchmarks/results/duckdb-perf-2026-10-15T010700Z/findings.md.
- External:
  - DuckDB registry PR duckdb/community-extensions#3072 (1.14.0) is open.
  - Codeberg PR #324 is closed.
  - The Quack backlog issue is duckdb/duckdb-quack#318.
- EC2 (kiwi): every mentat-* instance, SG and key is deleted. The hotdog
  profile is gone; use kiwi.
- (superseded: 1.15.0 is released, see below)

## v1.15.0 RELEASED (2026-10-15) — tag 88ee547f
- Gate (EC2 c6i.4xlarge, kiwi):
  - pgrx PG16/17 1880/0, +script 1934/0/1.
  - 1.14.0->1.15.0 upgrade == fresh (202 functions, 327 objects, idents and
    schema rows).
  - DuckDB: harness, smoke, SQLLogicTest, concurrency, the #26828 repro, and
    repair of a 1.14.0-corrupted store.
- GitHub Release has 6 assets (shipped control file has `trusted = true`).
  PGXN and crates.io are at 1.15.0; a clean consumer ran a tx-fn on
  mentatdb =1.15.0.
- DuckDB registry PR duckdb/community-extensions#3072 is retitled "Update
  mentat to 1.15.0" (ref 88ee547f, 1.11.0 -> 1.15.0). The fork build passed
  on all 5 platforms. It waits on the DuckDB maintainers.
- EC2: all mentat-* instances, SGs and keys are deleted.

## master after v1.15.0 (2026-10-17): PostgreSQL 19 support (unreleased)
- 3d0e1608: pgrx 0.17 -> 0.19.3 (pgrx 0.17 has no PG19 bindings, which was the
  user's PG19rc1 build failure). Toolchain 1.90 -> 1.96 everywhere; the
  pgrx_embed bin is gone. CI test-pg matrix 13..19, where pg19 builds 19rc1
  from source because pgrx's download fetches 19beta4. duckdb 1.10506.1
  (zip 9, RUSTSEC-2026-0367..0369).
- Verified:
  - EC2: pgrx +script on 13..19rc1, 1934/0/1 each; plain pg19/pg16 1880/0;
    DuckDB gate.
  - Local: Rust 1.96 gate.
  - nix pg18 smoke.sql.
  - GitHub CI green, including test-pg (pg19).
- AWS: the kiwi burner was REPLACED on 2026-10-17. kiwi is now account
  505435643998. The old 830118047484 is gone, along with an orphaned
  mentat-pg19 box that went with it. The new account has others' instances
  (libumem-*, pgtv-*, undo-*, pcompress-dev, pgprop-*); never touch them.
  Every mentat-* resource in the new account is deleted.
- (superseded: 1.16.0 is released, see below)

## v1.16.0 RELEASED (2026-10-17): tag 28817a03, PostgreSQL 19 support
- release.yml builds pg15..pg19. The pg19 leg adds the PGDG component "19"
  (19~rc1).
- GitHub Release has 8 assets (pg15-19, CLI, SQLite ext, DuckDB ext).
  PGXN, and crates.io (20 crates), are at 1.16.0.
- Verified the released tarballs on Ubuntu 24.04 + PGDG 15.19, 16.15, 17.11,
  18.6 and 19rc1:
  - smoke.sql PASS on each;
  - a real upgrade from the 1.15.0 tarballs (pg15/16/17) via ALTER EXTENSION
    UPDATE keeps data written under 1.15.0;
  - upgrade == fresh on PG16/17.
- pgrx +script 1934/0/1 against PGDG pg18/pg19.
- flake: no pg_mentat-pg19, because the locked nixpkgs lacks postgresql_19
  (nixos-unstable has 19beta4). Add it when nixpkgs ships 19.0.
- #331 REOPENED: non-superuser CREATE EXTENSION never worked ("permission
  denied for language c"). PG ignores trusted=true unless superuser=true.
  The fix needs superuser=true (pgrx accepts trusted then) plus GRANTs on
  the mentat schema, which is a security-model decision for the user. Noted
  as a Known issue in the 1.16.0 CHANGELOG and release notes.
- DuckDB registry PR #3072 is now "Update mentat to 1.16.0" (ref 28817a03).
  The fork build passed on all 5 platforms; waiting on maintainers.
- EC2 (kiwi 505435643998): all mentat-* resources deleted.

## v1.16.1 RELEASED (2026-10-19): tag b752845a, get-else fix + glibc floor
- 670aaeaa: get-else is a correlated COALESCE((SELECT ...), default). The
  LEFT JOIN placed after a comma FROM list could not see non-last aliases
  (report 2026-10-18).
  - as-of / since read the value at that basis.
  - Cardinality-many is an error, as in Datomic.
  - 8 regression tests in src/get_else_tests.rs; 7 of them fail on 1.16.0.
- #336: the 1.16.0 pg tarballs needed GLIBC_2.38/2.39 (Rust 1.96 std
  pidfd_spawnp on Ubuntu 24.04, plus __isoc23_sscanf from PG's
  xlog_internal.h). release.yml's build job now runs in container
  debian:bookworm, and a "glibc floor" step fails if the .so needs more than
  GLIBC_2.34. Every 1.16.1 asset needs 2.34. The 1.16.0 release notes carry
  a warning that points at 1.16.1.
- Qualified on Debian 12 EC2 (PGDG 15-19rc1):
  - pgrx +script pg13-19, 1942/0/1 each;
  - the released tarballs: 1.15.0 db -> ALTER EXTENSION UPDATE -> 1.16.1,
    and the report's queries are correct on pg15-19.
- Filed:
  - #334: a predicate can't use a computed binding (get-else/arithmetic).
    This predates 1.16.1.
  - #335: the embedded SQLite/DuckDB backends lack get-else and missing?.
  - #336: the glibc issue above, fixed.
- GitHub Release (8 assets), PGXN and crates.io (20 crates) are at 1.16.1.
  DuckDB registry PR #3072 is "Update mentat to 1.16.1" (ref b752845a); the
  fork build is green on 5 platforms.
- EC2 (kiwi 505435643998): all mentat-* resources deleted.
- Note: `cargo clippy -p pg_mentat -D warnings` has 6 pre-existing lints
  (auto_index.rs is_multiple_of, query.rs row_num and doc indentation). CI
  excludes pg_mentat from clippy.

## v1.17.0 RELEASED (2026-10-19): tag 24f4153a, the three known issues
- #331 (bbfdeb9d..ef529668): trusted install. The control file is
  superuser = true + trusted = true; 27_dump_config.sql (finalize) grants
  @extowner@ USAGE on mentat plus table/sequence privileges WITH GRANT OPTION.
  Nothing goes to PUBLIC. release.yml/flake no longer inject `trusted`;
  release.yml asserts it. Before this, even a superuser install left other
  roles with "permission denied for schema mentat".
- #334 (bbfdeb9d): predicates on computed bindings. get-else keeps a
  native-typed form (pred_bindings) used in predicates and NUM_VAR_REF.
  EDN: + - / are symbols (sign_symbol_name), so [(+ ...)] parses.
- #335 (a9367a83): crates/sqlite/query-algebrizer/src/where_fn_desugar.rs.
  missing? becomes not; get-else becomes an or-join whose second arm copies a
  sibling pattern binding ?e. DuckDB's differential test fails on a
  both-engines error for get-else/missing?.
- create_store(): fixed the lookup_entity PL/pgSQL (RETURN QUERY per type).
  Optional indexes on shared tables are created only by their owner.
  #337 is still OPEN: named-store writes fail (the transactor writes
  <schema>.current_*, which create_store never creates). Needs a design
  decision (a/b/c in the issue).
- Qualified on Debian 12 EC2:
  - pgrx +script pg13-19, 1945/0/1 each;
  - the released tarballs on pg15-19: a 1.16.1 db upgrades, superuser
    smoke.sql passes, and a non-superuser can install, query and grant.
  - crates.io mentatdb =1.17.0 runs get-else/missing? in a clean consumer.
- Codeberg #331/#334/#335 closed; #337 open. GitHub Release (8 assets),
  PGXN and crates.io are at 1.17.0. DuckDB registry PR #3072 is moving to
  1.17.0 (the fork build was running at checkpoint time).
- Gotcha: something on floki briefly holds .git/index.lock. Use
  ~/.cache/mentat/g.sh (git with retry). The Codeberg->GitHub push mirror
  can lag; trigger it with `tea api -X POST /repos/gregburd/mentat/push_mirrors-sync`.
- EC2 (kiwi 505435643998): all mentat-* resources deleted.

## v1.17.1 RELEASED (2026-10-21): tag b67bb394, DuckDB extension loads into DuckDB 2.0
- 15aaf81b: another agent's change, reviewed and fixed. The DuckDB extension
  is on the stable C API (USE_UNSTABLE_C_API dropped; footer C_STRUCT, floor
  v1.5.6). 1.17.0 (C_STRUCT_UNSTABLE) is refused by DuckDB 2.0. The registry
  builds with 2.0 since community-extensions#3079: commit d54cbbe3, reported
  as v2.0.0, since 2026-10-20 (it was b15358c3 / v2.0.0-alpha46057 before).
  2.0's duckdb_ext_api_v1 = v1.5.6's 546 entries + 2 appended; duckdb-rs
  1.10506 uses the same 546.
- crates/duckdb/test/cross-version.sh: footer check, smoke under v1.5.6 and
  2.0 CLIs, SQLLogicTest + concurrency under py duckdb 1.5.6 and
  2.0.0.dev2610192346. scripts/duckdb-clis.sh builds the 2.0 CLI at
  V20_COMMIT. That takes ~20 min cold on a GitHub runner, so the CLIs are
  cached (key duckdb-cli-v1.5.6-d54cbbe3df-*).
  WHEN THE REGISTRY MOVES ITS PIN: update V20_COMMIT, the cache keys in
  ci.yml/release.yml/forgejo ci.yml, and the dev wheel in cross-version.sh.
- Not merged: the .envrc edits (personal direnv: project_steering,
  project_mcp, git_policy allow-force-push) are still uncommitted in the
  tree; improv-suggested.diff (a scratch copy of the diff) is in the trash.
- b67bb394 release: Cargo.lock also gets rustls-webpki 0.103.16 and
  webpki-roots 1.0.10 (RUSTSEC-2026-0382/0381, which failed cargo deny). They
  come only via the ureq build-dependency of libduckdb-sys.
- Qualified on Debian 12 EC2:
  - pgrx +script pg13-19: 1945/0/1 each;
  - pg15-19 packages: a 1.17.0 db upgrades, smoke passes, the upgraded
    install matches a fresh one (pg_proc/objects), and a non-superuser can
    CREATE EXTENSION; GLIBC_2.34;
  - DuckDB harness and cross-version both pass.
  GitHub CI is green (test-duckdb took 33 min cold).
- Shipped: GitHub Release (8 assets; the DuckDB asset footer is C_STRUCT),
  PGXN 1.17.1, crates.io 20 crates 1.17.1.
- Registry: #3072 (1.17.0) MERGED 2026-10-20 21:05 by lghavami. The v2.0.0
  path now serves 1.17.0, which does NOT load in 2.0. The v1.5.6 path still
  serves 1.10.3. New PR #3162 "Update mentat to 1.17.1" (fork branch
  mentat-1.17.1). The fork build is green on 4 platforms, and its
  linux_amd64 artifact is C_STRUCT and loads in duckdb 2.0.
- EC2 (kiwi 505435643998): all mentat-* resources deleted.

## v1.17.2 RELEASED (2026-10-22): tag 926de18c (commit dc9022346), security fix
- pg_mentat 1.17.0/1.17.1 (trusted) let a database owner become superuser by
  planting public.format / array_length / jsonb_build_object before CREATE
  EXTENSION. 1.17.2 qualifies every script-time call and pins search_path per
  DO block with pg_catalog.set_config (never SET LOCAL). CI check:
  scripts/pg/check-script-search-path.py. Edge 1.17.1--1.17.2 is a no-op.
- Shipped: GitHub Release (8 assets), PGXN, crates.io 20 crates 1.17.2
  (published from the clean v1.17.2 worktree; publish.sh now refuses a dirty
  DIR or a version mismatch). DuckDB extension unchanged, so no registry PR.
- master d20ac8653 pushed with it: duckdb-migrate, pull-asof-nested (#364),
  duckdb-pool-per-db (#363 part; watcher held back as #378). 1.18.0 edges start
  from 1.17.2.

## v1.18.0 TAGGED + PUSHED (2026-10-23 19:17 UTC): tag c36976ed on edd11b46c
- Merged for 1.18.0 (each worker -> reviewer -> fix rounds -> verifier):
  duckdb-migrate, pull-asof-nested (#364/#371), duckdb-pool-per-db (#363
  part; watcher held as #378), mozilla-issues (#12 #119 #123 #145 #152 #179
  #225 #237 #244 #249 #253 #264 #266 #267 #272 #281 #286 #362 #368 #369
  #375), pg-history-in-not-rules (rules, untyped comparisons), named stores
  (#337 option b), duckdb-fulltext-attach, #385 (option B), or-aggregate
  (#390). CHANGELOG [1.18.0] has Breaking (Rust API).
- Release gate on EC2 (kiwi) was cut short by the account expiring at
  19:33 UTC: pgrx +script pg13/14/15/16 green on the release commit
  (2050/2057/2057/2057, 0 failed). NOT run on the release commit: pg17-19
  pgrx, pg15-19 packages + glibc floor, upgrade==fresh from the released
  1.17.1/1.17.2 tarballs, trusted install + hijack, DuckDB xv/harness. Each
  merged branch passed pg13+pg17 and the DuckDB gates on its own; master
  after each merge passed pg13+pg17. CI (GitHub, release.yml) builds the
  pg15-19 packages with the glibc-floor check.
  => Re-run ~/.cache/mentat/sec/relgate118.sh (+ -b.sh) on a new box when one
  exists, and fix forward in 1.18.1 if anything fails.
- EC2: i-06cf4157edb2987e2 terminated, key mentat-dev-20261021-130040-key and
  sg-0ba6602da16c28ce5 deleted (19:18 UTC). Logs copied to
  ~/.cache/mentat/ec2-final/ (2.3 GB). kiwi account expires 19:33 UTC.
- Post-tag on master: ctutils 0.4.5 (RUSTSEC-2026-0385), tokio 1.53.3
  (RUSTSEC-2026-0386), both mentatd-only, Cargo.lock only.
- crates.io: ~/.cache/mentat/rel1180.sh waits for the release run and
  publishes from /scratch/mentat/rel-1.18.0 (log ~/.cache/mentat/logs/rel1180.log).
- DuckDB registry PR for 1.18.0: not opened yet (PAT unset; by hand).
- DuckDB use-after-free report: sent privately to Jelte Fennema-Nio by the
  user; files in ~/.cache/mentat/duckup/send/. Keep private.
- Open follow-ups filed: #376 #378 #379 #381-#384 #386-#389 #391.

## v1.18.0 RELEASED and QUALIFIED (2026-10-23)
- Channels: GitHub Release (8 assets, all builds incl. pg15-19 glibc floor
  green), PGXN 1.18.0, crates.io: 20 crates at 1.18.0 (mino_gc 0.5.1 and
  mino_gc_derive 0.5.0 unchanged, so skipped). DuckDB registry PR
  duckdb/community-extensions#3348 (fork run 40028563491 green on 4
  platforms; linux_amd64 artifact C_STRUCT 1.18.0 loads + queries in the
  v1.5.6 and 2.0 CLIs). Needs a maintainer v1.5.6 (variegata) dispatch
  after merge, as #3171 did.
- Full release gate re-run on the TAGGED tree on a new box (kiwi account
  437803535746, c7i.24xlarge, Debian 12):
  - pgrx +script: pg13 2050/0/1, pg14-19 2057/0/1 each.
  - packages pg15-19: GLIBC_2.34 max, 1.17.1/1.17.2 edges present.
  - Upgrade with the RELEASED tarballs (install released 1.17.1 or 1.17.2
    package, add data + a named store, install the released 1.18.0 package
    over it, restart, ALTER EXTENSION UPDATE), pg15-19 x {1.17.1,1.17.2}:
    all reach 1.18.0, data reads back, the named store is rebuilt with its
    WARNING and t()/q() work on it, functions and extension members are
    identical to a fresh install. Only difference: the leftover
    mentat.idx_app_mentat_fts_text from 1.17 create_store (#381, documented).
    (The first attempt in relgate118-b.sh mixed the 1.17.x SQL with the 1.18.0
    .so and its install omitted the script-feature functions; up118.sh is the
    correct procedure.)
  - Trusted install by a non-superuser owner: 1.18.0 on pg15-19.
  - Hijack test: owner never becomes superuser (f f t f = before/after/works/after_use).
  - DuckDB: build ok, cross-version PASS (v1.5.6 and v2.0), harness 59/0.
- EC2 torn down: i-024ef67cf2f84ec44, key, SG deleted (account 437803535746).
- kiwi burner: account 437803535746, expires 2026-10-30 19:14:53 UTC. The
  account also holds someone else's libdtfl-dev-* instance: never touch it.

## DuckDB registry after #3348 (checked 2026-10-29)
- #3348 merged 2026-10-24 by sebastiaan-dev. v2.0.0/* serves mentat 1.18.0
  (C_STRUCT, floor v1.5.6, deployed 2026-10-24 17:51).
- v1.5.6/* still serves 1.10.3 (C_STRUCT_UNSTABLE, 2026-10-05). The
  maintainer's v1.5.6 dispatch (run 40116772143) failed in Generate matrix:
  it passed ci_tools_version v1.5-variegata, but _extension_distribution.yml
  @v2.0-cyanoptera needs extension-ci-tools/scripts/extbuild/go.mod, which
  only v2.0-cyanoptera has. Working v1.5.6 dispatches use
  duckdb_version v1.5.6 + ci_tools_version v2.0-cyanoptera.
- Asked on #3348 (comment 6496532709) for a re-run with those inputs.
  Verify after: footer field 5 of v1.5.6/linux_amd64/mentat.duckdb_extension.gz
  should read v1.18.0.

## DuckDB registry: 1.18.0 on both lines (checked 2026-11-01)
- sebastiaan-dev re-dispatched the v1.5.6 build on 2026-10-29 12:27 UTC
  (run 40873436339) after our comment: success on linux_amd64, linux_arm64,
  osx_arm64, windows_amd64, deployed 13:12 UTC.
- v1.5.6/linux_amd64 and v2.0.0/linux_amd64 both serve mentat v1.18.0,
  C_STRUCT. Nothing open for 1.18.0.
- Scratch state (~/.cache/mentat: worker brief, dev.sh, gate scripts, review
  notes) lives on floki, not werk.

## v1.19.0 RELEASED (2026-11-03) — tag v1.19.0 on 92f5e4c4
- Work merged for 1.19.0 (each through review, a fix round and an
  independent verifier): #374 #376 #379-#384 #389 #391-#400 #402-#406
  #410(docs) #411 #413-#416 #426. Highlights: pg SQL views and helpers read
  current state (#395); the upgrade cleans up 1.5.0-1.18.0 excisions,
  running each statement as the store tables' owner (#396, #426); per-store
  write locks keep card-one/cas/unique under READ COMMITTED (#376);
  :db/ident upserts plus mentat.moved_idents/repair_moved_idents (#415);
  enum keywords in ref value places (#416); tx-fns on named stores, pinned
  to their store (#389, #405); "datomic.tx" (#414); tempid-not-an-entity
  (#384); per-role plan cache (#402).
- Channels: GitHub Release (8 assets; run 41682883862 all green), PGXN
  1.19.0, crates.io 20 crates at 1.19.0 (mino_gc 0.5.1 / mino_gc_derive
  0.5.0 unchanged). Codeberg mirrors commits to GitHub but NOT tags: push the
  tag to the `github` remote directly. The release run's DuckDB registry PR
  and PostgreSQL announce jobs skip (COMMUNITY_EXT_PAT and PGORG_* unset):
  registry PR duckdb/community-extensions#3522 opened by hand from
  gburd/community-extensions branch mentat-1.19.0 (ref = variegata =
  92f5e4c4). Fork run 41710561816: linux_amd64 + linux_arm64 green when
  opened; the linux_amd64 artifact (footer C_STRUCT v1.19.0 v1.5.6) loads
  and answers queries in the v1.5.6 and 2.0 CLIs. After merge it needs the
  maintainer v1.5.6 dispatch (duckdb_version v1.5.6 + ci_tools_version
  v2.0-cyanoptera); verify footer field 5 on both v1.5.6/ and v2.0.0/.
- Release gate on the release commit (chef account 842964983020,
  c7i.8xlarge us-east-1, Debian 12; scripts ~/.cache/mentat-werk/rel/119/):
  - pgrx +script: pg13 2200/0/1, pg14-19 2214/0/1 (pg17: one flake, #427,
    two reruns clean).
  - packages pg15-19: GLIBC_2.34, 1.18.0->1.19.0 edge present.
  - Upgrade from the released 1.18.0 tarballs, pg15-19: data and named
    stores work; vs fresh only edn_eval/mentat_eval absent (released
    tarballs have no script feature) and refresh_datalog_view whitespace;
    indexes identical. 1.17.2 -> 1.19.0 chain OK (pg15/17/19). The gate's
    1.17.2 rows fail in SETUP only (create_store via the 1.19 .so on 1.17 SQL).
  - Trusted install OK, hijack f f t f, DuckDB build + cross-version PASS
    (v1.5.6 and v2.0, footer C_STRUCT v1.19.0 floor v1.5.6) + harness 64/0.
  - werk: workspace 1925/0, mino 204/0, clippy, cargo deny clean.
- Build host is now werk (floki's ~/.cache/mentat kit copied to
  ~/.cache/mentat-werk/rel/). Plan/log: ~/.cache/mentat-werk/plan-1.19.md.
- Open follow-ups from this cycle include #386 #387 #388p2 #401 #407-#412
  #417-#425 #427.
- EC2 torn down 2026-11-03 20:45 UTC: i-03d57d2ff9bce7abc, its SG and key
  (chef 842964983020, expires 2026-11-05 13:17:18 UTC). No mentat-* resources
  left in us-east-1/us-east-2/us-west-2. Gate logs kept in
  ~/.cache/mentat-werk/rel/119/results/.
- DuckDB registry (checked 2026-11-04 12:10 UTC): #3522 merged 08:43 UTC;
  sebastiaan-dev dispatched the v1.5.6 build (run 41801804989) unasked.
  v1.5.6/ and v2.0.0/ both serve mentat v1.19.0 (C_STRUCT, floor v1.5.6) on
  linux_amd64 and osx_arm64. Nothing open for 1.19.0 on the registry.

## v1.19.1 RELEASED (2026-11-04) — tag v1.19.1 on c9ebe020
- Fix: the 1.18.0 -> 1.19.0 upgrade script took its locks one at a time
  and deadlocked with any concurrent t() (user report, #428). New direct
  pg_mentat--1.18.0--1.19.1.sql = the released 1.18.0--1.19.0 script
  (unchanged) after a first `upgrade-locks` section that takes every lock up
  front with NOWAIT, rolls back and retries, and fails with 55P03 after 30 s.
  pg_mentat--1.19.0--1.19.1.sql is empty. Paths: 1.18.0->1.19.1 one step,
  1.17.2->1.18.0->1.19.1, 1.19.0->1.19.1. Docs for #429 (tempids "datomic.tx"
  meaning; 1.19 behaviour changes take effect at library load).
- Channels: GitHub Release (8 assets, run 41912831861 green), PGXN 1.19.1,
  crates.io 20 crates at 1.19.1, DuckDB registry PR
  duckdb/community-extensions#3529 by hand (fork run 41914785054;
  linux_amd64 artifact C_STRUCT v1.19.1 loads in v1.5.6 + 2.0 CLIs).
  After merge: the v1.5.6 dispatch (duckdb_version v1.5.6 +
  ci_tools_version v2.0-cyanoptera); verify footers.
- Release gate on c9ebe020 (woof account 176550300114, c7i.8xlarge
  us-east-1; scripts ~/.cache/mentat-werk/rel/1191/, results in
  rel/1191/results/): pgrx +script pg13 2204/0, pg14-19 2218/0; packages
  pg15-19 GLIBC_2.34 with both new edges; upgrade from released 1.18.0 and
  1.19.0 tarballs on pg15-19 takes the intended path, data + named stores
  work, vs fresh only the script-feature functions and refresh_datalog_view
  whitespace; trusted install OK, hijack f f t f; writer repro
  (upgrade_with_writers.sh, two writers at 50/s) 5/5 on pg15/18/19, 0
  deadlocks, 0 writer errors, longest write ~0.2 s; DuckDB build,
  cross-version PASS, harness 64/0.
- Gate-box lesson: `cargo pgrx init` in devbox-setup.sh can fail on a TLS
  EOF fetching postgresql.org versions.rss; setup now retries it.
- EC2 torn down: i-0427c58e372e0690a, SG, key (woof). woof expires
  2026-11-10 18:43:17 UTC; its quotas were raised to match chef.
- DuckDB registry for 1.19.1 (checked 2026-11-07 20:40 UTC): #3529 merged
  2026-11-05 09:28 by sebastiaan-dev. v1.5.6/ serves 1.19.1 (linux_amd64,
  osx_arm64, deployed 09:47). v2.0.0/ still serves 1.19.0: the merge's
  default build, run 42002625404, failed in linux_arm64 `Build` (~30 s) and
  linux_amd64 was cancelled, the same as #3526's merge build a minute
  earlier; the fork built the same ref green. Re-runs need repo admin.
  Asked on #3529 (comment 6712846365) for a re-run or dispatch. Verify after:
  footer field 5 of v2.0.0/<platform>/mentat.duckdb_extension.gz = v1.19.1.

## v1.20.0 released (2026-11-09)

- Signed tag `v1.20.0` on c3695412 (origin + github). Commits: 0be4d8e6,
  c4517fd1, e0fd49d8 (#430, stale Store metadata; merge 400ff8e9), 168c61d1
  (deps), e659d47e (release bump), c3695412 (CHANGELOG names #430/#431).
- Why: RUSTSEC-2026-0459 (#431). libsqlite3-sys 0.38.2 bundled SQLite 3.53.2;
  now rusqlite 0.41.1 / libsqlite3-sys 0.39.1 / SQLite 3.54.1. Improv
  (rusqlite 0.40 because mentat pinned ~0.40) was blocked: one program can link
  one bundled libsqlite3-sys. MSRV 1.88 -> 1.90 (rusqlite 0.41: 1.89,
  ordered-float 5.5: 1.90); 1.90.0 builds mentatdb + mentat_cli.
- Out: GitHub Release 8 assets (run 42641137563), PGXN 1.20.0, crates.io 20
  crates, DuckDB registry PR duckdb/community-extensions#3574 (by hand; fork run
  42644860565 linux green, footer `C_STRUCT v1.20.0 v1.5.6`). Published
  mentat-cli and libmentat_sqlite.so carry SQLITE_SOURCE_ID 2026-10-16 555e07ef
  (3.54.1); the DuckDB extension has no SQLite.
- Gate (woof box, results ~/.cache/mentat-werk/rel/120/results/): pgrx +script
  pg13 2204, pg14-19 2218, all 0 failed; packages pg15-19 glibc 2.34; upgrade ==
  fresh from released 1.18.0 (path 1.18.0--1.19.1--1.20.0) and 1.19.1, the known
  FN/OB diffs only; trusted install; hijack f f t f; #428 writer repro 5/5 on
  pg15/18/19 with 0 deadlocks; long reader -> busy after 30.1 s, writers
  unaffected; DuckDB build, xv PASS (v1.5.6 + v2.0), harness 64/0. werk: ws
  1932/0, mino 211/0, mino-rs 157/0, ext 9/0, clippy x3, fmt, deny.
- The second bug report given with this release
  (/tmp/pg_mentat-1.19.0-upgrade-deadlock-2026-11-03.md) is byte-identical to
  #428's, fixed in 1.19.1 and re-proved above on the 1.20.0 path.
- EC2 torn down: i-05c6d4f34e8c1f0df, SG, key (woof). No mentat EC2 resources.
- Lessons: the gate box needs `git submodule update --init` in the pushed tree
  (dev.sh push copies the worktree; a fresh worktree has an empty
  extension-ci-tools, so `make configure` fails). The installcheck workflow
  (PG16 from Ubuntu's archive) fails since ubuntu-latest moved to 26.04,
  which has no postgresql-16; it has failed on every push since 2026-11-04
  and needs PGDG like release.yml. A `git checkout` meant for another clone
  ran in ~/ws/mentat after a failed `cd`: always `cd X && ...`.
- Next: watch #3574 (merge, then a maintainer dispatches v1.5.6; check footers on
  v1.5.6/ and v2.0.0/); v2.0.0/ may still serve 1.19.0 (#3529's merge build
  failed). Improv: replies drafted in ~/.cache/mentat-werk/reply-*.md, patch
  ~/.cache/mentat-werk/improv/rusqlite-0.41.patch.
- DuckDB registry for 1.20.0 (checked 2026-11-11): #3574 merged 16:45 UTC;
  v2.0.0/ serves 1.20.0 (linux_amd64, osx_arm64), so #3529's v2.0.0 gap is
  closed too. v1.5.6/ still serves 1.19.1: asked on #3574 (comment
  7016255734) for the variegata dispatch. Verify after: footer field 4 of
  v1.5.6/<platform>/mentat.duckdb_extension.gz = v1.20.0.

## After 1.20.0, on master (2026-11-19), unreleased

- c45b22ac on master, CI green on every job (test-pg pg13..pg19, installcheck).
- fce2817f (merge 17eb5a20): explicit entids don't upsert; one transaction can
  move a unique value (report 2026-11-18, #424 part 1). Behaviour change: a lone
  explicit-entid assert of a held value is now :db.error/unique-conflict (it was
  a silent no-op on pg). Reply draft ~/.cache/mentat-werk/reply-identity-move.md.
- d9eeef63 (merge d8cecce7): pgrx 0.19.4 for CVE-2026-6460 (user: security over
  compatibility). Builds against 14.25/15.20/16.16/17.12/18.7/19.0 headers don't
  load into earlier minors (tested: 17.11 -> undefined symbol
  DatumGetHeapTupleHeader). PG13 EOL at 13.23, builds without the check. CI pg19
  builds 19.0 from source; release.yml pg19 from PGDG main. cargo-pgrx 0.19.4 on
  werk: ~/.cache/mentat-werk/pgrx-tools-0194 (env.sh still points at 0.19.3).
  Patched PG builds on werk: /scratch/mentat-pg19/install (19.0), install17 (17.12);
  pgrx home /scratch/mentat-pgrx/p194.
- installcheck fixed (#432, merge c45b22ac): PGDG PG16, its own pg_config, a 16
  cluster on 5432, PGRX_HOME through sudo.
- deny.toml ignores RUSTSEC-2026-0543 (chrono unmaintained) until 2027-02-01; #433.
- Gates: pgrx pg13 2205, pg17.12 / pg19.0 2219 (merged tree); ws 1933, mino 212,
  DuckDB 65.
- Next release needs: a version bump (1.21.0: behaviour change + new PG minimums),
  a new AWS burner (woof expired), the EC2 gate on patched PGDG minors.
- /scratch was 96% full: /scratch/mentat-trash holds 210 GB of this session's
  build trees and needs deleting by the user (agent deletes are policy-blocked).

## v1.21.0 and v1.21.1 released (2026-11-20)

- v1.21.0 (signed tag on 60f65b8a): pgrx 0.19.4 (CVE-2026-6460), PostgreSQL 19.0,
  explicit entids don't upsert / one transaction can move a unique value (#424
  part 1), rusqlite 0.43 (use-after-free fixes; SQLite still 3.54.1), synstructure
  0.14 (mino_gc_derive 0.5.1, mino_gc 0.5.2), release.yml refuses headers without
  the CVE fix. Gate on the breakfast box (account 847218423625, torn down): pgrx
  pg13 2205, pg14-19 2219; packages pg15-19 glibc 2.34 with the CVE symbols;
  upgrade == fresh from released 1.18.0/1.19.1/1.20.0 on pg15-19 (known FN/OB
  diffs only); trusted install; hijack f f t f; #428 writers 5/5 on pg15/18/19;
  reader -> busy after 30 s; DuckDB build + xv (v1.5.6 + v2.0) + harness 65.
  Results ~/.cache/mentat-werk/rel/121/results/.
- v1.21.1 (signed tag on dc6f0e42): the flake. Its nixpkgs lock (2026-05) had
  PostgreSQL 15.17..18.3, so `nix build .#pg_mentat-pgNN` lacked the CVE check.
  Lock -> nixpkgs master 0d43da39 (15.20, 16.16, 17.12, 18.7, 19.0); new
  pg_mentat-pg19, pg_mentat-pg14 dropped (nixpkgs dropped 14); the flake build
  refuses unpatched headers. All flake outputs built and checked; the pg19 one
  ran on nixpkgs' PG 19.0. No code or SQL changes.
- Both: GitHub Release 8 assets, PGXN, crates.io 22 crates. DuckDB registry PR
  duckdb/community-extensions#3686 for 1.21.0 (by hand; fork run 44767005778
  green on all four platforms, footer C_STRUCT v1.21.0 v1.5.6). 1.21.1 needs no
  registry PR (DuckDB extension unchanged). v1.5.6/ still serves 1.19.1 pending
  the maintainer dispatch asked for on #3574.
- pg15 packages reference only DatumGetHeapTupleHeader, not heap_datum_check: in
  15 pgrx's heap_getattr port isn't reached (pg_mentat reads through
  SPI_getbinval, the server's own, patched). Same in the release package.
- publish.sh now checks each crate's own version (mino_gc / mino_gc_derive
  don't track the workspace version).
- /scratch hit 97% again: /scratch/mentat-trash holds today's build trees and
  worktrees for the user to delete.
- Replies drafted, not sent: ~/.cache/mentat-werk/reply-identity-move.md,
  reply-improv-rustsec-0459.md, reply-stale-store.md.

## v1.22.0 released (2026-11-21): pg_gaps integration

- Signed tag v1.22.0 on ac70a081 (feature 4d034f21). pg_gaps
  (~/ws/pg_gaps, codeberg gregburd/pg_gaps, 0.1.0, PG17+): BayesStore-style
  inference over missing values. pg_mentat adds sql/33_pg_gaps_helpers.sql:
  mentat.has_pg_gaps, gaps_column, create_gaps_view (security_invoker view, one
  row per entity, NULL = missing; refuses PG<15), gaps_declare (declare_attribute
  + add_stripe by ident, domain from data); where-fns gaps-marginals /
  gaps-impute in functions/query.rs (build_pg_gaps_join; matches the column by
  its COMMENT = ident). docs/src/pg_gaps.md. 13 tests in pg_gaps_tests.rs.
  Reviewed + re-reviewed by sub-agents (notes ~/.cache/mentat-werk/review-gaps/).
- Gate (breakfast box, torn down): pgrx pg13 2219, pg14-19 2233, all with
  pg_gaps happy paths run (pg_gaps built into PGDG 17-19 and pgrx 13/14 skip);
  packages pg15-19 with CVE symbols and the 1.21.1->1.22.0 edge; upgrades from
  released 1.19.1/1.20.0/1.21.1 == fresh (known diffs); trusted install; hijack
  f f t f; #428 writers 5/5 pg15/18/19 (first run's images lacked
  pg_mentat--1.18.0.sql: the gate's image step copies only the from-versions'
  scripts; rerun added it); reader busy at 30 s; DuckDB xv + harness 65.
  Results ~/.cache/mentat-werk/rel/122/results/. werk: pg13 2219, pg17 2233,
  pg19 2233, ws 1933, mino 212, mino-rs+gc 191, ext 9, DuckDB 65, clippy, deny.
- Out: GitHub Release 8 assets, PGXN 1.22.0, crates.io 22, DuckDB PR #3694
  (fork run 44953402535 green on 4 platforms). #3686 (1.21.0) merged; registry
  v2.0.0/ still showed 1.20.0 and v1.5.6/ 1.21.0 at 21:20Z (deploy lag/dispatch).
- The released pg19 package + pg_gaps ran the docs' quick start end to end.
- Gate lesson: when the upgrade from-versions change, relgate*-b.sh's image
  step must still include pg_mentat--1.18.0.sql for the writers test.

- 2026-11-23: checked PG19 + flake on the v1.22.0 tag: `nix build
  github:gburd/mentat/v1.22.0#pg_mentat-pg19` builds against nixpkgs' 19.0, has
  the CVE-2026-6460 symbols and the pg_gaps helpers, and installs and answers
  edn_t / edn_q / create_gaps_view on nixpkgs' PostgreSQL 19.0. No new release
  needed (hound EC2 account not used). CI's nix-build job now builds
  pg_mentat-pg19 too (c4432e15; green, run 46643068946).

## v1.23.0 released (2027-01-01): security fixes, correct history, right answers

- Signed tag v1.23.0 on b7d738bff. Out: GitHub Release (8 assets, with the
  security note on the release page), crates.io (22 crates), PGXN. DuckDB
  registry: duckdb/community-extensions#4178, opened by hand; it needs the
  maintainers' v1.5.6 dispatch after the merge. macOS arm64 was not built on the
  fork (GitHub gave it no runner).
- Gate: pgrx pg13-19 2395/0 each on the tagged commit; packages, upgrades from
  1.18.0, 1.19.1, 1.21.1, and 1.22.0, live writers, and the DuckDB cross-version
  test on e5edbf9f1, which differs from the tag in three test files only. The
  published packages were installed and upgraded from 1.22.0 on 15-19.
- CI on the tag is red in four jobs because of tests, not the product: time
  limits that debug builds on GitHub's machines missed, and a test that took a
  key=value DATABASE_URL for a URL. Fixed in 12d5a0e6c; CI on master is green.
- Lessons: run the suites with CI's own commands (debug builds, its
  DATABASE_URL) before the tag. Tests that read pg_locks must filter by pid, and
  ones that read pg_indexes.indexdef must not look at other tests' schemas.
  Statements that the manual gives a superuser need SET search_path first;
  check-upgrade.sh runs them with functions of another role in place.
- Closed: #337, #361, #363, #364, #368, #369, #407, #408, and those the commits
  close. Still wrong in 1.23.0: #419.
- Next: the next release drops PostgreSQL 13 and 14 (the user decided it on
  2027-01-01), which pgrx 0.20 requires, and so does Rust 1.99;
  chrono's advisory is ignored in deny.toml until 2027-02-01 (#433).
