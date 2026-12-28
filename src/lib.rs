/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! extDB-RS: pure-Rust drop-in rebuild of extDB3 (Arma extension).
//!
//! Exported symbols, as extDB3 1.033: `RVExtension(char *output, int
//! outputSize, const char *function)`, `RVExtensionVersion` and
//! `RVExtensionArgs` (`__stdcall` on Windows is a no-op distinction on
//! x86_64). Initialization is lazy (first call) — no work happens
//! under the Windows loader lock beyond storing the module handle in
//! `DllMain`. Panics are caught at this boundary and turned into the
//! extDB3Exception error string; output writes are clamped to
//! `outputSize - 1` payload bytes.

use std::ffi::{c_char, c_int, CStr};
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

pub(crate) mod affinity;
pub mod beguid;
pub mod config;
pub mod db;
pub mod ext;
pub mod format;
pub mod logger;
pub mod pool;
pub mod protocols;
pub mod slowlog;
pub mod sqfparser;
pub mod timeutil;

pub use ext::Ext;

static EXT: OnceLock<Ext> = OnceLock::new();

/// Lock a mutex, recovering from poisoning. Every lock in this crate guards
/// plain data (maps, counters, pool/logger state) with no cross-lock
/// invariants that a panic mid-operation could corrupt in a way that makes
/// recovery unsafe: std collections stay structurally valid, and the
/// panicking call itself is converted to an error string at the FFI/worker
/// boundary. Without recovery, one panic would brick the extension for the
/// rest of the process lifetime (every later call re-panics on the poison).
#[inline]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// RwLock read guard with poison recovery (see [`lock`]).
#[inline]
pub(crate) fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    match lock.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// RwLock write guard with poison recovery (see [`lock`]).
#[inline]
pub(crate) fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    match lock.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(windows)]
static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);

#[cfg(windows)]
mod ffi_windows {
    use super::MODULE_HANDLE;
    use std::sync::atomic::Ordering;

    /// Attach stores the module handle ONLY (no work under the loader lock).
    /// Detach finishes the open queries, see [`super::finish`]; worker
    /// threads are never joined here (that would deadlock under the loader
    /// lock).
    #[no_mangle]
    pub extern "system" fn DllMain(
        hinst: *mut std::ffi::c_void,
        reason: u32,
        reserved: *mut std::ffi::c_void,
    ) -> i32 {
        const DLL_PROCESS_ATTACH: u32 = 1;
        const DLL_PROCESS_DETACH: u32 = 0;
        match reason {
            DLL_PROCESS_ATTACH => {
                MODULE_HANDLE.store(hinst as usize, Ordering::SeqCst);
            }
            DLL_PROCESS_DETACH => {
                // Null: FreeLibrary. Arma does that when the server stops
                // normally, all threads still run (measured on 2.22, see
                // README). Otherwise the process already ends and the
                // worker threads are gone: only write out buffered logs
                // (never blocks).
                if reserved.is_null() {
                    super::finish();
                } else {
                    crate::logger::flush_buffered();
                }
            }
            _ => {}
        }
        1 // TRUE
    }
}

/// The library is being unloaded: finish the open queries. Without a call
/// before there is nothing to finish, and nothing is started for it.
fn finish() {
    if let Some(ext) = EXT.get() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ext.unload()));
    }
}

/// Linux counterpart of `DLL_PROCESS_DETACH`: runs at process exit and on
/// `dlclose`, in both cases with all threads alive.
#[cfg(target_os = "linux")]
#[used]
#[link_section = ".fini_array"]
static FINISH_ON_UNLOAD: extern "C" fn() = {
    extern "C" fn unload() {
        finish();
        crate::logger::flush_buffered();
    }
    unload
};

fn module_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = windows_module_path() {
            return p;
        }
    }
    #[cfg(unix)]
    {
        if let Some(p) = unix_module_path() {
            return p;
        }
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(windows)]
fn windows_module_path() -> Option<PathBuf> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{
        GetModuleFileNameW, GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    };

    // Without UNCHANGED_REFCOUNT this call keeps the library loaded: the
    // game's FreeLibrary would do nothing, and the detach would only come at
    // the end of the process, when the worker threads are already gone.
    let flags =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut hmod: HMODULE = std::ptr::null_mut();
    let addr = RVExtension as *const c_void as *const u16;
    let ok = unsafe { GetModuleHandleExW(flags, addr, &mut hmod) };
    if ok == 0 || hmod.is_null() {
        if MODULE_HANDLE.load(Ordering::SeqCst) != 0 {
            hmod = MODULE_HANDLE.load(Ordering::SeqCst) as HMODULE;
        } else {
            return None;
        }
    }
    let mut buf = vec![0u16; 1024];
    let len = loop {
        let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) };
        if len == 0 {
            return None;
        }
        // GetModuleFileNameW returns the buffer size when the path did not
        // fit; grow and retry instead of silently truncating the config dir.
        if (len as usize) < buf.len() || buf.len() >= 32_768 {
            break len as usize;
        }
        buf.resize(buf.len() * 2, 0);
    };
    let s = String::from_utf16_lossy(&buf[..len]);
    Some(PathBuf::from(s))
}

