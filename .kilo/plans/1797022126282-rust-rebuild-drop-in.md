# extDB-RS — Rust rebuild of extDB3 (drop-in, MySQL 8.4, all-cores pool)

Greenfield rebuild of extDB3 1.032 (`Optional/legacy/original_source_code` in the archive) as a pure-Rust
`cdylib` in this repo (currently only `README.md`). Windows + Linux, x86_64 only. No 32-bit builds.

## Decisions made

| Topic | Decision |
|---|---|
| Fidelity | **Fix quirks to sane behaviour** (documented deviations list below); no crash/UB replication. |
| Pool scaling | Default worker count = `2 × available_parallelism` (min 2), **not** capped at 8. Per-DB pool retained cap = worker count. Safe-to-exceed exceptions only: (1) one transient overflow connection for the synchronous path, (2) explicit ini `Thread/Threads` up to a 256 sanity cap. |
| Linux target | `x86_64-unknown-linux-gnu` built on `ubuntu-22.04` (glibc floor = 22.04). No musl. |
| Windows target | `x86_64-pc-windows-msvc` with **static CRT** (`+crt-static`) — no VC++ redistributable dependency. |
| Version | Crate `0.5.1`; `9:VERSION` returns **`"0.5.1"`**. ⚠️ Known break: shipped SQF init examples/frameworks abort on `parseNumber _result < 1.026` (`0.5.1 < 1.026`). The bundled PBO `fn_preInit` only checks non-empty, so the addon loads; README/migration note must tell users to drop/adjust that check. `EXTDB_VERSION` is derived via `env!("CARGO_PKG_VERSION")` from Cargo.toml `[package].version`, so bumping the crate version there is the only edit needed. |
| DB driver | Pure-Rust `mysql` crate v28 (sync `Conn`) + own small pool. No native libmariadb/libmysqlclient, no tokio. |

### Why a new driver is required (MySQL 8.4)

- `caching_sha2_password` is the default auth plugin since 8.0; in **8.4 `mysql_native_password` is disabled by
  default** (removed in 9.0), so the old workaround of creating native-password accounts stops working.
- The shipped extDB3 binary statically links a ~2016 MariaDB Connector/C which lacks `caching_sha2_password`.
- The `mysql` crate supports `mysql_native_password` **and** `caching_sha2_password` incl. full-auth RSA key
  exchange over plaintext TCP — so it works against a stock 8.4 server with no TLS and no server config change.
- MariaDB (10.x/11.x) uses `mysql_native_password` by default; enable the crate's `client_ed25519` feature so
  MariaDB `IDENTIFIED VIA ed25519` accounts also work (verify feature name/proxying in the milestone-0 spike).

## Compatibility contract (drop-in)

Same files in `@extDB3/`: `extDB3_x64.dll`, `extDB3.dll`, `extDB3_x64.so`, `extDB3.so` (the non-`_x64` names are
byte-identical copies of the 64-bit build), unchanged `extdb3-conf.ini`, unchanged `addons/extdb3.pbo`
(copied from the archive; `config.cpp`/`fn_preInit.sqf` need no rebuild), unchanged `sql_custom/*.ini` files.
Only exported symbol: `RVExtension(char *output, int outputSize, const char *function)`
(`__stdcall` on Windows — a no-op distinction on x64). No `RVExtensionVersion` in the original; don't add one.

### Wire protocol (port `src/ext.cpp:callExtension` exactly, subject to fixes below)

Input is dispatched on the first byte; anything with length ≤ 2 → `[0,"Error Invalid Message"]`.

