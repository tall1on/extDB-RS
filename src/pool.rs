/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Per-database connection pool over long-lived `mysql::Conn`s.
//!
//! - Retained cap = worker count. Checkout pops idle, else creates
//!   below cap (connecting outside the lock), else waits on a Condvar (worker path; progress is guaranteed because
//!   each job holds at most one connection and workers ≤ cap).
//! - Sync/setup checkout may exceed the cap by an overflow connection —
//!   the synchronous path never stalls behind async load. One of these is
//!   kept as a spare, so a sync call made while every worker is busy does
//!   not have to log in to the server on the Arma thread each time.
//! - Idle connections are handed out without a ping, which would cost a
//!   round trip, for sync calls on the Arma thread. Callers repeat a
//!   statement once when a reused connection turns out to be dead.
//! - Connections that error with conn-loss codes are discarded, never
//!   returned. A lost connection also retires every other connection opened
//!   before it (`generation`): after a server restart they are all dead,
//!   and each would otherwise fail one more statement.
//! - Prepared-statement cache lives on the `Conn`, so retaining connections
//!   retains cache hits.

use crate::db::{connect, DbConfig, DbError};
use mysql::Conn;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar};
use std::time::{Duration, Instant};

pub struct PooledConn {
    conn: Conn,
    last_used: Instant,
}

struct PoolState {
    idle: Vec<PooledConn>,
    /// Idle + checked-out non-overflow connections.
    live: usize,
    /// One idle overflow connection, not counted in `live`.
    spare: Option<PooledConn>,
    /// Bumped when a connection is lost; older ones are not reused.
    generation: u64,
    /// Checkouts blocked on `cond`; nobody needs waking while it is 0.
    waiting: usize,
}

pub struct DatabasePool {
    cfg: DbConfig,
    stmt_cache_size: Arc<AtomicUsize>,
    max_retained: usize,
    state: std::sync::Mutex<PoolState>,
    cond: Condvar,
}

/// RAII checkout. Dropping returns the connection to the pool (overflow
/// connections are closed instead; `mark_bad` connections are discarded).
pub struct Checkout {
    pool: Arc<DatabasePool>,
    conn: Option<Conn>,
    overflow: bool,
    bad: bool,
    reused: bool,
    generation: u64,
}

impl Checkout {
    pub fn conn(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("checkout conn missing")
    }

    /// Mark the connection for discard on drop (conn-loss errors, or
    /// prepared-statement state that must be reset).
    pub fn mark_bad(&mut self) {
        self.bad = true;
    }

    /// The server connection is gone: discard it, and every connection that
    /// was opened before this point with it.
    pub fn mark_lost(&mut self) {
        self.bad = true;
        self.pool.retire(self.generation);
    }

    /// False when the connection was opened for this checkout.
    pub fn is_reused(&self) -> bool {
        self.reused
    }

    pub fn is_overflow(&self) -> bool {
        self.overflow
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let reusable = !self.bad;
            self.pool
                .return_conn(conn, self.overflow, reusable, self.generation);
        }
    }
}

impl DatabasePool {
    pub fn new(
        cfg: DbConfig,
        max_retained: usize,
        stmt_cache_size: Arc<AtomicUsize>,
    ) -> DatabasePool {
        DatabasePool {
            cfg,
            stmt_cache_size,
            max_retained: max_retained.max(1),
            state: std::sync::Mutex::new(PoolState {
                idle: Vec::new(),
                live: 0,
                spare: None,
                generation: 0,
                waiting: 0,
            }),
            cond: Condvar::new(),
        }
    }

    pub fn config(&self) -> &DbConfig {
        &self.cfg
    }

    fn connect_new(&self) -> Result<Conn, DbError> {
        // Relaxed: a sizing hint read at connect time, no invariant attached.
        let size = self.stmt_cache_size.load(Ordering::Relaxed);
        connect(&self.cfg, size.max(1))
    }

    fn return_conn(&self, conn: Conn, overflow: bool, reusable: bool, generation: u64) {
        let conn = PooledConn {
            conn,
            last_used: Instant::now(),
        };
        let (unused, wake) = {
            let mut st = crate::lock(&self.state);
            let wake = !overflow && st.waiting > 0;
            let reusable = reusable && generation == st.generation;
            let unused = if reusable && !overflow {
                st.idle.push(conn);
                None
            } else if reusable && st.spare.is_none() {
                st.spare = Some(conn);
                None
            } else {
                if !overflow {
                    st.live = st.live.saturating_sub(1);
                }
                Some(conn)
            };
            (unused, wake)
        };
        if wake {
            self.cond.notify_one();
        }
        // Socket close IO happens here, after releasing the lock.
        drop(unused);
    }

    /// Stop reusing all connections of `generation` (see [`PoolState`]).
    /// Idle ones are closed now, checked-out ones when they are returned.
    fn retire(&self, generation: u64) {
        let dropped = {
            let mut st = crate::lock(&self.state);
            if st.generation != generation {
                return; // already retired by another caller
            }
            st.generation += 1;
            let idle = std::mem::take(&mut st.idle);
            st.live = st.live.saturating_sub(idle.len());
            (idle, st.spare.take())
        };
        self.cond.notify_all();
        drop(dropped);
    }

