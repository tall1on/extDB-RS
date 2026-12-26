/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Opt-in slow-query logging (`[Log] Slow Query Log` in `extdb3-conf.ini`).
//!
//! There is no fixed millisecond threshold: whether a statement counts as
//! "slow" is judged against the *global typical* statement time observed
//! so far in this process (all databases, all protocols, cumulative since
//! startup). Latencies are multiplicative and heavy-tailed, so the stats
//! are kept in log space (Welford over `ln(duration)`):
//!
//! - `typical` = `exp(mean(ln d))` — the geometric mean, i.e. the median
//!   statement duration for a log-normal-like mix. Robust to the odd
//!   multi-second outlier that would drag an arithmetic mean around.
//! - `sigma` = std-dev of `ln d` (capped), describing how spread out the
//!   workload's durations naturally are.
//!
//! Cutoffs derived from the stats *before* the current statement is folded
//! in (an outlier never raises its own bar):
//!
//! - slow:      `duration >= max(typical * max(8,  e^(3*sigma)), 1 ms)`
//! - very slow: `duration >= max(typical * max(32, e^(5*sigma)), 10 ms)`
//!
//! The sigma term widens the cutoff when the workload is naturally
//! heterogeneous (a legitimately heavy statement shape is not flagged on
//! every call); the absolute floors keep sub-millisecond jitter on a quiet
//! LAN (typical Arma queries run in tens of microseconds) out of the log.
//! Nothing is classified until [`MIN_SAMPLES`] prior statements have formed
//! a baseline.
//!
//! Timing happens per statement in the SQL / SQL_CUSTOM protocols, around
//! the database execution only (connection checkout/wait time excluded;
//! row streaming and SQF formatting are included, as they are part of the
//! statement's experienced cost). When the ini setting is off no tracker
//! exists and the protocols do not even start a timer. Slow lines go to
//! the main extDB log via [`Logger`] and include the statement text
//! (for SQL_CUSTOM the ini template, never the bound/substituted values),
//! the same trade-off as a server slow-query log — do not enable it if raw
//! SQL statements may carry secrets.

use crate::logger::Logger;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Prior statements required before any classification happens.
const MIN_SAMPLES: u64 = 64;
/// Absolute floors: below these a duration is never "slow", however large
/// its ratio to `typical` is.
const MIN_SLOW_US: f64 = 1_000.0;
const MIN_VERY_SLOW_US: f64 = 10_000.0;
/// Multiplicative factors over `typical`...
const SLOW_FACTOR: f64 = 8.0;
const VERY_SLOW_FACTOR: f64 = 32.0;
/// ...combined with these log-space sigma multiples (whichever is larger).
const SLOW_SIGMAS: f64 = 3.0;
const VERY_SLOW_SIGMAS: f64 = 5.0;
/// Cap on the sigma fed into the exponent, so a wildly mixed workload
/// (durations spanning many orders of magnitude) cannot push the cutoff
/// to infinity and effectively disable the feature.
const MAX_SIGMA_LN: f64 = 1.5;
/// Statement text kept on one log line, at most this many bytes.
const MAX_LABEL_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlowLevel {
    Slow,
    VerySlow,
}

impl SlowLevel {
    fn tag(self) -> &'static str {
        match self {
            SlowLevel::Slow => "slow",
            SlowLevel::VerySlow => "very-slow",
        }
    }
}

/// One classified-slow observation, snapshot against the stats as they
/// were *before* this statement was folded into them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlowVerdict {
    pub level: SlowLevel,
    pub duration_us: f64,
    pub typical_us: f64,
    pub cutoff_us: f64,
    /// `duration / typical`.
    pub ratio: f64,
    /// Number of prior statements the baseline was built from.
    pub samples: u64,
}

/// Welford accumulators over `ln(duration_us)`.
#[derive(Debug, Default)]
struct Stats {
    count: u64,
    mean_ln: f64,
    m2_ln: f64,
}

impl Stats {
    fn typical_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.mean_ln.exp()
        }
    }

    fn sigma_ln(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.m2_ln / self.count as f64).sqrt()
        }
    }

    /// Classify `duration_us` against the current (prior) stats, then fold
    /// it into the stats. Returns the verdict when slow.
    fn observe(&mut self, duration_us: f64) -> Option<SlowVerdict> {
        // Clamp: a zero/sub-microsecond duration has no meaningful log.
        let duration_us = duration_us.max(1.0);
        let verdict = classify(self, duration_us);
        let x = duration_us.ln();
        self.count += 1;
        let delta = x - self.mean_ln;
        self.mean_ln += delta / self.count as f64;
        let delta2 = x - self.mean_ln;
        self.m2_ln += delta * delta2;
        verdict
    }
}

