// Freeze the imports of the locked standard library after applying the provider overrides.
use rustpython_ruff_python_ast::{ExceptHandler, Stmt};
use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::{Path, PathBuf},
};

include!("src/modules.rs");

fn module_path(name: &str) -> PathBuf {
    name.split('.').collect()
}

// Follow module-level imports and their fallbacks in the locked sources. Once the
// guard is installed, function bodies can only import already-loaded public modules.
fn imports(body: &[Stmt], package: &Path, pending: &mut Vec<PathBuf>) {
    for stmt in body {
        match stmt {
            Stmt::Import(i) => pending.extend(i.names.iter().map(|n| module_path(n.name.as_str()))),
            Stmt::ImportFrom(i) => {
                let mut base = PathBuf::new();
                if i.level > 0 {
                    base.push(package);
                    for _ in 1..i.level {
                        base.pop();
                    }
                }
                if let Some(module) = &i.module {
                    base.push(module_path(module.as_str()));
                }
                // A name in a from-list can itself be a submodule (e.g. json.scanner).
                pending.extend(i.names.iter().map(|n| base.join(n.name.as_str())));
                pending.push(base);
            }
            Stmt::Try(t) => {
                imports(&t.body, package, pending);
                for ExceptHandler::ExceptHandler(handler) in &t.handlers {
                    imports(&handler.body, package, pending);
                }
            }
            _ => {}
        }
    }
}

fn freeze(lib: &Path, frozen: &Path, mut patches: HashMap<&Path, String>) -> io::Result<()> {
    // Cargo reuses OUT_DIR even when a module is removed from the policy.
    if frozen.try_exists()? {
        fs::remove_dir_all(frozen)?;
    }
    // Private imports in policy::install and RustPython's startup codecs.
    let codecs = ["encodings.ascii", "encodings.latin_1", "encodings.utf_8"];
    let mut pending = ALLOWED_MODULES
        .iter()
        .copied()
        .chain(["heapq", "numbers"])
        .chain(codecs)
        .map(module_path)
        .collect::<Vec<_>>();
    // The policy supplies native _io, and RustPython has native _abc.
    let mut seen = HashSet::from([module_path("io"), module_path("_py_abc")]);
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let mut file = path.join("__init__.py");
        if !lib.join(&file).try_exists()? {
            file = path.with_extension("py");
        }
        let source = match patches.remove(file.as_path()) {
            Some(source) => source,
            None if lib.join(&file).try_exists()? => fs::read_to_string(lib.join(&file))?,
            None => continue, // Native module or imported attribute.
        };
        let package = file.parent().ok_or_else(|| changed(file.display()))?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            pending.push(parent.to_owned());
        }
        let parsed = rustpython_ruff_python_parser::parse_module(&source)
            .map_err(|error| changed(format!("{}: {error}", file.display())))?;
        imports(&parsed.syntax().body, package, &mut pending);
        fs::create_dir_all(frozen.join(package))?;
        fs::write(frozen.join(&file), source).map_err(|error| {
            io::Error::new(error.kind(), format!("freeze {}: {error}", file.display()))
        })?;
    }
    Ok(())
}

fn changed(detail: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("locked stdlib changed: {detail}"),
    )
}

fn occurrences(source: &str, marker: &str, expected: usize) -> io::Result<()> {
    let count = source.matches(marker).count();
    if count != expected {
        return Err(changed(format!(
            "expected {expected} occurrences of {marker:?}, found {count}"
        )));
    }
    Ok(())
}

fn unique(source: &str, marker: &str) -> io::Result<usize> {
    occurrences(source, marker, 1)?;
    locate(source, marker)
}

fn replace(source: &mut String, old: &str, new: &str) -> io::Result<()> {
    let start = unique(source, old)?;
    source.replace_range(start..start + old.len(), new);
    Ok(())
}

fn locate(source: &str, marker: &str) -> io::Result<usize> {
    source
        .find(marker)
        .ok_or_else(|| changed(format!("missing {marker:?}")))
}

