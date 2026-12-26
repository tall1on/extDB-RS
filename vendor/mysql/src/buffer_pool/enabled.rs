#![cfg(feature = "buffer-pool")]

// extDB-RS patch: upstream keeps all buffers in one process-wide lock-free
// queue behind an `Arc`, which costs four contended atomic operations per
// packet (row, column definition, command) across all worker threads. A
// thread works on one connection at a time, so a short free list per thread
// serves the same purpose without sharing, and hands back the buffer that
// was used last. `RUST_MYSQL_BUFFER_POOL_CAP` is no longer read.

use std::{cell::RefCell, mem::take, ops::Deref, sync::OnceLock};

/// A packet and the one being read next to it are the most a thread holds.
const BUFFERS_PER_THREAD: usize = 2;
/// Upstream keeps up to 4 MiB, here that would be per worker thread. Larger
/// packets are rare: rows that fit the read buffer do not come through here.
const DEFAULT_MYSQL_BUFFER_SIZE_CAP: usize = 64 * 1024;

thread_local! {
    static FREE: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// Spare capacity a buffer may keep while it is not in use.
fn buffer_size_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("RUST_MYSQL_BUFFER_SIZE_CAP")
            .ok()
            .and_then(|x| x.parse().ok())
            .unwrap_or(DEFAULT_MYSQL_BUFFER_SIZE_CAP)
    })
}

/// Returns an empty buffer.
#[inline]
pub fn get_buffer() -> Buffer {
    // The list is gone while its thread shuts down: allocate instead.
    let buf = FREE.try_with(|free| free.borrow_mut().pop());
    Buffer(buf.ok().flatten().unwrap_or_default())
}

/// Packet buffer that returns to the free list of the dropping thread.
#[derive(Debug)]
pub struct Buffer(Vec<u8>);

impl AsMut<Vec<u8>> for Buffer {
    fn as_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.0.deref()
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        let mut buf = take(&mut self.0);
        if buf.capacity() == 0 {
            return;
        }
        buf.clear();
        buf.shrink_to(buffer_size_cap());
        let _ = FREE.try_with(|free| {
            let mut free = free.borrow_mut();
            if free.len() < BUFFERS_PER_THREAD {
                free.push(buf);
            }
        });
    }
}
