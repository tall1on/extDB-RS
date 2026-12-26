/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Pure SQF formatters and SQL_CUSTOM option transforms (unit-testable
//! without a database).
//!
//! Unified cell formatting (deliberate fixes vs the original's three
//! separate implementations):
//! - `DATE → [Y,M,D]`, `DATETIME/TIMESTAMP → [Y,M,D,H,M,S]`,
//!   `TIME → [H,M,S]`, all unpadded ints; zero dates → `[]`.
//! - FLOAT/DOUBLE → shortest round-trip decimal (Rust `{}`).
//! - DECIMAL stays as server bytes.
//! - NULL and empty string are distinguished (empty → `""` always).

use crate::beguid::{beguid_from_str, parse_leading_i64};
use crate::db::ColumnType;
use mysql::{RawCell, Value};
use std::borrow::Cow;
use std::ffi::CStr;
use std::fmt::Write as _;

/// Shared `sql_option` struct (port of `mariaDB/abstract.h`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SqlOption {
    pub beguid_convert: bool,
    pub bool_convert: bool,
    pub null_convert: bool,
    pub time_convert: bool,
    pub stringify: bool,
    pub stringify2: bool,
    pub string_add_escape_quotes: bool,
    pub string_remove_escape_quotes: bool,
    pub string_remove_quotes: bool,
    pub mysql_escape: bool,
    pub strip: bool,
    pub value_number: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransformError {
    /// Strip-chars mode 2 on input tokens: abort the whole call.
    StripFound,
    /// Generic extDB3Exception (output strip mode 2, invalid time token…).
    Ext(String),
}

/// Result of an input transform.
#[derive(Debug, Clone, PartialEq)]
pub enum InputValue {
    /// Text-mode substitution bytes / prepared VARCHAR bytes.
    Text(Vec<u8>),
    /// Prepared NULL bind.
    Null,
    /// Prepared DATETIME bind: (year, month, day, hour, minute, second).
    DateTime(u16, u8, u8, u8, u8, u8),
}

// ---------------------------------------------------------------------------
// Byte helpers
// ---------------------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len().saturating_sub(from) {
        return None;
    }
    if needle.len() == 1 {
        haystack[from..]
            .iter()
            .position(|b| *b == needle[0])
            .map(|p| from + p)
    } else {
        haystack[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|p| from + p)
    }
}

/// Cow replace core: borrows `haystack` unchanged when `needle` is absent
/// (the common case for quote transforms), allocates once otherwise.
fn replace_in_cow<'a>(haystack: Cow<'a, [u8]>, needle: &[u8], replacement: &[u8]) -> Cow<'a, [u8]> {
    if needle.is_empty() || needle == replacement {
        return haystack;
    }
    let Some(first) = find_subslice(&haystack, needle, 0) else {
        return haystack;
    };
    let mut out = Vec::with_capacity(haystack.len() + replacement.len());
    let mut cursor = 0usize;
    let mut pos = first;
    loop {
        out.extend_from_slice(&haystack[cursor..pos]);
        out.extend_from_slice(replacement);
        let after = pos + needle.len();
        match find_subslice(&haystack, needle, after) {
            Some(next) => {
                cursor = after;
                pos = next;
            }
            None => {
                out.extend_from_slice(&haystack[after..]);
                return Cow::Owned(out);
            }
        }
    }
}

/// Non-overlapping left-to-right replace (Boost `replace_all` semantics).
pub fn replace_all_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    replace_in_cow(Cow::Borrowed(haystack), needle, replacement).into_owned()
}

/// Cow erase core: borrows unchanged when no needle byte is present.
/// Returns `(result, changed)`.
fn erase_any_cow<'a>(haystack: Cow<'a, [u8]>, needle_set: &[u8]) -> (Cow<'a, [u8]>, bool) {
    if needle_set.is_empty() || !contains_any_byte(&haystack, needle_set) {
        return (haystack, false);
    }
    let out = if needle_set.len() > 8 {
        // Large strip sets: one stack lookup table, single pass.
        let mut table = [false; 256];
        for &b in needle_set {
            table[b as usize] = true;
        }
        haystack
            .iter()
            .copied()
            .filter(|b| !table[*b as usize])
            .collect()
    } else {
        haystack
            .iter()
            .copied()
            .filter(|b| !needle_set.contains(b))
            .collect()
    };
    (Cow::Owned(out), true)
}

pub fn erase_all_bytes(haystack: &[u8], needle: &[u8]) -> Vec<u8> {
    erase_any_cow(Cow::Borrowed(haystack), needle)
        .0
        .into_owned()
}

pub fn contains_any_byte(haystack: &[u8], needle_set: &[u8]) -> bool {
    haystack.iter().any(|b| needle_set.contains(b))
}

fn escape_replacement(b: u8) -> Option<&'static [u8]> {
    Some(match b {
        0 => b"\\0",
        b'\n' => b"\\n",
        b'\r' => b"\\r",
        b'\\' => b"\\\\",
        b'\'' => b"\\'",
        b'"' => b"\\\"",
        0x1A => b"\\Z",
        _ => return None,
    })
}

/// Manual byte escaping for utf8mb4 text queries:
/// `\0 \n \r \\ \' \" \Z` (all ASCII, safe for multibyte UTF-8 content).
/// Cow core: borrows unchanged when no byte needs escaping.
fn mysql_escape_cow<'a>(input: Cow<'a, [u8]>) -> Cow<'a, [u8]> {
    if !input.iter().any(|b| escape_replacement(*b).is_some()) {
        return input;
    }
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input.iter() {
        match escape_replacement(b) {
            Some(rep) => out.extend_from_slice(rep),
            None => out.push(b),
        }
    }
    Cow::Owned(out)
}

pub fn mysql_escape_bytes(input: &[u8]) -> Vec<u8> {
    mysql_escape_cow(Cow::Borrowed(input)).into_owned()
}

fn wrap(data: &[u8], quote: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 2);
    out.push(quote);
    out.extend_from_slice(data);
    out.push(quote);
    out
}

fn wrap_cow<'a>(data: Cow<'a, [u8]>, quote: u8) -> Cow<'a, [u8]> {
    Cow::Owned(wrap(&data, quote))
}

// ---------------------------------------------------------------------------
// Allocation-free scalar formatting (shared by hot paths and the logger)
// ---------------------------------------------------------------------------

