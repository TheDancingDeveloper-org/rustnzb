//! Bounded pool of decoded-output buffers (#327).
//!
//! Every article decodes to roughly 750 KB. Allocating that fresh per article
//! put page faults, zeroing and `free` on the hot path (about 14–17 % of CPU
//! in the Node B `perf` capture). The raw NNTP body is already pooled per
//! connection (`nzb-nntp` `body_pool`); this pools the decoded side the same
//! way, without a custom allocator or `unsafe`.
//!
//! Bounds, so retained memory cannot grow without limit:
//! - at most [`MAX_POOLED`] buffers are kept; extra returns are dropped;
//! - a buffer whose capacity exceeds [`MAX_RETAINED_CAPACITY`] is dropped
//!   rather than kept, so one oversize article does not pin its allocation.
//!
//! Worst-case retained memory is `MAX_POOLED * MAX_RETAINED_CAPACITY` (128 MiB),
//! typical is `MAX_POOLED * ~750 KB`. A buffer is always cleared on return, and
//! `decode_yenc_into` clears it again before writing, so stale bytes are never
//! read.

use parking_lot::Mutex;

/// Most buffers kept. Sized above the usual number of concurrent decodes
/// (blocking-pool threads busy decoding at once).
pub(crate) const MAX_POOLED: usize = 64;

/// Largest capacity a returned buffer may have and still be kept (2 MiB).
pub(crate) const MAX_RETAINED_CAPACITY: usize = 2 * 1024 * 1024;

/// A bounded free list of `Vec<u8>` output buffers.
pub(crate) struct DecodedBufferPool {
    free: Mutex<Vec<Vec<u8>>>,
    max_pooled: usize,
    max_capacity: usize,
}

impl DecodedBufferPool {
    pub(crate) const fn new(max_pooled: usize, max_capacity: usize) -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            max_pooled,
            max_capacity,
        }
    }

    /// Take a cleared buffer, reusing a pooled one when there is one.
    pub(crate) fn take(&self) -> Vec<u8> {
        self.free.lock().pop().unwrap_or_default()
    }

    /// Return a buffer. It is cleared; it is dropped instead when the pool is
    /// full, when it never allocated, or when its capacity is over the cap.
    pub(crate) fn give(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > self.max_capacity {
            return;
        }
        buf.clear();
        let mut free = self.free.lock();
        if free.len() < self.max_pooled {
            free.push(buf);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.free.lock().len()
    }
}

/// The process-wide pool used by the download engine's decode path.
pub(crate) static DECODED_BUFFERS: DecodedBufferPool =
    DecodedBufferPool::new(MAX_POOLED, MAX_RETAINED_CAPACITY);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returned_buffer_is_reused_and_cleared() {
        let pool = DecodedBufferPool::new(4, 1024);
        let mut buf = pool.take();
        buf.extend_from_slice(b"stale bytes");
        let ptr = buf.as_ptr();
        let cap = buf.capacity();
        pool.give(buf);
        assert_eq!(pool.len(), 1);

        let again = pool.take();
        assert_eq!(again.as_ptr(), ptr, "same allocation handed back");
        assert_eq!(again.capacity(), cap);
        assert!(again.is_empty(), "stale contents must be cleared");
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn pool_count_is_capped() {
        let pool = DecodedBufferPool::new(2, 1024);
        for _ in 0..5 {
            pool.give(Vec::with_capacity(16));
        }
        assert_eq!(pool.len(), 2);
    }

    #[test]
    fn oversize_and_empty_buffers_are_dropped() {
        let pool = DecodedBufferPool::new(4, 1024);
        pool.give(Vec::with_capacity(4096));
        pool.give(Vec::new());
        assert_eq!(pool.len(), 0);
        pool.give(Vec::with_capacity(1024));
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn empty_pool_hands_out_fresh_buffer() {
        let pool = DecodedBufferPool::new(4, 1024);
        let buf = pool.take();
        assert!(buf.is_empty());
        assert_eq!(buf.capacity(), 0);
    }
}
