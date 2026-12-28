/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! SQF wire-protocol dispatcher (port of `src/ext.cpp`), lock state
//! machine, results store, worker supervision and RESET.
//!
//! Modes: `0:` sync (calling thread), `1:` async oneway, `2:` async+save,
//! `4:` get single-part, `5:` get multi-part (chunked with an offset
//! cursor), `9:` system/setup commands. IDs start at 100 (`AtomicU64`).
//!
//! Deliberate fixes vs the original: `2:`/`0:` protocol existence checks
//! use a local input length (no shared mutable parse state); effective
//! output limit is `outputSize - 1` everywhere; multi-part chunks split
//! on UTF-8 char boundaries; `UPTIME2` also works unlocked; worker count
//! defaults to 1× logical CPUs (no 8 cap; explicit ini values capped at
//! 256). `available_parallelism` counts logical CPUs (SMT threads), not
//! physical cores — on a 9800X3D (8 cores / 16 threads) auto is 16, not 32.
//! Worker (and reaper) threads can be pinned round-robin to logical
//! CPUs (`Main.Thread Affinity`, off by default — measured slower, see
//! [`crate::affinity`]); the calling Arma thread is never rebound.

use crate::config::{self, IniFile};
use crate::db::DbConfig;
use crate::logger::Logger;
use crate::pool::DatabasePool;
use crate::protocols::log::LogProtocol;
use crate::protocols::sql::SqlProtocol;
use crate::protocols::sql_custom::{self, SqlCustomProtocol};
use crate::protocols::Protocol;
use crate::slowlog::SlowQueryLog;
use crate::timeutil;
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// Wire version reply (`9:VERSION`): deliberately our own version, not an
/// extDB3 number. Derived from `[package].version` in Cargo.toml so a
/// version bump there is the only edit needed.
pub const EXTDB_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const EXTDB_CONF_VERSION: i64 = 1;
const FIRST_ID: u64 = 100;
const MAX_MANUAL_THREADS: usize = 256;

#[derive(Debug, Clone)]
pub struct ExtInfo {
    pub base_path: PathBuf,
    pub log_path: PathBuf,
    pub logger_flush: bool,
    pub allow_reset: bool,
    pub max_threads: usize,
    /// Whether worker threads are pinned to logical CPUs (round-robin).
    /// `false` when disabled in config or unavailable on the platform.
    pub pin_threads: bool,
    /// Whether slow-query logging is opted in (`Log.Slow Query Log`).
    pub slow_query_log: bool,
}

#[derive(Debug)]
struct StoredResult {
    message: Vec<u8>,
    /// Offset cursor for multi-part retrieval.
    offset: usize,
}

/// One async job's result slot. The submit path inserts the cell (in
/// `Pending` state) into the sharded results map, the worker completes
/// it directly through its `Arc` (no map lock on completion). Scripts poll
/// a pending job over and over, so that only reads `ready`; the result
/// itself is behind the lock. `None` inside a ready cell means it was
/// already taken by a retrieval.
struct ResultCell {
    ready: AtomicBool,
    inner: Mutex<Option<StoredResult>>,
}

impl ResultCell {
    fn pending() -> Arc<Self> {
        Arc::new(ResultCell {
            ready: AtomicBool::new(false),
            inner: Mutex::new(None),
        })
    }

    fn ready(message: Vec<u8>) -> Arc<Self> {
        Arc::new(ResultCell {
            ready: AtomicBool::new(true),
            inner: Mutex::new(Some(StoredResult { message, offset: 0 })),
        })
    }

    fn complete(&self, message: Vec<u8>) {
        *crate::lock(&self.inner) = Some(StoredResult { message, offset: 0 });
        // Release: whoever sees `ready` also finds the message.
        self.ready.store(true, Ordering::Release);
    }
}

/// Results map sharded by `id & (RESULT_SHARDS - 1)` (sequential IDs
/// distribute evenly). Inserts/removals take one shard's write lock;
/// polls clone the cell `Arc` of a finished job under a brief read lock,
/// then work on the cell without touching the map again.
const RESULT_SHARDS: usize = 32;

/// FxHash-style hasher (rustc-hash algorithm) for the results shards and
/// the protocol names. Keys are sequential internal IDs or the few names
/// the server's own scripts register (not attacker-controlled), and both
/// lookups run on the Arma calling thread; SipHash cost dominated them.
/// Not DoS-resistant by design.
#[derive(Default)]
struct FxHasher {
    hash: u64,
}