fn classify(stats: &Stats, duration_us: f64) -> Option<SlowVerdict> {
    if stats.count < MIN_SAMPLES {
        return None;
    }
    let typical_us = stats.typical_us();
    let sigma = stats.sigma_ln().min(MAX_SIGMA_LN);
    let slow_cutoff = (typical_us * SLOW_FACTOR.max((SLOW_SIGMAS * sigma).exp())).max(MIN_SLOW_US);
    if duration_us < slow_cutoff {
        return None;
    }
    let very_slow_cutoff =
        (typical_us * VERY_SLOW_FACTOR.max((VERY_SLOW_SIGMAS * sigma).exp())).max(MIN_VERY_SLOW_US);
    let (level, cutoff_us) = if duration_us >= very_slow_cutoff {
        (SlowLevel::VerySlow, very_slow_cutoff)
    } else {
        (SlowLevel::Slow, slow_cutoff)
    };
    Some(SlowVerdict {
        level,
        duration_us,
        typical_us,
        cutoff_us,
        ratio: duration_us / typical_us,
        samples: stats.count,
    })
}

/// Process-global slow-query tracker. Constructed only when the ini opt-in
/// is on; protocols hold an `Option<Arc<SlowQueryLog>>` (`None` = disabled,
/// zero timing overhead).
pub struct SlowQueryLog {
    logger: Arc<Logger>,
    stats: Mutex<Stats>,
}

impl SlowQueryLog {
    pub fn new(logger: Arc<Logger>) -> SlowQueryLog {
        SlowQueryLog {
            logger,
            stats: Mutex::new(Stats::default()),
        }
    }

    /// Fold one statement duration into the global stats; returns a
    /// verdict when the statement was slow against the prior baseline.
    pub fn observe(&self, duration: Duration) -> Option<SlowVerdict> {
        crate::lock(&self.stats).observe(duration.as_micros() as f64)
    }

    /// [`observe`](Self::observe) plus, when slow, one main-log line.
    /// `label` is only built when the statement actually classified slow,
    /// so callers can pass a `format!` closure for free on the fast path.
    pub fn record<F>(&self, duration: Duration, label: F)
    where
        F: FnOnce() -> String,
    {
        if let Some(verdict) = self.observe(duration) {
            self.logger.info(&format_line(&verdict, &label()));
        }
    }
}

fn format_line(verdict: &SlowVerdict, label: &str) -> String {
    format!(
        "extDB3: SlowQuery[{}] duration={:.3}ms typical={:.3}ms cutoff={:.3}ms ratio={:.1}x samples={} stmt=\"{}\"",
        verdict.level.tag(),
        verdict.duration_us / 1_000.0,
        verdict.typical_us / 1_000.0,
        verdict.cutoff_us / 1_000.0,
        verdict.ratio,
        verdict.samples,
        sanitize_label(label),
    )
}

