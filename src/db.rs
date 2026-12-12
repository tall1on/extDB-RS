/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Thin wrapper over the pure-Rust `mysql` crate.
//!
//! Milestone-0 spike findings (mysql 28.0.4):
//! - Features `minimal-rust`, `buffer-pool`, `client_ed25519` all resolve.
//! - There is no `get_server_public_key` builder in this version; the
//!   `server_key_path` docs state the default (`None`) retains automatic
//!   server RSA key retrieval, i.e. `caching_sha2_password` full auth over
//!   plaintext TCP works by default — no flag/TLS needed on stock MySQL 8.4.
//! - No charset builder; the handshake collation is server-version based.
//!   We issue `SET NAMES utf8mb4` via `init` commands for determinism
//!   (sane fix vs the original's deprecated `utf8`/mb3 alias).
//! - `Conn::prep` uses the crate's per-connection statement LRU cache
//!   (`stmt_cache_size`); calling `prep` per execution gives cache hits
//!   on long-lived pooled connections, replacing the original's manual
//!   per-session statement map.

use mysql::{Conn, Error, OptsBuilder, Params, QueryResult, Row};
use std::fmt;

/// `ColumnType` is re-exported by the `mysql` crate under `consts`.
pub use mysql::consts::ColumnType;

#[derive(Debug, Clone)]
pub struct DbConfig {
    pub ip: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbErrorKind {
    Connector,
    Query,
    Stmt0,
    Stmt1,
    Ext,
}

#[derive(Debug, Clone)]
pub struct DbError {
    pub kind: DbErrorKind,
    pub message: String,
    /// True when the connection must be discarded, never returned to the pool.
    pub discard: bool,
}

impl DbError {
    /// Exact SQF error string for this kind (wire contract).
    pub fn error_string(&self) -> &'static [u8] {
        match self.kind {
            DbErrorKind::Connector => b"[0,\"Error MariaDBConnectorException Exception\"]",
            DbErrorKind::Query => b"[0,\"Error MariaDBQueryException Exception\"]",
            DbErrorKind::Stmt0 => b"[0,\"Error MariaDBStatementException0 Exception\"]",
            DbErrorKind::Stmt1 => b"[0,\"Error MariaDBStatementException1 Exception\"]",
            DbErrorKind::Ext => b"[0,\"Error extDB3Exception Exception\"]",
        }
    }

    pub fn ext(message: impl Into<String>) -> DbError {
        DbError {
            kind: DbErrorKind::Ext,
            message: message.into(),
            discard: false,
        }
    }

