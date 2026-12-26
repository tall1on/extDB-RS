/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! SQL_CUSTOM protocol (port of `protocols/sql_custom.cpp`): ini-defined
//! named calls with text-substitution or prepared execution.
//!
//! Loader semantics preserved: destructive consumption of known keys
//! (leftovers = unknown-setting init failure), `[Default]` inheritance,
//! `SQL<n>_<m>` continuation lines joined with one space, one shared
//! `OUTPUT` re-read per statement, positional OUTPUT options (numeric
//! suffix parsed but ignored), `value_number` selecting the token while
//! list position selects the placeholder. Known settings with an empty or
//! unparsable value use their default (Boost `get` semantics). In text mode
//! a call returns the rows of its last statement only; prepared calls
//! return the rows of all statements.
//!
//! Deliberate fixes: single-pass `$CUSTOM_n$` expansion (no re-substitution
//! injection), sane max-across-statements highest-input validation,
//! `null`→SQL `NULL` / `time`→validated literal in text mode,
//! `mysql_escape` no-op in prepared mode, strip mode 2 aborts in both modes.

use super::{log_error, Protocol};
use crate::beguid::parse_leading_i64;
use crate::config::IniFile;
use crate::db::{self, DbError};
use crate::format::{
    append_custom_cell, contains_any_byte, push_u64, result_buffer, transform_input_cow, InputCow,
    RowWriter, SqlOption, TransformError,
};
use crate::logger::Logger;
use crate::pool::{Checkout, DatabasePool};
use crate::slowlog::SlowQueryLog;
use crate::sqfparser;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct StatementDef {
    pub sql: String,
    pub input_options: Vec<SqlOption>,
    pub output_options: Vec<SqlOption>,
}

#[derive(Debug, Clone)]
pub struct Call {
    pub prepared: bool,
    pub return_insert_id: bool,
    pub return_insert_id_string: bool,
    pub strip_chars: Vec<u8>,
    pub strip_chars_mode: i32,
    pub input_sqf_parser: bool,
    pub highest_input_value: i32,
    pub num_of_retrys: i32,
    pub sql: Vec<StatementDef>,
}

pub struct SqlCustomProtocol {
    pool: Arc<DatabasePool>,
    logger: Arc<Logger>,
    calls: HashMap<String, Call>,
    /// Opt-in slow-query tracker (`[Log] Slow Query Log`); `None` = off,
    /// and statements are not timed at all.
    slow_log: Option<Arc<SlowQueryLog>>,
}

#[derive(Debug)]
pub struct LoadedCustom {
    pub calls: HashMap<String, Call>,
    /// Total prepared statements (drives the per-connection stmt cache size).
    pub prepared_count: usize,
}

// ---------------------------------------------------------------------------
// Loader
// ---------------------------------------------------------------------------

type OptSetter = fn(&mut SqlOption);

fn parse_sub_token(
    token: &str,
    opt: &mut SqlOption,
    names: &[(&str, OptSetter)],
) -> Result<(), String> {
    for (name, f) in names {
        if token.eq_ignore_ascii_case(name) {
            f(opt);
            return Ok(());
        }
    }
    match parse_leading_i64(token.as_bytes()) {
        Some(v) => {
            opt.value_number = v as i32;
            Ok(())
        }
        None => Err(token.to_string()),
    }
}

