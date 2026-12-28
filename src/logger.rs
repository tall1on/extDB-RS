/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Rotating file logger matching the original spdlog layout:
//! `<logs>/<Y>/<M>/<D>/<H>-<M>-<S>.log`, rotated at 100 MiB into
//! `<name>.1.log` … `<name>.3.log`. The `.log` extension is always
//! appended (a LOG protocol file `mylog` becomes `mylog.log`). Lines end
//! in CRLF on Windows and LF elsewhere, as the original.
//!
//! `Log.Flush=true` flushes after every record (original default, kept
//! for compatibility). With `false`, buffered lines are written by the
//! reaper thread once per second and when the library is unloaded.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};

pub const MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Rotated backups kept next to the live file (spdlog `max_files`).
pub const MAX_BACKUPS: usize = 3;

#[cfg(windows)]
const EOL: &[u8] = b"\r\n";
#[cfg(not(windows))]
const EOL: &[u8] = b"\n";

struct RotatingWriter {
    file: Option<BufWriter<File>>,
    /// Path without the `.log` extension.
    base: PathBuf,
    size: u64,
    max_bytes: u64,
    max_backups: usize,
}

impl RotatingWriter {
    fn open(base: &Path, max_bytes: u64, max_backups: usize) -> RotatingWriter {
        if let Some(parent) = base.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let (file, size) = open_append(&numbered(base, 0));
        RotatingWriter {
            file: file.map(BufWriter::new),
            base: base.to_path_buf(),
            size,
            max_bytes,
            max_backups,
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        // Drop the oldest backup, then shift: .2 -> .3, .1 -> .2, live -> .1.
        if self.max_backups > 0 {
            let _ = std::fs::remove_file(numbered(&self.base, self.max_backups));
            for i in (0..self.max_backups).rev() {
                let src = numbered(&self.base, i);
                if src.exists() {
                    let _ = std::fs::rename(&src, numbered(&self.base, i + 1));
                }
            }
        }
        let (file, size) = open_fresh(&numbered(&self.base, 0));
        self.file = file.map(BufWriter::new);
        self.size = size;
    }

    fn write_line(&mut self, parts: &[&[u8]], flush: bool) {
        let total_len: u64 = parts.iter().map(|p| p.len() as u64).sum();
        if self.file.is_none() {
            // Retry opening lazily (e.g. directory created after startup).
            if let Some(parent) = self.base.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let (file, size) = open_append(&numbered(&self.base, 0));
            self.file = file.map(BufWriter::new);
            self.size = size;
        }
        if self.size > 0 && self.size + total_len > self.max_bytes {
            self.rotate();
        }
        let Some(w) = self.file.as_mut() else { return };
        for part in parts {
            let _ = w.write_all(part);
        }
        self.size += total_len;
        if flush {
            let _ = w.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(w) = self.file.as_mut() {
            let _ = w.flush();
        }
    }
}

/// `<base>.log` for the live file (`n == 0`), `<base>.<n>.log` for backups.
fn numbered(base: &Path, n: usize) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    if n > 0 {
        s.push(format!(".{n}"));
    }
    s.push(".log");
    PathBuf::from(s)
}

/// Writers created with `flush = false`, so their buffers can be written
/// out from outside the logging path (see [`flush_buffered`]).
static BUFFERED: Mutex<Vec<Weak<Mutex<RotatingWriter>>>> = Mutex::new(Vec::new());

fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// Write out every buffered (`Log.Flush=false`) log. Never blocks: it also
/// runs while the library unloads, when a terminated thread may still own
/// a lock. A busy logger is skipped.
pub(crate) fn flush_buffered() {
    let Some(writers) = try_lock(&BUFFERED) else {
        return;
    };
    for writer in writers.iter().filter_map(Weak::upgrade) {
        if let Some(mut writer) = try_lock(&writer) {
            writer.flush();
        }
    }
}

fn open_append(path: &Path) -> (Option<File>, u64) {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(f) => {
            let size = f.metadata().map(|m| m.len()).unwrap_or(0);
            (Some(f), size)
        }
        Err(_) => (None, 0),
    }
}

fn open_fresh(path: &Path) -> (Option<File>, u64) {
    match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    {
        Ok(f) => (Some(f), 0),
        Err(_) => (None, 0),
    }
}

/// Thread-safe rotating logger. All IO errors are swallowed: logging must
/// never break the extension call path.
pub struct Logger {
    writer: Arc<Mutex<RotatingWriter>>,
    flush: bool,
    path: PathBuf,
}

impl Logger {
    /// `base_path` is the file path without the `.log` extension.
    pub fn new(base_path: &Path, flush: bool) -> Logger {
        Logger::with_limits(base_path, flush, MAX_BYTES, MAX_BACKUPS)
    }