| Mode | Form | Behaviour |
|---|---|---|
| `0` SYNC | `0:<protocol>:<data>` | Execute on the **calling (Arma) thread**. Result ≤ limit → returned directly; else stored and `[2,"<id>"]` returned. |
| `1` ASYNC | `1:<protocol>:<data>` | Queued to a worker, result discarded. Output buffer untouched (write `""`). |
| `2` ASYNC+SAVE | `2:<protocol>:<data>` | Queued; replies `[2,"<id>"]` immediately. IDs start at **100**, `AtomicU64`++. |
| `4` GET single | `4:<id>` | Pending → `[3]`; ready-too-big → `[5]`; ready-fits → result + entry deleted; unknown → `""`. |
| `5` GET multi | `5:<id>` | Pending → `[3]`; else next chunk (**chunk = outputSize−1 bytes**, stored with an offset cursor instead of the original O(n²) `substr`); exhausted/unknown → `""` + entry deleted. |
| `9` SYSTEM | `9:<CMD>[:...]` | See state machine below. |

Effective output limit everywhere = `outputSize − 1` (original decrements once). Never write past it; guard
`outputSize <= 0` / null pointers (original would overflow — fixed).

`9:` commands, tokenised by `:` (tokens[0] is `"9"`):

- Always allowed (locked or not): `VERSION` → crate version (`0.5.1`); `LOCAL_TIME`/`UTC_TIME` (2-token, and 3-token with offset);
  `LOCK_STATUS` → `[1]` if locked else `[0]`; `UPTIME:<MINUTES\|HOURS\|SECONDS>` → bare number;
  `DATEADD:<[Y,M,D,H,M,S]>:<[d,h,m,s]>` → `[1,[Y,M,D,H,M,S]]`.
- Unlocked only: `LOCK`|`LOCK:<code>` → `[1]`, sets lock state (+code); `UNLOCK` → `[1]` (no-op);
  `RESET` → `[1]` iff ini `Main.Allow Reset` else `[0]`; `OUTPUTSIZE` → decimal outputSize;
  `ADD_DATABASE:<confSection>[:<dbId>]` (id defaults to section name);
  `ADD_PROTOCOL:<proto>:<name>[:<init>]` (non-DB protocols, i.e. `LOG`);
  `ADD_DATABASE_PROTOCOL:<dbId>:<proto>:<name>[:<init>]`.
- Locked only: `UPTIME2:<unit>` → `[1,<n>]`; `UNLOCK:<code>` → `[1]` + unlock iff code matches a non-empty
  stored code, else `[0]`.
- Anything else / wrong arity → `[0,"Error Invalid Format"]`, logged. Protocol-name collision →
  `[0,"Error Protocol Name Already Taken"]`; unknown protocol → `[0,"Error Unknown Protocol"]`.

Preserved exact error strings include: `[0,"Already Connected to Database"]`, `[0,"Database Config Error"]`,
`[0,"Database Connection Error"]`, `[0,"Error MariaDBQueryException Exception"]`,
`[0,"Error MariaDBConnectorException Exception"]`, `[0,"Error MariaDBStatementException0 Exception"]`,
`[0,"Error MariaDBStatementException1 Exception"]`, `[0,"Error extDB3Exception Exception"]`,
`[0,"Error No Custom Call Not Found"]`, `[0,"Error Strip Char Found"]`, `[0,"Error LOGGER"]`.

`RESET` semantics (original): stop/recreate workers, clear protocols + DB pools; lock state, results store,
ID counter, and uptime start are **kept**.

### Protocols

- **SQL** (raw text query): init options `-`-separated, case-insensitive: `TEXT` (mode 1, `"`-quote strings),
  `TEXT2` (mode 2, `'`-quote), `NULL` (NULL → `objNull`, else `""`). Result `[1,[[...],...]]`; multi-result
  sets (stored procs / multi-statements) are merged into one row list (original loops `mysql_next_result`).
