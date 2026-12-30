use rustpython_vm::{
    AsObject, Py, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
    builtins::{PyDictRef, PyStrInterned, PyType},
};

include!("modules.rs");

const REMOVED_BUILTINS: [&str; 6] = ["open", "input", "breakpoint", "compile", "eval", "exec"];
const DENIED_MODULES: [&str; 14] = [
    "sys",
    "os",
    "pathlib",
    "hashlib",
    "hmac",
    "socket",
    "ssl",
    "sqlite3",
    "subprocess",
    "threading",
    "ctypes",
    "tkinter",
    "webbrowser",
    "_dekopon_policy",
];

#[rustpython_vm::pymodule(name = "_dekopon_policy")]
pub(crate) mod policy_module {
    use rustpython_vm::{
        AsObject, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
        builtins::{PyStrRef, PyTupleRef},
        function::FuncArgs,
    };

    const IMPORT_ARGUMENTS: [&str; 5] = ["name", "globals", "locals", "fromlist", "level"];

    fn import_argument(
        args: &FuncArgs,
        index: usize,
        name: &str,
        vm: &VirtualMachine,
    ) -> PyResult<Option<PyObjectRef>> {
        let positional = args.args.get(index).cloned();
        let keyword = args.kwargs.get(name).cloned();
        if positional.is_some() && keyword.is_some() {
            return Err(vm.new_type_error(format!(
                "__import__() got multiple values for argument '{name}'"
            )));
        }
        Ok(positional.or(keyword))
    }

    #[pyfunction]
    fn guarded_import(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        if args.args.len() > IMPORT_ARGUMENTS.len() {
            return Err(vm.new_type_error(format!(
                "__import__() takes at most {} arguments ({} given)",
                IMPORT_ARGUMENTS.len(),
                args.args.len()
            )));
        }
        if let Some(unexpected) = args
            .kwargs
            .keys()
            .find(|keyword| !IMPORT_ARGUMENTS.contains(&keyword.as_str()))
        {
            return Err(vm.new_type_error(format!(
                "__import__() got an unexpected keyword argument '{unexpected}'"
            )));
        }

        let name_object = import_argument(&args, 0, "name", vm)?
            .ok_or_else(|| vm.new_type_error("__import__() missing required argument 'name'"))?;
        let name = PyStrRef::try_from_object(vm, name_object)?;
        let name = name
            .to_str()
            .ok_or_else(|| vm.new_import_error("module name must be UTF-8", name.clone()))?;

        let level = import_argument(&args, 4, "level", vm)?
            .map(|value| i32::try_from_object(vm, value))
            .transpose()?
            .unwrap_or(0);
        if level != 0 || !super::is_allowed_module(name) {
            return Err(vm.new_import_error(
                format!("import of '{name}' is not permitted"),
                vm.ctx.new_utf8_str(name),
            ));
        }

        // Return a module from the Rust-owned `sys`; never keep or call Python's own import
        // functions.
        let modules = vm.sys_module.get_attr("modules", vm)?;
        let module = modules.get_item(name, vm)?;

        // Refuse private names, `*` and modules, or `from json import decoder` would get around the
        // list.
        if let Some(fromlist) = import_argument(&args, 3, "fromlist", vm)?
            && !vm.is_none(&fromlist)
        {
            if !fromlist.class().is(vm.ctx.types.tuple_type) {
                return Err(vm.new_type_error("__import__() fromlist must be an exact tuple"));
            }
            let fromlist = PyTupleRef::try_from_object(vm, fromlist)?;
            for requested in fromlist.iter() {
                let requested_object = PyStrRef::try_from_object(vm, requested.clone())?;
                let requested = requested_object
                    .to_str()
                    .ok_or_else(|| {
                        vm.new_import_error("imported name must be UTF-8", requested_object.clone())
                    })?
                    .to_owned();
                if requested == "*" || requested.starts_with('_') {
                    return Err(vm.new_import_error(
                        format!("import of '{name}.{requested}' is not permitted"),
                        vm.ctx.new_utf8_str(format!("{name}.{requested}")),
                    ));
                }
                let value = module.get_attr(&requested_object, vm).map_err(|_| {
                    vm.new_import_error(
                        format!("cannot import name '{requested}' from '{name}'"),
                        vm.ctx.new_utf8_str(name),
                    )
                })?;
                if value.class().fast_issubclass(vm.ctx.types.module_type) {
                    return Err(vm.new_import_error(
                        format!("module-valued import of '{name}.{requested}' is not permitted"),
                        vm.ctx.new_utf8_str(format!("{name}.{requested}")),
                    ));
                }
            }
        }

        Ok(module)
    }
}