    pub fn with_limits(
        base_path: &Path,
        flush: bool,
        max_bytes: u64,
        max_backups: usize,
    ) -> Logger {
        let writer = Arc::new(Mutex::new(RotatingWriter::open(
            base_path,
            max_bytes,
            max_backups,
        )));
        if !flush {
            let mut buffered = crate::lock(&BUFFERED);
            buffered.retain(|w| w.strong_count() > 0);
            buffered.push(Arc::downgrade(&writer));
        }
        Logger {
            writer,
            flush,
            path: numbered(base_path, 0),
        }
    }

    /// The live log file, including its `.log` extension.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn log(&self, msg: &[u8]) {
        // Stack-assembled prefix (see `timestamp_prefix`), written in
        // pieces: no per-line heap allocation before the locked write.
        let mut prefix = [0u8; 64];
        let plen = timestamp_prefix(&mut prefix);
        let mut w = crate::lock(&self.writer);
        w.write_line(&[&prefix[..plen], msg, EOL], self.flush);
    }

    pub fn info(&self, msg: &str) {
        self.log(msg.as_bytes());
    }

    pub fn flush_now(&self) {
        crate::lock(&self.writer).flush();
    }
}

thread_local! {
    /// OS thread id cached per thread; `0` is the uninitialized sentinel.
    static THREAD_NUM: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
fn os_thread_id() -> u64 {
    // SAFETY: no arguments, cannot fail.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() as u64 }
}

#[cfg(target_os = "linux")]
fn os_thread_id() -> u64 {
    // SAFETY: gettid takes no arguments and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as u64 }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn os_thread_id() -> u64 {
    1
}

fn thread_num() -> u64 {
    THREAD_NUM.with(|cell| {
        if cell.get() == 0 {
            cell.set(os_thread_id());
        }
        cell.get()
    })
}

fn push_byte(buf: &mut [u8; 64], len: &mut usize, b: u8) {
    buf[*len] = b;
    *len += 1;
}

fn push_bytes(buf: &mut [u8; 64], len: &mut usize, bytes: &[u8]) {
    buf[*len..*len + bytes.len()].copy_from_slice(bytes);
    *len += bytes.len();
}

fn push_num(buf: &mut [u8; 64], len: &mut usize, mut v: u64) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    push_bytes(buf, len, &tmp[i..]);
}

fn push_padded(buf: &mut [u8; 64], len: &mut usize, v: u64, width: usize) {
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    let mut v = v;
    loop {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let digits = tmp.len() - i;
    for _ in digits..width {
        push_byte(buf, len, b'0');
    }
    push_bytes(buf, len, &tmp[i..]);
}

/// Local time for a log line.
///
/// `chrono::Local` keeps the time zone in thread-local storage on Unix and
/// panics when that is gone. At the end of a Linux process it is gone before
/// the library is told to stop, and that is still logged. The C library
/// knows the offset without it.
#[cfg(unix)]
fn local_now() -> chrono::DateTime<chrono::FixedOffset> {
    let now = chrono::Utc::now();
    let seconds = now.timestamp() as libc::time_t;
    // SAFETY: both pointers are valid for the call, all fields of `tm` may
    // be zero.
    let offset = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&seconds, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i32
        }
    };
    let utc = chrono::Offset::fix(&chrono::Utc);
    now.with_timezone(&chrono::FixedOffset::east_opt(offset).unwrap_or(utc))
}

#[cfg(not(unix))]
fn local_now() -> chrono::DateTime<chrono::Local> {
    chrono::Local::now()
}

