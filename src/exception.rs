use rustpython_vm::{
    PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyType, PyTypeRef},
    types::{PyTypeFlags, PyTypeSlots},
};

// A script can still change `__annotations__`, which RustPython leaves mutable; nothing here reads
// it. The cache lives as long as the thread, as `Context::genesis` does.
pub(crate) type ExceptionClass = std::cell::OnceCell<PyTypeRef>;

pub(crate) fn immutable_exception_type(
    cache: &'static std::thread::LocalKey<ExceptionClass>,
    vm: &VirtualMachine,
    module: &'static str,
    name: &'static str,
    base: PyTypeRef,
) -> PyResult<PyTypeRef> {
    if let Some(class) = cache.with(|cell| cell.get().cloned()) {
        return Ok(class);
    }
    let attrs = [(
        vm.ctx.intern_str("__module__"),
        vm.ctx.new_str(module).into(),
    )]
    .into_iter()
    .collect();
    let class = PyType::new_heap(
        name,
        vec![base],
        attrs,
        PyTypeSlots::new(
            name,
            PyTypeFlags::heap_type_flags() | PyTypeFlags::HAS_DICT | PyTypeFlags::IMMUTABLETYPE,
        ),
        vm.ctx.types.type_type.to_owned(),
        &vm.ctx,
    )
    .map_err(|cause| vm.new_runtime_error(format!("creating {module}.{name}: {cause}")))?;
    Ok(cache.with(|cell| cell.get_or_init(|| class).clone()))
}

pub(crate) fn exception(
    vm: &VirtualMachine,
    class: PyResult<PyTypeRef>,
    message: impl Into<String>,
) -> PyBaseExceptionRef {
    match class {
        Ok(class) => vm.new_exception_msg(class, message.into().into()),
        Err(error) => error,
    }
}
