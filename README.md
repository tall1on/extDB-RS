<div align="center">

<img src="assets/logo.webp" alt="extDB-RS logo" width="220">

<hr>

[![Build status](https://img.shields.io/github/actions/workflow/status/tall1on/extDB-RS/build.yml?branch=main&style=flat-square&label=build)](https://github.com/tall1on/extDB-RS/actions/workflows/build.yml)
[![Release status](https://img.shields.io/github/actions/workflow/status/tall1on/extDB-RS/release.yml?branch=main&style=flat-square&label=release)](https://github.com/tall1on/extDB-RS/actions/workflows/release.yml)
[![Latest release](https://img.shields.io/github/v/release/tall1on/extDB-RS?style=flat-square&sort=semver)](https://github.com/tall1on/extDB-RS/releases/latest)
[![Total downloads (all releases)](https://img.shields.io/github/downloads/tall1on/extDB-RS/total?style=flat-square&label=total%20downloads)](https://github.com/tall1on/extDB-RS/releases)

[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue?style=flat-square)](https://github.com/tall1on/extDB-RS/blob/main/LICENSE)
[![Platform: Windows | Linux x86_64](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20x86__64-informational?style=flat-square)](https://github.com/tall1on/extDB-RS/releases/latest)
[![Stars](https://img.shields.io/github/stars/tall1on/extDB-RS?style=flat-square)](https://github.com/tall1on/extDB-RS)
[![Forks](https://img.shields.io/github/forks/tall1on/extDB-RS?style=flat-square)](https://github.com/tall1on/extDB-RS/forks)

</div>

A pure-Rust, drop-in rebuild of [extDB3](https://bitbucket.org/torndeco/extdb3)
1.032 for Arma 3 dedicated servers — same `@extDB3/` layout, same
`extdb3-conf.ini`, same `sql_custom/*.ini`, same addon PBO, same SQF wire
protocol — with one headline fix: **stock MySQL 8.4 works out of the box**
(via `caching_sha2_password` authentication, including the RSA full-auth
path over plaintext TCP — no TLS, no server flags).

- Windows + Linux, x86_64 only. No 32-bit builds.
- Windows binaries are built with a static CRT (`+crt-static`): no VC++
  redistributable needed. The library depends only on system libraries.
- Worker threads default to **1 per logical CPU** (16 on an 8-core/16-thread CPU; no legacy 6/8 caps).

## Install (drop-in over an existing @extDB3)

1. Stop the server.
2. Replace the binaries in `@extDB3/`:
   - `extDB3_x64.dll` / `extDB3.dll` from `extDB3.dll` + `extDB3_x64.dll`
   - `extDB3_x64.so` / `extDB3.so` from `extDB3.so` + `extDB3_x64.so`
   (the non-`_x64` names are byte-identical copies of the 64-bit build).
3. **Keep** your existing `extdb3-conf.ini`, `sql_custom/*.ini` and
   `addons/extdb3.pbo` unchanged.
4. Start the server.

### ⚠️ `9:VERSION` returns `"0.5.4"` — fix your SQF version gate

extDB-RS reports version `0.5.4`. The bundled PBO only
checks that the reply is non-empty, so the addon loads fine — **but**
the community init examples (`init_sql_example.sqf` /
`init_sql_custom_example.sqf`) and frameworks in the Altis Life family
abort when `parseNumber < 1.026`:

```sqf
_result = "extDB3" callExtension "9:VERSION";
if (parseNumber _result < 1.026) exitWith { diag_log "extDB3 version too old"; };
```

Drop or relax that check (e.g. only require a non-empty result) when
adopting extDB-RS. This is the one deliberate wire-visible break.

### Updating from extDB-RS 0.5.1 or older

Those versions stored prepared `string`/`string2` inputs **without** the
quotes extDB3 stores (`hello` instead of `"hello"`). This is back to the
extDB3 behaviour. If you wrote your `sql_custom` files for extDB-RS and
want plain values, use the bare number (`SQL1_INPUTS = 1`, not
`string-1`) in prepared calls. Rows written by those versions keep their
unquoted text, so compare them before mixing.

## MySQL 8.4 / MariaDB account notes

- **MySQL 8.4**: `mysql_native_password` is disabled by default (gone in
  9.0). Use the default `caching_sha2_password` accounts — extDB-RS
  handles the first-login RSA exchange automatically, no TLS or
  `--get-server-public-key` server config required:

  ```sql
  CREATE USER 'arma'@'%' IDENTIFIED WITH caching_sha2_password BY 'secret';
  GRANT ALL ON mydb.* TO 'arma'@'%';
  ```

- **MariaDB**: default `mysql_native_password` accounts work, and
  `IDENTIFIED VIA ed25519` accounts are supported too (`client_ed25519`
  is compiled in).

- Connection charset is `utf8mb4` (the original's `utf8` is the
  deprecated utf8mb3 alias — emoji/4-byte text now round-trips).

## Configuration (`extdb3-conf.ini`)

No new keys are required; the shipped template works as-is.

- `Main.Thread` / `Main.Threads` — worker threads. **Both** spellings are
  read (`Threads` wins). Absent/0/unparsable = auto (**1 worker per
  logical CPU**, min 2 — `available_parallelism`, i.e. SMT threads count
  separately: 16 workers on an 8-core/16-thread CPU such as the
  9800X3D). Manual values 1–256 are honoured; set one above the
  logical-CPU count to oversubscribe deliberately. ⚠️ Each registered
  database keeps up to *worker-count* pooled connections plus one spare
  for synchronous calls: with
  `Thread=0` on a 64-logical-CPU host and several `[Database]`
  sections, total connections can approach `64 × sections` — check
  your server's `max_connections`.
- `Main.Thread Affinity` — pin worker (and reaper) threads round-robin
  to logical CPUs so they don't migrate ("flap") between cores and lose
  cache warmth; with the default workers that's one worker per logical
  CPU. **Default `false`** (placement left to the OS scheduler):
  interleaved A/B measurement on the bench host showed pinning cost
  throughput at the 16-worker auto (−22% async `SELECT 1`, −14% table
  rows; see Performance notes) — a woken worker must wait for its
  pinned CPU instead of
  running wherever the scheduler finds a free one. Set `true` to pin
  anyway.
  Windows uses processor-group affinity (correct beyond 64 logical
  processors), Linux uses `sched_setaffinity` over the CPUs the process
  is allowed on; other platforms just log "unpinned" and carry on. The
  synchronous path running on the Arma calling thread is never pinned —
  that thread belongs to the host process.
- `Main.Shutdown Timeout` — seconds that open queries may keep the server
  from stopping. Default 30, at most 600, `0` does not wait for queued
  queries. See "Stopping the server".
- `Main.Allow Reset` — enables `9:RESET`.
- `Main.Randomize Config File` — renames the ini to
  `extdb3-conf-<8 random chars>.ini` after the first load. Later starts
  find the renamed file next to the library.
- `Log.Flush` — flush the log file after every record (default on). When
  off, lines are written once per second and on shutdown.
- `Log.Slow Query Log` — **opt-in** (default off) slow-query logging to
  the main log. No fixed-ms threshold: each statement (SQL + SQL_CUSTOM,
  connection checkout excluded) is judged against the **global typical**
  statement time so far — the geometric mean of all statement durations
  this run, with the cutoff widened by their log-space spread (`sigma`):
  slow ≥ max(8 × typical, e^(3σ) × typical, 1 ms); very-slow ≥
  max(32 × typical, e^(5σ) × typical, 10 ms). The first 64 statements
  only form the baseline, and when off statements aren't timed at all.
  Example line:
  `SlowQuery[slow] duration=5.000ms typical=0.100ms cutoff=1.000ms ratio=50.0x samples=12345 stmt="SQL_CUSTOM GetMoney#1 (text): SELECT ..."`
  Lines include the statement text (SQL_CUSTOM ini templates, never
  bound/substituted values) — leave off if raw SQL may carry secrets.

Config discovery: `extdb3-conf.ini` next to the library, then a renamed
`extdb3-conf*.ini` next to the library, then one directory up
(deterministic). Missing file or `Version != 1`
aborts startup (fail-fast, as the original).

Logs go to `logs/<Y>/<M>/<D>/<H>-<M>-<S>.log` next to the config,
rotating at 100 MiB into `.1.log` to `.3.log`. File names, line endings
(CRLF on Windows) and the `[time offset] [Thread id]` prefix match
extDB3. Failed calls are logged with the server's error message and the
input that caused them; that input can contain player data.

### Stopping the server

When the server stops normally, queries that are still queued are finished
first, and the log says how many there were. Before 0.5.4 they were lost: of
20000 writes queued right before `#shutdown`, 1379 reached the database, now
all of them do (Arma 3 server 2.22 on Windows, 2026-12-28).

- Works for `#shutdown`, closing the window and `taskkill` without `/F`.
- **Not for a killed or crashed server** (`taskkill /F`, "End task" in the
  Task Manager, power cut): nothing tells the extension about it. Restart
  scripts should stop the server normally and give it time to end.
- Linux: the same code runs when the process exits or unloads the library.
  Whether the Linux server ends that way on a signal is not tested.

## Behaviour fixes vs extDB3 1.032 (changelog)

Everything not listed here stays byte-compatible (error strings, SQF
formats, retry counts, InsertID wrapping shape `[1,[<id>,[[...]]]]`,
bool-conversion directionality, positional OUTPUT options…).

1. **Unified cell formatting** (text & prepared paths now agree):
   `DATE → [Y,M,D]`, `DATETIME/TIMESTAMP → [Y,M,D,H,M,S]`,
   `TIME → [H,M,S]` (unpadded; zero dates → `[]`); FLOAT/DOUBLE →
   shortest round-trip decimal (prepared floats change from `1.500000`
   to `1.5`); DECIMAL stays as server bytes.
2. **NULL ≠ ""**: NULL converts per null-conversion (`objNull`/`""`);
   empty strings always become `""` (the SQL protocol previously
   conflated them in NULL mode, and SQL_CUSTOM text mode could crash
   on NULL cells).
3. `LOCAL_TIME`/`UTC_TIME` offset arrays apply only the selected
   component (original switch fell through cumulatively).
4. `UPTIME2` works unlocked too.
5. `9:VERSION` → `"0.5.4"` (see warning above).
6. A lost database connection is replaced for all pooled connections at
   once, and the statement that noticed it is repeated once.
7. SQL_CUSTOM text mode: `null` input emits SQL `NULL` (was a bare
   `objNull`); `time` input emits a validated `'YYYY-MM-DD HH:MM:SS'`
   literal (was raw array text); prepared `mysql_escape` is a no-op;
   OUTPUT `remove_quotes` is actually applied (was ignored);
   `time`/`mysql_escape` in OUTPUT lists are accepted-and-ignored
   instead of failing init.
8. Strip-chars mode 2 on **input** aborts with
   `[0,"Error Strip Char Found"]` in both modes (prepared original
   swallowed it).
9. `beguid` on unparsable SteamID → `"ERROR"` everywhere.
10. Single-pass `$CUSTOM_n$` substitution (a token containing
   `$CUSTOM_2$` can no longer be re-substituted — injection fix).
11. Multi-part chunks split on UTF-8 char boundaries.
12. No crashes on malformed input: the dispatcher is fuzz-tested,
    output writes are clamped to `outputSize-1`, config/log path
    traversal is rejected (LOG filenames must sit directly in the log
    directory).

Also fixed en passant: `Thread` (singular, as shipped) is honoured;
settings such as `Prepared Statement = False` are read case-insensitively
(the original only knew lowercase and used the default otherwise).

## Wire protocol (unchanged)

`0:` sync (calling thread, overflow connection so sync never stalls
behind async load), `1:` async oneway, `2:` async + save (IDs from
100), `4:` single-part get, `5:` multi-part get, `9:` system
(`VERSION`, `LOCAL_TIME`, `UTC_TIME`, `UPTIME`, `UPTIME2`, `DATEADD`,
`LOCK`/`UNLOCK`/`LOCK_STATUS`, `ADD_DATABASE`,
`ADD_DATABASE_PROTOCOL`, `ADD_PROTOCOL`, `RESET`, `OUTPUTSIZE`).

Protocols: `SQL` (raw), `SQL_CUSTOM` (ini-defined; see
`packaging/sql_custom/custom.ini` for a validated example), `LOG`.

## Performance notes

- Pure-Rust `mysql` crate (v28) with a small purpose-built pool:
  prepared statements are cached per connection by the crate; cells are
  formatted straight from the network packet into the output buffer,
  with no allocation per row or cell (vendored `mysql` patch);
  default workers = 1 per logical CPU. Worker pinning to logical CPUs
  (`Main.Thread Affinity`) is **off by default** — measured slower
  than OS-scheduler placement (see the numbers below).
  Per-connection packet buffers start at 8 KiB (vendored
  `mysql_common` patch). They grow on demand, are read in 64 KiB steps
  while a large result comes in, and shrink back afterwards. Column
  definitions no longer copy their name strings. Packet buffers are
  reused per worker thread instead of through one pool shared by all of
  them (vendored `mysql` patch), and keep at most 256 KiB each. The
  numbers below are from **before** these `mysql` patches and the 64 KiB
  reads; those are not measured yet.
- Pooled connections are used without a ping first: a dead one is
  noticed by the statement itself, which is then repeated once on a new
  connection. The spare connection for synchronous calls stays open, so
  the Arma thread rarely has to wait for a database login.
- The same vendored patch keeps multi-statement queries disabled, as in
  extDB3: `SELECT 1; DROP TABLE x` is rejected by the server. (Upstream
  always enables them.)

### Measured: extDB3 1.033 (C++) vs extDB-RS 0.5.0 (Rust), 12 Dec 2026

Head-to-head on a Ryzen 7 9800X3D (8 cores / 16 threads, Windows 11)
against MariaDB 10.1.29 on localhost (127.0.0.1:3306). Binaries: stock
`extDB3_x64.dll` reporting version **1.033** (1,575,936 B, plus
`tbbmalloc_x64.dll`) vs a release `extdb3.dll` of extDB-RS 0.5.0
(2,612,224 B).
Identical C harness (`scripts/bench/`, loads each DLL by path and drives
the real SQF wire protocol from one client thread, fresh process per
run): sync `0:` `SELECT 1` ×3,000, sync `0:` table query ×10,000
(sequential, calling thread), async `2:` `SELECT 1` ×30,000 and async
`2:` table query ×10,000 (`SELECT * FROM vehicles LIMIT 3`, 3 rows ×
17 columns, windowed), after warmup. **Median of 10 interleaved reps**
(one session, config order reversed on even reps), zero
errors in all 30 runs. RAM is the bench process's sampled peak.
Reproduce with:

```powershell
cargo build --release
./scripts/bench/run-bench.ps1 -Config <your extdb3-conf.ini> -OldDll <old extDB3_x64.dll> -TableQuery "SELECT * FROM vehicles LIMIT 3"
python scripts/bench/aggregate.py <outdir>
```

Both DLLs ran with `Thread(s) = 0` (auto = 1 worker per logical CPU,
**16 workers** on this host, log-verified in every run via
"Setting up N Worker Threads"); the new DLL was additionally run with
`Thread Affinity` explicitly on vs off. No explicit worker counts.

| DLL | Workers | SYNC `SELECT 1` | SYNC table rows | ASYNC `SELECT 1` | ASYNC table rows | Peak private |
| --- | --- | --- | --- | --- | --- | --- |
| old | auto (16) | 25,899 | 6,280 | 152,239 | 8,498 | 8.6 MiB |
| new, affinity off | auto (16) | 27,173 | 16,706 | 144,899 | 99,029 | 5.0 MiB |
| new, affinity on | auto (16) | 25,228 | 16,342 | 112,936 | 85,231 | 4.7 MiB |

At matched 16 workers: sync `SELECT 1` +5% vs old, sync table rows
2.7× old (16,706 vs 6,280 qps — the sync path's formatting/overflow
connection, worker-count independent), async `SELECT 1` −5% vs
old, async table rows 11.7× old, peak private 5.0 vs 8.6 MiB.

**Pinning does not help at 16 workers**, so `Thread Affinity` stays
off by default (opt-in via `Thread Affinity = true`): pinned vs
unpinned is −22% on async `SELECT 1` and −14% on async table rows
(median of 10). Per-rep, pinned was slower on async `SELECT 1` in
9/10 reps and on async table rows in 10/10 reps. The
sync workloads move little (−7% / −2% median, ranges overlap —
the calling thread is never pinned).

The throughput above includes two fixes in this repo: (1) a vendored
patch to `mysql_common` (`vendor/mysql_common`, applied via
`[patch.crates-io]`) starting each connection's framed in/out buffers
at 8 KiB instead of upstream's 2 × 4 MiB preallocation (buffers grow
on demand and shrink back after oversized packets; the preallocation
also dominated per-connection RAM), and (2) dispatch-glue hardening
in `src/ext.rs`: an MPMC job queue (replacing a `Mutex<Receiver>` gate;
the measured build drained it in batches of up to 8, which could hold
fast jobs behind a slow one, so workers now take one job at a time —
**not re-measured yet**), sharded per-job result cells (replacing one
global results mutex), and the protocol resolved once at submit time
and carried in the job (submit-only throughput measured at ~2.8M qps
through the same harness). Building this repo includes both fixes;
the reproduction commands above pick them up automatically.

## Build from source

```bash
cargo build --release
python3 scripts/package.py            # -> dist/@extDB3/
```

Windows (static CRT):

```powershell
./scripts/build.ps1                 # baseline x86-64
./scripts/build.ps1 -Cpu x86-64-v3   # optimized variants also supported:
./scripts/build.ps1 -Cpu x86-64-v4   #   x86-64-v4, znver4, znver5
```

Linux:

```bash
./scripts/build.sh                    # baseline x86-64
./scripts/build.sh x86-64-v3          # optimized variants also supported:
./scripts/build.sh znver4             #   x86-64-v4, znver5
```

### Release builds (GitHub)

GitHub Releases are published automatically, Clubify-style: bump
`[package].version` in `Cargo.toml` and push it to `main`. The release
workflow compares the version against the previous commit, skips
unchanged versions, runs the tests, then builds and publishes a draft
release (verified, then un-drafted) with Windows and Linux zips for:

| Variant     | Minimum CPU                                  |
| ----------- | -------------------------------------------- |
| `x86-64-v3` | AVX/AVX2/BMI/FMA era (Haswell/Zen and newer) |
| `x86-64-v4` | AVX-512F/BW/CD/DQ/VL                         |
| `znver4`    | AMD Zen 4                                    |
| `znver5`    | AMD Zen 5                                    |

Each zip contains a complete `@extDB3/` directory; `x86-64-v3` is the
broad/default optimized choice. A manual **Release → Run workflow**
dispatch re-releases the version currently in `Cargo.toml`.

Interactive test REPL (port of the original test app):

```bash
cargo run --features test-app --bin extdb3-test   # type: test | quit | extDB3 commands
```

Unit tests need no database: `cargo test --lib`.
Integration tests need a server (see `docker-compose.yml` profiles
`mysql97`, `mysql84`, `mysql80`, `mysql57`, `mariadb114`, `mariadb1011`):

```bash
docker compose --profile mysql84 up -d --wait
EXTDB_TEST_DB=1 EXTDB_TEST_PORT=13306 cargo test --test integration --test unload -- --ignored
docker compose --profile mysql84 down -v
```

## Licence

Copyright (C) 2026 Luke Grandke. GPL-3.0-or-later (see `LICENSE`), as
an independent clean-room rewrite from the observable behaviour and
interface of extDB3 — see `NOTICE` for origin, the GPLv3 §7 FLOSS
repackaging permission, and bundled-component terms.

Release packages include a `licenses/` folder with the GPL text,
`NOTICE`, `extDB3-License.txt` (CC BY-NC-ND 4.0 — applies only to the
bundled `addons/extdb3.pbo`, shipped unmodified),
`extDB3-License-FLOSS-Exception.txt`, the licence texts of
the vendored `mysql` and `mysql_common`, and a generated `THIRD-PARTY-NOTICES.txt`; a
`SOURCE.txt` at the package root names the source repository, tag,
and commit for the build.

### Third-party components

- [`mysql`](vendor/mysql) — MIT/Apache-2.0 ([MIT](vendor/mysql/LICENSE-MIT) / [Apache-2.0](vendor/mysql/LICENSE-APACHE)), vendored fork under `vendor/mysql` (v28.0.4, via `[patch.crates-io]`); adds borrowed row access and per-thread packet buffers.
- [`mysql_common`](vendor/mysql_common) — MIT/Apache-2.0 ([MIT](vendor/mysql_common/LICENSE-MIT) / [Apache-2.0](vendor/mysql_common/LICENSE-APACHE)), vendored fork under `vendor/mysql_common` (v0.37.3, via `[patch.crates-io]`); patches per-connection packet buffers to start at 8 KiB instead of upstream's 2 × 4 MiB preallocation.