/// Append `v` in decimal without allocating (stack digit buffer).
pub(crate) fn push_u64(out: &mut Vec<u8>, v: u64) {
    // Date parts and flags.
    if v < 10 {
        out.push(b'0' + v as u8);
        return;
    }
    if v < 100 {
        out.extend_from_slice(&[b'0' + (v / 10) as u8, b'0' + (v % 10) as u8]);
        return;
    }
    let mut buf = [0u8; 20];
    let mut n = v;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

/// Append `v` in decimal without allocating.
pub(crate) fn push_i64(out: &mut Vec<u8>, v: i64) {
    if v < 0 {
        out.push(b'-');
        push_u64(out, v.unsigned_abs());
    } else {
        push_u64(out, v as u64);
    }
}

/// Append `[a,b,…]` SQF array text for `vals` (empty slice → `[]`).
pub(crate) fn push_int_array(out: &mut Vec<u8>, vals: &[i64]) {
    out.push(b'[');
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        push_i64(out, *v);
    }
    out.push(b']');
}

/// `fmt::Write` adapter over a byte vec (float `Display` streams straight
/// into the destination with no intermediate `String`).
struct VecWriter<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for VecWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

pub(crate) fn push_f32(out: &mut Vec<u8>, v: f32) {
    let _ = write!(VecWriter(out), "{v}");
}

pub(crate) fn push_f64(out: &mut Vec<u8>, v: f64) {
    let _ = write!(VecWriter(out), "{v}");
}

// ---------------------------------------------------------------------------
// Input transforms (SQL_CUSTOM)
// ---------------------------------------------------------------------------

/// Parse an SQF time-array token (`[Y,M,D,H,M,S]`, possibly quote-wrapped
/// by a preceding `string`/`string2` transform) into components. Missing
/// time components are zero, so `[Y,M,D]` is midnight (as the original).
/// Validates ranges the way MySQL DATETIME would accept.
pub fn parse_time_token(token: &[u8]) -> Result<(u16, u8, u8, u8, u8, u8), TransformError> {
    let mut s: &[u8] = token;
    while !s.is_empty() && matches!(s[0], b'"' | b'\'' | b'[') {
        s = &s[1..];
    }
    while !s.is_empty() && matches!(s[s.len() - 1], b'"' | b'\'' | b']') {
        s = &s[..s.len() - 1];
    }
    // Stack array; extra parts are still parsed (and can fail) exactly as
    // the previous Vec version did, only the first six are kept.
    let mut parts = [0i64; 6];
    let mut count = 0usize;
    for part in s.split(|b| *b == b',') {
        if part.is_empty() {
            return Err(TransformError::Ext("Invalid Time Format".into()));
        }
        let value = parse_leading_i64(part).ok_or_else(|| {
            TransformError::Ext(format!(
                "Invalid Time Format: {}",
                String::from_utf8_lossy(token)
            ))
        })?;
        if count < 6 {
            parts[count] = value;
        }
        count += 1;
    }
    if !(3..=6).contains(&count) {
        return Err(TransformError::Ext("Invalid Time Format".into()));
    }
    let (y, mo, d, h, mi, se) = (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
    let valid = (1000..=9999).contains(&y)
        && (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && (0..=23).contains(&h)
        && (0..=59).contains(&mi)
        && (0..=59).contains(&se);
    if !valid {
        return Err(TransformError::Ext(format!(
            "Invalid Time Format: {}",
            String::from_utf8_lossy(token)
        )));
    }
    Ok((y as u16, mo as u8, d as u8, h as u8, mi as u8, se as u8))
}

fn format_time_literal(dt: (u16, u8, u8, u8, u8, u8)) -> Vec<u8> {
    format!(
        "'{:04}-{:02}-{:02} {:02}:{:02}:{:02}'",
        dt.0, dt.1, dt.2, dt.3, dt.4, dt.5
    )
    .into_bytes()
}

/// Apply an input option to a token. Transform order matches the original
/// (strip → beguid → bool → null → remove/add escape quotes → remove quotes
/// → stringify → time → mysql_escape), with the deliberate fixes:
/// text `null` emits SQL `NULL`; text `time` emits a validated
/// `'YYYY-MM-DD HH:MM:SS'` literal; prepared `mysql_escape` is a no-op;
/// strip mode 2 on input aborts in both modes. `string`/`string2` wrap the
/// value in both modes: a prepared `string` input stores the quotes too,
/// which existing extDB3 data and lookups rely on.
pub fn transform_input(
    token: &[u8],
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
    prepared: bool,
) -> Result<InputValue, TransformError> {
    match transform_input_cow(token, opt, strip_chars, strip_mode, prepared)? {
        InputCow::Text(buf) => Ok(InputValue::Text(buf.into_owned())),
        InputCow::Null => Ok(InputValue::Null),
        InputCow::DateTime(y, mo, d, h, mi, se) => Ok(InputValue::DateTime(y, mo, d, h, mi, se)),
    }
}

pub(crate) enum InputCow<'a> {
    Text(Cow<'a, [u8]>),
    Null,
    DateTime(u16, u8, u8, u8, u8, u8),
}

/// Cow core of [`transform_input`]: unchanged tokens stay borrowed; each
/// step allocates only if it actually changes the bytes.
pub(crate) fn transform_input_cow<'a>(
    token: &'a [u8],
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
    prepared: bool,
) -> Result<InputCow<'a>, TransformError> {
    let mut buf: Cow<'a, [u8]> = Cow::Borrowed(token);
    if opt.strip {
        let (stripped, changed) = erase_any_cow(buf, strip_chars);
        if changed {
            if strip_mode == 2 {
                return Err(TransformError::StripFound);
            }
            buf = stripped;
        } else {
            buf = stripped;
        }
    }
    if opt.beguid_convert {
        buf = Cow::Owned(beguid_from_str(&buf).into_bytes());
    }
    if opt.bool_convert {
        // Directionality is intentional in the original and preserved:
        // text mode "1"->true / else false; prepared mode "true"->1 / else 0.
        buf = if prepared {
            if buf.eq_ignore_ascii_case(b"true") {
                Cow::Borrowed(b"1")
            } else {
                Cow::Borrowed(b"0")
            }
        } else if *buf == *b"1" {
            Cow::Borrowed(b"true")
        } else {
            Cow::Borrowed(b"false")
        };
    }
    let mut is_null = false;
    if opt.null_convert && buf.is_empty() {
        is_null = true;
        if !prepared {
            buf = Cow::Borrowed(b"NULL");
        }
    }
    if opt.string_remove_escape_quotes {
        buf = replace_in_cow(buf, b"\"\"", b"\"");
    }
    if opt.string_add_escape_quotes {
        buf = replace_in_cow(buf, b"\"", b"\"\"");
    }
    if opt.string_remove_quotes {
        buf = erase_any_cow(buf, b"\"'").0;
    }
    if opt.stringify {
        buf = wrap_cow(buf, b'"');
    }
    if opt.stringify2 {
        buf = wrap_cow(buf, b'\'');
    }
    if opt.time_convert {
        let dt = parse_time_token(&buf)?;
        return Ok(if prepared {
            InputCow::DateTime(dt.0, dt.1, dt.2, dt.3, dt.4, dt.5)
        } else {
            InputCow::Text(Cow::Owned(format_time_literal(dt)))
        });
    }
    if !prepared && opt.mysql_escape {
        buf = mysql_escape_cow(buf);
    }
    if prepared && is_null {
        return Ok(InputCow::Null);
    }
    Ok(InputCow::Text(buf))
}