/// Shared INPUT/OUTPUT option parser. The name tables are identical
/// (OUTPUT additionally *accepts* `time`/`mysql_escape` and ignores them at
/// runtime — deliberate fix vs the original failing init). Difference:
/// INPUT entries are kept only when `value_number > 0` (the number selects
/// the token); OUTPUT entries are positional and always kept.
/// Errors read `<unknown option> in <whole entry>`.
fn parse_options(s: &str, positional: bool) -> Result<Vec<SqlOption>, String> {
    let names: &[(&str, OptSetter)] = &[
        ("beguid", |o| o.beguid_convert = true),
        ("bool", |o| o.bool_convert = true),
        ("null", |o| o.null_convert = true),
        ("time", |o| o.time_convert = true),
        ("string", |o| o.stringify = true),
        ("string2", |o| o.stringify2 = true),
        ("add_escape_quotes", |o| o.string_add_escape_quotes = true),
        ("remove_escape_quotes", |o| {
            o.string_remove_escape_quotes = true
        }),
        ("remove_quotes", |o| o.string_remove_quotes = true),
        ("strip", |o| o.strip = true),
        ("mysql_escape", |o| o.mysql_escape = true),
    ];
    let mut out = Vec::new();
    if s.trim().is_empty() {
        return Ok(out);
    }
    for token in s.split(',') {
        let token = token.trim();
        let mut opt = SqlOption::default();
        for sub in token.split('-') {
            parse_sub_token(sub.trim(), &mut opt, names)
                .map_err(|unknown| format!("{unknown} in {token}"))?;
        }
        if positional || opt.value_number > 0 {
            out.push(opt);
        }
    }
    Ok(out)
}

/// Load a `sql_custom/*.ini` file. `Err` = init failure
/// (`[0,"Failed to Load Protocol"]` at the dispatcher) with every reason
/// found, worded as in the original's log.
pub fn load_config(ini: &IniFile) -> Result<LoadedCustom, Vec<String>> {
    if !ini.has_section("Default") {
        return Err(vec!["No such node (Default)".to_string()]);
    }
    let mut ini = ini.clone();
    let mut errors: Vec<String> = Vec::new();

    let def_strip = ini.get_string("Default", "Strip Chars", "");
    let def_strip_mode = parse_i32(ini.get("Default", "Strip Chars Mode"), 0);
    let def_retrys = parse_i32(ini.get("Default", "Number of Retrys"), 1).max(0);
    let def_sqf = parse_bool(ini.get("Default", "Input SQF Parser"), false);

    for key in [
        "Strip Chars",
        "Strip Chars Mode",
        "Version",
        "Input SQF Parser",
        "Number of Retrys",
    ] {
        ini.take("Default", key);
    }
    for key in ini.remaining_keys("Default") {
        errors.push(format!("Section Default Unknown Setting: {key}"));
    }

    let section_names = ini.section_names();
    let mut calls: HashMap<String, Call> = HashMap::new();
    let mut prepared_count = 0usize;

    for section in &section_names {
        if section == "Default" || section.is_empty() {
            continue;
        }
        let mut call = Call {
            prepared: true,
            return_insert_id: false,
            return_insert_id_string: false,
            strip_chars: def_strip.as_bytes().to_vec(),
            strip_chars_mode: def_strip_mode,
            input_sqf_parser: def_sqf,
            highest_input_value: 0,
            num_of_retrys: def_retrys,
            sql: Vec::new(),
        };

        // Statements SQL1_1..., with one shared OUTPUT re-read per statement.
        let mut num_line = 1usize;
        loop {
            let first_key = format!("SQL{num_line}_1");
            if ini.get(section, &first_key).is_none() {
                break;
            }
            let mut sql = String::new();
            let mut part = 1usize;
            loop {
                let key = format!("SQL{num_line}_{part}");
                match ini.take(section, &key) {
                    Some(line) => {
                        sql.push_str(&line);
                        sql.push(' ');
                        part += 1;
                    }
                    None => break,
                }
            }
            if sql.ends_with(' ') {
                sql.pop();
            }

            let inputs_str = ini
                .take(section, &format!("SQL{num_line}_INPUTS"))
                .unwrap_or_default();
            let output_str = ini.get(section, "OUTPUT").unwrap_or("").to_string();

            let input_options = parse_options(&inputs_str, false).unwrap_or_else(|e| {
                errors.push(format!("Section: {section} Unknown INPUT Option: {e}"));
                Vec::new()
            });
            for o in &input_options {
                if o.value_number > call.highest_input_value {
                    call.highest_input_value = o.value_number;
                }
            }
            let output_options = parse_options(&output_str, true).unwrap_or_else(|e| {
                errors.push(format!("Section: {section} Unknown OUTPUT Option: {e}"));
                Vec::new()
            });
            call.sql.push(StatementDef {
                sql,
                input_options,
                output_options,
            });
            num_line += 1;
        }
        ini.take(section, "OUTPUT");

        let mut take = |key: &str| ini.take(section, key);
        call.prepared = parse_bool(take("Prepared Statement").as_deref(), true);
        call.return_insert_id = parse_bool(take("Return InsertID").as_deref(), false);
        call.return_insert_id_string = parse_bool(take("Return InsertID String").as_deref(), false);
        if let Some(chars) = take("Strip Chars") {
            call.strip_chars = chars.into_bytes();
        }
        call.strip_chars_mode = parse_i32(take("Strip Chars Mode").as_deref(), def_strip_mode);
        call.input_sqf_parser = parse_bool(take("Input SQF Parser").as_deref(), def_sqf);
        call.num_of_retrys = parse_i32(take("Number of Retrys").as_deref(), def_retrys).max(0);

        for key in ini.remaining_keys(section) {
            errors.push(format!("Section: {section} Unknown Setting: {key}"));
        }
        if call.prepared {
            prepared_count += call.sql.len();
        }
        calls.insert(section.clone(), call);
    }

    if errors.is_empty() {
        Ok(LoadedCustom {
            calls,
            prepared_count,
        })
    } else {
        Err(errors)
    }
}