- **SQL_CUSTOM**: loads `<dll_dir>/sql_custom/<init_str>` at registration. Port `loadConfig` faithfully:
  - `[Default]` defaults inherited per-call: `Strip Chars`, `Strip Chars Mode`, `Number of Retrys` (default 1 →
    attempts = retries+1), `Input SQF Parser`; `Version` consumed/ignored. Unknown keys in `[Default]` or in a
    call section → init fails (`[0,"Failed to Load Protocol"]`).
  - Per call section: `SQL1_1`, `SQL1_2`, … continuation lines joined with one space (trailing space trimmed);
    `SQL<n>_INPUTS` per statement; one shared `OUTPUT` for all statements of the call (re-read per statement in
    the original — keep); `Prepared Statement` (default **true**), `Return InsertID` (default false),
    `Return InsertID String` (default false), and the four `[Default]` keys as per-call overrides.
  - Call input `callname[:token:token...]`; token count − 1 must equal the highest input value_number, else
    `[0,"Error extDB3Exception Exception"]`. With `Input SQF Parser`, tokens come from the SQF array parser
    (below) instead of `:`-splitting.
  - Input options (in list order; each selects token by its numeric suffix):
    `beguid,bool,null,time,string,string2,add_escape_quotes,remove_escape_quotes,remove_quotes,strip,mysql_escape,<int>`.
    `$CUSTOM_<list-position>$` substitution in text mode; positional `?` binding in prepared mode.
  - Output options are positional by column (their numeric suffix is parsed but **ignored** — preserve):
    `beguid,bool,null,string,string2,add_escape_quotes,remove_escape_quotes,remove_quotes,strip,<int>`.
  - `Return InsertID[ String]` wraps result as `[1,<id-or-"id">,[[...]]]` (note extra closing bracket).
  - Unprepared mode is raw substitution (escaping is the config's job via `mysql_escape`/`strip`); prepared mode
    binds binary params — all params VARCHAR except `null`→NULL, `time`→DATETIME.
- **LOG**: init_str empty → main logger; else a rotating file named by init_str **directly inside** the log dir
  (reject separators/`..`). `callProtocol` writes the input line, returns `[1]`.

### Config (`extdb3-conf.ini`) — no new keys required

- Search: (1) `<library_dir>/extdb3-conf.ini`; (2) one level up, filenames starting `extdb3-conf` ending `.ini`
  (deterministic sorted pick — sane fix vs arbitrary dir order). Library path via `GetModuleHandleExW(FROM_ADDRESS)`
  on Windows, `dladdr` on Linux. If `Main.Randomize Config File=true` and found via (1): rename after load to
  `extdb3-conf-<8 chars A-Z0-9>.ini`. Missing file or `Main.Version != 1` → log critical + `exit(1)` (sane fix vs
  original `EXIT_SUCCESS`); also matches original fail-fast intent.
- Keys (section/key names are case-sensitive as in Boost ptree; values trimmed):
  `Main.Randomize Config File` (def false), `Main.Allow Reset` (def false), `Log.Flush` (def true),
  per-database sections (arbitrary names referenced from SQF): `.IP .Port .Username .Password .Database`.
  `Password =  changeme` (leading space in the shipped ini) must trim to `changeme`.
- Thread key: read **`Main.Threads`, falling back to `Main.Thread`** (shipped ini uses the singular; original
  code only read the plural — a latent bug). Absent/≤0/unparsable → auto (warn on unparsable, sane fix).
- Own ~150-line INI parser (no ini crate): `;` full-line comments only, first `=` splits, trimmed key/value,
  duplicates = first occurrence wins (Boost `get` semantics), sections preserve case/order.

### Logging

Same layout: `<library_dir>/logs/<Y>/<M>/<D>/<H>-<M>-<S>` (unpadded ints, no extension), rotating
100 MiB × 3 files (`spdlog` naming: base, `.1`, `.2`). `Log.Flush=true` flushes each record (original default —
kept for compat). Line format may be unified timestamped (`[HH:MM:SS.mmm +zzzz] [Thread <id>] msg`) — not a contract.

## Deliberate behaviour fixes (the "sane quirks" list — each needs a golden test + README changelog entry)

1. **Unified cell formatting** across text & prepared paths (original std::to_string/boost-facet differences):
   `DATE → [Y,M,D]`, `DATETIME/TIMESTAMP → [Y,M,D,H,M,S]`, `TIME → [H,M,S]`, all unpadded ints; zero dates → `[]`.
   FLOAT/DOUBLE → shortest round-trip decimal (Rust `{}`); DECIMAL stays as server bytes. This changes prepared
   floats from `1.500000` → `1.5` and prepared dates from 6 components → type-appropriate arity.
2. **NULL vs empty string distinguished**: NULL → `objNull`/`""` per null-conversion; empty string → `""` always.
   (Original SQL-protocol text mode conflated them under NULL mode; SQL_CUSTOM text mode dereferenced NULL → crash.)
3. `LOCAL_TIME`/`UTC_TIME` offset arrays: apply only the selected component (original switch fallthrough applied
   cumulatively). Indices: 0=year,1=month (ignored, as original), 2=days, 3=hours, 4=mins, 5=secs; scalar = hours.
4. `UPTIME2` accepted unlocked too (original: locked only).
5. `9:VERSION` → crate version (`"0.5.1"`) (see decision above).
6. SQL_CUSTOM text mode: `null` conversion emits SQL `NULL` (was bare `objNull`); `time` conversion formats the
   SQF array token as a validated `YYYY-MM-DD HH:MM:SS` literal (was: raw substitution of the array text).
   `mysql_escape` in prepared mode is a no-op (binary binding needs no escaping). Output `remove_quotes` actually
   applied (was parsed, never applied). `time`/`mysql_escape` recognised in OUTPUT lists (warn + ignore) instead
   of failing init.
7. Strip-chars mode 2 on **input** aborts with `[0,"Error Strip Char Found"]` in both modes (prepared original
   swallowed it and overwrote the result).
8. `beguid` on unparsable SteamID → `"ERROR"` in all paths (text-input original injected the C++ exception text).
9. Single-pass `$CUSTOM_n$` expansion (original sequential `replace_all` let a token containing `$CUSTOM_2$`
   be re-substituted — injection bug; fixed as a security improvement).
10. Multi-part chunks split on UTF-8 char boundaries ≤ limit (original byte-split could halve a character).
11. SQF parser bounds-checked (original reads `pos+1` past end); config/log-path traversal hardened (see LOG).

Everything else stays byte-compatible, including: INSERT-ID-as-string quoting, `objNull` spelling, bool input
conversion directionality (`"1"→true` in text mode, `"true"→1` in prepared mode — intentional, keep), positional
OUTPUT options, and retry counts.

## Architecture (single crate, `crate-type = ["cdylib", "rlib"]`)

```
src/lib.rs        FFI entry: RVExtension (extern "C"/stdcall), catch_unwind, null/limit checks.
                  DllMain / ctor-dtor: store module handle + shutdown flag ONLY (no work under loader lock).
                  Lazy global init via OnceLock<Ext> on first call (config exit happens here, not in DllMain).
src/ext.rs        Dispatcher for modes 0/1/2/4/5/9, lock state machine, results store, worker supervision, RESET.
src/config.rs     Own INI parser + search/randomize + typed getters.
src/pool.rs       Per-database pool over mysql::Conn (see below).
src/db.rs         Thin wrapper: build Opts (charset, stmt_cache_size, get_server_public_key), text query
                  (multi-result merge), prepared exec via crate's per-Conn statement cache.
src/format.rs     Pure SQF formatters (mode-aware cell → bytes) + bound-param transforms. Unit-testable w/o DB.
src/protocols/    sql.rs, sql_custom.rs (config model + loader), log.rs. Trait: init(db_pool, opts)->bool,
                  call(input:&[u8], async:bool, unique_id)->Result<Vec<u8>, ErrorString>.
src/sqfparser.rs  Byte-based port of sqfparser.cpp (nested arrays skipped, ''/"" doubling, <...> emitted,
                  numbers = [0-9.eE+-]... original set is e,+,-,digits,. — keep set, add bounds checks).
src/timeutil.rs   UPTIME/UPTIME2/LOCAL_TIME/UTC_TIME/DATEADD via chrono (fixed offset semantics above).
src/logger.rs     Rotating writer + LOG-protocol logger registry.
src/beguid.rs     SteamID→BE-GUID (MD5("BE" + 8 LE bytes), md-5 crate).
src/bin/extdb3-test.rs  (feature = "test-app") REPL equivalent of test.cpp: reads lines, outputSize 80
                        (env override), `quit` exits, `test` spams 10k × five 1:SQL:... calls. Core-API only.
```

Deps: `mysql = { version="28", default-features=false, features=["minimal-rust","buffer-pool","client_ed25519"] }`
(verify all three feature names in milestone 0; drop any that don't exist), `md-5`, `chrono` (clock),
`libc` (unix, `dladdr`), `windows-sys` (windows only, LibraryLoader + Foundation). No tokio/serde/tracing.
Release profile: `lto="fat", codegen-units=1, strip=true, opt-level=3`; keep `panic=unwind` (catch at FFI/worker
boundary — a panic must become an error string, never unwind into Arma or kill a worker silently).

### Pool design (the perf/scaling core)

- `Ext` owns `workers` std threads + a bounded `flume`/std-mpsc job channel (`Job { protocol_name, data, Option<unique_id> }`).
  Workers catch panics per job; async-save stores `[0,"Error extDB3Exception Exception"]` on panic.
- `DatabasePool { opts_data, inner: Mutex<{idle: Vec<PooledConn>, live: usize}>, Condvar, max_retained }`:
  - `max_retained = workers` per database. Checkout: pop idle (validate with ping if idle > 30 s; discard+replace
    on failure) → else if `live < max` reserve slot, connect **outside** the lock → else wait on Condvar
    (worker path; progress guaranteed since each job holds ≤1 conn and workers ≤ max).
  - Sync/setup checkout may exceed `max` by creating **one overflow connection** (single-threaded Arma caller),
    closed on return instead of pooling — sync never stalls behind async load. This is the only beyond-cap case
    besides explicit ini thread counts.
  - `PooledConn { conn: mysql::Conn, last_used: Instant, overflow: bool }`; on return, update `last_used`, notify.
    Connections that error with conn-loss codes (2006/2013/2055/Io) are discarded, never returned.
  - Reaper thread (every 60 s): per pool, drop idle conns older than 600 s but keep ≥1 warm (matches original
    probe-on-`ADD_DATABASE` behaviour: connect once, return to idle).
- Connection opts: `charset = "utf8mb4"` (sane fix vs original `utf8`=mb3 — emoji/4-byte safe; spike-verified),
  `stmt_cache_size` = max(64, total prepared statements across registered SQL_CUSTOM protocols) recomputed for
  new conns when protocols register (existing conns keep theirs — acceptable), `get_server_public_key = true`
  (caching_sha2 full-auth RSA without TLS), no compression, no TLS (matches original; caching_sha2 RSA path
  covers plaintext; TLS is out of scope, see below).
- Perf measures vs original: stream rows straight into the output `Vec<u8>` (no `Vec<Vec<String>>` materialisation,
  no per-field locale/facet allocations — hand-rolled int formatting), `Cow` tokens in transforms, offset-cursor
  chunking, prepared statements cached per-`Conn` by the crate (call `conn.prep(sql)` each time; cache hit is
  internal), results store behind one `Mutex<HashMap>` (id counter is `AtomicU64`).

## Implementation steps (order matters; spike first)

0. **Driver spike** (throwaway `#[ignore]` integration test or example bin, then delete/keep as gated test):
   against `mysql:8.4` — fresh `caching_sha2_password` user, **first** login (cache cleared via new user server
   restart/`FLUSH PRIVILEGES`), no TLS: connect with `get_server_public_key`. Against `mariadb:11.4` — native +
   `ed25519` accounts. Confirm: `?`-prepared exec + re-`prep` cache hit on same `Conn`, multi-result text query,
   `ColumnType` variants for VARCHAR/TEXT/ENUM/SET/JSON/BLOB/DATE/DATETIME/TIMESTAMP/TIME/DECIMAL,
   `client_ed25519`/`buffer-pool` features resolve, charset `utf8mb4` vs `utf8mb3` acceptance on 8.4.
   **Gate:** if caching_sha2 full-auth cannot be made to work without TLS, STOP and revisit (options: rustls
   feature + preferred TLS, or `server_key_path` ini key) before writing the pool.
1. **Scaffold**: Cargo.toml (cdylib+rlib, profiles, windows-sys/libc target deps), FFI shell returning the crate
   version for `9:VERSION`, build scripts (below), rename-to-4-filenames packaging. Smoke: load `.so`/`.dll` via python
   `ctypes` and call `RVExtension`.
2. **Core plumbing**: INI parser + config search/randomize/exit, logger, `timeutil`, SQF parser, results store,
   `9:` dispatcher incl. lock machine, `RESET` skeleton (workers later).
3. **Pool + SQL protocol**: `db.rs` text path, `format.rs` (SQL mode), ADD_DATABASE probe connect, idle reaper.
4. **SQL_CUSTOM**: config loader, SQF-parser tokenisation, text mode, transforms (incl. `mysql_escape` manual
   byte escaping for utf8mb4: `\0 \n \r \\ \' \" \Z`).
5. **Prepared mode**: param binding (VARCHAR bytes / NULL / Date), `time` token parsing (`[Y,M,D,H,M,S]` ints →
   `Value::Date`, errors → extDB3Exception string + discard conn), output transforms shared with text mode.
6. **LOG protocol + async workers + RESET** (real worker lifecycle, shutdown flag on detach/`stop()` joins —
   never join under DllMain loader lock; detach only signals).
7. **Hardening**: panic nets, output-limit fuzz of dispatcher (random bytes in → no crash/overflow), `test-app` bin.

## Testing

- **Unit** (no DB): INI parser fixtures (leading-space password, duplicate keys, `;` comments, randomized-search),
  dispatcher/lock state machine table tests with a fake in-memory protocol, results store (4:/5: chunking incl.
  char-boundary, `[3]`/`[5]`), SQF parser golden cases ported from `sqfparser.cpp` behaviour, formatter golden
  cases per type/mode above (incl. zero dates, NULL vs empty, DECIMAL bytes, float `1.5`), sql_custom loader
  (defaults inheritance, continuation lines, shared OUTPUT, unknown-key failure, retry counts), beguid vectors,
  time offsets/DATEADD.
- **Integration** (`#[ignore]`, env-gated `EXTDB_TEST_<DB>=1`, `docker-compose.yml` profiles: `mysql:8.4` default,
  `mysql:8.0`, `mysql:5.7`, `mariadb:11.4`, `mariadb:10.11`): auth matrix (native, caching_sha2 fresh-login,
  ed25519), real-schema type golden tests for SQL + SQL_CUSTOM text + prepared against the fix list, multi-result
  proc, InsertID forms, strip modes 0/1/2, conn-kill recovery (`KILL <id>` via a side connection → next call
  succeeds), pool stress (concurrent `2:` calls > workers; sync `0:` while all workers busy must not deadlock),
  large result chunk reassembly, non-ASCII round-trip.
- **Benchmark** (manual milestone, record numbers in release notes): same DB, old `.dll` vs new — `1:` oneway
  trivial query/sec, `2:`+poll latency, `0:` sync latency, at 2/4/8 workers equivalent. Acceptance: ≥ old
  throughput; no invented absolute target. Use `extdb3-test` spam mode.
- **CI**: `cargo test` (unit) on `windows-latest` + `ubuntu-22.04`; integration job runs the compose matrix
  sequentially on Linux; build jobs produce artifacts (below). `cargo clippy -D warnings` on the lib.

## Build & packaging

- `.github/workflows/build.yml` (push/PR/tag): matrix
  `{windows-latest, x86_64-pc-windows-msvc, RUSTFLAGS="-C target-feature=+crt-static"}`,
  `{ubuntu-22.04, x86_64-unknown-linux-gnu}` → `cargo build --release` → `scripts/package.py` (stdlib-only,
  cross-platform) assembles `dist/@extDB3/` with the four renamed binaries, `extdb3-conf.ini` (shipped template,
  comments updated: `Thread`/`Threads` alias, auto = cores×2), `addons/extdb3.pbo` (from archive),
  `sql_custom/` with one validated example `custom.ini`, `logs/` placeholder. Upload per-OS zips + combined
  `@extDB3.zip` + `SHA256SUMS.txt`. Tag `v*` → GitHub Release with the same assets.
- Local: `scripts/build.ps1` / `scripts/build.sh` = release build + package into `dist/@extDB3/`.
- Verify each produced `.so` has no unexpected deps (`ldd`) and each `.dll` no VC-runtime import (`dumpbin /dependents` in CI).

## Docs & legal residue (in-repo)

- `README.md`: drop-in replacement instructions (swap files in `@extDB3`, keep ini/sql_custom/PBO), the
  `9:VERSION` SQF-gate warning + one-line fix, MySQL 8.4 account note (`ALTER USER ... IDENTIFIED WITH
  caching_sha2_password BY ...`, no server flags needed), MariaDB ed25519 note, behaviour-fix changelog,
  `Thread(s)` semantics + `max_connections` warning with many DB sections/cores, log location, build-from-source.
- Copy the archive's `extDB3-License.txt` + `extDB3-License-FLOSS-Exception.txt` into the repo root; add a
  `LICENSE` note (original code is GPL-3.0-or-later per its headers; this port follows the same terms) — flag for
  the repo owner to confirm before public release. New code written from the C++ behaviour spec, with file headers
  `./* extDB-RS — based on extDB3 (Torndeco) */`.

## Risks / open points to verify during implementation

- `mysql` crate vs MariaDB handshake quirks (`5.5.5-10.x-MariaDB` version string) — covered by the MariaDB
  integration matrix; if a version fails, note it and pin the supported floor.
- FLOAT/DOUBLE shortest-form output may differ from the *server's* text form for some doubles (e.g. `1e20`);
  golden tests pin whatever we ship — SQF `parseNumber` equality is the contract that matters.
- `available_parallelism` respects cgroup CPU quota on Linux — desirable, but document that `Thread=1..256`
  overrides it.
- Arma3 Linux dedicated expects `extDB3_x64.so`/`extDB3.so` next to the server binary — both are shipped
  identical; real-server load test if a server install is available, else the `ctypes` smoke test stands.
- Out of scope v1: TLS connections, unix-socket/named-pipe DB endpoints (ini is TCP-only, as original),
  transactions, a global cross-database connection budget (per-DB formula + docs instead), result-store TTL
  eviction (original leaks unpolled results; kept for compat), rebuilding the PBO.

## Acceptance criteria

1. Drop the built files over an existing `@extDB3` install (same ini, same `sql_custom/*.ini`, same PBO):
   `9:VERSION` → crate version (`0.5.1`), `ADD_DATABASE`/`ADD_DATABASE_PROTOCOL`/`LOCK` flow works, SQL + SQL_CUSTOM (text and
   prepared) + LOG calls return contract-correct results against MySQL 5.7/8.0/8.4 and MariaDB 10.11/11.4.
2. Stock MySQL 8.4 + fresh `caching_sha2_password` user + no TLS: connects (the headline fix).
3. 16-core host, stock ini (`Thread=0`): 32 workers, no 8-cap anywhere; explicit `Thread=4` honoured;
   sync calls never deadlock under full async load.
4. Windows + Linux artifacts from CI load and answer calls with zero extra runtime dependencies; unit +
   integration suites green.