// ---------------------------------------------------------------------------
// Output transforms (SQL_CUSTOM)
// ---------------------------------------------------------------------------

/// Apply an output option to a raw cell text. Order matches the original:
/// strip → beguid → bool → remove/add escape quotes → remove quotes
/// (deliberate fix: actually applied) → stringify. `time`/`mysql_escape`
/// in OUTPUT lists are recognised in the config but ignored here.
pub fn transform_output(
    raw: &[u8],
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
) -> Result<Vec<u8>, TransformError> {
    Ok(transform_output_cow(Cow::Borrowed(raw), opt, strip_chars, strip_mode)?.into_owned())
}

/// Cow core of [`transform_output`]: borrows `raw` when no option changes
/// it, so the per-cell hot path copies exactly once (into the output).
pub(crate) fn transform_output_cow<'a>(
    raw: Cow<'a, [u8]>,
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
) -> Result<Cow<'a, [u8]>, TransformError> {
    let mut buf = raw;
    if opt.strip {
        let (stripped, changed) = erase_any_cow(buf, strip_chars);
        if changed && strip_mode == 2 {
            return Err(TransformError::Ext(
                "Bad Character detected from database query".into(),
            ));
        }
        buf = stripped;
    }
    if opt.beguid_convert {
        buf = Cow::Owned(beguid_from_str(&buf).into_bytes());
    }
    if opt.bool_convert {
        buf = if *buf == *b"1" {
            Cow::Borrowed(b"true")
        } else {
            Cow::Borrowed(b"false")
        };
    }
    if opt.string_remove_escape_quotes {
        buf = replace_in_cow(buf, b"\"\"", b"\"");
    }
    if opt.string_add_escape_quotes {
        buf = replace_in_cow(buf, b"\"", b"\"\"");
    }
    if opt.string_remove_quotes {
        buf = erase_any_cow(buf, b"\"'").0;
    }
    if opt.stringify {
        buf = wrap_cow(buf, b'"');
    }
    if opt.stringify2 {
        buf = wrap_cow(buf, b'\'');
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Cell formatting (unified)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum CellKind {
    Null,
    /// Already-formatted SQF array text, e.g. `[2024,1,2]` or `[]`.
    Array(Vec<u8>),
    /// Raw text (server bytes / shortest decimal / decoded binary value).
    Text(Vec<u8>),
}

fn fmt_ints(vals: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    push_int_array(&mut out, vals);
    out
}

/// Date/time array components held on the stack (never heap-allocated on
/// the per-cell hot path); `len == 0` renders as `[]` (zero dates).
#[derive(Debug, Clone, Copy)]
struct SmallInts {
    vals: [i64; 6],
    len: u8,
}

impl SmallInts {
    fn empty() -> SmallInts {
        SmallInts {
            vals: [0; 6],
            len: 0,
        }
    }
    fn from_slice(vals: &[i64]) -> SmallInts {
        let mut arr = [0i64; 6];
        arr[..vals.len()].copy_from_slice(vals);
        SmallInts {
            vals: arr,
            len: vals.len() as u8,
        }
    }
    fn as_slice(&self) -> &[i64] {
        &self.vals[..self.len as usize]
    }
}

fn time_vals(neg: bool, total_hours: i64, minutes: i64, seconds: i64) -> SmallInts {
    let (mut h, mut m, mut s) = (total_hours, minutes, seconds);
    if neg {
        if h != 0 {
            h = -h;
        } else if m != 0 {
            m = -m;
        } else if s != 0 {
            s = -s;
        }
    }
    SmallInts::from_slice(&[h, m, s])
}

fn parse_leading_u32(bytes: &[u8]) -> Option<u32> {
    let v = parse_leading_i64(bytes)?;
    if v < 0 || v > u32::MAX as i64 {
        return None;
    }
    Some(v as u32)
}

/// Value of `N` ASCII digits; `None` if there is anything else.
fn fixed_digits<const N: usize>(bytes: &[u8; N]) -> Option<i64> {
    let mut v = 0;
    for b in bytes {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        v = v * 10 + i64::from(d);
    }
    Some(v)
}

/// `YYYY-MM-DD`, the way the server writes every date.
fn fixed_date(b: &[u8; 10]) -> Option<[i64; 3]> {
    let [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1] = *b else {
        return None;
    };
    Some([
        fixed_digits(&[y0, y1, y2, y3])?,
        fixed_digits(&[m0, m1])?,
        fixed_digits(&[d0, d1])?,
    ])
}

/// Fast path of [`parse_date_vals`]; `None` leaves it to the general one.
fn fixed_date_vals(bytes: &[u8]) -> Option<SmallInts> {
    Some(match fixed_date(bytes.try_into().ok()?)? {
        [0, 0, 0] => SmallInts::empty(),
        date => SmallInts::from_slice(&date),
    })
}

/// Fast path of [`parse_datetime_vals`] for `YYYY-MM-DD HH:MM:SS`, with or
/// without a fraction; `None` leaves it to the general one.
fn fixed_datetime_vals(bytes: &[u8]) -> Option<SmallInts> {
    let (date, rest) = bytes.split_first_chunk::<10>()?;
    let (time, fraction) = rest.split_first_chunk::<9>()?;
    let [b' ' | b'T', h0, h1, b':', m0, m1, b':', s0, s1] = *time else {
        return None;
    };
    if !matches!(fraction.first(), None | Some(b'.')) {
        return None;
    }
    let [y, m, d] = fixed_date(date)?;
    let h = fixed_digits(&[h0, h1])?;
    let mi = fixed_digits(&[m0, m1])?;
    let s = fixed_digits(&[s0, s1])?;
    Some(if (y, m, d) == (0, 0, 0) {
        SmallInts::empty()
    } else {
        SmallInts::from_slice(&[y, m, d, h, mi, s])
    })
}

/// Whether parsing `b` as a float and printing the shortest text for it
/// gives `b` again, so that it can be copied. True for plain decimals of up
/// to `digits` significant digits (15 for `f64`, 6 for `f32`): no two of
/// them share a float, so none has a shorter text. May say no needlessly.
fn is_shortest_decimal(b: &[u8], digits: usize) -> bool {
    let b = b.strip_prefix(b"-").unwrap_or(b);
    // The length keeps the value far away from the subnormal range.
    if b.is_empty() || b.len() > 24 {
        return false;
    }
    let mut point = None;
    let mut significant = 0;
    for (i, c) in b.iter().enumerate() {
        match c {
            b'0' if significant == 0 => {}
            b'0'..=b'9' => significant += 1,
            b'.' if point.is_none() => point = Some(i),
            _ => return false,
        }
    }
    let whole = point.unwrap_or(b.len());
    significant <= digits
        && whole > 0
        && (whole == 1 || b[0] != b'0')
        && (point.is_none() || !matches!(b[b.len() - 1], b'0' | b'.'))
}

fn parse_date_vals(bytes: &[u8]) -> SmallInts {
    let mut it = bytes.split(|b| *b == b'-');
    let (Some(p0), Some(p1), Some(p2)) = (it.next(), it.next(), it.next()) else {
        return SmallInts::empty();
    };
    if it.next().is_some() {
        return SmallInts::empty();
    }
    let (y, m, d) = match (
        parse_leading_u32(p0),
        parse_leading_u32(p1),
        parse_leading_u32(p2),
    ) {
        (Some(y), Some(m), Some(d)) => (y, m, d),
        _ => return SmallInts::empty(),
    };
    if y == 0 && m == 0 && d == 0 {
        return SmallInts::empty();
    }
    SmallInts::from_slice(&[y as i64, m as i64, d as i64])
}

fn parse_datetime_vals(bytes: &[u8]) -> SmallInts {
    let Some(sep) = bytes.iter().position(|b| *b == b' ' || *b == b'T') else {
        return SmallInts::empty();
    };
    let (date_part, time_part) = (&bytes[..sep], &bytes[sep + 1..]);
    let mut dit = date_part.split(|b| *b == b'-');
    let (Some(d0), Some(d1), Some(d2)) = (dit.next(), dit.next(), dit.next()) else {
        return SmallInts::empty();
    };
    if dit.next().is_some() {
        return SmallInts::empty();
    }
    // At least three time components; any further components are ignored,
    // exactly as the previous `.len() < 3` check behaved.
    let mut tit = time_part.split(|b| *b == b':');
    let (Some(t0), Some(t1), Some(t2)) = (tit.next(), tit.next(), tit.next()) else {
        return SmallInts::empty();
    };
    let parsed = (
        parse_leading_u32(d0),
        parse_leading_u32(d1),
        parse_leading_u32(d2),
        parse_leading_u32(t0),
        parse_leading_u32(t1),
        parse_leading_u32(t2),
    );
    let (y, m, d, h, mi, se) = match parsed {
        (Some(y), Some(m), Some(d), Some(h), Some(mi), Some(se)) => (y, m, d, h, mi, se),
        _ => return SmallInts::empty(),
    };
    if y == 0 && m == 0 && d == 0 {
        return SmallInts::empty();
    }
    SmallInts::from_slice(&[y as i64, m as i64, d as i64, h as i64, mi as i64, se as i64])
}

fn parse_time_vals(bytes: &[u8]) -> SmallInts {
    let (neg, rest) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let mut it = rest.split(|b| *b == b':');
    let (Some(p0), Some(p1), Some(p2)) = (it.next(), it.next(), it.next()) else {
        return SmallInts::empty();
    };
    if it.next().is_some() {
        return SmallInts::empty();
    }
    let (h, m, s) = match (
        parse_leading_u32(p0),
        parse_leading_u32(p1),
        parse_leading_u32(p2),
    ) {
        (Some(h), Some(m), Some(s)) => (h, m, s),
        _ => return SmallInts::empty(),
    };
    time_vals(neg, h as i64, m as i64, s as i64)
}

/// Borrowed single-source cell classification for the append hot paths.
/// `Text` borrows the driver's byte buffer; numerics stay typed so writers
/// can format them with zero intermediate allocation.
#[derive(Debug, Clone, Copy)]
enum CellRef<'a> {
    Null,
    Text(&'a [u8]),
    Array(SmallInts),
    Int(i64),
    UInt(u64),
    Float(f32),
    Double(f64),
}

fn resolve_cell<'a>(col: ColumnType, cell: RawCell<'a>) -> CellRef<'a> {
    use ColumnType::*;
    match cell {
        RawCell::Null => CellRef::Null,
        RawCell::Date(y, mo, d, h, mi, se) => {
            let zero_date = y == 0 && mo == 0 && d == 0;
            match col {
                MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => {
                    if zero_date {
                        CellRef::Array(SmallInts::empty())
                    } else {
                        CellRef::Array(SmallInts::from_slice(&[y as i64, mo as i64, d as i64]))
                    }
                }
                MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => {
                    CellRef::Array(time_vals(false, h as i64, mi as i64, se as i64))
                }
                _ => {
                    if zero_date {
                        CellRef::Array(SmallInts::empty())
                    } else if col == MYSQL_TYPE_YEAR {
                        CellRef::UInt(y as u64)
                    } else {
                        CellRef::Array(SmallInts::from_slice(&[
                            y as i64, mo as i64, d as i64, h as i64, mi as i64, se as i64,
                        ]))
                    }
                }
            }
        }
        RawCell::Time(neg, days, h, m, s) => CellRef::Array(time_vals(
            neg,
            (days as i64) * 24 + h as i64,
            m as i64,
            s as i64,
        )),
        RawCell::Float(f) => CellRef::Float(f),
        RawCell::Double(f) => CellRef::Double(f),
        RawCell::Int(i) => CellRef::Int(i),
        RawCell::UInt(u) => CellRef::UInt(u),
        RawCell::Bytes(b) => match col {
            MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => {
                CellRef::Array(fixed_date_vals(b).unwrap_or_else(|| parse_date_vals(b)))
            }
            MYSQL_TYPE_DATETIME
            | MYSQL_TYPE_DATETIME2
            | MYSQL_TYPE_TIMESTAMP
            | MYSQL_TYPE_TIMESTAMP2 => {
                CellRef::Array(fixed_datetime_vals(b).unwrap_or_else(|| parse_datetime_vals(b)))
            }
            MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => CellRef::Array(parse_time_vals(b)),
            MYSQL_TYPE_FLOAT if is_shortest_decimal(b, 6) => CellRef::Text(b),
            MYSQL_TYPE_DOUBLE if is_shortest_decimal(b, 15) => CellRef::Text(b),
            MYSQL_TYPE_FLOAT => match std::str::from_utf8(b)
                .ok()
                .and_then(|s| s.parse::<f32>().ok())
            {
                Some(f) => CellRef::Float(f),
                None => CellRef::Text(b),
            },
            MYSQL_TYPE_DOUBLE => match std::str::from_utf8(b)
                .ok()
                .and_then(|s| s.parse::<f64>().ok())
            {
                Some(f) => CellRef::Double(f),
                None => CellRef::Text(b),
            },
            // Digits only, never a NUL.
            MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_YEAR
            | MYSQL_TYPE_NEWDECIMAL => CellRef::Text(b),
            // C-string semantics of the original: a cell ends at its first
            // NUL. BIT(1) = 0 is a single NUL byte and becomes `""`; a raw
            // NUL in the reply would cut it off at the FFI boundary.
            _ => CellRef::Text(match CStr::from_bytes_until_nul(b) {
                Ok(text) => text.to_bytes(),
                Err(_) => b,
            }),
        },
    }
}