// Every interpreter on a thread shares `type`, so dropping this puts `__subclasses__` back, or the
// next one fails in frozen `abc` code.
#[must_use]
pub(crate) struct ClosedIntrospection {
    type_type: &'static Py<PyType>,
    name: &'static PyStrInterned,
    subclasses: Option<PyObjectRef>,
}

impl Drop for ClosedIntrospection {
    fn drop(&mut self) {
        if let Some(subclasses) = self.subclasses.take() {
            self.type_type
                .attributes
                .write()
                .insert(self.name, subclasses);
            self.type_type.modified();
        }
    }
}

pub(crate) fn install(vm: &VirtualMachine, sql: bool) -> PyResult<ClosedIntrospection> {
    // Import everything while RustPython's own import machinery is intact. Its frozen io.py needs a
    // `FileIO` that `_io` lacks, so `io` is `_io`'s memory streams, set before csv imports it.
    let memory_io = vm.import("_io", 0)?;
    for name in ["open", "open_code", "FileIO"] {
        let _removed = memory_io.del_attr(name, vm);
    }
    vm.sys_module
        .get_attr("modules", vm)?
        .set_item("io", memory_io.clone(), vm)?;
    let public_modules = ALLOWED_MODULES
        .iter()
        .copied()
        .chain(sql.then_some("sqlite3"))
        .map(|name| vm.import(name, 0).map(|module| (name, module)))
        .collect::<PyResult<Vec<_>>>()?;
    // Cache warming is optional because the RustPython fork checks subclasses natively, so never
    // expose a traversal callable to scripts.
    let numbers = vm.import("numbers", 0)?;
    let scalar_types = [
        vm.ctx.types.int_type.as_object().to_owned(),
        vm.ctx.types.bool_type.as_object().to_owned(),
        vm.ctx.types.float_type.as_object().to_owned(),
        vm.ctx.types.complex_type.as_object().to_owned(),
        vm.import("decimal", 0)?.get_attr("Decimal", vm)?,
        vm.import("fractions", 0)?.get_attr("Fraction", vm)?,
    ];
    let issubclass = vm.builtins.get_attr("issubclass", vm)?;
    let mut numeric_abcs = ["Number", "Complex", "Real", "Rational", "Integral"]
        .into_iter()
        .map(|name| numbers.get_attr(name, vm))
        .collect::<PyResult<Vec<_>>>()?;
    numeric_abcs.push(scalar_types[5].clone()); // Fraction itself has ABCMeta.
    for abc in numeric_abcs {
        for scalar in &scalar_types {
            issubclass.call((scalar.clone(), abc.clone()), vm)?;
        }
    }
    // `Counter.most_common(n)` and `statistics.mode` import heapq when called, which the guard
    // refuses.
    let collections = vm.import("collections", 0)?;
    collections.set_attr("heapq", vm.import("heapq", 0)?, vm)?;

    let script_sys = vm.import("_dekopon_sys", 0)?;
    let policy = vm.import("_dekopon_policy", 0)?;
    let guarded_import = policy.get_attr("guarded_import", vm)?;

    let modules_object = vm.sys_module.get_attr("modules", vm)?;
    let modules = PyDictRef::try_from_object(vm, modules_object)?;

    // Frozen modules can hold aliases of these. Compare identities, not names, or `re.compile` goes
    // too.
    let privileged_callables = ["__import__"]
        .into_iter()
        .chain(REMOVED_BUILTINS)
        .filter_map(|name| vm.builtins.get_attr(name, vm).ok())
        .collect::<Vec<_>>();
    // namedtuple calls the `eval` that this policy removes, so it would only fail with a NameError.
    let namedtuple = collections.get_attr("namedtuple", vm)?;
    let denied_modules = DENIED_MODULES
        .iter()
        .filter_map(|name| modules.get_item(*name, vm).ok())
        .collect::<Vec<_>>();

    for module in modules.values_vec() {
        // Loaders and specs lead back to frozen importlib functions, a way around the guard.
        for metadata in ["__loader__", "__spec__", "__cached__", "__file__"] {
            let _removed = module.del_attr(metadata, vm);
        }
        let Ok(namespace) = module.get_attr("__dict__", vm) else {
            continue;
        };
        let Ok(namespace) = PyDictRef::try_from_object(vm, namespace) else {
            continue;
        };
        for (key, value) in namespace.items_vec() {
            let privileged = privileged_callables
                .iter()
                .any(|callable| value.is(callable))
                || value.is(&namedtuple);
            let denied_reference = denied_modules
                .iter()
                .any(|denied_module| value.is(denied_module));
            if privileged || denied_reference {
                let _removed = namespace.del_item(key.as_object(), vm);
            }
        }
    }

    // `re.enum` leads to `enum.sys.modules`, and `re` no longer needs it.
    if let Some((_, re_module)) = public_modules.iter().find(|(name, _)| *name == "re") {
        let _removed = re_module.del_attr("enum", vm);
    }

    // `type.__subclasses__` reaches importlib's loader classes, and RustPython 0.5.0 can panic
    // while listing them.
    let type_type = vm.ctx.types.type_type;
    let name = vm.ctx.intern_str("__subclasses__");
    type_type.modified();
    let closed = ClosedIntrospection {
        type_type,
        name,
        subclasses: type_type.attributes.write().shift_remove(name),
    };
    if closed.subclasses.is_none() {
        return Err(vm.new_runtime_error("failed to close type introspection"));
    }

    vm.builtins.set_attr("__import__", guarded_import, vm)?;
    let builtins = vm.builtins.dict();
    for name in REMOVED_BUILTINS {
        let _removed = builtins.del_item(name, vm);
    }

    // A leftover reference to the real `sys` must not lead back to importlib or a denied module.
    let public_registry = vm.ctx.new_dict();
    for (name, module) in public_modules {
        public_registry.set_item(name, module, vm)?;
    }
    // Not earlier: it would stand in for the real `sys` among `denied_modules`, and references to
    // that one would survive.
    public_registry.set_item("sys", script_sys, vm)?;
    vm.sys_module.set_attr("modules", public_registry, vm)?;
    Ok(closed)
}

