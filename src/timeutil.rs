/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! `9:` system time commands: UPTIME/UPTIME2, LOCAL_TIME/UTC_TIME with
//! offsets, DATEADD.
//!
//! Deliberate fix: offset arrays apply only the selected component
//! (the original C++ switch fell through cumulatively). Index meaning:
//! 0=year (ignored), 1=month (ignored), 2=days, 3=hours, 4=minutes, 5=seconds.
//! A scalar offset is hours.

use crate::beguid::parse_leading_i64;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use std::time::Instant;

pub const ERR_INVALID_FORMAT: &[u8] = b"[0,\"Error Invalid Format\"]";
pub const ERR_ERROR: &[u8] = b"[0,\"ERROR\"]";

fn uptime_units(start: Instant, token: &[u8]) -> Option<i64> {
    let secs = start.elapsed().as_secs() as i64;
    match token {
        b"MINUTES" => Some(secs / 60),
        b"HOURS" => Some(secs / 3600),
        b"SECONDS" => Some(secs),
        _ => None,
    }
}

/// `9:UPTIME:<unit>` — bare number (or invalid-format error).
pub fn uptime(start: Instant, token: &[u8]) -> Vec<u8> {
    match uptime_units(start, token) {
        Some(n) => n.to_string().into_bytes(),
        None => ERR_INVALID_FORMAT.to_vec(),
    }
}

/// `9:UPTIME2:<unit>` — `[1,<n>]` (or invalid-format error).
pub fn uptime2(start: Instant, token: &[u8]) -> Vec<u8> {
    match uptime_units(start, token) {
        Some(n) => format!("[1,{n}]").into_bytes(),
        None => ERR_INVALID_FORMAT.to_vec(),
    }
}

