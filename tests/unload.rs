/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! The finished library is loaded, gets many writes and is unloaded at once,
//! as Arma does it when the server stops. Needs a server like
//! `integration.rs` and takes the same settings:
//!
//!   EXTDB_TEST_DB=1 EXTDB_TEST_PORT=13306 cargo test --test unload -- --ignored
//!
//! The loading happens in a process of its own: its exit code tells whether
//! a thread ran on in code that was gone.

use extdb3::Ext;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

const WRITES: usize = 5_000;
type Call = extern "C" fn(*mut c_char, c_int, *const c_char);

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

const LIBRARY: &str = if cfg!(windows) {
    "extdb3.dll"
} else {
    "libextdb3.so"
};

/// Cargo itself tells where the finished library lies: the folders below
/// `target` differ between its versions, and an older build can lie around.
fn built_library() -> PathBuf {
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args(["build", "--lib", "--locked", "--message-format=json"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let done = cargo.output().unwrap();
    let text = String::from_utf8_lossy(&done.stdout);
    let errors = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{errors}");
    // File names are the only texts in there that end like this.
    let path = text
        .split('"')
        .rfind(|t| t.ends_with(LIBRARY))
        .unwrap_or_else(|| panic!("{LIBRARY} is not in the answer of cargo: {errors}"));
    PathBuf::from(path.replace(r"\\", r"\"))
}

/// Library with settings beside it in a folder of its own.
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
    let built = built_library();
    std::fs::copy(&built, dir.join(LIBRARY)).unwrap_or_else(|e| panic!("{}: {e}", built.display()));
    dir
}

#[cfg(windows)]
unsafe fn load(path: &Path) -> (*mut c_void, Call) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let library = LoadLibraryW(wide.as_ptr());
    assert!(!library.is_null());
    let call = GetProcAddress(library, c"RVExtension".as_ptr().cast()).unwrap();
    (
        library,
        std::mem::transmute::<unsafe extern "system" fn() -> isize, Call>(call),
    )
}

#[cfg(windows)]
unsafe fn unload(library: *mut c_void) {
    assert_ne!(windows_sys::Win32::Foundation::FreeLibrary(library), 0);
    // A thread that ran on would crash the process now.
    std::thread::sleep(std::time::Duration::from_millis(1500));
}

#[cfg(unix)]
unsafe fn load(path: &Path) -> (*mut c_void, Call) {
    let path = CString::new(path.to_str().unwrap()).unwrap();
    let library = libc::dlopen(path.as_ptr(), libc::RTLD_NOW);
    assert!(!library.is_null());
    let call = libc::dlsym(library, c"RVExtension".as_ptr());
    assert!(!call.is_null());
    (library, std::mem::transmute::<*mut c_void, Call>(call))
}

/// The end of the process does the rest.
#[cfg(unix)]
unsafe fn unload(library: *mut c_void) {
    libc::dlclose(library);
}

fn say(call: Call, text: &str) -> String {
    let mut out = [0u8; 1024];
    let text = CString::new(text).unwrap();
    call(out.as_mut_ptr().cast(), out.len() as c_int, text.as_ptr());
    let end = out.iter().position(|b| *b == 0).unwrap();
    String::from_utf8_lossy(&out[..end]).into_owned()
}

/// Not a test of its own: the process that `queued_writes_survive` starts.
#[test]
#[ignore = "started by queued_writes_survive"]
fn child() {
    let Ok(library) = std::env::var("EXTDB_UNLOAD_LIBRARY") else {
        return;
    };
    // SAFETY: the library exports what Arma expects.
    let (library, call) = unsafe { load(Path::new(&library)) };
    assert_eq!(say(call, "9:ADD_DATABASE:TestDB"), "[1]");
    assert_eq!(say(call, "9:ADD_DATABASE_PROTOCOL:TestDB:SQL:p"), "[1]");
    for i in 0..WRITES {
        say(
            call,
            &format!("1:p:INSERT INTO extdb_unload.rows_test (n) VALUES ({i})"),
        );
    }
    unsafe { unload(library) };
    std::process::exit(0);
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
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "child", "--nocapture"])
        .env("EXTDB_UNLOAD_LIBRARY", dir.join(LIBRARY))
        .status()
        .unwrap();
    let count = call("0:p:SELECT COUNT(*) FROM extdb_unload.rows_test");
    call("0:p:DROP DATABASE extdb_unload");
    ext.stop();
    assert_eq!(count, format!("[1,[[{WRITES}]]]"));
    assert_eq!(
        status.code(),
        Some(0),
        "the process with the library crashed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