/// Single-line, length-capped statement text for the log. Inner double
/// quotes become single quotes so the surrounding `stmt="..."` stays
/// unambiguous; other control characters become spaces.
fn sanitize_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().min(MAX_LABEL_BYTES));
    let mut truncated = false;
    for ch in label.chars() {
        let ch = match ch {
            '"' => '\'',
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if out.len() + ch.len_utf8() > MAX_LABEL_BYTES {
            truncated = true;
            break;
        }
        out.push(ch);
    }
    let out = out.trim_end();
    if truncated {
        format!("{out}...")
    } else {
        out.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn test_log(tag: &str) -> (Arc<Logger>, SlowQueryLog, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "extdb3rs-slowlog-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("log");
        let logger = Arc::new(Logger::new(&base, true));
        let slow = SlowQueryLog::new(logger.clone());
        let path = logger.path().to_path_buf();
        (logger, slow, path)
    }

    fn us(v: u64) -> Duration {
        Duration::from_micros(v)
    }

    /// Feed `n` identical durations (baseline), ignoring verdicts.
    fn baseline(slow: &SlowQueryLog, n: u64, micros: u64) {
        for _ in 0..n {
            let _ = slow.observe(us(micros));
        }
    }

    #[test]
    fn no_classification_before_baseline() {
        let (_logger, slow, base) = test_log("baseline");
        baseline(&slow, MIN_SAMPLES - 1, 100);
        // 100 ms against a 63-sample baseline: still not classified.
        assert!(slow.observe(us(100_000)).is_none());
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn typical_is_geometric_mean() {
        let (_logger, slow, base) = test_log("geomean");
        for v in [10_u64, 100, 1_000, 10_000] {
            let _ = slow.observe(us(v));
        }
        let st = crate::lock(&slow.stats);
        // (10 * 100 * 1000 * 10000)^(1/4) = 316.227...
        assert!((st.typical_us() - 316.228).abs() < 0.01);
        assert!(st.sigma_ln() > 0.0);
        drop(st);
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn slow_and_very_slow_tiers() {
        let (_logger, slow, base) = test_log("tiers");
        baseline(&slow, 100, 100);
        // typical = 100us, sigma = 0 -> cutoffs are the floors/factors:
        // slow = max(800us, 100us, 1ms) = 1ms; very = max(3.2ms, ..., 10ms).
        let v = slow.observe(us(5_000)).expect("5ms is slow");
        assert_eq!(v.level, SlowLevel::Slow);
        assert!((v.typical_us - 100.0).abs() < 1.0);
        assert_eq!(v.cutoff_us, MIN_SLOW_US);
        assert!((v.ratio - 50.0).abs() < 1.0);
        assert_eq!(v.samples, 100);

        let (_l2, slow2, base2) = test_log("tiers2");
        baseline(&slow2, 100, 100);
        let v = slow2.observe(us(50_000)).expect("50ms is very slow");
        assert_eq!(v.level, SlowLevel::VerySlow);
        assert_eq!(v.cutoff_us, MIN_VERY_SLOW_US);
        let _ = fs::remove_dir_all(base.parent().unwrap());
        let _ = fs::remove_dir_all(base2.parent().unwrap());
    }

    #[test]
    fn sub_millisecond_never_slow() {
        let (_logger, slow, base) = test_log("floor");
        baseline(&slow, 100, 10);
        // 50x typical, but under the 1ms floor: not slow.
        assert!(slow.observe(us(500)).is_none());
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn dispersion_raises_cutoff() {
        let (_logger, slow, base) = test_log("dispersion");
        // Bimodal workload: half 10us, half 10ms. typical ~= 316us,
        // sigma_ln ~= 3.45 (capped at 1.5 for the exponent), so the slow
        // cutoff is ~316us * e^4.5 ~= 28ms — a 20ms statement (63x typical)
        // is within the workload's normal spread and must not flag.
        for _ in 0..50 {
            let _ = slow.observe(us(10));
            let _ = slow.observe(us(10_000));
        }
        assert!(slow.observe(us(20_000)).is_none(), "20ms within spread");
        let v = slow
            .observe(us(100_000))
            .expect("100ms exceeds widened cutoff");
        assert_eq!(v.level, SlowLevel::Slow);
        assert!(v.cutoff_us > 20_000.0, "cutoff widened: {v:?}");
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn zero_duration_is_clamped() {
        let (_logger, slow, base) = test_log("zero");
        assert!(slow.observe(Duration::ZERO).is_none());
        let st = crate::lock(&slow.stats);
        assert_eq!(st.count, 1);
        assert!(st.typical_us().is_finite() && st.typical_us() > 0.0);
        drop(st);
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn record_writes_one_sanitized_line() {
        let (logger, slow, base) = test_log("record");
        baseline(&slow, 100, 100);
        // Fast statement: no line (label closure must not even run).
        slow.record(us(100), || panic!("label built for a fast query"));
        // Slow statement with a hostile label: newline + quotes + padding.
        let long = format!("SELECT \"x\"\n{}\nFROM t", "y".repeat(1_000));
        slow.record(us(5_000), || long.clone());
        logger.flush_now();
        let content = fs::read_to_string(&base).unwrap();
        let slow_lines: Vec<&str> = content
            .lines()
            .filter(|l| l.contains("SlowQuery[slow]"))
            .collect();
        assert_eq!(slow_lines.len(), 1, "content: {content}");
        let line = slow_lines[0];
        assert!(line.contains("duration=5.000ms"), "{line}");
        assert!(line.contains("typical=0.100ms"), "{line}");
        assert!(line.contains("cutoff=1.000ms"), "{line}");
        assert!(line.contains("samples=101"), "{line}"); // 100 baseline + 1 fast
        assert!(line.contains("stmt=\"SELECT 'x'"), "{line}");
        assert!(line.ends_with("...\""), "truncated: {line}");
        assert!(line.len() < 500, "bounded line: {}", line.len());
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }
}
