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

use mysql::{Conn, DriverError, Error, OptsBuilder, PacketCodecError, Params, QueryResult, RawRow};
use std::{fmt, io};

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
    /// True when the server connection was lost (implies `discard`): other
    /// pooled connections of the same age are most likely dead as well, and
    /// the statement can be repeated on a new one.
    pub lost: bool,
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

    /// Exception name as the original wrote it to the log.
    pub fn exception_name(&self) -> &'static str {
        match self.kind {
            DbErrorKind::Connector => "MariaDBConnectorException",
            DbErrorKind::Query => "MariaDBQueryException",
            DbErrorKind::Stmt0 => "MariaDBStatementException0",
            DbErrorKind::Stmt1 => "MariaDBStatementException1",
            DbErrorKind::Ext => "extDB3Exception",
        }
    }

    pub fn ext(message: impl Into<String>) -> DbError {
        DbError {
            kind: DbErrorKind::Ext,
            message: message.into(),
            discard: false,
            lost: false,
        }
    }

    pub fn from_mysql(kind: DbErrorKind, err: Error) -> DbError {
        let discard = is_conn_loss(&err);
        // A DriverError other than a desynchronised stream, or a statement
        // or row above max_allowed_packet, is no sign of a dead server: drop
        // that connection, but keep the rest of the pool and do not retry.
        let lost = discard
            && match &err {
                Error::DriverError(e) => matches!(e, DriverError::PacketOutOfSync),
                Error::CodecError(e) => !matches!(e, PacketCodecError::PacketTooLarge),
                _ => true,
            };
        let message = match err {
            // The bare server message, as the original logged it.
            Error::MySqlError(e) => e.message,
            e => e.to_string(),
        };
        DbError {
            kind,
            message,
            discard,
            lost,
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for DbError {}

/// Connection-loss heuristic: connectivity errors, client codes
/// CR_SERVER_GONE_ERROR (2006) / CR_SERVER_LOST (2013) /
/// CR_SERVER_LOST_EXTENDED (2055), or the server announcing that it closes
/// the connection: ER_SERVER_SHUTDOWN (1053), MariaDB
/// ER_CONNECTION_KILLED (1927), MySQL ER_CLIENT_INTERACTION_TIMEOUT (4031).
pub fn is_conn_loss(err: &Error) -> bool {
    if err.is_connectivity_error() {
        return true;
    }
    match err {
        Error::MySqlError(m) => matches!(m.code, 1053 | 1927 | 2006 | 2013 | 2055 | 4031),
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

/// Why a row callback stopped.
#[derive(Debug)]
pub enum RowError {
    /// The row packet could not be decoded.
    Malformed(io::Error),
    /// A cell was rejected while formatting it.
    Format(DbError),
}

impl From<io::Error> for RowError {
    fn from(err: io::Error) -> RowError {
        RowError::Malformed(err)
    }
}

impl From<DbError> for RowError {
    fn from(err: DbError) -> RowError {
        RowError::Format(err)
    }
}

/// Shared result-streaming loop for text and prepared execution: every row
/// of every result set (multi-result merge, as the original's
/// `mysql_next_result` loop) is handed to `on_row` as a [`RawRow`], whose
/// cells borrow from the network packet — nothing is allocated per row.
///
/// Returns the insert id of the last statement that produced no result set
/// (0 when it generated none), or `None` when there were only result sets:
/// a SELECT leaves an earlier INSERT's id alone, as `mysql_insert_id` does.
fn drain_results<'c, 't, 'tc, T, F>(
    qr: &mut QueryResult<'c, 't, 'tc, T>,
    kind: DbErrorKind,
    on_row: &mut F,
) -> Result<Option<u64>, DbError>
where
    T: mysql::prelude::Protocol,
    F: FnMut(RawRow<'_>) -> Result<(), RowError>,
{
    let mut insert_id: Option<u64> = None;
    while let Some(mut set) = qr.iter() {
        if set.columns().as_ref().is_empty() {
            insert_id = Some(set.last_insert_id().unwrap_or(0));
        }
        match set.for_each_raw_row(&mut *on_row) {
            Ok(Ok(())) => {}
            Ok(Err(RowError::Format(e))) => return Err(e),
            Ok(Err(RowError::Malformed(e))) => {
                return Err(DbError::from_mysql(kind, Error::IoError(e)))
            }
            Err(e) => return Err(DbError::from_mysql(kind, e)),
        }
    }
    Ok(insert_id)
}

/// Run a text query, streaming every row to `on_row`.
/// Returns the insert id (see [`drain_results`]).
pub fn text_query<F>(conn: &mut Conn, sql: &str, mut on_row: F) -> Result<Option<u64>, DbError>
where
    F: FnMut(RawRow<'_>) -> Result<(), RowError>,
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
) -> Result<Option<u64>, DbError>
where
    F: FnMut(RawRow<'_>) -> Result<(), RowError>,
{
    use mysql::prelude::Queryable;
    let stmt = conn
        .prep_raw(sql)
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
            lost: false,
        });
    }
    let mut qr = conn
        .exec_iter(stmt, Params::Positional(params))
        .map_err(|e| DbError::from_mysql(DbErrorKind::Stmt1, e))?;
    drain_results(&mut qr, DbErrorKind::Stmt1, &mut on_row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql::MySqlError;

    fn server_error(code: u16) -> DbError {
        DbError::from_mysql(
            DbErrorKind::Query,
            Error::MySqlError(MySqlError {
                state: "HY000".into(),
                message: "server text".into(),
                code,
            }),
        )
    }

    #[test]
    fn lost_connections_are_told_apart_from_sql_errors() {
        for code in [1053, 1927, 2006, 2013, 2055, 4031] {
            let e = server_error(code);
            assert!(e.lost && e.discard, "{code}");
        }
        // Unknown column / duplicate key: the connection stays usable.
        for code in [1054, 1062] {
            let e = server_error(code);
            assert!(!e.lost && !e.discard, "{code}");
            assert_eq!(e.message, "server text");
        }
        let io = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(DbError::from_mysql(DbErrorKind::Query, Error::IoError(io)).lost);
        // What a server that closed an idle connection looks like when its
        // farewell packet is read as the reply to the next statement.
        let e = Error::CodecError(PacketCodecError::PacketsOutOfSync);
        assert!(DbError::from_mysql(DbErrorKind::Query, e).lost);
        // Too large to send: must neither retire the pool nor be repeated.
        for e in [
            Error::DriverError(DriverError::PacketTooLarge),
            Error::CodecError(PacketCodecError::PacketTooLarge),
        ] {
            let e = DbError::from_mysql(DbErrorKind::Query, e);
            assert!(e.discard && !e.lost);
        }
    }
}