const FX_MULTIPLIER: u64 = 0x517c_c1b7_2722_0a95;

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash = (self.hash.rotate_left(5) ^ b as u64).wrapping_mul(FX_MULTIPLIER);
        }
    }

    #[inline]
    fn write_u64(&mut self, n: u64) {
        // Within a shard the low bits are constant. Mix the sequential
        // per-shard index into the bucket bits before multiplying.
        let index = n >> RESULT_SHARDS.trailing_zeros();
        self.hash = (self.hash.rotate_left(5) ^ index).wrapping_mul(FX_MULTIPLIER);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

type FxBuildHasher = std::hash::BuildHasherDefault<FxHasher>;
type ResultsMap = HashMap<u64, Arc<ResultCell>, FxBuildHasher>;
type ProtocolMap = HashMap<String, Arc<dyn Protocol>, FxBuildHasher>;

/// What `4:`/`5:` find under an ID.
enum Lookup {
    /// Never issued, or already retrieved.
    Unknown,
    /// Still queued or running.
    Pending,
    Ready(Arc<ResultCell>),
}

/// Reply to a poll for a job that has not finished.
const PENDING_REPLY: Reply = Reply::Static(b"[3]");

/// Reply to one call. Only results are on the heap: queueing a job and
/// asking for it are what scripts do most, all of it on the Arma thread.
pub enum Reply {
    Static(&'static [u8]),
    /// `[2,"<id>"]`
    Handle(u64),
    Owned(Vec<u8>),
}

/// `[2,"` + the longest `u64` + `"]`.
const HANDLE_LEN: usize = 4 + 20 + 2;

impl Reply {
    const EMPTY: Reply = Reply::Static(b"");

    /// Pass the text of the reply to `f`.
    pub fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let mut id = match self {
            Reply::Static(bytes) => return f(bytes),
            Reply::Owned(bytes) => return f(bytes),
            Reply::Handle(id) => *id,
        };
        let mut text = [0; HANDLE_LEN];
        let mut start = HANDLE_LEN - 2;
        text[start..].copy_from_slice(b"\"]");
        loop {
            start -= 1;
            text[start] = b'0' + (id % 10) as u8;
            id /= 10;
            if id == 0 {
                break;
            }
        }
        start -= 4;
        text[start..start + 4].copy_from_slice(b"[2,\"");
        f(&text[start..])
    }

    fn into_vec(self) -> Vec<u8> {
        match self {
            Reply::Owned(bytes) => bytes,
            other => other.with_bytes(<[u8]>::to_vec),
        }
    }
}

struct ResultsStore {
    shards: Vec<RwLock<ResultsMap>>,
}

impl ResultsStore {
    fn new() -> ResultsStore {
        ResultsStore {
            shards: (0..RESULT_SHARDS)
                .map(|_| RwLock::new(ResultsMap::default()))
                .collect(),
        }
    }

    fn shard(&self, id: u64) -> &RwLock<ResultsMap> {
        &self.shards[(id as usize) & (RESULT_SHARDS - 1)]
    }

    fn insert(&self, id: u64, cell: Arc<ResultCell>) {
        crate::write(self.shard(id)).insert(id, cell);
    }

    fn lookup(&self, id: u64) -> Lookup {
        match crate::read(self.shard(id)).get(&id) {
            None => Lookup::Unknown,
            Some(cell) if !cell.ready.load(Ordering::Acquire) => Lookup::Pending,
            Some(cell) => Lookup::Ready(cell.clone()),
        }
    }

    fn remove(&self, id: u64) {
        crate::write(self.shard(id)).remove(&id);
    }
}

struct Shared {
    protocols: RwLock<ProtocolMap>,
    pools: RwLock<HashMap<String, Arc<DatabasePool>>>,
    results: ResultsStore,
    counter: AtomicU64,
    stmt_cache_size: Arc<AtomicUsize>,
    custom_stmt_total: AtomicUsize,
    logger: Arc<Logger>,
    /// Process-global slow-query tracker; `None` when not opted in.
    /// Kept across RESET like the results store and ID counter.
    slow_log: Option<Arc<SlowQueryLog>>,
    base_path: PathBuf,
    log_dir: PathBuf,
}

/// A queued unit of work. The protocol is resolved once at submit time
/// (no per-job map lookup on the worker) and the result cell is carried
/// so completion needs no results-map lock at all.
struct Job {
    protocol: Arc<dyn Protocol>,
    data: Vec<u8>,
    cell: Option<Arc<ResultCell>>,
}

/// MPMC job queue. Workers take one job at a time: a job taken in advance
/// would wait behind a slow query while other workers are idle.
struct JobQueue {
    state: Mutex<JobQueueState>,
    cond: Condvar,
}

struct JobQueueState {
    queue: VecDeque<Job>,
    closed: bool,
    /// Workers blocked on `cond`. A push while it is 0 skips the wake-up
    /// call; busy workers look at the queue again before they block.
    sleeping: usize,
}

impl JobQueue {
    fn new() -> Arc<JobQueue> {
        Arc::new(JobQueue {
            state: Mutex::new(JobQueueState {
                queue: VecDeque::new(),
                closed: false,
                sleeping: 0,
            }),
            cond: Condvar::new(),
        })
    }

    /// Returns false when the queue is closed (job dropped by caller).
    fn push(&self, job: Job) -> bool {
        let wake = {
            let mut st = crate::lock(&self.state);
            if st.closed {
                return false;
            }
            st.queue.push_back(job);
            st.sleeping > 0
        };
        if wake {
            self.cond.notify_one();
        }
        true
    }

    fn close(&self) {
        {
            let mut st = crate::lock(&self.state);
            st.closed = true;
        }
        self.cond.notify_all();
    }

    /// Jobs that wait or run, for a queue with `workers` threads.
    fn open(&self, workers: usize) -> usize {
        let st = crate::lock(&self.state);
        st.queue.len() + workers.saturating_sub(st.sleeping)
    }

    /// Throw away what still waits; returns how many.
    fn clear(&self) -> usize {
        let dropped = std::mem::take(&mut crate::lock(&self.state).queue);
        dropped.len()
    }

    /// Next queued job. `None` when the queue is closed and fully drained
    /// (worker exit signal); queued jobs always run before the exit.
    fn pop(&self) -> Option<Job> {
        let mut st = crate::lock(&self.state);
        loop {
            if let Some(job) = st.queue.pop_front() {
                return Some(job);
            }
            if st.closed {
                return None;
            }
            st.sleeping += 1;
            st = self.cond.wait(st).unwrap_or_else(|e| e.into_inner());
            st.sleeping -= 1;
        }
    }
}

/// How the background threads end.
///
/// `end` is the normal way (RESET, test application): the threads return and
/// are joined. While the library is unloaded they must not return: a thread
/// needs the loader lock to exit, which the unloading thread holds, and its
/// code is gone right after. They stay in a system call instead, until the
/// process is gone.
#[derive(Default)]
struct Ending {
    ended: Mutex<bool>,
    cond: Condvar,
    unloading: AtomicBool,
    parked: AtomicUsize,
}

impl Ending {
    fn end(&self) {
        *crate::lock(&self.ended) = true;
        self.cond.notify_all();
    }

    /// Wait for `time` or until the end, whichever is first. True at the end.
    fn wait(&self, time: Duration) -> bool {
        let guard = crate::lock(&self.ended);
        let (guard, _) = self
            .cond
            .wait_timeout_while(guard, time, |ended| !*ended)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    /// Last step of each background thread. Returns only when the library
    /// stays loaded.
    fn leave(&self) {
        if self.unloading.load(Ordering::SeqCst) {
            crate::logger::flush_buffered();
            self.parked.fetch_add(1, Ordering::SeqCst);
            sleep_forever();
        }
    }
}

fn sleep_forever() -> ! {
    loop {
        // SAFETY: plain system calls. They do not return on Windows; a
        // signal can end `pause`.
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Threading::{Sleep, INFINITE};
            Sleep(INFINITE);
        }
        #[cfg(unix)]
        unsafe {
            libc::pause();
        }
    }
}

/// Stop threads for good before their code is unmapped: one that is still
/// busy after the time limit would crash the server on its way out.
fn freeze(threads: &[std::thread::JoinHandle<()>]) {
    #[cfg(windows)]
    for thread in threads {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the handle belongs to the JoinHandle and is still open.
        unsafe {
            windows_sys::Win32::System::Threading::SuspendThread(thread.as_raw_handle() as _);
        }
    }
    // Linux keeps the code mapped until the process ends (thread-local
    // destructors pin the library).
    #[cfg(not(windows))]
    let _ = threads;
}

struct Workers {
    queue: Option<Arc<JobQueue>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct LockState {
    locked: bool,
    code: String,
}

pub struct Ext {
    info: ExtInfo,
    config: IniFile,
    shared: Arc<Shared>,
    workers: Mutex<Workers>,
    /// Logical CPUs workers/reaper pin to, round-robin. Empty = unpinned
    /// (disabled in config, or affinity unavailable on this platform).
    cpus: Vec<usize>,
    reaper: Mutex<Option<std::thread::JoinHandle<()>>>,
    ending: Arc<Ending>,
    /// How long the server may be kept from stopping by open queries.
    shutdown_timeout: Duration,
    lock: Mutex<LockState>,
    uptime_start: Instant,
}

impl Ext {
    /// Full construction with config discovery (may `exit(1)` on missing or
    /// incompatible config, matching the original fail-fast intent).
    pub fn new(library_path: &Path) -> Ext {
        let lib_dir = config::library_dir(library_path);
        let discovered = config::discover(&lib_dir);
        let base_path = discovered
            .as_ref()
            .map(|d| d.base_path.clone())
            .unwrap_or_else(|| lib_dir.clone());

        let discovered = match discovered {
            Some(d) => d,
            None => {
                let (logger, _) = make_main_logger(&base_path, None);
                logger.info("extDB3: Unable to find extdb3-conf.ini");
                eprintln!("extDB3: Unable to find extdb3-conf.ini");
                std::process::exit(1);
            }
        };
        let ini = match config::load_file(&discovered.path) {
            Ok(ini) => ini,
            Err(e) => {
                let (logger, _) = make_main_logger(&base_path, None);
                logger.info(&format!("extDB3: Unable to read extdb3-conf.ini: {e}"));
                eprintln!("extDB3: {e}");
                std::process::exit(1);
            }
        };

        let logger_flush = ini.get_bool("Log", "Flush", true);
        let (logger, log_dir) = make_main_logger(&base_path, Some(logger_flush));
        logger.info("extDB3: https://github.com/tall1on/extDB-RS");
        logger.info(&format!("extDB3: Version: {EXTDB_VERSION}"));
        #[cfg(windows)]
        logger.info("extDB3: Windows Version");
        #[cfg(unix)]
        logger.info("extDB3: Linux Version");

        // Randomize once: a config that was found by searching has already
        // been renamed.
        if !discovered.found_via_search && ini.get_bool("Main", "Randomize Config File", false) {
            let _ = config::randomize(&discovered.path);
        }

        let version = ini.get_i64("Main", "Version").unwrap_or(0);
        if version != EXTDB_CONF_VERSION {
            logger.info(&format!(
                "extDB3: Incompatiable Config Version: {version},  Required Version: {EXTDB_CONF_VERSION}"
            ));
            eprintln!("extDB3: Incompatiable Config Version: {version}, Required Version: {EXTDB_CONF_VERSION}");
            std::process::exit(1);
        }
        logger.info("extDB3: Found extdb3-conf.ini");
        Ext::from_parts(ini, base_path, Some((logger, log_dir)))
    }

    /// Construct at an explicit base directory (used by tests / test app).
    pub fn new_at_base(base_path: &Path) -> Ext {
        let ini_path = base_path.join("extdb3-conf.ini");
        let ini = config::load_file(&ini_path).unwrap_or_else(|e| {
            eprintln!("extDB3: {e}");
            std::process::exit(1);
        });
        Ext::from_parts(ini, base_path.to_path_buf(), None)
    }

    fn from_parts(
        ini: IniFile,
        base_path: PathBuf,
        preset_logger: Option<(Arc<Logger>, PathBuf)>,
    ) -> Ext {
        // The driver keeps up to two packet buffers per thread for reuse,
        // each with up to 4 MiB of spare capacity by default. Cap that at
        // 256 KiB (larger packets still work, their buffer shrinks after
        // use) before the first connect, which is when it is read. An
        // explicit user setting in the environment wins.
        if std::env::var_os("RUST_MYSQL_BUFFER_SIZE_CAP").is_none() {
            std::env::set_var("RUST_MYSQL_BUFFER_SIZE_CAP", "262144");
        }
        let logger_flush = ini.get_bool("Log", "Flush", true);
        let allow_reset = ini.get_bool("Main", "Allow Reset", false);
        let (logger, log_dir) = match preset_logger {
            Some(pair) => pair,
            None => make_main_logger(&base_path, Some(logger_flush)),
        };
        let max_threads = resolve_threads(&ini, &logger);
        logger.info(&format!("extDB3: Setting up {max_threads} Worker Threads"));
        // Default OFF (measured 2026-12-12, see README perf notes):
        // round-robin pinning cost ~25% async throughput on the bench
        // host at both 32 workers (2 per logical CPU, the then-default)
        // and 16 — a woken worker must wait for its pinned CPU instead
        // of running wherever the scheduler finds a free one. The OS
        // scheduler places blocking IO workers better. Explicit
        // `Thread Affinity = true` still pins.
        let pin_setting = ini.get_bool("Main", "Thread Affinity", false);
        let cpus = if pin_setting {
            crate::affinity::available_cpus()
        } else {
            Vec::new()
        };
        if pin_setting && cpus.is_empty() {
            logger
                .info("extDB3: CPU affinity unavailable on this platform; worker threads unpinned");
        } else if !cpus.is_empty() {
            logger.info(&format!(
                "extDB3: Pinning worker threads to {} logical CPU(s) (round-robin)",
                cpus.len()
            ));
        }
        let pin_threads = !cpus.is_empty();

        // Opt-in only: absent/false/invalid leaves `slow_log` as `None`,
        // and the SQL protocols then skip timing entirely.
        let slow_query_log = resolve_slow_query_log(&ini, &logger);
        let slow_log = slow_query_log.then(|| Arc::new(SlowQueryLog::new(logger.clone())));
        if slow_query_log {
            logger.info("extDB3: Slow Query Log enabled (global typical cutoff)");
        }

        let shared = Arc::new(Shared {
            protocols: RwLock::new(ProtocolMap::default()),
            pools: RwLock::new(HashMap::new()),
            results: ResultsStore::new(),
            counter: AtomicU64::new(FIRST_ID),
            stmt_cache_size: Arc::new(AtomicUsize::new(64)),
            custom_stmt_total: AtomicUsize::new(0),
            logger: logger.clone(),
            slow_log: slow_log.clone(),
            base_path: base_path.clone(),
            log_dir: log_dir.clone(),
        });
        let ext = Ext {
            info: ExtInfo {
                base_path: base_path.clone(),
                log_path: log_dir.clone(),
                logger_flush,
                allow_reset,
                max_threads,
                pin_threads,
                slow_query_log,
            },
            shutdown_timeout: resolve_shutdown_timeout(&ini, &logger),
            config: ini,
            shared,
            workers: Mutex::new(Workers {
                queue: None,
                handles: Vec::new(),
            }),
            cpus,
            reaper: Mutex::new(None),
            ending: Arc::new(Ending::default()),
            lock: Mutex::new(LockState::default()),
            uptime_start: Instant::now(),
        };
        ext.start_workers();
        ext.start_reaper();
        ext
    }

    pub fn info(&self) -> &ExtInfo {
        &self.info
    }

    pub fn logger(&self) -> &Arc<Logger> {
        &self.shared.logger
    }

    /// Stop workers + reaper (join). Safe to call from the Arma thread
    /// (RESET path) or the test application; never call under the Windows
    /// loader lock.
    pub fn stop(&self) {
        self.ending.end();
        self.stop_workers();
        if let Some(h) = crate::lock(&self.reaper).take() {
            let _ = h.join();
        }
        crate::logger::flush_buffered();
    }

    /// The game unloads the library because the server stops: run what is
    /// still queued, wait for it (`Main.Shutdown Timeout`) and leave no
    /// thread behind that could still run code of this library. Called on
    /// the unloading thread, which holds the loader lock on Windows: nothing
    /// is joined here. Never call it when the process already ends: its
    /// threads are gone then, possibly with a lock in their hands.
    pub(crate) fn unload(&self) {
        // A line that cannot be written must not cost the queued data.
        let say = |text: String| {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.shared.logger.info(&text)
            }));
        };
        self.ending.unloading.store(true, Ordering::SeqCst);
        let (queue, mut threads) = {
            let mut w = crate::lock(&self.workers);
            (w.queue.take(), std::mem::take(&mut w.handles))
        };
        let open = queue.as_ref().map_or(0, |q| q.open(threads.len()));
        let limit = self.shutdown_timeout;
        if open > 0 {
            say(format!(
                "extDB3: Server stops, {open} queries are still open, waiting up to {} s for them",
                limit.as_secs()
            ));
        }
        let start = Instant::now();
        if let Some(q) = &queue {
            q.close();
        }
        self.ending.end();
        threads.extend(crate::lock(&self.reaper).take());
        let wait = |limit: Duration| {
            let start = Instant::now();
            loop {
                let busy = threads.len() - self.ending.parked.load(Ordering::SeqCst);
                if busy == 0 || start.elapsed() >= limit {
                    return busy;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait(limit);
        // Time is up: nothing new begins, what runs gets a last moment.
        let dropped = queue.map_or(0, |q| q.clear());
        let busy = wait(Duration::from_secs(2));
        // Written before `freeze`: a frozen thread could hold a lock that is
        // needed for it.
        if dropped + busy > 0 {
            say(format!(
                "extDB3: WARNING: {dropped} queries were not run and {busy} were still running after {} s, their data may be lost",
                start.elapsed().as_secs()
            ));
        } else if open > 0 {
            say(format!(
                "extDB3: Open queries finished in {} ms",
                start.elapsed().as_millis()
            ));
        }
        crate::logger::flush_buffered();
        freeze(&threads);
    }

    // ------------------------------------------------------------------
    // Workers
    // ------------------------------------------------------------------

    fn start_workers(&self) {
        let queue = JobQueue::new();
        let mut handles = Vec::with_capacity(self.info.max_threads);
        for i in 0..self.info.max_threads {
            let queue = queue.clone();
            let logger = self.shared.logger.clone();
            let ending = self.ending.clone();
            let cpu = crate::affinity::cpu_for_index(i, &self.cpus);
            let handle = std::thread::Builder::new()
                .name(format!("extdb3-worker-{i}"))
                .spawn(move || {
                    worker_loop(&queue, &logger, cpu);
                    ending.leave();
                })
                .expect("worker thread spawn");
            handles.push(handle);
        }
        let mut w = crate::lock(&self.workers);
        w.queue = Some(queue);
        w.handles = handles;
    }

    fn stop_workers(&self) {
        let (queue, handles) = {
            let mut w = crate::lock(&self.workers);
            (w.queue.take(), std::mem::take(&mut w.handles))
        };
        if let Some(q) = queue {
            q.close();
        }
        for h in handles {
            let _ = h.join();
        }
    }

    fn queue(&self, job: Job) {
        let queue = {
            let w = crate::lock(&self.workers);
            w.queue.clone()
        };
        if let Some(q) = queue {
            if !q.push(job) {
                self.shared
                    .logger
                    .info("extDB3: Worker queue closed, job dropped");
            }
        }
    }

    fn start_reaper(&self) {
        let ending = self.ending.clone();
        let shared = self.shared.clone();
        // Continue the round-robin after the last worker slot.
        let cpu = crate::affinity::cpu_for_index(self.info.max_threads, &self.cpus);
        let handle = std::thread::Builder::new()
            .name("extdb3-reaper".to_string())
            .spawn(move || {
                pin_self(cpu, &shared.logger, "reaper");
                let mut seconds = 0u32;
                while !ending.wait(Duration::from_secs(1)) {
                    crate::logger::flush_buffered();
                    seconds += 1;
                    if !seconds.is_multiple_of(60) {
                        continue;
                    }
                    let pools: Vec<Arc<DatabasePool>> =
                        crate::read(&shared.pools).values().cloned().collect();
                    for pool in pools {
                        pool.prune_idle(Duration::from_secs(600));
                    }
                }
                ending.leave();
            })
            .expect("reaper thread spawn");
        *crate::lock(&self.reaper) = Some(handle);
    }

    /// RESET semantics (original): stop/recreate workers, clear protocols
    /// + DB pools; lock state, results store, ID counter and uptime kept.
    fn reset(&self) {
        self.stop_workers();
        {
            crate::write(&self.shared.protocols).clear();
        }
        {
            crate::write(&self.shared.pools).clear();
        }
        {
            // Relaxed: sizing hints only, no invariant attached.
            self.shared.custom_stmt_total.store(0, Ordering::Relaxed);
            self.shared.stmt_cache_size.store(64, Ordering::Relaxed);
        }
        self.start_workers();
    }

    // ------------------------------------------------------------------
    // Results store
    // ------------------------------------------------------------------

    fn save_result(&self, message: Vec<u8>) -> u64 {
        // Relaxed suffices: the atomic RMW guarantees unique IDs, and the
        // shard insert below publishes the cell via its RwLock.
        let id = self.shared.counter.fetch_add(1, Ordering::Relaxed);
        self.shared.results.insert(id, ResultCell::ready(message));
        id
    }

    fn get_single(&self, id: u64, limit: usize) -> Reply {
        // Clone the cell Arc under a brief shard read lock, then take
        // the payload under the cell lock only; the common offset-0
        // path moves the stored buffer with no copy at all. A second
        // concurrent poll of the same id sees the taken (None) cell and
        // returns empty, matching the old remove-then-absent outcome.
        let cell = match self.shared.results.lookup(id) {
            Lookup::Ready(cell) => cell,
            Lookup::Pending => return PENDING_REPLY,
            Lookup::Unknown => return Reply::EMPTY,
        };
        let taken = {
            let mut inner = crate::lock(&cell.inner);
            let Some(entry) = inner.as_mut() else {
                return Reply::EMPTY;
            };
            if entry.message.len() - entry.offset > limit {
                return Reply::Static(b"[5]");
            }
            inner.take().expect("entry checked present above")
        };
        self.shared.results.remove(id);
        Reply::Owned(if taken.offset == 0 {
            taken.message
        } else {
            taken.message[taken.offset..].to_vec()
        })
    }

    fn get_multi(&self, id: u64, limit: usize) -> Reply {
        let cell = match self.shared.results.lookup(id) {
            Lookup::Ready(cell) => cell,
            Lookup::Pending => return PENDING_REPLY,
            Lookup::Unknown => return Reply::EMPTY,
        };
        let mut inner = crate::lock(&cell.inner);
        let Some(entry) = inner.as_mut() else {
            return Reply::EMPTY;
        };
        if entry.offset >= entry.message.len() {
            *inner = None;
            drop(inner);
            self.shared.results.remove(id);
            return Reply::EMPTY;
        }
        let end = chunk_end(&entry.message, entry.offset, limit);
        let chunk = entry.message[entry.offset..end].to_vec();
        entry.offset = end;
        if entry.offset >= entry.message.len() {
            *inner = None;
            drop(inner);
            self.shared.results.remove(id);
        }
        Reply::Owned(chunk)
    }

    // ------------------------------------------------------------------
    // Protocol calls
    // ------------------------------------------------------------------

    fn find_protocol(&self, name: &[u8]) -> Option<Arc<dyn Protocol>> {
        // Borrowed lookup on the valid-UTF-8 fast path (protocol names are
        // ASCII); lossy key only for invalid bytes, as before.
        if let Ok(key) = std::str::from_utf8(name) {
            return crate::read(&self.shared.protocols).get(key).cloned();
        }
        let key = String::from_utf8_lossy(name).into_owned();
        crate::read(&self.shared.protocols).get(&key).cloned()
    }

    /// Split `0:<proto>:<data>` / `1:` / `2:` at the second colon (index ≥ 2).
    /// Returns (protocol_name, data). Invalid when the colon is missing or
    /// is the last byte.
    fn split_protocol(input: &[u8]) -> Option<(&[u8], &[u8])> {
        let pos = input
            .iter()
            .enumerate()
            .skip(2)
            .find(|(_, b)| **b == b':')
            .map(|(i, _)| i)?;
        if pos == input.len() - 1 {
            return None;
        }
        Some((&input[2..pos], &input[pos + 1..]))
    }

    fn sync_call(&self, input: &[u8], limit: usize) -> Vec<u8> {
        let Some((name, data)) = Self::split_protocol(input) else {
            self.logger().info(&format!(
                "extDB3: Invalid Format: {}",
                String::from_utf8_lossy(input)
            ));
            return b"[0,\"Error Invalid Format\"]".to_vec();
        };
        let Some(protocol) = self.find_protocol(name) else {
            return b"[0,\"Error Unknown Protocol\"]".to_vec();
        };
        let result = call_catching(&protocol, data, false);
        if result.len() <= limit {
            result
        } else {
            let id = self.save_result(result);
            Reply::Handle(id).into_vec()
        }
    }

    fn oneway_call(&self, input: &[u8]) {
        let Some((name, data)) = Self::split_protocol(input) else {
            self.logger().info(&format!(
                "extDB3: Invalid Format: {}",
                String::from_utf8_lossy(input)
            ));
            return;
        };
        // Unknown protocol: silently dropped, exactly as before (the
        // worker-side lookup failure produced an error string that the
        // one-way path discarded).
        let Some(protocol) = self.find_protocol(name) else {
            return;
        };
        self.queue(Job {
            protocol,
            data: data.to_vec(),
            cell: None,
        });
    }

    fn async_save_call(&self, input: &[u8]) -> Reply {
        let Some((name, data)) = Self::split_protocol(input) else {
            self.logger().info(&format!(
                "extDB3: Error Invalid Format: {}",
                String::from_utf8_lossy(input)
            ));
            return Reply::Static(b"[0,\"Error Invalid Format\"]");
        };
        let Some(protocol) = self.find_protocol(name) else {
            self.logger().info(&format!(
                "extDB3: Error Unknown Protocol: {} Input String: {}",
                String::from_utf8_lossy(name),
                String::from_utf8_lossy(input)
            ));
            return Reply::Static(b"[0,\"Error Unknown Protocol\"]");
        };
        let id = self.shared.counter.fetch_add(1, Ordering::Relaxed);
        let cell = ResultCell::pending();
        self.shared.results.insert(id, cell.clone());
        self.queue(Job {
            protocol,
            data: data.to_vec(),
            cell: Some(cell),
        });
        Reply::Handle(id)
    }

    // ------------------------------------------------------------------
    // Setup: databases & protocols (9: commands, unlocked thread)
    // ------------------------------------------------------------------

    fn connect_database(&self, conf_section: &str, database_id: &str) -> Vec<u8> {
        if crate::read(&self.shared.pools).contains_key(database_id) {
            self.logger()
                .info("extDB3: Already Connected to a Database");
            return b"[0,\"Already Connected to Database\"]".to_vec();
        }
        let get = |key: &str| self.config.get(conf_section, key).map(|s| s.to_string());
        let port = self.config.get_i64(conf_section, "Port");
        let (ip, username, password, database, port) = match (
            get("IP"),
            port,
            get("Username"),
            get("Password"),
            get("Database"),
        ) {
            (Some(ip), Some(port), Some(username), Some(password), Some(database))
                if (0..=65535).contains(&port) =>
            {
                (ip, username, password, database, port as u16)
            }
            _ => {
                self.logger()
                    .info(&format!("extDB3: Config Error: {conf_section}"));
                return b"[0,\"Database Config Error\"]".to_vec();
            }
        };
        let cfg = DbConfig {
            ip,
            port,
            username,
            password,
            database,
        };
        let pool = Arc::new(DatabasePool::new(
            cfg,
            self.info.max_threads,
            self.shared.stmt_cache_size.clone(),
        ));
        match pool.probe() {
            Ok(()) => {
                crate::write(&self.shared.pools).insert(database_id.to_string(), pool);
                b"[1]".to_vec()
            }
            Err(e) => {
                self.logger().info(&format!(
                    "extDB3: MariaDBConnectorException: {conf_section}: {e}"
                ));
                b"[0,\"Database Connection Error\"]".to_vec()
            }
        }
    }

    fn add_protocol(
        &self,
        database_id: Option<&str>,
        protocol: &str,
        protocol_name: &str,
        init_data: &str,
    ) -> Vec<u8> {
        {
            let protocols = crate::read(&self.shared.protocols);
            if protocols.contains_key(protocol_name) {
                self.logger().info(&format!(
                    "extDB3: Error Protocol Name Already Taken: {protocol_name}"
                ));
                return b"[0,\"Error Protocol Name Already Taken\"]".to_vec();
            }
        }
        let built: Result<Arc<dyn Protocol>, AddProtoError> = match database_id {
            None => {
                if protocol.eq_ignore_ascii_case("LOG") {
                    match self.make_log_protocol(init_data) {
                        Some(p) => Ok(p),
                        None => Err(AddProtoError::Failed),
                    }
                } else {
                    Err(AddProtoError::Unknown)
                }
            }
            Some(db_id) => {
                let pool = crate::read(&self.shared.pools).get(db_id).cloned();
                let Some(pool) = pool else {
                    // Original init() fails when the database is unknown.
                    self.logger().info(&format!(
                        "extDB3: {protocol}: No Database Connection: {db_id}"
                    ));
                    return b"[0,\"Failed to Load Protocol\"]".to_vec();
                };
                if protocol.eq_ignore_ascii_case("SQL") {
                    Ok(Arc::new(
                        SqlProtocol::new(pool, self.shared.logger.clone(), init_data)
                            .with_slow_log(self.shared.slow_log.clone()),
                    ))
                } else if protocol.eq_ignore_ascii_case("SQL_CUSTOM") {
                    match self.make_sql_custom(pool, init_data) {
                        Some(p) => Ok(p),
                        None => Err(AddProtoError::Failed),
                    }
                } else {
                    Err(AddProtoError::Unknown)
                }
            }
        };
        match built {
            Ok(p) => {
                crate::write(&self.shared.protocols).insert(protocol_name.to_string(), p);
                b"[1]".to_vec()
            }
            Err(AddProtoError::Unknown) => {
                self.logger().info(&format!(
                    "extDB3: Failed to Load Unknown Protocol: {protocol}"
                ));
                b"[0,\"Error Unknown Protocol\"]".to_vec()
            }
            Err(AddProtoError::Failed) => {
                self.logger()
                    .info(&format!("extDB3: Failed to Load Protocol: {protocol}"));
                b"[0,\"Failed to Load Protocol\"]".to_vec()
            }
        }
    }

    fn make_log_protocol(&self, init_data: &str) -> Option<Arc<dyn Protocol>> {
        if init_data.is_empty() {
            return Some(Arc::new(LogProtocol::new(self.shared.logger.clone())));
        }
        // Custom filename must sit directly inside the log dir
        // (reject separators / `..` — path traversal hardening).
        if init_data.contains('/') || init_data.contains('\\') || init_data.contains("..") {
            self.logger()
                .info(&format!("extDB3: LOG: rejected filename: {init_data}"));
            return None;
        }
        let path = self.shared.log_dir.join(init_data);
        let logger = Arc::new(Logger::new(&path, self.info.logger_flush));
        Some(Arc::new(LogProtocol::new(logger)))
    }

    fn make_sql_custom(
        &self,
        pool: Arc<DatabasePool>,
        init_data: &str,
    ) -> Option<Arc<dyn Protocol>> {
        if init_data.is_empty() {
            self.logger()
                .info("extDB3: SQL_CUSTOM: Missing Config Parameter");
            return None;
        }
        // The init path must stay inside sql_custom/: reject absolute and
        // parent-escaping paths (Rust `join` with an absolute path would
        // otherwise discard `dir` — the C++ concatenation could not).
        // Plain relative subpaths (e.g. `sub/custom.ini`) remain allowed.
        let rel = Path::new(init_data);
        let escapes = rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    Component::RootDir | Component::Prefix(_) | Component::ParentDir
                )
            });
        if escapes {
            self.logger().info(&format!(
                "extDB3: SQL_CUSTOM: rejected filename: {init_data}"
            ));
            return None;
        }
        let dir = self.shared.base_path.join("sql_custom");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(rel);
        if !path.is_file() {
            self.logger().info(&format!(
                "extDB3: SQL_CUSTOM: {} doesn't exist",
                path.display()
            ));
            return None;
        }
        let loaded = match sql_custom::load_from_path(&path) {
            Ok(loaded) => loaded,
            Err(reasons) => {
                for reason in reasons {
                    self.logger()
                        .info(&format!("extDB3: SQL_CUSTOM Config Error: {reason}"));
                }
                return None;
            }
        };
        {
            let total = self
                .shared
                .custom_stmt_total
                .fetch_add(loaded.prepared_count, Ordering::Relaxed)
                + loaded.prepared_count;
            self.shared
                .stmt_cache_size
                .store(total.max(64), Ordering::Relaxed);
        }
        Some(Arc::new(
            SqlCustomProtocol::new(pool, self.shared.logger.clone(), loaded)
                .with_slow_log(self.shared.slow_log.clone()),
        ))
    }

    // ------------------------------------------------------------------
    // 9: system commands
    // ------------------------------------------------------------------

    fn system_call(&self, input: &[u8], limit: usize) -> Vec<u8> {
        // Stack token list: at most six tokens are ever inspected, but the
        // full count is preserved so >6-token inputs still take the
        // invalid-format path exactly as before.
        let mut items: [&[u8]; 6] = [&[]; 6];
        let mut token_count = 0usize;
        for token in input.split(|b| *b == b':') {
            if token_count < 6 {
                items[token_count] = token;
            }
            token_count += 1;
        }
        let eq = |i: usize, s: &[u8]| items.get(i).map(|t| *t == s).unwrap_or(false);
        let locked = crate::lock(&self.lock).locked;
        let invalid = |ext: &Ext| -> Vec<u8> {
            ext.logger().info(&format!(
                "extDB3: Error Invalid Format: {}",
                String::from_utf8_lossy(input)
            ));
            b"[0,\"Error Invalid Format\"]".to_vec()
        };

        // Always allowed (locked or not).
        if eq(1, b"VERSION") && token_count == 2 {
            return EXTDB_VERSION.as_bytes().to_vec();
        }
        if eq(1, b"LOCK_STATUS") && token_count == 2 {
            return if locked {
                b"[1]".to_vec()
            } else {
                b"[0]".to_vec()
            };
        }
        if eq(1, b"LOCAL_TIME") && token_count == 2 {
            return timeutil::local_time(None);
        }
        if eq(1, b"UTC_TIME") && token_count == 2 {
            return timeutil::utc_time(None);
        }
        if eq(1, b"LOCAL_TIME") && token_count == 3 {
            return timeutil::local_time(Some(items[2]));
        }
        if eq(1, b"UTC_TIME") && token_count == 3 {
            return timeutil::utc_time(Some(items[2]));
        }
        if token_count == 3 && eq(1, b"UPTIME") {
            return timeutil::uptime(self.uptime_start, items[2]);
        }
        // Deliberate fix: UPTIME2 also accepted unlocked (original: locked only).
        if token_count == 3 && eq(1, b"UPTIME2") {
            return timeutil::uptime2(self.uptime_start, items[2]);
        }
        if token_count == 4 && eq(1, b"DATEADD") {
            return timeutil::dateadd(items[2], items[3]);
        }

        if locked {
            if eq(1, b"UNLOCK") && token_count == 2 {
                return b"[0]".to_vec();
            }
            if eq(1, b"UNLOCK") && token_count == 3 {
                let code = String::from_utf8_lossy(items[2]).into_owned();
                let unlocked = {
                    let mut lock = crate::lock(&self.lock);
                    if !lock.code.is_empty() && lock.code == code {
                        lock.code.clear();
                        lock.locked = false;
                        true
                    } else {
                        false
                    }
                };
                if unlocked {
                    self.logger().info("extDB3: UnLocked");
                    return b"[1]".to_vec();
                }
                return b"[0]".to_vec();
            }
            return invalid(self);
        }

        // Unlocked-only commands.
        match token_count {
            2 => {
                if eq(1, b"LOCK") {
                    {
                        let mut lock = crate::lock(&self.lock);
                        lock.locked = true;
                        lock.code.clear();
                    }
                    self.logger().info("extDB3: Locked");
                    b"[1]".to_vec()
                } else if eq(1, b"UNLOCK") {
                    b"[1]".to_vec()
                } else if eq(1, b"RESET") {
                    if self.info.allow_reset {
                        self.reset();
                        b"[1]".to_vec()
                    } else {
                        b"[0]".to_vec()
                    }
                } else if eq(1, b"OUTPUTSIZE") {
                    self.logger().info(&format!("extDB3: Output Size: {limit}"));
                    limit.to_string().into_bytes()
                } else {
                    invalid(self)
                }
            }
            3 => {
                if eq(1, b"ADD_DATABASE") {
                    let section = String::from_utf8_lossy(items[2]).into_owned();
                    let id = section.clone();
                    self.connect_database(&section, &id)
                } else if eq(1, b"LOCK") {
                    let code = String::from_utf8_lossy(items[2]).into_owned();
                    {
                        let mut lock = crate::lock(&self.lock);
                        lock.locked = true;
                        lock.code = code;
                    }
                    self.logger().info("extDB3: Locked");
                    b"[1]".to_vec()
                } else {
                    invalid(self)
                }
            }
            4 => {
                if eq(1, b"ADD_DATABASE") {
                    let section = String::from_utf8_lossy(items[2]).into_owned();
                    let id = String::from_utf8_lossy(items[3]).into_owned();
                    self.connect_database(&section, &id)
                } else if eq(1, b"ADD_PROTOCOL") {
                    let proto = String::from_utf8_lossy(items[2]).into_owned();
                    let name = String::from_utf8_lossy(items[3]).into_owned();
                    self.add_protocol(None, &proto, &name, "")
                } else {
                    invalid(self)
                }
            }
            5 => {
                if eq(1, b"ADD_PROTOCOL") {
                    let proto = String::from_utf8_lossy(items[2]).into_owned();
                    let name = String::from_utf8_lossy(items[3]).into_owned();
                    let init = String::from_utf8_lossy(items[4]).into_owned();
                    self.add_protocol(None, &proto, &name, &init)
                } else if eq(1, b"ADD_DATABASE_PROTOCOL") {
                    let db = String::from_utf8_lossy(items[2]).into_owned();
                    let proto = String::from_utf8_lossy(items[3]).into_owned();
                    let name = String::from_utf8_lossy(items[4]).into_owned();
                    self.add_protocol(Some(&db), &proto, &name, "")
                } else {
                    invalid(self)
                }
            }
            6 => {
                if eq(1, b"ADD_DATABASE_PROTOCOL") {
                    let db = String::from_utf8_lossy(items[2]).into_owned();
                    let proto = String::from_utf8_lossy(items[3]).into_owned();
                    let name = String::from_utf8_lossy(items[4]).into_owned();
                    let init = String::from_utf8_lossy(items[5]).into_owned();
                    self.add_protocol(Some(&db), &proto, &name, &init)
                } else {
                    invalid(self)
                }
            }
            _ => invalid(self),
        }
    }

    // ------------------------------------------------------------------
    // Entry point
    // ------------------------------------------------------------------

    /// Dispatch one wire input. `limit` is the effective payload capacity
    /// (`outputSize - 1`, as the original decremented once in `main.cpp`).
    pub fn call(&self, input: &[u8], limit: usize) -> Vec<u8> {
        self.reply(input, limit).into_vec()
    }

    /// [`Self::call`] without an allocation for constant replies: scripts
    /// ask for a pending result many times before it is there.
    pub fn reply(&self, input: &[u8], limit: usize) -> Reply {
        match input {
            [b'4', _, id @ ..] if !id.is_empty() => self.get_single(parse_id(id), limit),
            [b'5', _, id @ ..] if !id.is_empty() => self.get_multi(parse_id(id), limit),
            [b'2', _, _, ..] => self.async_save_call(input),
            _ => Reply::Owned(self.dispatch(input, limit)),
        }
    }

    fn dispatch(&self, input: &[u8], limit: usize) -> Vec<u8> {
        if input.len() <= 2 {
            self.logger().info(&format!(
                "extDB3: Invalid Message: {}",
                String::from_utf8_lossy(input)
            ));
            return b"[0,\"Error Invalid Message\"]".to_vec();
        }
        match input[0] {
            b'1' => {
                self.oneway_call(input);
                Vec::new()
            }
            b'0' => self.sync_call(input, limit),
            b'9' => self.system_call(input, limit),
            _ => {
                self.logger().info(&format!(
                    "extDB3: Error Invalid Message: {}",
                    String::from_utf8_lossy(input)
                ));
                b"[0,\"Error Invalid Message\"]".to_vec()
            }
        }
    }
}