fn push_numeric(out: &mut Vec<u8>, cell: &CellRef<'_>) {
    match cell {
        CellRef::Int(i) => push_i64(out, *i),
        CellRef::UInt(u) => push_u64(out, *u),
        CellRef::Float(f) => push_f32(out, *f),
        CellRef::Double(f) => push_f64(out, *f),
        _ => unreachable!("push_numeric on non-numeric cell"),
    }
}

/// Unified raw cell classification from a driver value + column type.
/// Compatibility wrapper over [`resolve_cell`] (owned form).
pub fn cell_kind(col: ColumnType, value: &Value) -> CellKind {
    match resolve_cell(col, value.into()) {
        CellRef::Null => CellKind::Null,
        CellRef::Text(b) => CellKind::Text(b.to_vec()),
        CellRef::Array(vals) => CellKind::Array(fmt_ints(vals.as_slice())),
        numeric @ (CellRef::Int(_) | CellRef::UInt(_) | CellRef::Float(_) | CellRef::Double(_)) => {
            let mut out = Vec::with_capacity(24);
            push_numeric(&mut out, &numeric);
            CellKind::Text(out)
        }
    }
}

/// Append an SQL-protocol cell directly to `out` (hot path: zero allocs).
/// `string_mode`: 1 → `"`-quote VAR_STRING, 2 → `'`-quote VAR_STRING,
/// 0 → raw. NULL → `objNull` iff `null_obj`, else `""`. Empty strings are
/// always `""` (never conflated with NULL).
pub(crate) fn append_sql_cell(
    out: &mut Vec<u8>,
    col: ColumnType,
    cell: RawCell<'_>,
    string_mode: u8,
    null_obj: bool,
) {
    match resolve_cell(col, cell) {
        CellRef::Null => {
            if null_obj {
                out.extend_from_slice(b"objNull");
            } else {
                out.extend_from_slice(b"\"\"");
            }
        }
        CellRef::Array(vals) => push_int_array(out, vals.as_slice()),
        CellRef::Text(b) => {
            if b.is_empty() {
                out.extend_from_slice(b"\"\"");
            } else if col == ColumnType::MYSQL_TYPE_VAR_STRING && string_mode != 0 {
                let quote = if string_mode == 1 { b'"' } else { b'\'' };
                out.push(quote);
                out.extend_from_slice(b);
                out.push(quote);
            } else {
                out.extend_from_slice(b);
            }
        }
        numeric @ (CellRef::Int(_) | CellRef::UInt(_) | CellRef::Float(_) | CellRef::Double(_)) => {
            // Preserve the legacy quoting rule for typed numerics too
            // (only reachable with a VAR_STRING column type).
            if col == ColumnType::MYSQL_TYPE_VAR_STRING && string_mode != 0 {
                let quote = if string_mode == 1 { b'"' } else { b'\'' };
                out.push(quote);
                push_numeric(out, &numeric);
                out.push(quote);
            } else {
                push_numeric(out, &numeric);
            }
        }
    }
}