/// `default` when the setting is absent, empty or not a number.
fn parse_i32(value: Option<&str>, default: i32) -> i32 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// `default` when the setting is absent, empty or not a bool.
fn parse_bool(value: Option<&str>, default: bool) -> bool {
    value
        .and_then(crate::config::parse_bool_lenient)
        .unwrap_or(default)
}

impl SqlCustomProtocol {
    pub fn new(
        pool: Arc<DatabasePool>,
        logger: Arc<Logger>,
        loaded: LoadedCustom,
    ) -> SqlCustomProtocol {
        SqlCustomProtocol {
            pool,
            logger,
            calls: loaded.calls,
            slow_log: None,
        }
    }

    /// Attach the process-global slow-query tracker (builder form; the
    /// dispatcher passes `None` when the ini opt-in is off).
    pub fn with_slow_log(mut self, slow_log: Option<Arc<SlowQueryLog>>) -> Self {
        self.slow_log = slow_log;
        self
    }

    pub fn prepared_count(calls: &HashMap<String, Call>) -> usize {
        calls
            .values()
            .filter(|c| c.prepared)
            .map(|c| c.sql.len())
            .sum()
    }
}

enum AttemptError {
    /// Abort immediately with this SQF error string (strip mode 2).
    Fatal(&'static [u8]),
    /// Retryable DB error (attempts loop re-checks out a connection).
    Retryable(DbError),
    /// A pooled connection turned out to be dead on the call's first
    /// statement, so no earlier statement of the call has run yet.
    DeadConnection(DbError),
}

/// Discard the connection where `error` requires it, and classify it.
fn statement_failed(error: DbError, stmt_idx: usize, checkout: &mut Checkout) -> AttemptError {
    if error.lost {
        checkout.mark_lost();
        if stmt_idx == 0 && checkout.is_reused() {
            return AttemptError::DeadConnection(error);
        }
    } else if error.discard {
        checkout.mark_bad();
    }
    AttemptError::Retryable(error)
}

fn substitute_single_pass<T: AsRef<[u8]>>(sql: &str, transformed: &[T]) -> String {
    // Replaces $CUSTOM_<n>$ for n in 1..=transformed.len() in one pass;
    // unknown indices are left literal (server will reject, as before).
    // Reserve for one use of each token. Repeated placeholders can grow
    // the buffer. Valid UTF-8 reuses its allocation below.
    let bytes = sql.as_bytes();
    let capacity = bytes.len() + transformed.iter().map(|v| v.as_ref().len()).sum::<usize>();
    let mut out: Vec<u8> = Vec::with_capacity(capacity);
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|b| *b == b'$') else {
            out.extend_from_slice(&bytes[i..]);
            break;
        };
        let dollar = i + rel;
        out.extend_from_slice(&bytes[i..dollar]);

