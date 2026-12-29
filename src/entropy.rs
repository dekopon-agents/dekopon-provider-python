use dekopon_provider_sdk::provider::Random;
use std::cell::RefCell;

thread_local! {
    static CURRENT: RefCell<Option<Random>> = const { RefCell::new(None) };
}

pub(crate) struct EntropyScope(Option<Random>);

impl EntropyScope {
    pub(crate) fn install(random: Random) -> Self {
        Self(CURRENT.with(|current| current.replace(Some(random))))
    }
}

impl Drop for EntropyScope {
    fn drop(&mut self) {
        CURRENT.with(|current| {
            current.replace(self.0.take());
        });
    }
}

pub(crate) fn active() -> bool {
    CURRENT.with(|current| current.borrow().is_some())
}

pub(crate) fn draw(destination: &mut [u8]) -> Result<(), ()> {
    CURRENT.with(|current| {
        let borrowed = current.borrow();
        let random = borrowed.as_ref().ok_or(())?;
        #[cfg(test)]
        READS.with(|reads| reads.set(reads.get() + 1));
        random.fill(destination);
        Ok(())
    })
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn fill_random02(destination: &mut [u8]) -> Result<(), getrandom02::Error> {
    draw(destination).map_err(|()| getrandom02::Error::UNSUPPORTED)
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
getrandom02::register_custom_getrandom!(fill_random02);

// ahash initializes its two sets of four u64 keys once, in RustPython's
// genesis context. Only that getrandom 0.3 request gets a reproducible seed.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
thread_local! {
    static HASH_SEED: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) fn with_hash_seed<T>(initialize: impl FnOnce() -> T) -> T {
    HASH_SEED.set(Some(crate::limits::HASH_SEED));
    let result = initialize();
    HASH_SEED.set(None);
    result
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    destination: *mut u8,
    length: usize,
) -> Result<(), getrandom::Error> {
    if destination.is_null() && length != 0 {
        return Err(getrandom::Error::UNEXPECTED);
    }
    let mut bytes = vec![0; length];
    if let Some(seed) = HASH_SEED.take() {
        if length != 64 {
            return Err(getrandom::Error::UNEXPECTED);
        }
        let mut keys = mt19937::MT19937::new_with_slice_seed(&[seed]);
        rand_core::RngCore::fill_bytes(&mut keys, &mut bytes);
    } else {
        draw(&mut bytes).map_err(|()| getrandom::Error::UNEXPECTED)?;
    }
    if length != 0 {
        // SAFETY: getrandom supplies a writable region of `length` bytes; the initialized
        // temporary owns precisely that many bytes and a null pointer is used only for zero.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, length) };
    }
    Ok(())
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v04_custom(
    destination: *mut u8,
    length: usize,
) -> Result<(), getrandom04::Error> {
    if destination.is_null() && length != 0 {
        return Err(getrandom04::Error::UNEXPECTED);
    }
    let mut bytes = vec![0; length];
    draw(&mut bytes).map_err(|()| getrandom04::Error::UNEXPECTED)?;
    if length != 0 {
        // SAFETY: getrandom supplies a writable region of length bytes.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, length) };
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub(crate) static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[rustpython_vm::pymodule(name = "_dekopon_entropy")]
pub(crate) mod entropy_module {
    use crate::limits::ENTROPY_BYTES;
    use rustpython_vm::{PyResult, VirtualMachine, builtins::PyBytesRef};

    #[pyfunction]
    fn draw(length: isize, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        // Fail closed before sizing anything from the script.
        if !super::active() {
            return Err(vm.new_runtime_error("entropy unavailable outside invocation"));
        }
        let length =
            usize::try_from(length).map_err(|_| vm.new_value_error("negative entropy length"))?;
        if length > ENTROPY_BYTES {
            return Err(vm.new_value_error(format!("entropy length exceeds {ENTROPY_BYTES} bytes")));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| vm.new_memory_error("cannot allocate entropy buffer"))?;
        bytes.resize(length, 0);
        super::draw(&mut bytes)
            .map_err(|()| vm.new_runtime_error("entropy unavailable outside invocation"))?;
        Ok(vm.ctx.new_bytes(bytes))
    }
}