/// SQL-protocol cell formatting. Compatibility wrapper over
/// [`append_sql_cell`].
pub fn format_sql_cell(col: ColumnType, value: &Value, string_mode: u8, null_obj: bool) -> Vec<u8> {
    let mut out = Vec::new();
    append_sql_cell(&mut out, col, value.into(), string_mode, null_obj);
    out
}

/// Append a SQL_CUSTOM cell directly to `out` (hot path). `scratch` is a
/// caller-owned reused buffer for formatting typed numerics before the
/// output transforms run over them. NULL handling first, date/time arrays
/// pass through untransformed, text runs through the output transforms.
pub(crate) fn append_custom_cell(
    out: &mut Vec<u8>,
    col: ColumnType,
    cell: RawCell<'_>,
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
    scratch: &mut Vec<u8>,
) -> Result<(), TransformError> {
    let cell = resolve_cell(col, cell);
    // Write plain and quoted values in place. Only transformations
    // that inspect the bytes need a separate numeric scratch buffer.
    if !(matches!(cell, CellRef::Null | CellRef::Array(_))
        || opt.strip
        || opt.beguid_convert
        || opt.bool_convert
        || opt.string_remove_escape_quotes
        || opt.string_add_escape_quotes
        || opt.string_remove_quotes)
    {
        if opt.stringify2 {
            out.push(b'\'');
        }
        if opt.stringify {
            out.push(b'"');
        }
        if let CellRef::Text(bytes) = cell {
            out.extend_from_slice(bytes);
        } else {
            push_numeric(out, &cell);
        }
        if opt.stringify {
            out.push(b'"');
        }
        if opt.stringify2 {
            out.push(b'\'');
        }
        return Ok(());
    }
    match cell {
        CellRef::Null => {
            out.extend_from_slice(if opt.null_convert {
                b"objNull"
            } else {
                b"\"\""
            });
            Ok(())
        }
        CellRef::Array(vals) => {
            push_int_array(out, vals.as_slice());
            Ok(())
        }
        CellRef::Text(b) => {
            let transformed = transform_output_cow(Cow::Borrowed(b), opt, strip_chars, strip_mode)?;
            out.extend_from_slice(&transformed);
            Ok(())
        }
        numeric @ (CellRef::Int(_) | CellRef::UInt(_) | CellRef::Float(_) | CellRef::Double(_)) => {
            scratch.clear();
            push_numeric(scratch, &numeric);
            let transformed =
                transform_output_cow(Cow::Borrowed(scratch), opt, strip_chars, strip_mode)?;
            out.extend_from_slice(&transformed);
            Ok(())
        }
    }
}

/// SQL_CUSTOM cell formatting with output options. Compatibility wrapper
/// over [`append_custom_cell`].
pub fn format_custom_cell(
    col: ColumnType,
    value: &Value,
    opt: &SqlOption,
    strip_chars: &[u8],
    strip_mode: i32,
) -> Result<Vec<u8>, TransformError> {
    let mut out = Vec::new();
    let mut scratch = Vec::new();
    append_custom_cell(
        &mut out,
        col,
        value.into(),
        opt,
        strip_chars,
        strip_mode,
        &mut scratch,
    )?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Result assembly
// ---------------------------------------------------------------------------

/// Reserve room for a typical result of a few rows, so that it does not have
/// to grow several times.
pub(crate) fn result_buffer() -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(b"[1,[");
    out
}