    /// Give up a connection slot reserved by `checkout`.
    fn release_slot(&self, overflow: bool) {
        if !overflow {
            let mut st = crate::lock(&self.state);
            st.live = st.live.saturating_sub(1);
            self.cond.notify_one();
        }
    }

    /// Checkout a connection. `allow_overflow` (sync/setup path) may use
    /// one connection above the retained cap instead of waiting.
    pub fn checkout(self: &Arc<Self>, allow_overflow: bool) -> Result<Checkout, DbError> {
        loop {
            let (found, overflow, generation) = {
                let mut st = crate::lock(&self.state);
                let generation = st.generation;
                if let Some(pc) = st.idle.pop() {
                    (Some(pc), false, generation)
                } else if st.live < self.max_retained {
                    st.live += 1;
                    (None, false, generation)
                } else if allow_overflow {
                    (st.spare.take(), true, generation)
                } else {
                    // Wait on the guard we already hold: registering with
                    // the condvar and releasing the lock are atomic, so a
                    // concurrent return_conn cannot notify into the gap
                    // (the previous drop-then-relock pattern could lose the
                    // wakeup and stall for the full timeout). The timeout
                    // remains as a spurious-wakeup recheck bound.
                    st.waiting += 1;
                    let (mut st, _) = self
                        .cond
                        .wait_timeout(st, Duration::from_secs(5))
                        .unwrap_or_else(|e| e.into_inner());
                    st.waiting -= 1;
                    continue;
                }
            };
            // All connection IO below runs outside the lock.
            if let Some(pc) = found {
                return Ok(self.wrap(pc.conn, overflow, true, generation));
            }
            return match self.connect_new() {
                Ok(conn) => Ok(self.wrap(conn, overflow, false, generation)),
                Err(e) => {
                    self.release_slot(overflow);
                    Err(e)
                }
            };
        }
    }

    fn wrap(
        self: &Arc<Self>,
        conn: Conn,
        overflow: bool,
        reused: bool,
        generation: u64,
    ) -> Checkout {
        Checkout {
            pool: self.clone(),
            conn: Some(conn),
            overflow,
            bad: false,
            reused,
            generation,
        }
    }

    /// Connect once and return the connection to idle (probe semantics of
    /// the original `ADD_DATABASE`).
    pub fn probe(self: &Arc<Self>) -> Result<(), DbError> {
        let _checkout = self.checkout(false)?;
        Ok(())
    }

    /// Drop idle connections older than `max_idle`, keeping at least the
    /// newest one warm. The spare connection stays as well: replacing it
    /// means a login on the Arma thread. Called by the reaper thread every
    /// 60 s.
    pub fn prune_idle(&self, max_idle: Duration) {
        // Partition under the lock, but drop the pruned connections (socket
        // close IO) after releasing it.
        let mut dropped: Vec<PooledConn> = Vec::new();
        {
            let mut st = crate::lock(&self.state);
            if st.idle.is_empty() {
                return;
            }
            let newest = st
                .idle
                .iter()
                .enumerate()
                .max_by_key(|(_, pc)| pc.last_used)
                .map(|(i, _)| i)
                .unwrap();
            let idle = std::mem::take(&mut st.idle);
            let mut keep = Vec::with_capacity(idle.len());
            for (idx, pc) in idle.into_iter().enumerate() {
                if pc.last_used.elapsed() <= max_idle || idx == newest {
                    keep.push(pc);
                } else {
                    dropped.push(pc);
                }
            }
            let dropped_count = dropped.len();
            st.idle = keep;
            st.live = st.live.saturating_sub(dropped_count);
            if dropped_count > 0 {
                self.cond.notify_all();
            }
        }
        drop(dropped);
    }

    pub fn live_count(&self) -> usize {
        crate::lock(&self.state).live
    }

    pub fn idle_count(&self) -> usize {
        crate::lock(&self.state).idle.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbErrorKind;

    fn cfg() -> DbConfig {
        DbConfig {
            ip: "127.0.0.1".into(),
            port: 1, // nothing listens: exercises connect-failure path only
            username: "u".into(),
            password: "p".into(),
            database: "d".into(),
        }
    }

    #[test]
    fn connect_failure_is_connector_error_and_rolls_back_live() {
        let pool = Arc::new(DatabasePool::new(cfg(), 2, Arc::new(AtomicUsize::new(64))));
        let err = pool.checkout(false).err().expect("connect must fail");
        assert_eq!(err.kind, DbErrorKind::Connector);
        assert_eq!(pool.live_count(), 0, "failed reserve must be rolled back");
    }

    #[test]
    fn retire_only_advances_the_current_generation() {
        let pool = DatabasePool::new(cfg(), 2, Arc::new(AtomicUsize::new(64)));
        pool.retire(0);
        assert_eq!(crate::lock(&pool.state).generation, 1);
        // A second connection of the old generation failing later must not
        // throw away the replacements that were opened in the meantime.
        pool.retire(0);
        assert_eq!(crate::lock(&pool.state).generation, 1);
    }

    #[test]
    fn prune_on_empty_pool_is_noop() {
        let pool = DatabasePool::new(cfg(), 2, Arc::new(AtomicUsize::new(64)));
        pool.prune_idle(Duration::from_secs(600));
        assert_eq!(pool.idle_count(), 0);
    }
}