enum AddProtoError {
    Unknown,
    Failed,
}

/// Pin the calling thread to `cpu` when assigned (best-effort; one log
/// line on refusal, then the thread runs on default placement).
fn pin_self(cpu: Option<usize>, logger: &Logger, role: &str) {
    if let Some(cpu) = cpu {
        if !crate::affinity::pin_current(cpu) {
            logger.info(&format!(
                "extDB3: Failed to pin {role} thread to CPU {cpu}; continuing unpinned"
            ));
        }
    }
}

fn worker_loop(queue: &JobQueue, logger: &Logger, cpu: Option<usize>) {
    pin_self(cpu, logger, "worker");
    // Ends when the queue is closed and drained (shutdown / RESET).
    while let Some(job) = queue.pop() {
        let result = call_catching(&job.protocol, &job.data, true);
        if let Some(cell) = &job.cell {
            cell.complete(result);
        }
    }
}

/// Panic net: a panicking protocol call becomes the extDB3Exception error
/// string, never unwinds into a worker death or the Arma thread.
fn call_catching(protocol: &Arc<dyn Protocol>, data: &[u8], async_: bool) -> Vec<u8> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| protocol.call(data, async_))) {
        Ok(bytes) => bytes,
        Err(_) => b"[0,\"Error extDB3Exception Exception\"]".to_vec(),
    }
}