        let mut replaced = false;
        if bytes[dollar..].starts_with(b"$CUSTOM_") {
            let digits_start = dollar + "$CUSTOM_".len();
            let mut j = digits_start;
            let mut n: usize = 0;
            let mut overflow = false;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                match n
                    .checked_mul(10)
                    .and_then(|v| v.checked_add((bytes[j] - b'0') as usize))
                {
                    Some(v) => n = v,
                    None => overflow = true,
                }
                j += 1;
            }
            if !overflow
                && j > digits_start
                && j < bytes.len()
                && bytes[j] == b'$'
                && n >= 1
                && n <= transformed.len()
            {
                out.extend_from_slice(transformed[n - 1].as_ref());
                i = j + 1;
                replaced = true;
            }
        }
        if !replaced {
            out.push(b'$');
            i = dollar + 1;
        }
    }
    // Same lossy semantics as before on the (rare) invalid-UTF-8 path.
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Resolve the token selected by an input option. The loader guarantees
/// `1 <= value_number <= highest_input_value` and the caller validates the
/// token count against that maximum, so this cannot miss for loaded calls;
/// the checked lookup keeps manually-constructed `Call`s panic-free too
/// (same wire error the boundary catch would have produced).
fn token_for<'t>(tokens: &'t [Cow<'_, [u8]>], opt: &SqlOption) -> Result<&'t [u8], AttemptError> {
    tokens
        .get(opt.value_number as usize)
        .map(|t| t.as_ref())
        .ok_or_else(|| {
            AttemptError::Retryable(DbError::ext("SQL Invalid Number of Inputs".to_string()))
        })
}

impl SqlCustomProtocol {
    /// Shared input-transform error mapping for both execution modes. The
    /// prepared path discards the connection on ext errors (original reset
    /// the session); the text path does not — preserved via `prepared`.
    fn transform_token<'a>(
        &self,
        token: &'a [u8],
        opt: &SqlOption,
        call: &Call,
        prepared: bool,
        input: &[u8],
    ) -> Result<InputCow<'a>, AttemptError> {
        // Strip modes 1 (log) and 2 (log + error) report what they caught.
        if opt.strip
            && matches!(call.strip_chars_mode, 1 | 2)
            && contains_any_byte(token, &call.strip_chars)
        {
            self.logger.info(&format!(
                "extDB3: SQL_CUSTOM: Error Bad Char Detected: Input: {} Token: {}",
                String::from_utf8_lossy(input),
                String::from_utf8_lossy(token)
            ));
        }
        transform_input_cow(
            token,
            opt,
            &call.strip_chars,
            call.strip_chars_mode,
            prepared,
        )
        .map_err(|e| match e {
            TransformError::StripFound => AttemptError::Fatal(b"[0,\"Error Strip Char Found\"]"),
            TransformError::Ext(message) => AttemptError::Retryable(DbError {
                discard: prepared,
                ..DbError::ext(message)
            }),
        })
    }

    fn run_text_attempt(
        &self,
        call_name: &str,
        call: &Call,
        input: &[u8],
        tokens: &[Cow<'_, [u8]>],
        checkout: &mut Checkout,
    ) -> Result<Vec<u8>, AttemptError> {
        let mut out = result_buffer();
        let rows_start = out.len();
        let mut insert_id: u64 = 0;
        let mut scratch: Vec<u8> = Vec::new();
        for (stmt_idx, stmt) in call.sql.iter().enumerate() {
            // Only the last statement's rows are returned (original).
            out.truncate(rows_start);
            let mut writer = RowWriter::new(&mut out);
            // Transform each input option (list order = placeholder order).
            let mut transformed = Vec::with_capacity(stmt.input_options.len());
            for opt in &stmt.input_options {
                let token = token_for(tokens, opt)?;
                match self.transform_token(token, opt, call, false, input)? {
                    InputCow::Text(b) => transformed.push(b),
                    // Text mode never yields non-Text by construction.
                    _ => {
                        return Err(AttemptError::Fatal(
                            b"[0,\"Error extDB3Exception Exception\"]",
                        ))
                    }
                }
            }
            let substituted;
            let sql = if transformed.is_empty() {
                stmt.sql.as_str()
            } else {
                substituted = substitute_single_pass(&stmt.sql, &transformed);
                &substituted
            };
            // Slow-log timing covers the DB execution only (checkout
            // excluded); the label uses the ini template, never the
            // substituted values.
            let slow_start = self.slow_log.as_ref().map(|_| Instant::now());
            let result = db::text_query(checkout.conn(), sql, |row| {
                format_row(&mut writer, row, &stmt.output_options, call, &mut scratch)
            });
            if let (Some(slow), Some(start)) = (&self.slow_log, &slow_start) {
                let n = stmt_idx + 1;
                slow.record(start.elapsed(), || {
                    format!("SQL_CUSTOM {call_name}#{n} (text): {}", stmt.sql)
                });
            }
            match result {
                // A SELECT leaves the id of an earlier INSERT in place.
                Ok(id) => insert_id = id.unwrap_or(insert_id),
                Err(e) => return Err(statement_failed(e, stmt_idx, checkout)),
            }
        }
        Ok(finish_result(out, call, insert_id))
    }

    fn run_prepared_attempt(
        &self,
        call_name: &str,
        call: &Call,
        input: &[u8],
        tokens: &[Cow<'_, [u8]>],
        checkout: &mut Checkout,
    ) -> Result<Vec<u8>, AttemptError> {
        let mut out = result_buffer();
        let mut insert_id: u64 = 0;
        let mut scratch: Vec<u8> = Vec::new();
        {
            let mut writer = RowWriter::new(&mut out);
            for (stmt_idx, stmt) in call.sql.iter().enumerate() {
                let mut params: Vec<mysql::Value> = Vec::with_capacity(stmt.input_options.len());
                for opt in &stmt.input_options {
                    let token = token_for(tokens, opt)?;
                    match self.transform_token(token, opt, call, true, input)? {
                        InputCow::Text(b) => params.push(mysql::Value::Bytes(b.into_owned())),
                        InputCow::Null => params.push(mysql::Value::NULL),
                        InputCow::DateTime(y, mo, d, h, mi, se) => {
                            params.push(mysql::Value::Date(y, mo, d, h, mi, se, 0))
                        }
                    }
                }
                // See run_text_attempt: DB execution only, template label.
                let slow_start = self.slow_log.as_ref().map(|_| Instant::now());
                let result = db::prep_execute(checkout.conn(), &stmt.sql, params, |row| {
                    format_row(&mut writer, row, &stmt.output_options, call, &mut scratch)
                });
                if let (Some(slow), Some(start)) = (&self.slow_log, &slow_start) {
                    let n = stmt_idx + 1;
                    slow.record(start.elapsed(), || {
                        format!("SQL_CUSTOM {call_name}#{n} (prepared): {}", stmt.sql)
                    });
                }
                match result {
                    // A SELECT leaves the id of an earlier INSERT in place.
                    Ok(id) => insert_id = id.unwrap_or(insert_id),
                    Err(e) => return Err(statement_failed(e, stmt_idx, checkout)),
                }
            }
        }
        Ok(finish_result(out, call, insert_id))
    }
}

fn format_row(
    writer: &mut RowWriter<'_>,
    row: mysql::RawRow<'_>,
    output_options: &[SqlOption],
    call: &Call,
    scratch: &mut Vec<u8>,
) -> Result<(), db::RowError> {
    writer.begin_row();
    for (i, cell) in row.enumerate() {
        let (col, cell) = cell?;
        let opt = output_options.get(i).copied().unwrap_or_default();
        let mut cell_result: Result<(), DbError> = Ok(());
        writer.field_with(|out| {
            cell_result = append_custom_cell(
                out,
                col,
                cell,
                &opt,
                &call.strip_chars,
                call.strip_chars_mode,
                scratch,
            )
            .map_err(|e| match e {
                TransformError::Ext(msg) => DbError::ext(msg),
                TransformError::StripFound => {
                    DbError::ext("Bad Character detected from database query")
                }
            });
        });
        cell_result?;
    }
    writer.end_row();
    Ok(())
}

/// Assemble the final wire result. `out` already holds `[1,[` + rows.
/// InsertID wrapping follows the original byte-for-byte:
/// `[1,[<id>,[[...rows...]]]]` (note the nested brackets).
fn finish_result(mut out: Vec<u8>, call: &Call, insert_id: u64) -> Vec<u8> {
    if call.return_insert_id || call.return_insert_id_string {
        // Append the prefix in spare capacity and move it ahead of the rows.
        // The common INSERT with no rows needs no movement.
        let end = out.len();
        let quoted = !call.return_insert_id;
        if quoted {
            out.push(b'"');
        }
        push_u64(&mut out, insert_id);
        if quoted {
            out.push(b'"');
        }
        out.extend_from_slice(b",[");
        let added = out.len() - end;
        out[4..].rotate_right(added);
        out.push(b']');
    }
    out.extend_from_slice(b"]]");
    out
}

impl Protocol for SqlCustomProtocol {
    fn call(&self, input: &[u8], async_: bool) -> Vec<u8> {
        let found = input.iter().position(|b| *b == b':');
        let callname_bytes: &[u8] = match found {
            Some(i) => &input[..i],
            None => input,
        };
        // Borrowed lookup on the valid-UTF-8 fast path (call names are
        // ASCII); the lossy owned key is only built for invalid bytes,
        // preserving the previous lookup semantics exactly. The name is
        // also the slow-log label prefix.
        let call_name: Cow<'_, str> = String::from_utf8_lossy(callname_bytes);
        let call = self.calls.get(call_name.as_ref());
        let call = match call {
            Some(c) => c,
            None => {
                self.logger.info(&format!(
                    "extDB3: SQL_CUSTOM: Error No Custom Call Not Found: Input String {}",
                    String::from_utf8_lossy(input)
                ));
                self.logger.info(&format!(
                    "extDB3: SQL_CUSTOM: Error No Custom Call Not Found: Callname {call_name}"
                ));
                return b"[0,\"Error No Custom Call Not Found\"]".to_vec();
            }
        };

        // Colon mode borrows token slices from `input` (zero-copy); SQF
        // parser mode owns its decoded tokens. Transforms copy only when
        // a conversion actually changes the bytes.
        let tokens: Vec<Cow<'_, [u8]>> = if call.input_sqf_parser {
            let mut toks: Vec<Cow<'_, [u8]>> = vec![Cow::Borrowed(callname_bytes)];
            if let Some(i) = found {
                let mut owned: Vec<Vec<u8>> = Vec::new();
                sqfparser::parse(&input[i + 1..], &mut owned);
                toks.extend(owned.into_iter().map(Cow::Owned));
            }
            toks
        } else {
            input.split(|b| *b == b':').map(Cow::Borrowed).collect()
        };

        let given = tokens.len().saturating_sub(1);
        if tokens.is_empty() || given as i32 != call.highest_input_value {
            let e = DbError::ext(format!(
                "Config Invalid Number Number of Inputs Got {given} Expected {}",
                call.highest_input_value
            ));
            log_error(&self.logger, &e, input);
            return e.error_string().to_vec();
        }

        let mut attempts_left = (call.num_of_retrys.max(0) as usize) + 1;
        let mut reconnected = false;
        loop {
            let mut checkout = match self.pool.checkout(!async_) {
                Ok(c) => c,
                Err(e) => {
                    log_error(&self.logger, &e, input);
                    return e.error_string().to_vec();
                }
            };
            let outcome = if call.prepared {
                self.run_prepared_attempt(&call_name, call, input, &tokens, &mut checkout)
            } else {
                self.run_text_attempt(&call_name, call, input, &tokens, &mut checkout)
            };
            // Checkout drops at the end of the iteration: returns the conn
            // unless marked bad or lost.
            let error = match outcome {
                Ok(bytes) => return bytes,
                Err(AttemptError::Fatal(s)) => return s.to_vec(),
                // Replacing a dead pooled connection is not a retry of the
                // call: repeat once even with `Number of Retrys = 0`.
                Err(AttemptError::DeadConnection(_)) if !reconnected => {
                    reconnected = true;
                    continue;
                }
                Err(AttemptError::DeadConnection(e) | AttemptError::Retryable(e)) => e,
            };
            log_error(&self.logger, &error, input);
            attempts_left -= 1;
            if attempts_left == 0 {
                self.logger.info("extDB3: SQL: Error Max Retrys Reached");
                return error.error_string().to_vec();
            }
        }
    }
}