pub(crate) fn is_allowed_module(name: &str) -> bool {
    ALLOWED_MODULES.contains(&name)
        || name == "sys"
        || (name == "sqlite3" && crate::sqlite::active())
}

#[cfg(test)]
mod tests {
    use super::{ALLOWED_MODULES, is_allowed_module};

    #[test]
    fn allowlist_is_exact_and_closed() {
        for allowed in [
            "json",
            "re",
            "yaml",
            "time",
            "math",
            "random",
            "secrets",
            "datetime",
            "statistics",
            "collections",
            "itertools",
            "functools",
            "decimal",
            "fractions",
            "csv",
            "io",
            "base64",
            "dekopon_requests",
            "dekopon_subshell",
            "dekopon_numeric",
            "sys",
        ] {
            assert!(is_allowed_module(allowed), "{allowed}");
        }
        assert_eq!(
            is_allowed_module("dekopon_tables"),
            cfg!(feature = "tables")
        );
        let mut exact = vec![
            "json",
            "re",
            "yaml",
            "time",
            "math",
            "random",
            "secrets",
            "datetime",
            "statistics",
            "collections",
            "itertools",
            "functools",
            "decimal",
            "fractions",
            "csv",
            "io",
            "base64",
            "dekopon_numeric",
        ];
        if cfg!(feature = "tables") {
            exact.push("dekopon_tables");
        }
        if cfg!(feature = "http") {
            exact.extend(["dekopon_requests", "dekopon_subshell"]);
        }
        assert_eq!(ALLOWED_MODULES, exact);
        for denied in [
            "re._parser",
            "json.decoder",
            "_dekopon_sys",
            "os",
            "hashlib",
            "hmac",
            "ssl",
            "socket",
            "subprocess",
            "ctypes",
        ] {
            assert!(!is_allowed_module(denied), "{denied}");
        }
    }
}