/// `strtoul(..., base 0)` semantics, subset: leading whitespace/sign,
/// `0x` hex, leading-`0` octal, else decimal prefix. No digits → 0.
fn parse_id(bytes: &[u8]) -> u64 {
    let mut i = 0usize;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C) {
        i += 1;
    }
    let mut neg = false;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        neg = bytes[i] == b'-';
        i += 1;
    }
    let (radix, digits): (u64, &[u8]) = if i + 1 < bytes.len()
        && bytes[i] == b'0'
        && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
    {
        (16, &bytes[i + 2..])
    } else if i < bytes.len() && bytes[i] == b'0' && bytes.len() > i + 1 {
        (8, &bytes[i..])
    } else {
        (10, &bytes[i..])
    };
    let mut value: u64 = 0;
    let mut any = false;
    for &b in digits {
        let d = match (b as char).to_digit(radix as u32) {
            Some(d) => d as u64,
            None => break,
        };
        any = true;
        value = value.wrapping_mul(radix).wrapping_add(d);
    }
    if !any {
        return 0;
    }
    if neg {
        value.wrapping_neg()
    } else {
        value
    }
}

/// End index for a multi-part chunk: `start + limit`, backed off to a
/// UTF-8 char boundary (deliberate fix: original byte-split could halve
/// a character). Guarantees progress of at least one byte.
fn chunk_end(bytes: &[u8], start: usize, limit: usize) -> usize {
    let mut end = (start + limit).min(bytes.len());
    while end > start && end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    if end == start {
        end = start + 1;
    }
    end
}

