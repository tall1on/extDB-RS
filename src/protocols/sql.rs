/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Raw SQL protocol (port of `protocols/sql.cpp`).
//!
//! Init options are `-`-separated, case-insensitive: `TEXT` (mode 1,
//! `"`-quote strings), `TEXT2` (mode 2, `'`-quote), `NULL`
//! (NULL → `objNull`, else `""`). Result `[1,[[...],...]]`; multi-result
//! sets are merged into one row list.

use super::{log_error, Protocol};
use crate::db::{self, DbError};
use crate::format::{append_sql_cell, RowWriter};
use crate::logger::Logger;
use crate::pool::DatabasePool;
use crate::slowlog::SlowQueryLog;
use std::sync::Arc;
use std::time::Instant;

pub struct SqlProtocol {
    pool: Arc<DatabasePool>,
    logger: Arc<Logger>,
    string_mode: u8,
    null_obj: bool,
    /// Opt-in slow-query tracker (`[Log] Slow Query Log`); `None` = off,
    /// and statements are not timed at all.
    slow_log: Option<Arc<SlowQueryLog>>,
}

impl SqlProtocol {
    pub fn new(pool: Arc<DatabasePool>, logger: Arc<Logger>, init_options: &str) -> SqlProtocol {
        let mut string_mode = 0u8;
        let mut null_obj = false;
        for token in init_options.split('-') {
            if token.eq_ignore_ascii_case("TEXT") {
                string_mode = 1;
            } else if token.eq_ignore_ascii_case("TEXT2") {
                string_mode = 2;
            } else if token.eq_ignore_ascii_case("NULL") {
                null_obj = true;
            }
        }
        SqlProtocol {
            pool,
            logger,
            string_mode,
            null_obj,
            slow_log: None,
        }
    }

    /// Attach the process-global slow-query tracker (builder form; the
    /// dispatcher passes `None` when the ini opt-in is off).
    pub fn with_slow_log(mut self, slow_log: Option<Arc<SlowQueryLog>>) -> Self {
        self.slow_log = slow_log;
        self
    }
}

impl Protocol for SqlProtocol {
    fn call(&self, input: &[u8], async_: bool) -> Vec<u8> {
        // Borrow the SQL text when it is valid UTF-8 (the norm); the lossy
        // owned copy is only materialized for invalid bytes, preserving
        // the previous conversion semantics exactly.
        let owned_sql;
        let sql: &str = match std::str::from_utf8(input) {
            Ok(s) => s,
            Err(_) => {
                owned_sql = String::from_utf8_lossy(input).into_owned();
                &owned_sql
            }
        };
        let mut retried = false;
        loop {
            let mut checkout = match self.pool.checkout(!async_) {
                Ok(c) => c,
                Err(e) => {
                    log_error(&self.logger, &e, input);
                    return e.error_string().to_vec();
                }
            };
            let e = match self.run(sql, checkout.conn()) {
                Ok(out) => return out,
                Err(e) => e,
            };
            if e.lost {
                checkout.mark_lost();
                // A pooled connection can die unnoticed while idle (server
                // restart, wait_timeout). Repeat the statement once on a new
                // one, as the original did on 2006/2013.
                if checkout.is_reused() && !retried {
                    retried = true;
                    continue;
                }
            } else if e.discard {
                checkout.mark_bad();
            }
            log_error(&self.logger, &e, input);
            return e.error_string().to_vec();
        }
    }
}

impl SqlProtocol {
    fn run(&self, sql: &str, conn: &mut mysql::Conn) -> Result<Vec<u8>, DbError> {
        let mut out = crate::format::result_buffer();
        let string_mode = self.string_mode;
        let null_obj = self.null_obj;
        // Timed only when slow logging is opted in (checkout excluded).
        let slow_start = self.slow_log.as_ref().map(|_| Instant::now());
        let result = {
            let mut writer = RowWriter::new(&mut out);
            db::text_query(conn, sql, |row| {
                writer.begin_row();
                for cell in row {
                    let (col, cell) = cell?;
                    writer.field_with(|out| append_sql_cell(out, col, cell, string_mode, null_obj));
                }
                writer.end_row();
                Ok(())
            })
        };
        // Recorded on success and error alike: a query that fails slowly
        // (timeout, lock wait) is exactly what the log is for.
        if let (Some(slow), Some(start)) = (&self.slow_log, &slow_start) {
            slow.record(start.elapsed(), || format!("SQL: {sql}"));
        }
        result?;
        out.extend_from_slice(b"]]");
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DbConfig;
    use crate::pool::DatabasePool;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn init_option_parsing() {
        let pool = Arc::new(DatabasePool::new(
            DbConfig {
                ip: "127.0.0.1".into(),
                port: 1,
                username: "u".into(),
                password: "p".into(),
                database: "d".into(),
            },
            1,
            Arc::new(AtomicUsize::new(64)),
        ));
        let dir = std::env::temp_dir().join(format!("extdb3rs-sql-test-{}", std::process::id()));
        let logger = Arc::new(Logger::new(&dir.join("t"), true));
        let p = SqlProtocol::new(pool.clone(), logger.clone(), "TEXT-NULL");
        assert_eq!(p.string_mode, 1);
        assert!(p.null_obj);
        let p = SqlProtocol::new(pool.clone(), logger.clone(), "text2");
        assert_eq!(p.string_mode, 2);
        assert!(!p.null_obj);
        let p = SqlProtocol::new(pool, logger, "");
        assert_eq!(p.string_mode, 0);
        assert!(!p.null_obj);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