#[cfg(unix)]
fn unix_module_path() -> Option<PathBuf> {
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        let ret = libc::dladdr(RVExtension as *const libc::c_void, &mut info);
        if ret == 0 || info.dli_fname.is_null() {
            return None;
        }
        let cstr = CStr::from_ptr(info.dli_fname);
        Some(PathBuf::from(cstr.to_string_lossy().into_owned()))
    }
}

fn global_ext() -> &'static Ext {
    EXT.get_or_init(|| Ext::new(&module_path()))
}

fn write_output(output: *mut c_char, output_size: c_int, bytes: &[u8]) {
    if output.is_null() || output_size <= 0 {
        return;
    }
    let limit = (output_size - 1) as usize;
    let bytes = &bytes[..bytes.len().min(limit)];
    // C-string semantics: stop at the first NUL. This runs on the Arma
    // thread for every reply; the std search checks a word at a time.
    let bytes = CStr::from_bytes_until_nul(bytes).map_or(bytes, CStr::to_bytes);
    let n = bytes.len();
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output as *mut u8, n);
        *output.add(n) = 0;
    }
}

/// The Arma extension entry point. `outputSize` includes the NUL
/// terminator, exactly as Arma passes it; the effective payload limit
/// is `outputSize - 1` (the original decremented once in `main.cpp`).
#[no_mangle]
// FFI contract with Arma: pointers are valid for the call duration.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn RVExtension(output: *mut c_char, output_size: c_int, function: *const c_char) {
    if output.is_null() || output_size <= 0 {
        return;
    }
    if function.is_null() {
        write_output(output, output_size, b"");
        return;
    }
    // SAFETY: Arma guarantees a NUL-terminated input string, valid for the
    // call duration. Borrowed zero-copy: `Ext::reply` copies only for queued
    // async jobs, which own their data.
    let input = unsafe { CStr::from_ptr(function) }.to_bytes();
    let limit = (output_size - 1) as usize;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        global_ext().reply(input, limit)
    }))
    .unwrap_or(ext::Reply::Static(
        b"[0,\"Error extDB3Exception Exception\"]",
    ));
    result.with_bytes(|bytes| write_output(output, output_size, bytes));
}

/// Called once by Arma when it loads the extension; the text only goes to
/// the server's RPT log. Kept below the 32 bytes older engines pass.
#[no_mangle]
pub extern "C" fn RVExtensionVersion(output: *mut c_char, output_size: c_int) {
    const VERSION: &str = concat!("extDB3 v1033 (extDB-RS ", env!("CARGO_PKG_VERSION"), ")");
    write_output(output, output_size, VERSION.as_bytes());
}

/// `callExtension` with an argument array: exported but not supported,
/// exactly as in extDB3 1.033.
#[no_mangle]
pub extern "C" fn RVExtensionArgs(
    output: *mut c_char,
    output_size: c_int,
    _function: *const c_char,
    _argv: *const *const c_char,
    _argc: c_int,
) -> c_int {
    write_output(output, output_size, b"not supported");
    0
}

#[cfg(test)]
mod driver_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_args_exports() {
        let mut buf = [0x7f as c_char; 32];
        RVExtensionVersion(buf.as_mut_ptr(), buf.len() as c_int);
        let text = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
        assert!(text.starts_with("extDB3 v1033 (extDB-RS "), "{text}");
        let null = std::ptr::null();
        let code = RVExtensionArgs(buf.as_mut_ptr(), 4, null, std::ptr::null(), 0);
        assert_eq!(code, 0);
        let text = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().unwrap();
        assert_eq!(text, "not", "clamped to the buffer");
        RVExtensionVersion(std::ptr::null_mut(), 32);
    }

    #[test]
    fn output_is_clamped_and_ends_at_the_first_nul() {
        // Returns what was written before the terminator, and checks that
        // nothing after it was touched.
        let write = |size: usize, bytes: &[u8]| {
            let mut buf = vec![0x7fu8; 64];
            write_output(buf.as_mut_ptr() as *mut c_char, size as c_int, bytes);
            let end = buf.iter().position(|b| *b == 0).unwrap();
            assert!(end < size);
            assert!(buf[end + 1..].iter().all(|b| *b == 0x7f));
            buf.truncate(end);
            buf
        };
        assert_eq!(write(16, b"[1,[[1]]]"), b"[1,[[1]]]");
        assert_eq!(write(16, b""), b"");
        assert_eq!(write(1, b"abc"), b"");
        // Exactly full, and one byte too long.
        assert_eq!(write(4, b"abc"), b"abc");
        assert_eq!(write(4, b"abcd"), b"abc");
        // NUL inside, right at and beyond the limit.
        assert_eq!(write(16, b"ab\0cd"), b"ab");
        assert_eq!(write(16, b"\0ab"), b"");
        assert_eq!(write(4, b"abc\0"), b"abc");
        assert_eq!(write(4, b"abcde\0f"), b"abc");
        // Every position within a longer reply (word-wise search).
        for nul in 0..40 {
            let mut bytes = [b'x'; 40];
            bytes[nul] = 0;
            assert_eq!(write(64, &bytes).len(), nul);
        }
    }
}