/// Opt-in slow-query logging (`Log.Slow Query Log`, default off). Strict
/// like the thread count: a present-but-unparsable value is logged and
/// treated as off, rather than silently picking a side.
fn resolve_slow_query_log(ini: &IniFile, logger: &Logger) -> bool {
    match ini.get_bool_strict("Log", "Slow Query Log", false) {
        Ok(v) => v,
        Err(e) => {
            logger.info(&format!("extDB3: {e}; disabling Slow Query Log"));
            false
        }
    }
}

/// `Main.Shutdown Timeout` in seconds: 30 without it, 0 = do not wait.
fn resolve_shutdown_timeout(ini: &IniFile, logger: &Logger) -> Duration {
    const DEFAULT: u64 = 30;
    let seconds = match ini.get("Main", "Shutdown Timeout") {
        None => DEFAULT,
        Some(v) => v.trim().parse::<u64>().map_or_else(
            |_| {
                logger.info(&format!(
                    "extDB3: Invalid Main.Shutdown Timeout value {v:?}, using {DEFAULT}"
                ));
                DEFAULT
            },
            |n| n.min(600),
        ),
    };
    Duration::from_secs(seconds)
}

fn resolve_threads(ini: &IniFile, logger: &Logger) -> usize {
    // Logical CPUs available to this process (affinity mask / cgroup
    // quota), NOT physical cores: SMT siblings count separately, so a
    // 9800X3D (8 cores / 16 threads) reports 16 here.
    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let raw = ini
        .get("Main", "Threads")
        .or_else(|| ini.get("Main", "Thread"));
    match raw {
        Some(v) => match v.trim().parse::<i64>() {
            Ok(n) if n > 0 => {
                let n = n as usize;
                if n > MAX_MANUAL_THREADS {
                    logger.info(&format!(
                        "extDB3: Sanity Check, Setting up {MAX_MANUAL_THREADS} Worker Threads (config settings {n})"
                    ));
                    MAX_MANUAL_THREADS
                } else {
                    n
                }
            }
            Ok(_) => auto_threads(logical_cpus),
            Err(_) => {
                logger.info(&format!(
                    "extDB3: Invalid Main.Threads value {v:?}, auto-detecting"
                ));
                auto_threads(logical_cpus)
            }
        },
        None => auto_threads(logical_cpus),
    }
}