/// Zero-padded like the original (`[1,[2026,02,03,04,05,06]]`).
fn format_dt(dt: NaiveDateTime) -> Vec<u8> {
    format!(
        "[1,[{:04},{:02},{:02},{:02},{:02},{:02}]]",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
    .into_bytes()
}

/// Apply a LOCAL_TIME/UTC_TIME offset argument to `base`.
/// `None`/empty argument means no offset. Errors → `None`.
fn offset_datetime(base: NaiveDateTime, arg: Option<&[u8]>) -> Option<NaiveDateTime> {
    let arg = match arg {
        Some(a) if !a.is_empty() => a,
        _ => return Some(base),
    };
    if arg[0] == b'[' {
        let inner: &[u8] = if arg.len() >= 2 {
            &arg[1..arg.len() - 1]
        } else {
            &arg[1..]
        };
        let mut result = base;
        for (i, part) in inner.split(|b| *b == b',').enumerate() {
            let offset = parse_leading_i64(part)?;
            // `try_*` durations: absurd offsets (e.g. i64-scale inputs)
            // yield `None` -> the intended error string, instead of the
            // panicking `Duration::days/hours/…` constructors.
            let delta = match i {
                2 => Some(chrono::TimeDelta::try_days(offset)?),
                3 => Some(chrono::TimeDelta::try_hours(offset)?),
                4 => Some(chrono::TimeDelta::try_minutes(offset)?),
                5 => Some(chrono::TimeDelta::try_seconds(offset)?),
                _ => None, // 0,1 and beyond: ignored (year/month as original)
            };
            if let Some(delta) = delta {
                result = result.checked_add_signed(delta)?;
            }
        }
        Some(result)
    } else {
        let hours = parse_leading_i64(arg)?;
        base.checked_add_signed(chrono::TimeDelta::try_hours(hours)?)
    }
}

fn local_now() -> NaiveDateTime {
    chrono::Local::now().naive_local()
}

fn utc_now() -> NaiveDateTime {
    Utc::now().naive_utc()
}

/// `9:LOCAL_TIME[:<offset>]`.
pub fn local_time(arg: Option<&[u8]>) -> Vec<u8> {
    match offset_datetime(local_now(), arg) {
        Some(dt) => format_dt(dt),
        None => ERR_ERROR.to_vec(),
    }
}

/// `9:UTC_TIME[:<offset>]`.
pub fn utc_time(arg: Option<&[u8]>) -> Vec<u8> {
    match offset_datetime(utc_now(), arg) {
        Some(dt) => format_dt(dt),
        None => ERR_ERROR.to_vec(),
    }
}

/// Strip the surrounding `[` … `]` (original erased first char and popped
/// the last char regardless), then split on commas into leading integers.
fn parse_int_array(token: &[u8]) -> Option<Vec<i64>> {
    if token.len() <= 2 {
        return None;
    }
    let inner = &token[1..token.len() - 1];
    let mut out = Vec::new();
    for part in inner.split(|b| *b == b',') {
        out.push(parse_leading_i64(part)?);
    }
    Some(out)
}

/// `9:DATEADD:<[Y,M,D,H,M,S]>:<[d,h,m,s]>` → `[1,[Y,M,D,H,M,S]]`.
/// Mirrors the original: a first token of length ≤ 2 yields an empty
/// result (the original left `result` untouched).
pub fn dateadd(token: &[u8], token2: &[u8]) -> Vec<u8> {
    if token.len() <= 2 {
        return Vec::new();
    }
    let v = match parse_int_array(token) {
        Some(v) if v.len() == 6 => v,
        _ => return ERR_INVALID_FORMAT.to_vec(),
    };
    let (year, month, day, hour, minute, second) = (v[0], v[1], v[2], v[3], v[4], v[5]);
    let date = NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32);
    let time = NaiveTime::from_hms_opt(hour as u32, minute as u32, second as u32);
    let (date, time) = match (date, time) {
        (Some(d), Some(t)) => (d, t),
        _ => return ERR_INVALID_FORMAT.to_vec(),
    };
    if token2.len() <= 2 {
        return ERR_INVALID_FORMAT.to_vec();
    }
    let w = match parse_int_array(token2) {
        Some(w) if w.len() == 4 => w,
        _ => return ERR_INVALID_FORMAT.to_vec(),
    };
    let base = date.and_time(time);
    // Sequential checked adds with `try_*` durations (see offset_datetime):
    // huge components become the invalid-format error, never a panic, and
    // valid inputs produce the identical result as summing the durations.
    let deltas = [
        chrono::TimeDelta::try_days(w[0]),
        chrono::TimeDelta::try_hours(w[1]),
        chrono::TimeDelta::try_minutes(w[2]),
        chrono::TimeDelta::try_seconds(w[3]),
    ];
    let mut dt = base;
    for delta in deltas {
        match delta.and_then(|d| dt.checked_add_signed(d)) {
            Some(next) => dt = next,
            None => return ERR_INVALID_FORMAT.to_vec(),
        }
    }
    format_dt(dt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, s)
            .unwrap()
    }

    #[test]
    fn offset_array_applies_selected_component_only() {
        let base = dt(2024, 1, 1, 12, 0, 0);
        // 2 days, 3 hours, 4 mins, 5 secs — original fallthrough would
        // have applied the day offset cumulatively to h/m/s too.
        let out = offset_datetime(base, Some(b"[0,0,2,3,4,5]")).unwrap();
        assert_eq!(out, dt(2024, 1, 3, 15, 4, 5));
        // Year/month indices ignored.
        let out = offset_datetime(base, Some(b"[99,99,0,0,0,0]")).unwrap();
        assert_eq!(out, base);
        // Partial arrays.
        let out = offset_datetime(base, Some(b"[0,0,1]")).unwrap();
        assert_eq!(out, dt(2024, 1, 2, 12, 0, 0));
    }

    #[test]
    fn offset_scalar_is_hours() {
        let base = dt(2024, 1, 1, 12, 0, 0);
        assert_eq!(
            offset_datetime(base, Some(b"5")).unwrap(),
            dt(2024, 1, 1, 17, 0, 0)
        );
        assert_eq!(
            offset_datetime(base, Some(b"-2")).unwrap(),
            dt(2024, 1, 1, 10, 0, 0)
        );
        assert_eq!(offset_datetime(base, Some(b"")).unwrap(), base);
        assert_eq!(offset_datetime(base, None).unwrap(), base);
        assert!(offset_datetime(base, Some(b"abc")).is_none());
        assert!(offset_datetime(base, Some(b"[0,0,x]")).is_none());
        // Absurd magnitudes must error, not panic in Duration constructors.
        assert!(offset_datetime(base, Some(b"999999999999999999")).is_none());
        assert!(offset_datetime(base, Some(b"[0,0,999999999999999999,0,0,0]")).is_none());
        assert!(offset_datetime(base, Some(b"[0,0,0,999999999999999999,0,0]")).is_none());
    }

    #[test]
    fn dateadd_valid() {
        // 2024-01-31 23:59:59 + [1,0,0,1] = 2024-02-02 00:00:00
        assert_eq!(
            String::from_utf8(dateadd(b"[2024,1,31,23,59,59]", b"[1,0,0,1]")).unwrap(),
            "[1,[2024,02,02,00,00,00]]"
        );
        // Negative: 2024-03-01 00:00:00 + [-1,0,0,0] = 2024-02-29 (leap year)
        assert_eq!(
            String::from_utf8(dateadd(b"[2024,3,1,0,0,0]", b"[-1,0,0,0]")).unwrap(),
            "[1,[2024,02,29,00,00,00]]"
        );
    }

    #[test]
    fn dateadd_invalid() {
        assert_eq!(dateadd(b"[2024,1,1]", b"[0,0,0,0]"), ERR_INVALID_FORMAT);
        assert_eq!(
            dateadd(b"[2024,13,1,0,0,0]", b"[0,0,0,0]"),
            ERR_INVALID_FORMAT
        );
        assert_eq!(dateadd(b"[2024,1,1,0,0,0]", b"[1,2,3]"), ERR_INVALID_FORMAT);
        assert_eq!(dateadd(b"[2024,1,1,0,0,0]", b"x"), ERR_INVALID_FORMAT);
        assert_eq!(dateadd(b"[]", b"[0,0,0,0]"), Vec::<u8>::new());
    }

    #[test]
    fn uptime_formats() {
        let start = Instant::now();
        let v = uptime(start, b"SECONDS");
        assert_eq!(v, b"0");
        assert_eq!(uptime2(start, b"SECONDS"), b"[1,0]");
        assert_eq!(uptime(start, b"DAYS"), ERR_INVALID_FORMAT);
        assert_eq!(uptime2(start, b"days"), ERR_INVALID_FORMAT);
    }

    #[test]
    fn utc_time_shape() {
        let out = utc_time(None);
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("[1,["), "got {s}");
        assert_eq!(s.matches(',').count(), 6, "outer comma + 5 separators: {s}");
        let before = Utc::now().naive_utc();
        let out = utc_time(Some(b"[0,0,1,0,0,0]"));
        let after = Utc::now().naive_utc();
        let text = String::from_utf8(out).unwrap();
        let nums: Vec<i64> = text
            .trim_start_matches("[1,[")
            .trim_end_matches("]]")
            .split(',')
            .map(|p| p.parse().unwrap())
            .collect();
        let got = NaiveDate::from_ymd_opt(nums[0] as i32, nums[1] as u32, nums[2] as u32)
            .unwrap()
            .and_hms_opt(nums[3] as u32, nums[4] as u32, nums[5] as u32)
            .unwrap();
        let lo = before + chrono::Duration::days(1) - chrono::Duration::seconds(1);
        let hi = after + chrono::Duration::days(1) + chrono::Duration::seconds(1);
        assert!(got >= lo && got <= hi, "got {got} not in [{lo}, {hi}]");
    }
}
