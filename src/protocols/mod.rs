/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Protocol implementations: SQL (raw), SQL_CUSTOM (ini-defined calls),
//! LOG (file logger).

pub mod log;
pub mod sql;
pub mod sql_custom;

use crate::db::DbError;
use crate::logger::Logger;

/// Log a failed call the way the original did: the reason, then the input
/// that caused it. Callers only ever see the generic SQF error string.
fn log_error(logger: &Logger, error: &DbError, input: &[u8]) {
    let name = error.exception_name();
    logger.info(&format!("extDB3: SQL: Error {name}: {}", error.message));
    logger.info(&format!(
        "extDB3: SQL: Error {name}: Input: {}",
        String::from_utf8_lossy(input)
    ));
}

/// A registered protocol instance. `call` runs on the calling thread for
/// mode 0 and on a worker thread for modes 1/2; `async_` distinguishes them
/// (sync calls may use an overflow connection).
pub trait Protocol: Send + Sync {
    fn call(&self, input: &[u8], async_: bool) -> Vec<u8>;
}
