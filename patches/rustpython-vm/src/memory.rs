//! Dekopon: running out of linear memory becomes a `MemoryError`.
//!
//! Rust aborts when an allocation fails, and in the component an abort is a host trap that tells
//! the script's author nothing. Two checks run before that point, both asking the allocator itself
//! because the host's limit is not visible from here:
//!
//! - the allocator counts what it hands out, and each `CHECK_EVERY` bytes the eval loop and native
//!   iteration check that `RESERVE` is still free;
//! - an operation that makes one large allocation asks for it first (`check_memory`).
//!
//! The reserve counts only above `RESERVE_FROM`: concurrent invocations share a host budget, and
//! claiming a reserve a small script never needs would refuse scripts that fit.
//!
//! What stays a trap is one built-in call that runs past the reserve without asking, such as
//! `json.loads` on a million numbers, a format width in the millions, or `encode`, `upper`, `repr`
//! or `replace` on a string of tens of megabytes.

use crate::{PyObjectRef, PyResult, VirtualMachine};
use alloc::alloc::Layout;
#[cfg(target_arch = "wasm32")]
use core::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::{GlobalAlloc, System};

/// Kept free for what runs between two checks and for reporting the error itself.
const RESERVE: usize = 4 << 20;
/// Bytes handed out between two checks of the reserve. Smaller requests need no check of their own.
const CHECK_EVERY: usize = 1 << 20;
/// Linear memory below which no reserve is claimed. A started interpreter holds about 21 MiB.
#[cfg(target_arch = "wasm32")]
const RESERVE_FROM: usize = 32 << 20;

/// What must stay free once `bytes` more are in use.
fn reserve(bytes: usize) -> usize {
    #[cfg(target_arch = "wasm32")]
    if (core::arch::wasm32::memory_size(0) << 16).saturating_add(bytes) < RESERVE_FROM {
        return 0;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = bytes;
    RESERVE
}

fn has_room(bytes: usize) -> bool {
    let reserve = reserve(bytes);
    if bytes == 0 && reserve == 0 {
        return true;
    }
    let Some(layout) = bytes
        .checked_add(reserve)
        .and_then(|size| Layout::from_size_align(size, 16).ok())
    else {
        return false;
    };
    // SAFETY: the layout is not empty, and the block is freed with it and never read.
    // `black_box` keeps the compiler from dropping the unused allocation and assuming success.
    unsafe {
        let block = core::hint::black_box(System.alloc(layout));
        if block.is_null() {
            return false;
        }
        System.dealloc(block, layout);
    }
    true
}

/// Bytes handed out since the last check.
#[cfg(target_arch = "wasm32")]
static HANDED_OUT: AtomicUsize = AtomicUsize::new(0);
/// What may be handed out before the next one. Halved by each failed check, so that a handler gets
/// to run while a script that keeps catching the error cannot spend the reserve.
#[cfg(target_arch = "wasm32")]
static ALLOWANCE: AtomicUsize = AtomicUsize::new(CHECK_EVERY);

#[cfg(target_arch = "wasm32")]
struct Counted;

// SAFETY: every request goes to `System` unchanged.
#[cfg(target_arch = "wasm32")]
unsafe impl GlobalAlloc for Counted {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HANDED_OUT.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        HANDED_OUT.fetch_add(layout.size(), Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        HANDED_OUT.fetch_add(new_size, Ordering::Relaxed);
        unsafe { System.realloc(block, layout, new_size) }
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        unsafe { System.dealloc(block, layout) }
    }
}

#[cfg(target_arch = "wasm32")]
#[global_allocator]
static ALLOCATOR: Counted = Counted;

impl VirtualMachine {
    #[inline]
    pub(crate) fn memory_check_due(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            HANDED_OUT.load(Ordering::Relaxed) > ALLOWANCE.load(Ordering::Relaxed)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            false
        }
    }

    /// Run the periodic check if it is due.
    #[inline]
    pub(crate) fn check_reserve(&self) -> PyResult<()> {
        #[cfg(target_arch = "wasm32")]
        if self.memory_check_due() {
            let room = has_room(0);
            ALLOWANCE.store(
                if room {
                    CHECK_EVERY
                } else {
                    ALLOWANCE.load(Ordering::Relaxed) / 2
                },
                Ordering::Relaxed,
            );
            HANDED_OUT.store(0, Ordering::Relaxed);
            if !room {
                return Err(self.out_of_memory());
            }
        }
        Ok(())
    }

    /// Check that one allocation of `bytes` would succeed, before making it.
    #[inline]
    pub(crate) fn check_memory(&self, bytes: usize) -> PyResult<()> {
        if bytes < CHECK_EVERY || has_room(bytes) {
            Ok(())
        } else {
            Err(self.out_of_memory())
        }
    }

    /// Check the allocation that makes room for `additional` more elements of `size` bytes, which
    /// doubles the capacity. A buffer that would only just fit is refused: it leaves no reserve.
    #[inline]
    pub(crate) fn check_growth(
        &self,
        len: usize,
        capacity: usize,
        additional: usize,
        size: usize,
    ) -> PyResult<()> {
        let needed = len.saturating_add(additional);
        if needed <= capacity {
            return Ok(());
        }
        self.check_memory(needed.max(capacity.saturating_mul(2)).saturating_mul(size))
    }

    /// Make room in `elements` for `additional` more.
    #[inline]
    pub(crate) fn try_reserve<T>(&self, elements: &mut Vec<T>, additional: usize) -> PyResult<()> {
        self.check_growth(
            elements.len(),
            elements.capacity(),
            additional,
            size_of::<T>(),
        )?;
        elements.reserve(additional);
        Ok(())
    }

    /// Append one object that native code made, which runs no bytecode between two of them.
    pub(crate) fn push_object(
        &self,
        objects: &mut Vec<PyObjectRef>,
        object: PyObjectRef,
    ) -> PyResult<()> {
        self.check_reserve()?;
        self.try_reserve(objects, 1)?;
        objects.push(object);
        Ok(())
    }

    /// Collect objects that native code makes.
    pub(crate) fn collect_objects(
        &self,
        made: impl Iterator<Item = PyObjectRef>,
    ) -> PyResult<Vec<PyObjectRef>> {
        let mut objects = Vec::new();
        for object in made {
            self.push_object(&mut objects, object)?;
        }
        Ok(objects)
    }

    /// Copy a slice into one allocation of the exact size, checked first.
    pub(crate) fn copy_slice<T: Clone>(&self, slice: &[T]) -> PyResult<Vec<T>> {
        self.check_memory(size_of_val(slice))?;
        Ok(slice.to_vec())
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn out_of_memory(&self) -> crate::builtins::PyBaseExceptionRef {
        self.new_memory_error("the script ran out of memory")
    }
}