fn auto_threads(logical_cpus: usize) -> usize {
    // One worker per logical CPU (min 2). Workers are mostly blocked on
    // the MySQL socket, so this already allows a full set of in-flight
    // queries; the previous 2×logical default (32 on a 16-thread host)
    // measured no faster than 1×logical on the bench host (README perf
    // notes, round 1: 16 vs 32 workers) while doubling the per-database
    // pooled-connection cap. Oversubscription is still available via an
    // explicit Thread/Threads value.
    logical_cpus.max(2)
}

fn make_main_logger(base_path: &Path, flush: Option<bool>) -> (Arc<Logger>, PathBuf) {
    let now = chrono::Local::now();
    use chrono::Datelike;
    use chrono::Timelike;
    let log_dir = base_path
        .join("logs")
        .join(now.year().to_string())
        .join(now.month().to_string())
        .join(now.day().to_string());
    let file_base = log_dir.join(format!("{}-{}-{}", now.hour(), now.minute(), now.second()));
    let flush = flush.unwrap_or(true);
    (Arc::new(Logger::new(&file_base, flush)), log_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("extdb3rs-ext-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_ext(tag: &str, extra_main: &str) -> Ext {
        let base = temp_base(tag);
        let ini_text = format!(
            "[Main]\nVersion = 1\n{extra_main}\n[Log]\nFlush = true\n[Database]\nIP = 127.0.0.1\nPort = 1\nUsername = u\nPassword = p\nDatabase = d\n"
        );
        let ini = IniFile::parse(&ini_text).unwrap();
        Ext::from_parts(ini, base, None)
    }

    /// Takes its time and counts.
    struct SlowProtocol(AtomicUsize, Duration);
    impl Protocol for SlowProtocol {
        fn call(&self, _input: &[u8], _async_: bool) -> Vec<u8> {
            std::thread::sleep(self.1);
            self.0.fetch_add(1, Ordering::SeqCst);
            b"[1]".to_vec()
        }
    }

    fn ext_with_slow(tag: &str, extra_main: &str, each: Duration) -> (Ext, Arc<SlowProtocol>) {
        let ext = make_ext(tag, extra_main);
        let slow = Arc::new(SlowProtocol(AtomicUsize::new(0), each));
        crate::write(&ext.shared.protocols).insert("slow".into(), slow.clone());
        (ext, slow)
    }

    fn log_of(ext: &Ext) -> String {
        std::fs::read_to_string(ext.logger().path()).unwrap()
    }

    #[test]
    fn unload_runs_what_is_queued() {
        let (ext, slow) = ext_with_slow("unload", "Threads = 4", Duration::from_millis(1));
        for _ in 0..400 {
            ext.call(b"1:slow:x", 100);
        }
        ext.unload();
        assert_eq!(slow.0.load(Ordering::SeqCst), 400);
        // Workers and reaper are out of the way, none returned.
        assert_eq!(ext.ending.parked.load(Ordering::SeqCst), 5);
        let log = log_of(&ext);
        assert!(log.contains("queries are still open"), "{log}");
        assert!(log.contains("Open queries finished in"), "{log}");
        // A late call does no harm.
        ext.call(b"1:slow:x", 100);
        assert_eq!(slow.0.load(Ordering::SeqCst), 400);
    }

    #[test]
    fn unload_is_quick_and_quiet_without_work() {
        let (ext, _) = ext_with_slow("unload-idle", "Threads = 4", Duration::ZERO);
        std::thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        ext.unload();
        assert!(start.elapsed() < Duration::from_millis(500));
        let log = log_of(&ext);
        assert!(!log.contains("queries"), "{log}");
    }

    #[test]
    fn unload_ends_at_the_time_limit() {
        let main = "Threads = 2\nShutdown Timeout = 1";
        let (ext, slow) = ext_with_slow("unload-limit", main, Duration::from_millis(400));
        for _ in 0..50 {
            ext.call(b"1:slow:x", 100);
        }
        let start = Instant::now();
        ext.unload();
        assert!(start.elapsed() < Duration::from_millis(2500));
        let ran = slow.0.load(Ordering::SeqCst);
        assert!((4..=8).contains(&ran), "{ran}");
        let log = log_of(&ext);
        let lost = format!(
            "WARNING: {} queries were not run and 0 were still",
            50 - ran
        );
        assert!(log.contains(&lost), "{log}");
    }

    #[test]
    fn shutdown_timeout_values() {
        let seconds = |main: &str| make_ext("limit", main).shutdown_timeout.as_secs();
        assert_eq!(seconds(""), 30);
        assert_eq!(seconds("Shutdown Timeout = 0"), 0);
        assert_eq!(seconds("Shutdown Timeout = 90"), 90);
        assert_eq!(seconds("Shutdown Timeout = 99999"), 600);
        assert_eq!(seconds("Shutdown Timeout = soon"), 30);
    }

    struct EchoProtocol;
    impl Protocol for EchoProtocol {
        fn call(&self, input: &[u8], _async_: bool) -> Vec<u8> {
            let mut out = b"[1,[".to_vec();
            out.extend_from_slice(input);
            out.extend_from_slice(b"]]");
            out
        }
    }

    #[test]
    fn queue_drains_in_order_before_closing() {
        let queue = JobQueue::new();
        for id in 0..32 {
            assert!(queue.push(Job {
                protocol: Arc::new(EchoProtocol),
                data: vec![id],
                cell: None,
            }));
        }
        queue.close();
        let received: Vec<u8> = std::iter::from_fn(|| queue.pop())
            .map(|job| job.data[0])
            .collect();
        assert_eq!(received, (0..32).collect::<Vec<u8>>());
    }

    #[test]
    fn no_wakeup_is_lost_between_busy_and_sleeping_workers() {
        struct Count(AtomicUsize);
        impl Protocol for Count {
            fn call(&self, _input: &[u8], _async_: bool) -> Vec<u8> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Vec::new()
            }
        }
        let queue = JobQueue::new();
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let queue = queue.clone();
                std::thread::spawn(move || {
                    while let Some(job) = queue.pop() {
                        job.protocol.call(&job.data, true);
                    }
                })
            })
            .collect();
        let mut pushed = 0;
        // Bursts of 1 to 8 jobs; each must finish without a further push,
        // whatever mix of busy, waking and sleeping workers it meets.
        for burst in 0..2000usize {
            for _ in 0..=burst % 8 {
                let protocol: Arc<dyn Protocol> = count.clone();
                assert!(queue.push(Job {
                    protocol,
                    data: Vec::new(),
                    cell: None,
                }));
                pushed += 1;
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while count.0.load(Ordering::SeqCst) < pushed {
                assert!(Instant::now() < deadline, "burst {burst} got stuck");
                std::thread::yield_now();
            }
        }
        queue.close();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(crate::lock(&queue.state).sleeping, 0);
    }

    /// Blocks until the test releases it (or gives up after 10 s).
    struct GateProtocol(Mutex<std::sync::mpsc::Receiver<()>>);
    impl Protocol for GateProtocol {
        fn call(&self, _input: &[u8], _async_: bool) -> Vec<u8> {
            let _ = crate::lock(&self.0).recv_timeout(Duration::from_secs(10));
            b"[1]".to_vec()
        }
    }

    #[test]
    fn slow_job_does_not_hold_back_queued_ones() {
        let ext = make_ext("slowjob", "Threads = 2\n");
        register_echo(&ext, "ECHO");
        let register_gate = |name: &str| {
            let (open, gate) = std::sync::mpsc::channel();
            crate::write(&ext.shared.protocols)
                .insert(name.to_string(), Arc::new(GateProtocol(Mutex::new(gate))));
            open
        };
        let (gate_a, gate_b) = (register_gate("A"), register_gate("B"));
        // Occupy both workers, then queue one more slow job and fast ones
        // behind it.
        ext.call(b"1:A:x", 100);
        ext.call(b"1:A:x", 100);
        ext.call(b"1:B:x", 100);
        let ids: Vec<Vec<u8>> = (0..40).map(|_| ext.call(b"2:ECHO:x", 100)).collect();
        gate_a.send(()).unwrap();
        gate_a.send(()).unwrap();
        // B still blocks one worker; the other one must finish every fast job.
        let deadline = Instant::now() + Duration::from_secs(5);
        for handle in &ids {
            let id = String::from_utf8_lossy(&handle[4..handle.len() - 2]).into_owned();
            loop {
                let reply = ext.call(format!("4:{id}").as_bytes(), 100);
                if reply == b"[1,[x]]" {
                    break;
                }
                assert_eq!(reply, b"[3]");
                assert!(Instant::now() < deadline, "job {id} stuck behind B");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        gate_b.send(()).unwrap();
        ext.stop();
    }

    fn register_echo(ext: &Ext, name: &str) {
        ext.shared
            .protocols
            .write()
            .unwrap()
            .insert(name.to_string(), Arc::new(EchoProtocol));
    }

    #[test]
    fn invalid_messages() {
        let ext = make_ext("invalid", "");
        assert_eq!(ext.call(b"", 100), b"[0,\"Error Invalid Message\"]");
        assert_eq!(ext.call(b"9:", 100), b"[0,\"Error Invalid Message\"]");
        assert_eq!(ext.call(b"5", 100), b"[0,\"Error Invalid Message\"]");
        assert_eq!(ext.call(b"3:abc", 100), b"[0,\"Error Invalid Message\"]");
        ext.stop();
    }

    #[test]
    fn version_and_system_basics() {
        let ext = make_ext("version", "");
        assert_eq!(ext.call(b"9:VERSION", 100), EXTDB_VERSION.as_bytes());
        assert_eq!(ext.call(b"9:LOCK_STATUS", 100), b"[0]");
        assert_eq!(ext.call(b"9:OUTPUTSIZE", 8191), b"8191");
        assert_eq!(
            ext.call(b"9:RESET", 100),
            b"[0]",
            "Allow Reset defaults false"
        );
        assert_eq!(ext.call(b"9:UPTIME:SECONDS", 100), b"0");
        assert_eq!(
            ext.call(b"9:UPTIME2:SECONDS", 100),
            b"[1,0]",
            "UPTIME2 unlocked (fix)"
        );
        assert_eq!(
            ext.call(b"9:UPTIME:DAYS", 100),
            b"[0,\"Error Invalid Format\"]"
        );
        assert_eq!(ext.call(b"9:NOPE", 100), b"[0,\"Error Invalid Format\"]");
        ext.stop();
    }

    #[test]
    fn lock_machine() {
        let ext = make_ext("lock", "");
        assert_eq!(ext.call(b"9:LOCK:secret", 100), b"[1]");
        assert_eq!(ext.call(b"9:LOCK_STATUS", 100), b"[1]");
        assert_eq!(ext.call(b"9:VERSION", 100), EXTDB_VERSION.as_bytes());
        // Locked: setup commands rejected.
        assert_eq!(
            ext.call(b"9:ADD_DATABASE:Database", 100),
            b"[0,\"Error Invalid Format\"]"
        );
        assert_eq!(ext.call(b"9:RESET", 100), b"[0,\"Error Invalid Format\"]");
        // Wrong code stays locked.
        assert_eq!(ext.call(b"9:UNLOCK:wrong", 100), b"[0]");
        assert_eq!(ext.call(b"9:LOCK_STATUS", 100), b"[1]");
        // Bare UNLOCK while locked -> [0]
        assert_eq!(ext.call(b"9:UNLOCK", 100), b"[0]");
        // Right code unlocks.
        assert_eq!(ext.call(b"9:UNLOCK:secret", 100), b"[1]");
        assert_eq!(ext.call(b"9:LOCK_STATUS", 100), b"[0]");
        // Unlocked UNLOCK no-op -> [1]
        assert_eq!(ext.call(b"9:UNLOCK", 100), b"[1]");
        ext.stop();
    }

    #[test]
    fn lock_without_code_cannot_unlock_with_code() {
        let ext = make_ext("locknocode", "");
        assert_eq!(ext.call(b"9:LOCK", 100), b"[1]");
        assert_eq!(ext.call(b"9:UNLOCK:anything", 100), b"[0]");
        assert_eq!(ext.call(b"9:LOCK_STATUS", 100), b"[1]");
        ext.stop();
    }

    #[test]
    fn sync_echo_and_too_big() {
        let ext = make_ext("syncecho", "");
        register_echo(&ext, "ECHO");
        assert_eq!(ext.call(b"0:ECHO:hello", 100), b"[1,[hello]]");
        // Too-big sync result -> stored, [2,"<id>"] with first id 100.
        let big = b"0:ECHO:abcdefghijklmnopqrstuvwxyz0123456789";
        let r = ext.call(big, 10);
        assert_eq!(r, b"[2,\"100\"]");
        // Mode 4 too big -> [5]; mode 5 chunks reassemble.
        assert_eq!(ext.call(b"4:100", 10), b"[5]");
        let mut joined = Vec::new();
        for _ in 0..20 {
            let chunk = ext.call(b"5:100", 10);
            joined.extend_from_slice(&chunk);
            if chunk.is_empty() {
                break;
            }
        }
        assert_eq!(joined, b"[1,[abcdefghijklmnopqrstuvwxyz0123456789]]");
        // Unknown id -> ""
        assert_eq!(ext.call(b"4:999", 10), b"");
        assert_eq!(ext.call(b"5:999", 10), b"");
        ext.stop();
    }

    #[test]
    fn unknown_protocol_paths() {
        let ext = make_ext("unknownproto", "");
        assert_eq!(
            ext.call(b"0:NOPE:x", 100),
            b"[0,\"Error Unknown Protocol\"]"
        );
        assert_eq!(
            ext.call(b"2:NOPE:x", 100),
            b"[0,\"Error Unknown Protocol\"]"
        );
        // Bad format: no second colon / trailing colon.
        assert_eq!(ext.call(b"0:NOPE", 100), b"[0,\"Error Invalid Format\"]");
        assert_eq!(ext.call(b"2:NOPE:", 100), b"[0,\"Error Invalid Format\"]");
        // Mode-2 unknown protocol must not consume an ID.
        register_echo(&ext, "ECHO");
        assert_eq!(ext.call(b"2:ECHO:x", 100), b"[2,\"100\"]");
        ext.stop();
    }

    #[test]
    fn async_save_and_poll() {
        let ext = make_ext("asyncsave", "");
        register_echo(&ext, "ECHO");
        assert_eq!(ext.call(b"2:ECHO:ping", 100), b"[2,\"100\"]");
        // Poll until ready (may still be [3] briefly).
        let mut out = Vec::new();
        for _ in 0..200 {
            out = ext.call(b"4:100", 100);
            if out != b"[3]" {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(out, b"[1,[ping]]");
        // Consumed: next get -> ""
        assert_eq!(ext.call(b"4:100", 100), b"");
        ext.stop();
    }

    #[test]
    fn async_oneway_discards_result() {
        let ext = make_ext("oneway", "");
        register_echo(&ext, "ECHO");
        assert_eq!(ext.call(b"1:ECHO:x", 100), b"");
        ext.stop();
    }

    #[test]
    fn add_log_protocol_flow() {
        let ext = make_ext("logproto", "");
        assert_eq!(ext.call(b"9:ADD_PROTOCOL:LOG:MYLOG", 100), b"[1]");
        assert_eq!(
            ext.call(b"9:ADD_PROTOCOL:LOG:MYLOG", 100),
            b"[0,\"Error Protocol Name Already Taken\"]"
        );
        assert_eq!(ext.call(b"0:MYLOG:hello log", 100), b"[1]");
        assert_eq!(
            ext.call(b"9:ADD_PROTOCOL:SQL:DBSQL", 100),
            b"[0,\"Error Unknown Protocol\"]"
        );
        assert_eq!(
            ext.call(b"9:ADD_PROTOCOL:LOG:CUSTOMLOG:../escape", 100),
            b"[0,\"Failed to Load Protocol\"]"
        );
        assert_eq!(
            ext.call(b"9:ADD_PROTOCOL:LOG:CUSTOMLOG:a/b", 100),
            b"[0,\"Failed to Load Protocol\"]"
        );
        assert_eq!(
            ext.call(b"9:ADD_PROTOCOL:LOG:CUSTOMLOG:custom.log", 100),
            b"[1]"
        );
        assert_eq!(ext.call(b"0:CUSTOMLOG:to file", 100), b"[1]");
        // The extension is always appended, as in the original.
        let file = ext.info().log_path.join("custom.log.log");
        assert!(std::fs::read_to_string(file).unwrap().contains("to file"));
        assert!(ext.logger().path().to_string_lossy().ends_with(".log"));
        ext.stop();
    }

    #[test]
    fn failures_leave_their_reason_in_the_log() {
        let ext = make_ext("reasons", "");
        // Nothing listens on port 1, so a hand-made pool fails to connect.
        let cfg = DbConfig {
            ip: "127.0.0.1".into(),
            port: 1,
            username: "u".into(),
            password: "secretpw".into(),
            database: "d".into(),
        };
        let pool = Arc::new(DatabasePool::new(cfg, 1, Arc::new(AtomicUsize::new(64))));
        crate::write(&ext.shared.pools).insert("DB".into(), pool);
        let dir = ext.info().base_path.join("sql_custom");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("bad.ini"),
            "[Default]\nVersion = 1\n[A]\nSQL1_1 = SELECT 1\nFoo = 1\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("ok.ini"),
            "[Default]\nVersion = 1\n[A]\nSQL1_1 = SELECT 1\n",
        )
        .unwrap();
        let add = "9:ADD_DATABASE_PROTOCOL:DB";
        for (input, reply) in [
            (format!("{add}:SQL:S"), "[1]"),
            (format!("{add}:SQL_CUSTOM:C:ok.ini"), "[1]"),
            (
                format!("{add}:SQL_CUSTOM:X:bad.ini"),
                "[0,\"Failed to Load Protocol\"]",
            ),
            (
                "0:S:SELECT 42".into(),
                "[0,\"Error MariaDBConnectorException Exception\"]",
            ),
            (
                "0:C:Nope:1".into(),
                "[0,\"Error No Custom Call Not Found\"]",
            ),
            ("0:C:A:1".into(), "[0,\"Error extDB3Exception Exception\"]"),
        ] {
            let got = ext.call(input.as_bytes(), 200);
            assert_eq!(String::from_utf8_lossy(&got), reply, "{input}");
        }
        let log = std::fs::read_to_string(ext.logger().path()).unwrap();
        for expected in [
            "SQL_CUSTOM Config Error: Section: A Unknown Setting: Foo",
            "SQL: Error MariaDBConnectorException: Input: SELECT 42",
            "Error No Custom Call Not Found: Callname Nope",
            "Number of Inputs Got 1 Expected 0",
        ] {
            assert!(log.contains(expected), "missing {expected:?} in:\n{log}");
        }
        assert!(!log.contains("secretpw"));
        ext.stop();
    }

    #[test]
    fn add_database_config_error_and_connection_error() {
        let ext = make_ext("adddb", "");
        // Section exists but server at port 1 refuses -> Connection Error.
        assert_eq!(
            ext.call(b"9:ADD_DATABASE:Database", 100),
            b"[0,\"Database Connection Error\"]"
        );
        // Missing section -> Config Error.
        assert_eq!(
            ext.call(b"9:ADD_DATABASE:Nope", 100),
            b"[0,\"Database Config Error\"]"
        );
        ext.stop();
    }

    #[test]
    fn handles_print_like_format() {
        for id in [0, 1, 9, 10, 12345, u64::MAX - 1, u64::MAX] {
            let expected = format!("[2,\"{id}\"]");
            assert_eq!(Reply::Handle(id).into_vec(), expected.as_bytes());
        }
        assert_eq!(Reply::EMPTY.into_vec(), b"");
    }

    #[test]
    fn reset_clears_protocols_keeps_state() {
        let ext = make_ext("reset", "Allow Reset = true\n");
        register_echo(&ext, "ECHO");
        assert_eq!(ext.call(b"0:ECHO:x", 100), b"[1,[x]]");
        assert_eq!(ext.call(b"9:RESET", 100), b"[1]");
        assert_eq!(
            ext.call(b"0:ECHO:x", 100),
            b"[0,\"Error Unknown Protocol\"]"
        );
        assert_eq!(ext.call(b"9:VERSION", 100), EXTDB_VERSION.as_bytes());
        ext.stop();
    }

    #[test]
    fn multi_chunk_char_boundary() {
        let ext = make_ext("chunkutf8", "");
        register_echo(&ext, "ECHO");
        // "é" is 2 bytes (0xC3 0xA9). Payload "[1,[héllo]]" with limit 5:
        // bytes: [ 1 , [ h C3 A9 l l o ] ] -> offset 5 would split é
        // ([1,[h = 5 bytes) actually ends before C3; craft limit 6:
        // [1,[h + C3 -> half of é; chunk must back off to 5.
        let r = ext.call("0:ECHO:héllo".as_bytes(), 100);
        assert_eq!(r, "[1,[héllo]]".as_bytes());
        // Store result manually for a deterministic chunk test instead.
        let id = ext.save_result("[1,[héllo]]".as_bytes().to_vec());
        let first = ext.call(format!("5:{id}").as_bytes(), 6);
        assert_eq!(
            first,
            "[1,[h".as_bytes(),
            "chunk must not split é: {:?}",
            String::from_utf8_lossy(&first)
        );
        let second = ext.call(format!("5:{id}").as_bytes(), 6);
        assert_eq!(second, "éllo]".as_bytes());
        ext.stop();
    }

    #[test]
    fn parse_id_semantics() {
        assert_eq!(parse_id(b"100"), 100);
        assert_eq!(parse_id(b" 42"), 42);
        assert_eq!(parse_id(b"42x"), 42);
        assert_eq!(parse_id(b"x42"), 0);
        assert_eq!(parse_id(b""), 0);
        assert_eq!(parse_id(b"010"), 8);
        assert_eq!(parse_id(b"0x64"), 100);
    }

    #[test]
    fn thread_resolution() {
        let ini = IniFile::parse("[Main]\nVersion = 1\n").unwrap();
        let base = temp_base("threads");
        let logger = Arc::new(Logger::new(&base.join("t.log"), true));
        let auto = resolve_threads(&ini, &logger);
        let logical = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert_eq!(
            auto,
            logical.max(2),
            "auto = 1 worker per logical CPU (min 2), got {auto}"
        );
        let ini = IniFile::parse("[Main]\nVersion = 1\nThread = 4\n").unwrap();
        assert_eq!(resolve_threads(&ini, &logger), 4);
        let ini = IniFile::parse("[Main]\nVersion = 1\nThreads = 3\nThread = 4\n").unwrap();
        assert_eq!(resolve_threads(&ini, &logger), 3, "plural wins");
        let ini = IniFile::parse("[Main]\nVersion = 1\nThreads = 999\n").unwrap();
        assert_eq!(resolve_threads(&ini, &logger), 256);
        let ini = IniFile::parse("[Main]\nVersion = 1\nThreads = banana\n").unwrap();
        assert_eq!(resolve_threads(&ini, &logger), auto);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn thread_affinity_config() {
        // Default (off, measured slower — see from_parts): unpinned.
        let ext = make_ext("affinitydefault", "");
        assert!(!ext.info().pin_threads, "pinning should be off by default");
        assert!(ext.cpus.is_empty());
        ext.stop();

        // Explicitly disabled: same.
        let ext = make_ext("affinityoff", "Thread Affinity = false\n");
        assert!(!ext.info().pin_threads);
        assert!(ext.cpus.is_empty());
        ext.stop();

        // Explicitly enabled: pinned where the platform supports it.
        let ext = make_ext("affinityon", "Thread Affinity = true\n");
        #[cfg(any(windows, target_os = "linux"))]
        assert!(ext.info().pin_threads, "pinning should be on when enabled");
        #[cfg(not(any(windows, target_os = "linux")))]
        assert!(!ext.info().pin_threads, "no affinity API on this platform");
        assert_eq!(ext.info().pin_threads, !ext.cpus.is_empty());
        ext.stop();
    }

    #[test]
    fn slow_query_log_config() {
        // Default (absent): off, no tracker.
        let ext = make_ext("slowlogdefault", "");
        assert!(!ext.info().slow_query_log);
        assert!(ext.shared.slow_log.is_none());
        ext.stop();

        // Explicitly enabled via [Log].
        let base = temp_base("slowlogon");
        let ini =
            IniFile::parse("[Main]\nVersion = 1\n[Log]\nFlush = true\nSlow Query Log = true\n")
                .unwrap();
        let ext = Ext::from_parts(ini, base, None);
        assert!(ext.info().slow_query_log);
        assert!(ext.shared.slow_log.is_some());
        ext.stop();

        // Invalid value: logged, off (never silently on).
        let base = temp_base("slowlogbad");
        let ini = IniFile::parse("[Main]\nVersion = 1\n[Log]\nSlow Query Log = banana\n").unwrap();
        let ext = Ext::from_parts(ini, base, None);
        assert!(!ext.info().slow_query_log);
        assert!(ext.shared.slow_log.is_none());
        ext.stop();
    }

    #[test]
    fn dispatcher_fuzz_no_panic_and_limit_respected() {
        // Random bytes in -> no panic; for sane limits the returned payload
        // never exceeds the limit (FFI additionally clamps tiny limits).
        let ext = make_ext("fuzz", "");
        register_echo(&ext, "ECHO");
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..3000 {
            let len = (next() % 48) as usize;
            let mut input: Vec<u8> = (0..len).map(|_| (next() % 256) as u8).collect();
            // Bias towards structured prefixes so we reach deep paths.
            if len >= 2 {
                let modes = b"012459";
                input[0] = modes[(next() % 6) as usize];
                input[1] = b':';
            }
            let limit = 64 + (next() % 512) as usize;
            let out = ext.call(&input, limit);
            assert!(
                out.len() <= limit,
                "output {} > limit {limit} for input {:?}",
                out.len(),
                String::from_utf8_lossy(&input)
            );
        }
        ext.stop();
    }

    #[test]
    fn dateadd_via_dispatcher() {
        let ext = make_ext("dateadd", "");
        assert_eq!(
            ext.call(b"9:DATEADD:[2024,1,31,23,59,59]:[1,0,0,1]", 100),
            b"[1,[2024,02,02,00,00,00]]"
        );
        ext.stop();
    }
}