/// Streams formatted rows into a `[1,[`-opened output buffer. Fields are
/// written incrementally via [`RowWriter::field_with`] so hot paths never
/// materialize a `Vec<Vec<u8>>` per row; a field that writes nothing is
/// rendered as `""` (legacy empty-field rule).
pub struct RowWriter<'a> {
    out: &'a mut Vec<u8>,
    first_row: bool,
    first_field: bool,
}

impl<'a> RowWriter<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> RowWriter<'a> {
        RowWriter {
            out,
            first_row: true,
            first_field: true,
        }
    }

    pub fn begin_row(&mut self) {
        if !self.first_row {
            self.out.push(b',');
        }
        self.first_row = false;
        self.first_field = true;
        self.out.push(b'[');
    }

    /// Write one field by appending to the buffer directly. If the closure
    /// writes nothing, `""` is emitted (legacy empty-field semantics).
    pub fn field_with(&mut self, write: impl FnOnce(&mut Vec<u8>)) {
        if !self.first_field {
            self.out.push(b',');
        }
        self.first_field = false;
        let start = self.out.len();
        write(self.out);
        if self.out.len() == start {
            self.out.extend_from_slice(b"\"\"");
        }
    }

    /// Write one already-materialized field (compatibility convenience).
    pub fn field(&mut self, bytes: &[u8]) {
        self.field_with(|out| out.extend_from_slice(bytes));
    }

    pub fn end_row(&mut self) {
        self.out.push(b']');
    }

    pub fn row(&mut self, fields: &[Vec<u8>]) {
        self.begin_row();
        for field in fields {
            self.field(field);
        }
        self.end_row();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt() -> SqlOption {
        SqlOption::default()
    }

    /// Small deterministic generator (xorshift) for the comparisons below.
    fn random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn small_numbers_print_like_std() {
        for v in (0..2000).chain([u64::MAX, u64::MAX - 1, 10_000_000_000]) {
            let mut out = Vec::new();
            push_u64(&mut out, v);
            assert_eq!(out, v.to_string().as_bytes());
        }
        let mut out = Vec::new();
        push_int_array(&mut out, &[0, 9, 10, 99, 100, -1, -10, i64::MIN]);
        assert_eq!(out, b"[0,9,10,99,100,-1,-10,-9223372036854775808]");
    }

    /// The fast path must agree with the general parser on everything it
    /// accepts, and must accept what servers send.
    #[test]
    fn fixed_dates_match_the_general_parser() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        let base: &[&[u8]] = &[
            b"2024-02-09 01:02:03",
            b"2024-02-09T23:59:59.123456",
            b"0000-00-00 00:00:00",
            b"0000-00-00 11:12:13",
            b"2024-00-00 00:00:00",
            b"2024-02-09",
            b"0000-00-00",
        ];
        for text in base {
            let hit = fixed_date_vals(text).or_else(|| fixed_datetime_vals(text));
            assert!(hit.is_some(), "{}", String::from_utf8_lossy(text));
        }
        for i in 0..400_000 {
            let mut text = base[i % base.len()].to_vec();
            for _ in 0..random(&mut seed) % 4 {
                let at = random(&mut seed) as usize % text.len();
                let with = b"0123456789-: T.+x"[random(&mut seed) as usize % 17];
                match random(&mut seed) % 4 {
                    0 => text.insert(at, with),
                    1 if text.len() > 1 => drop(text.remove(at)),
                    _ => text[at] = with,
                }
            }
            let shown = String::from_utf8_lossy(&text);
            if let Some(fast) = fixed_date_vals(&text) {
                assert_eq!(
                    fast.as_slice(),
                    parse_date_vals(&text).as_slice(),
                    "{shown}"
                );
            }
            if let Some(fast) = fixed_datetime_vals(&text) {
                let general = parse_datetime_vals(&text);
                assert_eq!(fast.as_slice(), general.as_slice(), "{shown}");
            }
        }
    }

    /// Copied float text must be what parsing and printing would give.
    #[test]
    fn copied_floats_match_parse_and_print() {
        fn check(text: &str) {
            if is_shortest_decimal(text.as_bytes(), 15) {
                assert_eq!(text.parse::<f64>().unwrap().to_string(), text);
            }
            if is_shortest_decimal(text.as_bytes(), 6) {
                assert_eq!(text.parse::<f32>().unwrap().to_string(), text);
            }
        }
        for text in ["0", "-0", "1", "0.873", "-12.5", "100", "123456789012.345"] {
            assert!(is_shortest_decimal(text.as_bytes(), 15), "{text}");
            check(text);
        }
        for text in [
            "",
            "-",
            ".",
            "-.5",
            ".5",
            "1.",
            "1.0",
            "0.10",
            "007",
            "00",
            "+1",
            "1e5",
            "5.4e-18",
            "nan",
            "inf",
            "1.2.3",
            " 1",
            "1 ",
            "1234567890.123456",
            "0.1\0",
        ] {
            assert!(!is_shortest_decimal(text.as_bytes(), 15), "{text}");
        }
        assert!(is_shortest_decimal(b"1234.57", 6));
        assert!(!is_shortest_decimal(b"1234.567", 6));
        let mut seed = 0x2545_f491_4f6c_dd1d;
        for _ in 0..400_000 {
            let digits = random(&mut seed) % 10u64.pow(1 + (random(&mut seed) % 16) as u32);
            let mut text = digits.to_string();
            let zeros = (random(&mut seed) % 8) as usize;
            if random(&mut seed).is_multiple_of(4) {
                text = format!("0.{}{text}", "0".repeat(zeros));
            } else {
                text.insert(random(&mut seed) as usize % text.len() + 1, '.');
            }
            check(&text);
            check(&format!("-{text}"));
            check(text.trim_end_matches('.'));
        }
    }

    #[test]
    fn sql_cell_null_vs_empty() {
        // NULL + null mode -> objNull; NULL without -> ""
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &Value::NULL, 1, true),
            b"objNull"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &Value::NULL, 1, false),
            b"\"\""
        );
        // Empty string + null mode -> "" (deliberate fix, no conflation)
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                &Value::Bytes(vec![]),
                1,
                true
            ),
            b"\"\""
        );
        // VAR_STRING quoting modes
        let v = Value::Bytes(b"abc".to_vec());
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &v, 1, false),
            b"\"abc\""
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &v, 2, false),
            b"'abc'"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &v, 0, false),
            b"abc"
        );
        // Non-VAR_STRING types are not quoted even in TEXT mode.
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_STRING, &v, 1, false),
            b"abc"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_JSON, &v, 1, false),
            b"abc"
        );
    }

    #[test]
    fn sql_cell_dates_and_zero() {
        let d = Value::Date(2024, 2, 29, 0, 0, 0, 0);
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DATE, &d, 0, false),
            b"[2024,2,29]"
        );
        let dt = Value::Date(2024, 2, 29, 1, 2, 3, 0);
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DATETIME, &dt, 0, false),
            b"[2024,2,29,1,2,3]"
        );
        let zero = Value::Date(0, 0, 0, 0, 0, 0, 0);
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DATE, &zero, 0, false),
            b"[]"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DATETIME, &zero, 0, false),
            b"[]"
        );
        // Text-protocol bytes.
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_DATE,
                &Value::Bytes(b"2024-02-29".to_vec()),
                0,
                false
            ),
            b"[2024,2,29]"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_DATE,
                &Value::Bytes(b"0000-00-00".to_vec()),
                0,
                false
            ),
            b"[]"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_TIMESTAMP,
                &Value::Bytes(b"2024-02-29 01:02:03".to_vec()),
                0,
                false
            ),
            b"[2024,2,29,1,2,3]"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_TIME,
                &Value::Bytes(b"838:59:59".to_vec()),
                0,
                false
            ),
            b"[838,59,59]"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_TIME,
                &Value::Bytes(b"00:00:00".to_vec()),
                0,
                false
            ),
            b"[0,0,0]"
        );
    }

    #[test]
    fn sql_cell_numbers() {
        // Shortest round-trip (deliberate fix vs std::to_string "1.500000").
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_FLOAT, &Value::Float(1.5), 0, false),
            b"1.5"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DOUBLE, &Value::Double(1.5), 0, false),
            b"1.5"
        );
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_DOUBLE, &Value::Double(0.1), 0, false),
            b"0.1"
        );
        // Text FLOAT bytes re-formatted shortest.
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_FLOAT,
                &Value::Bytes(b"1.500000".to_vec()),
                0,
                false
            ),
            b"1.5"
        );
        // DECIMAL stays as server bytes in both paths.
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_NEWDECIMAL,
                &Value::Bytes(b"123.4500".to_vec()),
                0,
                false
            ),
            b"123.4500"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_LONGLONG,
                &Value::UInt(u64::MAX),
                0,
                false
            ),
            b"18446744073709551615"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_TIME,
                &Value::Time(true, 0, 1, 2, 3, 0),
                0,
                false
            ),
            b"[-1,2,3]"
        );
        assert_eq!(
            format_sql_cell(
                ColumnType::MYSQL_TYPE_TIME,
                &Value::Time(false, 2, 3, 4, 5, 0),
                0,
                false
            ),
            b"[51,4,5]"
        );
    }

    #[test]
    fn cells_end_at_first_nul() {
        // BIT(1) = 0 arrives as one NUL byte; it must never reach the reply.
        let bit0 = Value::Bytes(vec![0]);
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_BIT, &bit0, 0, false),
            b"\"\""
        );
        let embedded = Value::Bytes(b"a\0b".to_vec());
        assert_eq!(
            format_sql_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &embedded, 1, false),
            b"\"a\""
        );
        let mut o = opt();
        o.stringify = true;
        assert_eq!(
            format_custom_cell(ColumnType::MYSQL_TYPE_BLOB, &embedded, &o, b"", 0),
            Ok(b"\"a\"".to_vec())
        );
    }

    #[test]
    fn input_transforms() {
        // bool text mode: "1" -> true, anything else -> false
        let mut o = opt();
        o.bool_convert = true;
        o.value_number = 1;
        assert_eq!(
            transform_input(b"1", &o, b"", 0, false),
            Ok(InputValue::Text(b"true".to_vec()))
        );
        assert_eq!(
            transform_input(b"0", &o, b"", 0, false),
            Ok(InputValue::Text(b"false".to_vec()))
        );
        // bool prepared mode directionality: "true"->1, else 0 (original).
        let mut o = opt();
        o.bool_convert = true;
        assert_eq!(
            transform_input(b"true", &o, b"", 0, true),
            Ok(InputValue::Text(b"1".to_vec()))
        );
        assert_eq!(
            transform_input(b"1", &o, b"", 0, true),
            Ok(InputValue::Text(b"0".to_vec()))
        );
        // null text -> SQL NULL; prepared -> Null value
        let mut o = opt();
        o.null_convert = true;
        assert_eq!(
            transform_input(b"", &o, b"", 0, false),
            Ok(InputValue::Text(b"NULL".to_vec()))
        );
        assert_eq!(transform_input(b"", &o, b"", 0, true), Ok(InputValue::Null));
        assert_eq!(
            transform_input(b"x", &o, b"", 0, false),
            Ok(InputValue::Text(b"x".to_vec()))
        );
        // stringify/stringify2
        let mut o = opt();
        o.stringify = true;
        assert_eq!(
            transform_input(b"abc", &o, b"", 0, false),
            Ok(InputValue::Text(b"\"abc\"".to_vec()))
        );
        let mut o = opt();
        o.stringify2 = true;
        assert_eq!(
            transform_input(b"abc", &o, b"", 0, false),
            Ok(InputValue::Text(b"'abc'".to_vec()))
        );
        // Prepared mode binds the quotes as part of the value (original).
        let mut o = opt();
        o.stringify = true;
        assert_eq!(
            transform_input(b"abc", &o, b"", 0, true),
            Ok(InputValue::Text(b"\"abc\"".to_vec()))
        );
        let mut o = opt();
        o.stringify2 = true;
        assert_eq!(
            transform_input(b"abc", &o, b"", 0, true),
            Ok(InputValue::Text(b"'abc'".to_vec()))
        );
        // remove/add escape quotes + remove_quotes
        let mut o = opt();
        o.string_remove_escape_quotes = true;
        assert_eq!(
            transform_input(b"a\"\"b", &o, b"", 0, false),
            Ok(InputValue::Text(b"a\"b".to_vec()))
        );
        let mut o = opt();
        o.string_add_escape_quotes = true;
        assert_eq!(
            transform_input(b"a\"b", &o, b"", 0, false),
            Ok(InputValue::Text(b"a\"\"b".to_vec()))
        );
        let mut o = opt();
        o.string_remove_quotes = true;
        assert_eq!(
            transform_input(b"a'b\"c", &o, b"", 0, false),
            Ok(InputValue::Text(b"abc".to_vec()))
        );
        // beguid on garbage -> "ERROR"
        let mut o = opt();
        o.beguid_convert = true;
        assert_eq!(
            transform_input(b"xyz", &o, b"", 0, false),
            Ok(InputValue::Text(b"ERROR".to_vec()))
        );
        assert_eq!(
            transform_input(b"76561197960287930", &o, b"", 0, false),
            Ok(InputValue::Text(
                b"a357f31c8335a5263e0d816e64445b6a".to_vec()
            ))
        );
    }

    #[test]
    fn input_strip_modes() {
        let mut o = opt();
        o.strip = true;
        // mode 0 and 1: silently stripped / logged-only semantics -> stripped value
        assert_eq!(
            transform_input(b"a;b;c", &o, b";", 0, false),
            Ok(InputValue::Text(b"abc".to_vec()))
        );
        assert_eq!(
            transform_input(b"a;b;c", &o, b";", 1, false),
            Ok(InputValue::Text(b"abc".to_vec()))
        );
        // mode 2 aborts in both modes (deliberate fix)
        assert_eq!(
            transform_input(b"a;b", &o, b";", 2, false),
            Err(TransformError::StripFound)
        );
        assert_eq!(
            transform_input(b"a;b", &o, b";", 2, true),
            Err(TransformError::StripFound)
        );
        // no strip chars present -> no error even in mode 2
        assert_eq!(
            transform_input(b"abc", &o, b";", 2, false),
            Ok(InputValue::Text(b"abc".to_vec()))
        );
    }

    #[test]
    fn input_time_and_escape() {
        let mut o = opt();
        o.time_convert = true;
        // prepared -> DateTime value
        assert_eq!(
            transform_input(b"[2024,1,2,3,4,5]", &o, b"", 0, true),
            Ok(InputValue::DateTime(2024, 1, 2, 3, 4, 5))
        );
        // date only -> midnight (original); a lone year stays invalid
        assert_eq!(
            transform_input(b"[2024,1,2]", &o, b"", 0, true),
            Ok(InputValue::DateTime(2024, 1, 2, 0, 0, 0))
        );
        assert!(transform_input(b"[2024]", &o, b"", 0, true).is_err());
        assert!(transform_input(b"[2024,1,2,3,4,5,6]", &o, b"", 0, true).is_err());
        // text -> validated literal (deliberate fix)
        assert_eq!(
            transform_input(b"[2024,1,2,3,4,5]", &o, b"", 0, false),
            Ok(InputValue::Text(b"'2024-01-02 03:04:05'".to_vec()))
        );
        // invalid -> Ext error
        assert!(matches!(
            transform_input(b"[2024,13,2,3,4,5]", &o, b"", 0, true),
            Err(TransformError::Ext(_))
        ));
        assert!(matches!(
            transform_input(b"notatime", &o, b"", 0, false),
            Err(TransformError::Ext(_))
        ));
        // mysql_escape text manual escaping; prepared no-op
        let mut o = opt();
        o.mysql_escape = true;
        assert_eq!(
            transform_input(b"a'b\"c\\d\ne", &o, b"", 0, false),
            Ok(InputValue::Text(b"a\\'b\\\"c\\\\d\\ne".to_vec()))
        );
        assert_eq!(
            transform_input(b"a'b", &o, b"", 0, true),
            Ok(InputValue::Text(b"a'b".to_vec()))
        );
    }

    #[test]
    fn output_transforms() {
        let mut o = opt();
        o.bool_convert = true;
        assert_eq!(transform_output(b"1", &o, b"", 0), Ok(b"true".to_vec()));
        assert_eq!(transform_output(b"0", &o, b"", 0), Ok(b"false".to_vec()));
        // remove_quotes actually applied (deliberate fix)
        let mut o = opt();
        o.string_remove_quotes = true;
        assert_eq!(transform_output(b"a'b\"c", &o, b"", 0), Ok(b"abc".to_vec()));
        // strip mode 2 on output -> Ext error
        let mut o = opt();
        o.strip = true;
        assert!(matches!(
            transform_output(b"a;b", &o, b";", 2),
            Err(TransformError::Ext(_))
        ));
        assert_eq!(transform_output(b"a;b", &o, b";", 1), Ok(b"ab".to_vec()));
        // custom cell: NULL vs empty
        let mut o = opt();
        o.null_convert = true;
        assert_eq!(
            format_custom_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &Value::NULL, &o, b"", 0),
            Ok(b"objNull".to_vec())
        );
        assert_eq!(
            format_custom_cell(
                ColumnType::MYSQL_TYPE_VAR_STRING,
                &Value::Bytes(vec![]),
                &o,
                b"",
                0
            ),
            Ok(vec![])
        );
    }

    #[test]
    fn row_writer_joins() {
        let mut out = b"[1,[".to_vec();
        {
            let mut w = RowWriter::new(&mut out);
            w.row(&[b"1".to_vec(), b"\"x\"".to_vec()]);
            w.row(&[b"".to_vec()]);
        }
        out.extend_from_slice(b"]]");
        assert_eq!(out, b"[1,[[1,\"x\"],[\"\"]]]");
    }

    #[test]
    fn direct_custom_output_matches_transform_for_all_quote_modes() {
        for mode in 0..4 {
            let opt = SqlOption {
                stringify: mode & 1 != 0,
                stringify2: mode & 2 != 0,
                ..Default::default()
            };
            for value in [
                Value::Bytes(Vec::new()),
                Value::Bytes(b"a'b".to_vec()),
                Value::Int(-123),
            ] {
                let raw = match &value {
                    Value::Bytes(bytes) => bytes.as_slice(),
                    _ => b"-123",
                };
                let actual =
                    format_custom_cell(ColumnType::MYSQL_TYPE_VAR_STRING, &value, &opt, b"", 0);
                assert_eq!(actual, transform_output(raw, &opt, b"", 0));
            }
        }
    }

    #[test]
    fn custom_numeric_cells_go_through_output_transforms() {
        // Typed numerics are formatted into the scratch buffer, then run
        // through the same output transforms as text cells.
        let mut o = opt();
        o.bool_convert = true;
        o.stringify = true;
        assert_eq!(
            format_custom_cell(ColumnType::MYSQL_TYPE_LONGLONG, &Value::Int(1), &o, b"", 0),
            Ok(b"\"true\"".to_vec())
        );
        assert_eq!(
            format_custom_cell(
                ColumnType::MYSQL_TYPE_DOUBLE,
                &Value::Double(1.5),
                &o,
                b"",
                0
            ),
            Ok(b"\"false\"".to_vec()) // "1.5" != "1" -> bool false, then quoted
        );
        assert_eq!(
            format_custom_cell(
                ColumnType::MYSQL_TYPE_LONGLONG,
                &Value::UInt(42),
                &opt(),
                b"",
                0
            ),
            Ok(b"42".to_vec())
        );
        // Date/time arrays bypass transforms even with stringify set.
        assert_eq!(
            format_custom_cell(
                ColumnType::MYSQL_TYPE_DATE,
                &Value::Date(2024, 2, 29, 0, 0, 0, 0),
                &o,
                b"",
                0
            ),
            Ok(b"[2024,2,29]".to_vec())
        );
        // Incremental writer: a field_with that writes nothing renders "".
        let mut out = b"[1,[".to_vec();
        {
            let mut w = RowWriter::new(&mut out);
            w.begin_row();
            w.field_with(|_| {});
            w.field(b"x");
            w.end_row();
        }
        out.extend_from_slice(b"]]");
        assert_eq!(out, b"[1,[[\"\",x]]]");
    }
}