// `pass` rather than deletion: in re/_parser.py each block is the whole body of an `if`.
fn drop_warnings(source: &mut String) -> io::Result<()> {
    const IMPORT: &str = "import warnings\n";
    occurrences(source, IMPORT, 3)?;
    for _ in 0..3 {
        let import = locate(source, IMPORT)?;
        let (_, indent) = source[..import]
            .rsplit_once('\n')
            .ok_or_else(|| changed("missing line before re warning"))?;
        if !indent.bytes().all(|b| b == b' ')
            || !source[import..].starts_with(&format!("{IMPORT}{indent}warnings.warn(\n"))
        {
            return Err(changed("unexpected re warning block"));
        }
        let close = format!("\n{indent})\n");
        let end = import + locate(&source[import..], &close)? + close.len();
        source.replace_range(import..end, "pass\n");
    }
    Ok(())
}

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/modules.rs");
    println!("cargo:rerun-if-changed=src/python/time.py");
    let out = PathBuf::from(
        env::var_os("OUT_DIR")
            .filter(|dir| !dir.is_empty())
            .ok_or_else(|| {
                io::Error::other("OUT_DIR is required to freeze the standard library")
            })?,
    );
    let frozen = out.join("invocation_stdlib");
    let mut patches = HashMap::new();
    let lib = PathBuf::from(rustpython_pylib::LIB_PATH);
    let read = |name: &str| {
        fs::read_to_string(lib.join(name))
            .map_err(|error| io::Error::new(error.kind(), format!("read {name}: {error}")))
    };

    let mut random = read("random.py")?;
    replace(
        &mut random,
        "from os import urandom as _urandom",
        "from _dekopon_entropy import draw as _urandom",
    )?;
    replace(&mut random, "import os as _os", "")?;
    replace(&mut random, "_sha512 = None", "")?;
    let start = unique(
        &random,
        "        if version == 1 and isinstance(a, (str, bytes)):",
    )?;
    let end = start
        + unique(
            &random[start..],
            "        super().seed(a)\n        self.gauss_next = None",
        )?;
    random.replace_range(
        start..end,
        r#"        if isinstance(a, (str, bytes, bytearray)):
            raise TypeError('string and byte seeds are unavailable: no hash primitives')
        if a is not None and not isinstance(a, (int, float)):
            raise TypeError('seed must be None, int, or float')
"#,
    );
    // No process/fork lifecycle exists in the component.
    replace(
        &mut random,
        "if hasattr(_os, \"fork\"):\n    _os.register_at_fork(after_in_child=_inst.seed)",
        "",
    )?;
    patches.insert(Path::new("random.py"), random);
    let mut secrets = read("secrets.py")?;
    replace(&mut secrets, "from hmac import compare_digest", "")?;
    replace(&mut secrets, "           'compare_digest',", "")?;
    patches.insert(Path::new("secrets.py"), secrets);
    let mut datetime = read("_pydatetime.py")?;
    replace(&mut datetime, "import sys", "")?;
    replace(
        &mut datetime,
        "if t < max_fold_seconds and sys.platform.startswith(\"win\"):",
        "if False:  # UTC has no Windows local-time restriction",
    )?;
    // These legacy readers still work, without runtime imports after the guest guard.
    const WARNING: &str = "        import warnings\n        warnings.warn(";
    const END: &str = "                      stacklevel=2)\n";
    occurrences(&datetime, WARNING, 2)?;
    occurrences(&datetime, END, 2)?;
    for _ in 0..2 {
        let start = locate(&datetime, WARNING)?;
        let end = start + locate(&datetime[start..], END)? + END.len();
        datetime.replace_range(start..end, "");
    }
    patches.insert(Path::new("_pydatetime.py"), datetime);
    // re's deprecation and nested-set warnings import `warnings` at call time, which the guest
    // guard refuses; drop the warning, keep the result. The rest of `re` stays frozen upstream.
    for module in ["re/__init__.py", "re/_parser.py"] {
        let mut source = read(module)?;
        drop_warnings(&mut source)?;
        patches.insert(Path::new(module), source);
    }
    patches.insert(
        Path::new("time.py"),
        fs::read_to_string("src/python/time.py")?,
    );
    freeze(&lib, &frozen, patches)?;
    fs::write(
        out.join("invocation_frozen.rs"),
        format!("rustpython_vm::py_freeze!(dir = {:?})", frozen),
    )
    .map_err(|error| io::Error::new(error.kind(), format!("write invocation_frozen.rs: {error}")))
}
