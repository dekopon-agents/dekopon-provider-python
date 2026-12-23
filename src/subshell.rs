//! Child Dekopon shell scripts. Only the broker-granted spawn import runs them, under this
//! invocation's person, agent and budget.
use rustpython_vm::{
    PyPayload, PyResult, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyTypeRef},
};

use dekopon_provider_sdk::provider::{ChildStdin, Spawn};
use std::{
    cell::RefCell,
    collections::TryReserveError,
    io::{ErrorKind, Read},
};

use crate::limits::{CHILD_STDOUT_BYTES, SCRIPT_BYTES, STDOUT_BYTES};

thread_local! {
    static INVOCATION_SPAWN: RefCell<Option<Spawn>> = const { RefCell::new(None) };
}

struct ClearSpawn;
impl Drop for ClearSpawn {
    fn drop(&mut self) {
        INVOCATION_SPAWN.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

pub(crate) fn with_spawn<R>(spawn: Spawn, f: impl FnOnce() -> R) -> R {
    INVOCATION_SPAWN.with(|slot| {
        assert!(slot.borrow().is_none(), "nested Python spawn invocation");
        *slot.borrow_mut() = Some(spawn);
    });
    let _clear = ClearSpawn;
    f()
}

/// `raw` as text with U+FFFD for what is not UTF-8, cut at a character's edge, and whether it was
/// cut. The text is sized before it is made: replacements can triple a few megabytes.
fn bounded_utf8(raw: &[u8], limit: usize) -> Result<(String, bool), TryReserveError> {
    let pieces = || {
        raw.utf8_chunks().flat_map(|chunk| {
            let replacement = if chunk.invalid().is_empty() {
                ""
            } else {
                "\u{fffd}"
            };
            [chunk.valid(), replacement]
        })
    };
    let length: usize = pieces().map(str::len).sum();
    let mut text = String::new();
    text.try_reserve_exact(length.min(limit))?;
    for piece in pieces() {
        let room = limit - text.len();
        text.push_str(&piece[..piece.floor_char_boundary(room)]);
        if piece.len() > room {
            break;
        }
    }
    Ok((text, length > limit))
}

#[rustpython_vm::pymodule(name = "dekopon_subshell")]
pub(crate) mod subshell_module {
    use super::*;
    use rustpython_vm::{
        FromArgs, PyObjectRef, PyRef,
        builtins::{PyStrRef, PyUtf8StrRef},
        class::PyClassImpl,
        pyclass,
    };

    #[pyattr(name = "SubshellError", once)]
    fn error(vm: &VirtualMachine) -> PyTypeRef {
        crate::exception::immutable_exception_type(
            vm,
            "dekopon_subshell",
            "SubshellError",
            vm.ctx.exceptions.exception_type.to_owned(),
        )
    }

    #[pyattr]
    #[pyclass(module = "dekopon_subshell", name = "Inherit")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct Inherit;

    #[pyclass]
    impl Inherit {}

    #[pyattr(name = "INHERIT")]
    fn inherit(vm: &VirtualMachine) -> PyRef<Inherit> {
        Inherit::make_static_type();
        Inherit.into_ref(&vm.ctx)
    }

    #[pyattr]
    #[pyclass(module = "dekopon_subshell", name = "CompletedRun")]
    #[derive(Debug, PyPayload)]
    pub(crate) struct CompletedRun {
        returncode: u8,
        stdout: PyStrRef,
        stderr: String,
        truncated: bool,
    }

    #[pyclass]
    impl CompletedRun {
        #[pygetset]
        const fn returncode(&self) -> u8 {
            self.returncode
        }

        #[pygetset]
        fn stdout(&self) -> PyStrRef {
            self.stdout.clone()
        }

        #[pygetset]
        fn stderr(&self) -> String {
            self.stderr.clone()
        }

        #[pygetset]
        const fn truncated(&self) -> bool {
            self.truncated
        }
    }

    #[derive(FromArgs)]
    struct RunArgs {
        #[pyarg(any)]
        script: PyUtf8StrRef,
        #[pyarg(any, default)]
        stdin: Option<PyObjectRef>,
    }

    #[pyfunction]
    fn run(args: RunArgs, vm: &VirtualMachine) -> PyResult<CompletedRun> {
        let script = args.script.as_str();
        if script.len() > SCRIPT_BYTES {
            return Err(exception(vm, error(vm), "script exceeds 65536 UTF-8 bytes"));
        }
        let stdin = match args.stdin {
            None => ChildStdin::None,
            Some(value) if value.downcast_ref::<Inherit>().is_some() => ChildStdin::Inherit,
            Some(_) => {
                return Err(vm.new_type_error("stdin must be None or dekopon_subshell.INHERIT"));
            }
        };
        INVOCATION_SPAWN.with(|slot| {
            let handle = slot.borrow();
            let spawn = handle
                .as_ref()
                .ok_or_else(|| exception(vm, error(vm), "spawn not granted"))?;
            let mut child = spawn
                .run(script, stdin)
                .map_err(|failure| exception(vm, error(vm), &failure.to_string()))?;
            let mut raw = Vec::new();
            let read = (&mut child.stdout)
                .take(CHILD_STDOUT_BYTES as u64 + 1)
                .read_to_end(&mut raw);
            let exit = child.wait();
            let out_of_memory = || vm.new_memory_error("the script ran out of memory");
            read.map_err(|failure| {
                if failure.kind() == ErrorKind::OutOfMemory {
                    out_of_memory()
                } else {
                    let message = format!("child stdout could not be read: {failure}");
                    exception(vm, error(vm), &message)
                }
            })?;
            let (stdout, truncated) =
                bounded_utf8(&raw, CHILD_STDOUT_BYTES).map_err(|_| out_of_memory())?;
            let (stderr, _) =
                bounded_utf8(exit.stderr.as_bytes(), STDOUT_BYTES).map_err(|_| out_of_memory())?;
            Ok(CompletedRun {
                returncode: exit.status,
                stdout: vm.ctx.new_str(stdout),
                stderr,
                truncated,
            })
        })
    }
}

fn exception(vm: &VirtualMachine, class: PyTypeRef, message: &str) -> PyBaseExceptionRef {
    vm.new_exception_msg(class, message.to_owned().into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn text_is_cut_at_a_characters_edge_and_never_outgrows_the_limit() {
        for (raw, limit, text, truncated) in [
            (&b""[..], 4, "", false),
            (b"abcd", 4, "abcd", false),
            (b"abcde", 4, "abcd", true),
            ("ab€".as_bytes(), 5, "ab€", false),
            ("ab€".as_bytes(), 4, "ab", true),
            // Nothing follows the cut, though the last character would fit.
            (b"ab\xe2\x82\xac\xffc", 4, "ab", true),
            // Each byte that is not UTF-8 becomes three.
            (b"\xffab", 5, "\u{fffd}ab", false),
            (b"\xff\xff", 6, "\u{fffd}\u{fffd}", false),
            (b"\xff\xffa", 5, "\u{fffd}", true),
            // What was read ends inside a character.
            (b"abc\xe2\x82", 4, "abc", true),
        ] {
            assert_eq!(
                super::bounded_utf8(raw, limit).unwrap(),
                (text.to_owned(), truncated),
                "{raw:?} {limit}"
            );
        }
    }

    #[test]
    fn outside_invocation_run_has_no_spawn_handle() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                let script = "import dekopon_subshell as s\ns.run('gh pr list')";
                let before = crate::eval::evaluate(script);
                assert_eq!(
                    before.completion.unwrap_err().to_string(),
                    "SubshellError: spawn not granted"
                );
                let native = dekopon_provider_sdk_testkit::Native::<crate::PythonProvider>::new()
                    .child(dekopon_provider_sdk_testkit::ChildScript {
                        script: "gh pr list".to_owned(),
                        ..Default::default()
                    });
                let inside = native.call(
                    "python.eval",
                    &serde_json::json!({"script": script}).to_string(),
                );
                assert_eq!(inside.status, 0, "{}", inside.stderr);
                assert_eq!(native.children().len(), 1);
                let after = crate::eval::evaluate(script);
                assert_eq!(
                    after.completion.unwrap_err().to_string(),
                    "SubshellError: spawn not granted"
                );
                assert!(super::INVOCATION_SPAWN.with(|slot| slot.borrow().is_none()));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