/// Load from a file path (creates `LoadedCustom`), used by the dispatcher
/// during protocol registration.
pub fn load_from_path(path: &Path) -> Result<LoadedCustom, Vec<String>> {
    let ini = crate::config::load_file(path).map_err(|e| vec![e])?;
    load_config(&ini)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[Default]
Version = 1
Number of Retrys = 2
Strip Chars = ;
Strip Chars Mode = 1

[GetMoney]
SQL1_1 = SELECT money FROM players
SQL1_2 = WHERE uid = $CUSTOM_1$
SQL1_INPUTS = string-1
OUTPUT = string-2,null-3
Prepared Statement = false

[InsertLog]
SQL1_1 = INSERT INTO logs (msg) VALUES (?)
SQL1_INPUTS = string-1
Return InsertID = true
";

    #[test]
    fn loader_sample() {
        let ini = IniFile::parse(SAMPLE).unwrap();
        let loaded = load_config(&ini).expect("valid sample");
        assert_eq!(loaded.prepared_count, 1);
        let get = &loaded.calls["GetMoney"];
        assert!(!get.prepared);
        assert_eq!(get.sql.len(), 1);
        assert_eq!(
            get.sql[0].sql,
            "SELECT money FROM players WHERE uid = $CUSTOM_1$"
        );
        assert_eq!(get.highest_input_value, 1);
        assert_eq!(get.strip_chars, b";".to_vec());
        assert_eq!(get.strip_chars_mode, 1);
        assert_eq!(get.num_of_retrys, 2);
        assert_eq!(get.sql[0].output_options.len(), 2);
        assert!(get.sql[0].output_options[0].stringify);
        assert!(get.sql[0].output_options[1].null_convert);
        let ins = &loaded.calls["InsertLog"];
        assert!(ins.prepared, "default true");
        assert!(ins.return_insert_id);
        // Per-call defaults inherited.
        assert_eq!(ins.strip_chars_mode, 1);
        assert_eq!(ins.num_of_retrys, 2);
    }

    #[test]
    fn loader_unknown_keys_fail() {
        let bad_default = SAMPLE.replace("Strip Chars Mode = 1", "Bogus Key = 1");
        let ini = IniFile::parse(&bad_default).unwrap();
        assert_eq!(
            load_config(&ini).unwrap_err(),
            ["Section Default Unknown Setting: Bogus Key"]
        );
        let bad_call = SAMPLE.replacen(
            "OUTPUT = string-2,null-3",
            "OUTPUT = string-2,null-3\nBogus = x",
            1,
        );
        let ini = IniFile::parse(&bad_call).unwrap();
        assert_eq!(
            load_config(&ini).unwrap_err(),
            ["Section: GetMoney Unknown Setting: Bogus"]
        );
    }

    #[test]
    fn loader_empty_or_odd_values_use_defaults() {
        let text = "\
[Default]
Version = 1
Strip Chars =
Strip Chars Mode =
Number of Retrys = many
Input SQF Parser = maybe

[Call]
SQL1_1 = SELECT 1
Prepared Statement =
Return InsertID = no
Return InsertID String = yes
Strip Chars Mode = x
Number of Retrys = -3
";
        let loaded = load_config(&IniFile::parse(text).unwrap()).expect("must load");
        let call = &loaded.calls["Call"];
        assert!(call.prepared);
        assert!(!call.return_insert_id && !call.return_insert_id_string);
        assert!(!call.input_sqf_parser);
        assert_eq!((call.strip_chars_mode, call.num_of_retrys), (0, 0));
    }

    #[test]
    fn loader_missing_default_fails() {
        let ini = IniFile::parse("[Foo]\nSQL1_1 = SELECT 1\n").unwrap();
        assert!(load_config(&ini).is_err());
    }

    #[test]
    fn loader_unknown_option_fails() {
        let bad = SAMPLE.replace("string-1", "frobnicate-1");
        let ini = IniFile::parse(&bad).unwrap();
        assert!(load_config(&ini).unwrap_err().contains(
            &"Section: GetMoney Unknown INPUT Option: frobnicate in frobnicate-1".into()
        ));
    }

    #[test]
    fn loader_output_time_mysql_escape_accepted() {
        // Deliberate fix: recognised in OUTPUT instead of failing init.
        let ok = SAMPLE.replace("OUTPUT = string-2,null-3", "OUTPUT = time-1,mysql_escape-2");
        let ini = IniFile::parse(&ok).unwrap();
        assert!(load_config(&ini).is_ok());
    }

    #[test]
    fn loader_shared_output_multiple_statements() {
        let text = "\
[Default]
Version = 1

[Multi]
SQL1_1 = SELECT 1
SQL1_INPUTS = string-1
SQL2_1 = SELECT 2 $CUSTOM_1$
SQL2_INPUTS = string-1
OUTPUT = string-9
";
        let ini = IniFile::parse(text).unwrap();
        let loaded = load_config(&ini).unwrap();
        let call = &loaded.calls["Multi"];
        assert_eq!(call.sql.len(), 2);
        assert!(call.sql[0].output_options[0].stringify);
        assert!(call.sql[1].output_options[0].stringify);
    }

    #[test]
    fn single_pass_substitution_no_resubstitution() {
        // Token containing $CUSTOM_2$ must NOT be re-substituted (fix #9).
        let out = substitute_single_pass(
            "A $CUSTOM_1$ B $CUSTOM_2$",
            &[b"$CUSTOM_2$".to_vec(), b"X".to_vec()],
        );
        assert_eq!(out, "A $CUSTOM_2$ B X");
        // Unknown index left literal.
        let out = substitute_single_pass("A $CUSTOM_9$ B", &[b"one".to_vec()]);
        assert_eq!(out, "A $CUSTOM_9$ B");
    }

    #[test]
    fn insert_id_wrapping_shape() {
        // Original byte shape: [1,[<id>,[[rows]]]]
        let mut call = Call {
            prepared: false,
            return_insert_id: true,
            return_insert_id_string: false,
            strip_chars: vec![],
            strip_chars_mode: 0,
            input_sqf_parser: false,
            highest_input_value: 0,
            num_of_retrys: 0,
            sql: vec![],
        };
        let mut out = b"[1,[".to_vec();
        {
            let mut w = RowWriter::new(&mut out);
            w.row(&[b"1".to_vec(), b"2".to_vec()]);
        }
        let finished = finish_result(out, &call, 5);
        assert_eq!(finished, b"[1,[5,[[1,2]]]]");
        call.return_insert_id = false;
        call.return_insert_id_string = true;
        let mut out = b"[1,[".to_vec();
        {
            let mut w = RowWriter::new(&mut out);
            w.row(&[b"1".to_vec()]);
        }
        assert_eq!(finish_result(out, &call, 7), b"[1,[\"7\",[[1]]]]");
        assert_eq!(
            finish_result(result_buffer(), &call, u64::MAX),
            b"[1,[\"18446744073709551615\",[]]]"
        );
        call.return_insert_id = true;
        assert_eq!(finish_result(result_buffer(), &call, 0), b"[1,[0,[]]]");
    }

    #[test]
    fn packaged_example_loads() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/sql_custom/custom.ini");
        let ini = crate::config::load_file(&path).expect("packaged custom.ini readable");
        let loaded = load_config(&ini).expect("packaged custom.ini must validate");
        assert!(!loaded.calls.is_empty());
    }
}