/// Build the original's line prefix into `buf` (max 55 bytes for any `u64`
/// thread id), returning its length: `[HH:MM:SS:ffffff ±zz:zz] [Thread N] `
/// on Windows, the same without the microseconds elsewhere. `N` is the OS
/// thread id.
fn timestamp_prefix(buf: &mut [u8; 64]) -> usize {
    use chrono::Timelike;
    let now = local_now();
    let offset_secs = now.offset().local_minus_utc();
    let mut len = 0usize;
    push_byte(buf, &mut len, b'[');
    push_padded(buf, &mut len, now.hour() as u64, 2);
    push_byte(buf, &mut len, b':');
    push_padded(buf, &mut len, now.minute() as u64, 2);
    push_byte(buf, &mut len, b':');
    push_padded(buf, &mut len, now.second() as u64, 2);
    if cfg!(windows) {
        push_byte(buf, &mut len, b':');
        push_padded(buf, &mut len, now.timestamp_subsec_micros() as u64, 6);
    }
    push_byte(buf, &mut len, b' ');
    push_byte(buf, &mut len, if offset_secs < 0 { b'-' } else { b'+' });
    let abs = offset_secs.unsigned_abs();
    push_padded(buf, &mut len, (abs / 3600) as u64, 2);
    push_byte(buf, &mut len, b':');
    push_padded(buf, &mut len, ((abs % 3600) / 60) as u64, 2);
    push_bytes(buf, &mut len, b"] [Thread ");
    push_num(buf, &mut len, thread_num());
    push_bytes(buf, &mut len, b"] ");
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn local_time_is_the_one_of_chrono() {
        let (ours, theirs) = (local_now(), chrono::Local::now());
        assert_eq!(
            ours.offset().local_minus_utc(),
            theirs.offset().local_minus_utc()
        );
        assert!((theirs.timestamp() - ours.timestamp()).abs() <= 1);
    }

    /// The end of a Linux process logs when the storage of the main thread
    /// is gone. Storage goes in reverse order, so `Late` outlives the cache
    /// of chrono here.
    #[test]
    fn logs_after_thread_storage_is_gone() {
        struct Late(std::cell::RefCell<Option<std::sync::mpsc::Sender<usize>>>);
        impl Drop for Late {
            fn drop(&mut self) {
                let mut buf = [0u8; 64];
                let len = timestamp_prefix(&mut buf);
                if let Some(done) = self.0.borrow_mut().take() {
                    let _ = done.send(len);
                }
            }
        }
        thread_local!(static LATE: Late = const { Late(std::cell::RefCell::new(None)) });
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            LATE.with(|late| *late.0.borrow_mut() = Some(send));
            let _ = chrono::Local::now();
        })
        .join()
        .unwrap();
        assert!(receive.recv().unwrap() > 20);
    }

    fn temp_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("extdb3rs-logger-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("10-1-2")
    }

    #[test]
    fn writes_lines() {
        let base = temp_base("write");
        let log = Logger::new(&base, true);
        log.info("hello world");
        log.log(b"raw bytes line");
        log.flush_now();
        assert_eq!(log.path(), base.with_file_name("10-1-2.log"));
        let content = fs::read_to_string(log.path()).unwrap();
        assert!(content.contains("hello world"), "content: {content}");
        assert!(content.contains("raw bytes line"));
        assert!(
            content.contains("[Thread "),
            "timestamped format: {content}"
        );
        // Original line endings: CRLF on Windows, LF elsewhere.
        let lines = content.matches('\n').count();
        let crlf = content.matches("\r\n").count();
        assert_eq!(lines, 2);
        assert_eq!(crlf, if cfg!(windows) { 2 } else { 0 });
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn prefix_matches_original_layout() {
        let mut buf = [0u8; 64];
        let len = timestamp_prefix(&mut buf);
        let s = std::str::from_utf8(&buf[..len]).unwrap();
        // Digits collapsed to `0`, the UTC offset sign to `+`.
        let shape: String = s
            .split(" [Thread ")
            .next()
            .unwrap()
            .chars()
            .map(|c| match c {
                '0'..='9' => '0',
                '-' => '+',
                c => c,
            })
            .collect();
        let expected = if cfg!(windows) {
            "[00:00:00:000000 +00:00]"
        } else {
            "[00:00:00 +00:00]"
        };
        assert_eq!(shape, expected, "prefix: {s}");
    }

    #[test]
    fn buffered_log_is_written_without_the_logger_being_dropped() {
        let base = temp_base("buffered");
        let log = Logger::new(&base, false);
        log.info("last words before exit");
        // Other tests may hold the registry for a moment; `flush_buffered`
        // skips rather than blocks.
        let mut content = String::new();
        for _ in 0..100 {
            flush_buffered();
            content = fs::read_to_string(log.path()).unwrap();
            if !content.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(content.contains("last words"), "content: {content:?}");
        drop(log);
        let _ = fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn rotation_keeps_three_backups() {
        let base = temp_base("rotate");
        // Tiny limit: every few lines rotate.
        let log = Logger::with_limits(&base, true, 200, 3);
        for i in 0..20 {
            log.info(&format!("message number {i} with some padding padding"));
        }
        log.flush_now();
        for name in ["10-1-2.log", "10-1-2.1.log", "10-1-2.2.log", "10-1-2.3.log"] {
            assert!(base.with_file_name(name).exists(), "missing {name}");
        }
        assert!(!numbered(&base, 4).exists());
        let newest = fs::read_to_string(log.path()).unwrap();
        assert!(newest.contains("message number 19"), "newest: {newest}");
        let oldest = fs::read_to_string(numbered(&base, 3)).unwrap();
        assert!(!oldest.contains("message number 19"));
        let dir = base.parent().unwrap().to_path_buf();
        let _ = fs::remove_dir_all(&dir);
    }
}
