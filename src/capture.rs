//! What a script writes to its standard streams, and the small `sys` it writes and exits through.
use std::{cell::RefCell, collections::TryReserveError};

use rustpython_vm::{
    PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyStr},
};

use crate::limits::{STDERR_BYTES, STDOUT_BYTES};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// One stream's text up to its limit, and whether there was more.
#[derive(Debug, Default)]
pub(crate) struct Captured {
    pub(crate) text: String,
    pub(crate) cut: bool,
}

impl Captured {
    fn append(&mut self, value: &str, limit: usize) -> Result<(), TryReserveError> {
        if self.cut {
            return Ok(());
        }
        let kept = &value[..value.floor_char_boundary(limit - self.text.len())];
        let needed = self.text.len() + kept.len();
        if needed > self.text.capacity() {
            // Doubles as `push_str` would, but never past the limit, and a full memory is an error.
            let capacity = needed.max(self.text.capacity() * 2).min(limit);
            self.text.try_reserve_exact(capacity - self.text.len())?;
        }
        self.text.push_str(kept);
        self.cut = kept.len() < value.len();
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Streams {
    pub(crate) stdout: Captured,
    pub(crate) stderr: Captured,
}

thread_local! {
    static CAPTURE: RefCell<Streams> = RefCell::new(Streams::default());
}

pub(crate) fn nothing_printed() -> bool {
    CAPTURE.with(|capture| capture.borrow().stdout.text.is_empty())
}

/// Hand over what was captured and start again with nothing.
pub(crate) fn take() -> Streams {
    CAPTURE.with(RefCell::take)
}

fn append(stream: Stream, value: &str) -> Result<(), TryReserveError> {
    CAPTURE.with(|capture| {
        let mut capture = capture.borrow_mut();
        match stream {
            Stream::Stdout => capture.stdout.append(value, STDOUT_BYTES),
            Stream::Stderr => capture.stderr.append(value, STDERR_BYTES),
        }
    })
}

fn out_of_memory(vm: &VirtualMachine) -> PyBaseExceptionRef {
    vm.new_memory_error("the script ran out of memory")
}

/// The line `sys.exit(text)` leaves. It is kept apart from what the script wrote to standard
/// error, so that text cannot push it out.
pub(crate) fn exit_message(text: &PyStr, vm: &VirtualMachine) -> PyResult<Captured> {
    let mut message = Captured::default();
    for part in [text.to_string_lossy().as_ref(), "\n"] {
        message
            .append(part, STDERR_BYTES)
            .map_err(|_| out_of_memory(vm))?;
    }
    Ok(message)
}

/// What a script gets from `import sys`. `policy::install` puts it under that name.
#[rustpython_vm::pymodule(name = "_dekopon_sys")]
pub(crate) mod sys_module {
    use super::*;
    use rustpython_vm::{
        Py, PyPayload,
        builtins::{PyModule, PyStrRef},
        class::PyClassImpl,
        function::{ArgIterable, FuncArgs},
        pyclass,
    };

    fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        TextStream::make_static_type();
        module.set_attr("stdout", TextStream(Stream::Stdout).into_ref(&vm.ctx), vm)?;
        module.set_attr("stderr", TextStream(Stream::Stderr).into_ref(&vm.ctx), vm)
    }

    // Calls the interpreter's function instead of handing out an object of its `sys`.
    #[pyfunction]
    fn exit(args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        vm.sys_module.get_attr("exit", vm)?.call(args, vm)
    }

    #[pyfunction]
    fn __getattr__(name: PyStrRef, vm: &VirtualMachine) -> PyResult {
        let name = name.to_string_lossy();
        let hint = match name.as_ref() {
            #[cfg(feature = "http")]
            "stdin" if crate::subshell::can_spawn() => {
                ". dekopon_subshell.run('cat', stdin=dekopon_subshell.INHERIT).stdout reads what was piped in"
            }
            _ => "",
        };
        Err(vm.new_attribute_error(format!(
            "module 'sys' has no attribute '{name}' here, only exit, stdout and stderr{hint}"
        )))
    }

    #[pyclass(no_attr, module = "sys", name = "TextStream")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct TextStream(Stream);

    #[pyclass]
    impl TextStream {
        #[pymethod]
        fn write(&self, value: PyStrRef, vm: &VirtualMachine) -> PyResult<usize> {
            let text = value.to_string_lossy();
            append(self.0, &text).map_err(|_| out_of_memory(vm))?;
            Ok(text.chars().count())
        }

        #[pymethod]
        fn writelines(&self, lines: ArgIterable<PyStrRef>, vm: &VirtualMachine) -> PyResult<()> {
            for line in lines.iter(vm)? {
                self.write(line?, vm)?;
            }
            Ok(())
        }

        #[pymethod]
        const fn flush(&self) {}

        #[pymethod]
        const fn isatty(&self) -> bool {
            false
        }

        #[pygetset]
        const fn encoding(&self) -> &'static str {
            "utf-8"
        }
    }
}

pub(crate) fn install(vm: &VirtualMachine) -> PyResult<()> {
    let module = vm.import("_dekopon_sys", 0)?;
    module.set_attr("__name__", vm.ctx.new_str("sys"), vm)?;
    for (stream, original) in [("stdout", "__stdout__"), ("stderr", "__stderr__")] {
        let object = module.get_attr(stream, vm)?;
        vm.sys_module.set_attr(stream, object.clone(), vm)?;
        vm.sys_module.set_attr(original, object, vm)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Captured;

    #[test]
    fn cuts_at_a_utf8_boundary_and_keeps_nothing_after_it() {
        let mut captured = Captured::default();
        captured.append("abc", 4).unwrap();
        assert!(!captured.cut);
        captured.append("étail", 4).unwrap();
        captured.append("z", 4).unwrap();
        assert_eq!((captured.text.as_str(), captured.cut), ("abc", true));

        let mut exact = Captured::default();
        exact.append("abcd", 4).unwrap();
        exact.append("", 4).unwrap();
        assert_eq!((exact.text.as_str(), exact.cut), ("abcd", false));
    }

    #[test]
    fn chunks_of_any_width_never_exceed_or_split_the_limit() {
        const LIMIT: usize = 65_536;
        for offset in 0..64 {
            let mut captured = Captured::default();
            let mut written = String::new();
            for index in 0..4_096 {
                let chunk = match (index + offset) % 5 {
                    0 => "ascii",
                    1 => "é",
                    2 => "🦀",
                    3 => "\n",
                    _ => "日本語",
                }
                .repeat((index % 17) + 1);
                captured.append(&chunk, LIMIT).unwrap();
                written.push_str(&chunk);
                assert!(captured.text.capacity() <= LIMIT);
            }
            assert!(captured.cut);
            assert!(captured.text.len() > LIMIT - 4);
            assert!(written.starts_with(&captured.text));
        }
    }
}