    pub fn from_mysql(kind: DbErrorKind, err: Error) -> DbError {
        let discard = is_conn_loss(&err);
        DbError {
            kind,
            message: err.to_string(),
            discard,
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for DbError {}

/// Connection-loss heuristic: connectivity errors, or server error codes
/// CR_SERVER_GONE_ERROR (2006) / CR_SERVER_LOST (2013) / CR_SERVER_LOST_EXTENDED (2055).
pub fn is_conn_loss(err: &Error) -> bool {
    if err.is_connectivity_error() {
        return true;
    }
    match err {
        Error::MySqlError(m) => matches!(m.code, 2006 | 2013 | 2055),
        _ => false,
    }
}

/// Open a new connection. `stmt_cache_size` is per-connection prepared
/// statement cache capacity for this connection's whole lifetime.
pub fn connect(cfg: &DbConfig, stmt_cache_size: usize) -> Result<Conn, DbError> {
    let opts = OptsBuilder::default()
        .ip_or_hostname(Some(cfg.ip.as_str()))
        .tcp_port(cfg.port)
        .user(Some(cfg.username.as_str()))
        .pass(Some(cfg.password.as_str()))
        .db_name(Some(cfg.database.as_str()))
        // The ini is TCP-only (as the original); never let the driver
        // opportunistically try a named pipe / unix socket for localhost.
        .prefer_socket(false)
        .secure_auth(true)
        .stmt_cache_size(stmt_cache_size)
        // caching_sha2_password RSA full-auth over plaintext: automatic
        // server key retrieval is the v28 default (see module docs).
        .init(vec!["SET NAMES utf8mb4".to_string()]);
    let opts = mysql::Opts::from(opts);
    Conn::new(opts).map_err(|e| DbError::from_mysql(DbErrorKind::Connector, e))
}

/// Shared result-streaming loop for text and prepared execution: every row
/// of every result set (multi-result merge, as the original's
/// `mysql_next_result` loop) is handed to `on_row` as a borrowed `&Row`
/// plus the result set's columns — no per-row `Vec<Value>` clone. Returns
/// the last insert id seen (0 if none).
fn drain_results<'c, 't, 'tc, T, F>(
    qr: &mut QueryResult<'c, 't, 'tc, T>,
    kind: DbErrorKind,
    on_row: &mut F,
) -> Result<u64, DbError>
where
    T: mysql::prelude::Protocol,
    F: FnMut(&[ColumnType], &Row) -> Result<(), DbError>,
{
    let mut insert_id: u64 = 0;
    while let Some(mut set) = qr.iter() {
        if let Some(id) = set.last_insert_id() {
            insert_id = id;
        }
        // The metadata borrow must end before iteration. Keep common
        // projections on the stack, with no width limit for SELECT *.
        let mut inline = [ColumnType::MYSQL_TYPE_NULL; 32];
        let wide;
        let columns = set.columns();
        let columns = columns.as_ref();
        let cols = if columns.len() <= inline.len() {
            for (dst, col) in inline.iter_mut().zip(columns) {
                *dst = col.column_type();
            }
            &inline[..columns.len()]
        } else {
            wide = columns.iter().map(|c| c.column_type()).collect::<Vec<_>>();
            wide.as_slice()
        };
        for row_res in set.by_ref() {
            let row = row_res.map_err(|e| DbError::from_mysql(kind, e))?;
            on_row(cols, &row)?;
        }
    }
    Ok(insert_id)
}

/// Run a text query, streaming every row to `on_row`.
/// Returns the last insert id seen (0 if none).
pub fn text_query<F>(conn: &mut Conn, sql: &str, mut on_row: F) -> Result<u64, DbError>
where
    F: FnMut(&[ColumnType], &Row) -> Result<(), DbError>,
{
    use mysql::prelude::Queryable;
    let mut qr = conn
        .query_iter(sql)
        .map_err(|e| DbError::from_mysql(DbErrorKind::Query, e))?;
    drain_results(&mut qr, DbErrorKind::Query, &mut on_row)
}

/// Prepare (per-connection cache hit after first time) and execute with
/// positional params, streaming all rows. Prepare errors map to Stmt0,
/// execute/row errors to Stmt1 — mirroring the original split.
pub fn prep_execute<F>(
    conn: &mut Conn,
    sql: &str,
    params: Vec<mysql::Value>,
    mut on_row: F,
) -> Result<u64, DbError>
where
    F: FnMut(&[ColumnType], &Row) -> Result<(), DbError>,
{
    use mysql::prelude::Queryable;
    let stmt = conn
        .prep(sql)
        .map_err(|e| DbError::from_mysql(DbErrorKind::Stmt0, e))?;
    if stmt.params().len() != params.len() {
        return Err(DbError {
            kind: DbErrorKind::Ext,
            message: format!(
                "SQL Invalid Number of Inputs Got {} Expected {}",
                params.len(),
                stmt.params().len()
            ),
            discard: true,
        });
    }
    let mut qr = conn
        .exec_iter(stmt, Params::Positional(params))
        .map_err(|e| DbError::from_mysql(DbErrorKind::Stmt1, e))?;
    drain_results(&mut qr, DbErrorKind::Stmt1, &mut on_row)
}

/// Shared `NULL` fallback for absent row cells (matches the previous
/// `collect_values` fallback semantics without cloning the row).
pub(crate) static NULL_VALUE: mysql::Value = mysql::Value::NULL;
