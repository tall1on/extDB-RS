/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Plays the server of Arma when it stops: many writes are queued through
//! the entry point that the game calls, then the extension is told at once
//! that it is unloaded. All writes have to be stored. No library file is
//! built, searched or loaded for it. Needs a database server like
//! `integration.rs` and takes the same settings:
//!
//!   EXTDB_TEST_DB=1 EXTDB_TEST_PORT=13306 cargo test --test unload -- --ignored
//!
//! The game is a copy of this program in a folder with the settings beside
//! it, because a process can stop only once.
//!
//! Not covered, because nothing is really unloaded: that the library lets
//! itself be unloaded, and that no thread runs on in code that is gone.

use extdb3::{Ext, RVExtension};
use std::ffi::{c_int, CString};
use std::path::PathBuf;
use std::process::Command;

const WRITES: usize = 5_000;
const GAME: &str = if cfg!(windows) { "game.exe" } else { "game" };

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// The game with the settings beside it in a folder of its own.
fn folder(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("extdb3rs-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ini = format!(
        "[Main]\nVersion = 1\nThread = 4\nShutdown Timeout = 120\n[Log]\nFlush = true\n[TestDB]\nIP = {}\nPort = {}\nUsername = {}\nPassword = {}\nDatabase = mysql\n",
        env_or("EXTDB_TEST_HOST", "127.0.0.1"),
        env_or("EXTDB_TEST_PORT", "3306"),
        env_or("EXTDB_TEST_ROOT_USER", "root"),
        env_or("EXTDB_TEST_ROOT_PASS", "rootpw"),
    );
    std::fs::write(dir.join("extdb3-conf.ini"), ini).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), dir.join(GAME)).unwrap();
    dir
}

/// `callExtension` of the game.
fn say(text: &str) -> String {
    let mut out = [0u8; 1024];
    let text = CString::new(text).unwrap();
    RVExtension(out.as_mut_ptr().cast(), out.len() as c_int, text.as_ptr());
    let end = out.iter().position(|b| *b == 0).unwrap();
    String::from_utf8_lossy(&out[..end]).into_owned()
}

/// On Windows the game calls `FreeLibrary` when it stops: Windows then calls
/// `DllMain` with the reason "detach" and null, while all threads still run.
#[cfg(windows)]
fn stop() -> ! {
    use std::ffi::c_void;
    extern "system" {
        fn DllMain(library: *mut c_void, reason: u32, reserved: *mut c_void) -> i32;
    }
    const DLL_PROCESS_DETACH: u32 = 0;
    // SAFETY: this is what Windows does, neither pointer is followed.
    unsafe {
        DllMain(
            std::ptr::null_mut(),
            DLL_PROCESS_DETACH,
            std::ptr::null_mut(),
        )
    };
    std::process::exit(0)
}

/// On Linux the end of the process itself runs `.fini_array`.
#[cfg(unix)]
fn stop() -> ! {
    std::process::exit(0)
}

/// Not a test of its own: the game that `queued_writes_survive` starts.
#[test]
#[ignore = "started by queued_writes_survive"]
fn game() {
    if std::env::var("EXTDB_UNLOAD_GAME").is_err() {
        return;
    }
    assert_eq!(say("9:ADD_DATABASE:TestDB"), "[1]");
    assert_eq!(say("9:ADD_DATABASE_PROTOCOL:TestDB:SQL:p"), "[1]");
    for i in 0..WRITES {
        say(&format!(
            "1:p:INSERT INTO extdb_unload.rows_test (n) VALUES ({i})"
        ));
    }
    stop()
}

#[test]
#[ignore = "requires a database server"]
fn queued_writes_survive() {
    if std::env::var("EXTDB_TEST_DB").is_err() {
        return;
    }
    let dir = folder("unload");
    let ext = Ext::new_at_base(&dir);
    let call = |text: &str| String::from_utf8_lossy(&ext.call(text.as_bytes(), 8192)).into_owned();
    assert_eq!(call("9:ADD_DATABASE:TestDB"), "[1]");
    assert_eq!(call("9:ADD_DATABASE_PROTOCOL:TestDB:SQL:p"), "[1]");
    for sql in [
        "DROP DATABASE IF EXISTS extdb_unload",
        "CREATE DATABASE extdb_unload",
        "CREATE TABLE extdb_unload.rows_test (n INT PRIMARY KEY)",
    ] {
        assert!(call(&format!("0:p:{sql}")).starts_with("[1"), "{sql}");
    }
    let status = Command::new(dir.join(GAME))
        .args(["--ignored", "--exact", "game", "--nocapture"])
        .env("EXTDB_UNLOAD_GAME", "1")
        .status()
        .unwrap();
    let count = call("0:p:SELECT COUNT(*) FROM extdb_unload.rows_test");
    call("0:p:DROP DATABASE extdb_unload");
    ext.stop();
    assert_eq!(count, format!("[1,[[{WRITES}]]]"));
    assert_eq!(status.code(), Some(0), "the game crashed");
    let _ = std::fs::remove_dir_all(&dir);
}
