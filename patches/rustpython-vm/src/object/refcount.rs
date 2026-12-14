//! Dekopon: the strong count of `rustpython-common`'s `RefCount`, with room for a 32-bit target.
//!
//! Upstream splits the word between a weak count nothing reads and the strong count, which leaves
//! 15 bits on wasm32. Every `str` holds a reference to the `str` type, so some 18,000 live strings
//! on top of the standard library's own overflowed that type's count and aborted the process.
//! Here the strong count takes every bit the flags do not.

use crate::common::atomic::{Ordering, PyAtomic, Radium};

// State layout (usize): [1 bit: destructed] [1 bit: reserved] [1 bit: leaked] [strong count]
const DESTRUCTED: usize = 1 << (usize::BITS - 1);
const LEAKED: usize = 1 << (usize::BITS - 3);
/// 2^29 - 1 on wasm32: a reference is a four-byte pointer, so reaching it takes 2 GiB of them.
const STRONG: usize = LEAKED - 1;

#[inline(never)]
#[cold]
fn refcount_overflow() -> ! {
    std::process::abort();
}

pub(super) struct RefCount {
    state: PyAtomic<usize>,
}

impl RefCount {
    /// Create a new RefCount with strong count = 1
    pub(super) fn new() -> Self {
        Self {
            state: Radium::new(1),
        }
    }

    /// Get current strong count
    #[inline]
    pub(super) fn get(&self) -> usize {
        self.state.load(Ordering::Relaxed) & STRONG
    }

    /// Increment strong count
    #[inline]
    pub(super) fn inc(&self) {
        let old = self.state.fetch_add(1, Ordering::Relaxed);
        if old & DESTRUCTED != 0 || old & STRONG == STRONG {
            refcount_overflow();
        }
        if old & STRONG == 0 {
            // The previous fetch_add created a permission to run decrement again
            self.state.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn inc_by(&self, n: usize) {
        debug_assert!(n <= STRONG);
        let old = self.state.fetch_add(n, Ordering::Relaxed);
        if old & DESTRUCTED != 0 || old & STRONG > STRONG - n {
            refcount_overflow();
        }
    }

    /// Returns true if successful
    #[inline]
    #[must_use]
    pub(super) fn safe_inc(&self) -> bool {
        let mut old = self.state.load(Ordering::Relaxed);
        loop {
            if old & DESTRUCTED != 0 || old & STRONG == 0 {
                return false;
            }
            if old & STRONG == STRONG {
                refcount_overflow();
            }
            match self.state.compare_exchange_weak(
                old,
                old + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(curr) => old = curr,
            }
        }
    }

    /// Decrement strong count. Returns true when count drops to 0.
    #[inline]
    #[must_use]
    pub(super) fn dec(&self) -> bool {
        let old = self.state.fetch_sub(1, Ordering::Release);

        // LEAKED objects never reach 0
        if old & LEAKED != 0 {
            return false;
        }

        if old & STRONG == 1 {
            core::sync::atomic::fence(Ordering::Acquire);
            return true;
        }
        false
    }

    /// Mark this object as leaked (interned). It will never be deallocated.
    pub(super) fn leak(&self) {
        debug_assert!(!self.is_leaked());
        self.state.fetch_or(LEAKED, Ordering::AcqRel);
    }

    /// Check if this object is leaked (interned).
    pub(super) fn is_leaked(&self) -> bool {
        self.state.load(Ordering::Acquire) & LEAKED != 0
    }
}
