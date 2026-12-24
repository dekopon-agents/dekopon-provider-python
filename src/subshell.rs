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

mod side_by_side;

/// Ends the `stderr` of a `run_all` script whose result never came.
const NO_RESULT: &str = "run_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";

/// A child script's end, with its stdout as raw bytes.
struct Child {
    status: u8,
    stdout: Vec<u8>,
    stderr: String,
}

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
        FromArgs, PyObjectRef, PyRef, TryFromObject,
        builtins::{PyStr, PyStrRef, PyUtf8StrRef},
        class::PyClassImpl,
        function::ArgIterable,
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
        check_size(script, vm)?;
        let stdin = match args.stdin {
            None => ChildStdin::None,
            Some(value) if value.downcast_ref::<Inherit>().is_some() => ChildStdin::Inherit,
            Some(_) => {
                return Err(vm.new_type_error("stdin must be None or dekopon_subshell.INHERIT"));
            }
        };
        completed(&spawn(script, stdin, CHILD_STDOUT_BYTES, vm)?, vm)
    }

    #[pyfunction]
    fn run_all(scripts: PyObjectRef, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        // A string is iterable too, and would run letter by letter.
        if scripts.downcast_ref::<PyStr>().is_some() {
            return Err(vm.new_type_error("run_all takes a list of scripts: run_all([script])"));
        }
        let scripts: Vec<PyUtf8StrRef> = ArgIterable::<PyObjectRef>::try_from_object(vm, scripts)?
            .iter(vm)?
            .map(|script| script?.try_into_value(vm))
            .collect::<PyResult<_>>()?;
        let scripts: Vec<&str> = scripts.iter().map(|script| script.as_str()).collect();
        for script in &scripts {
            check_size(script, vm)?;
        }
        if let Some(script) = side_by_side::joined(&scripts) {
            // Past the pieces' own output there is a short header for each.
            let child = spawn(
                &script,
                ChildStdin::None,
                CHILD_STDOUT_BYTES + SCRIPT_BYTES,
                vm,
            )?;
            if !side_by_side::would_not_parse(child.status, &child.stdout) {
                return split(&child, scripts.len(), vm);
            }
        }
        scripts
            .into_iter()
            .map(|script| {
                let child = spawn(script, ChildStdin::None, CHILD_STDOUT_BYTES, vm)?;
                Ok(completed(&child, vm)?.into_pyobject(vm))
            })
            .collect()
    }

    /// Each script's result, in the order asked, from what the joined script printed.
    fn split(child: &Child, count: usize, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        let (found, rest) = side_by_side::split(&child.stdout, count);
        // The shell stopped before it printed some. They may have run, so none is run again.
        let lost = if found.contains(&None) {
            let lost = completed(
                &Child {
                    status: child.status.max(1),
                    stdout: rest.to_vec(),
                    stderr: format!("{}{NO_RESULT}", child.stderr),
                },
                vm,
            )?;
            Some(lost.into_pyobject(vm))
        } else {
            None
        };
        found
            .into_iter()
            .filter_map(|piece| {
                let Some(piece) = piece else {
                    return lost.clone().map(Ok);
                };
                let mut stdout = [piece.stdout, piece.end].concat();
                if !piece.cut && stdout.last().is_some_and(|last| *last != b'\n') {
                    stdout.push(b'\n');
                }
                let ran = Child {
                    status: piece.status,
                    stdout,
                    stderr: child.stderr.clone(),
                };
                Some(completed(&ran, vm).map(|mut run| {
                    run.truncated |= piece.cut;
                    run.into_pyobject(vm)
                }))
            })
            .collect()
    }

    fn check_size(script: &str, vm: &VirtualMachine) -> PyResult<()> {
        if script.len() > SCRIPT_BYTES {
            return Err(exception(vm, error(vm), "script exceeds 65536 UTF-8 bytes"));
        }
        Ok(())
    }

    /// Runs one child to its end and keeps `limit` bytes of its stdout, and one more if there was
    /// more.
    fn spawn(
        script: &str,
        stdin: ChildStdin,
        limit: usize,
        vm: &VirtualMachine,
    ) -> PyResult<Child> {
        INVOCATION_SPAWN.with(|slot| {
            let handle = slot.borrow();
            let spawn = handle
                .as_ref()
                .ok_or_else(|| exception(vm, error(vm), "spawn not granted"))?;
            let mut child = spawn
                .run(script, stdin)
                .map_err(|failure| exception(vm, error(vm), &failure.to_string()))?;
            let mut stdout = Vec::new();
            let read = (&mut child.stdout)
                .take(limit as u64 + 1)
                .read_to_end(&mut stdout);
            let exit = child.wait();
            read.map_err(|failure| {
                if failure.kind() == ErrorKind::OutOfMemory {
                    out_of_memory(vm)
                } else {
                    let message = format!("child stdout could not be read: {failure}");
                    exception(vm, error(vm), &message)
                }
            })?;
            Ok(Child {
                status: exit.status,
                stdout,
                stderr: exit.stderr,
            })
        })
    }

    fn completed(child: &Child, vm: &VirtualMachine) -> PyResult<CompletedRun> {
        let (stdout, truncated) =
            bounded_utf8(&child.stdout, CHILD_STDOUT_BYTES).map_err(|_| out_of_memory(vm))?;
        let (stderr, _) =
            bounded_utf8(child.stderr.as_bytes(), STDOUT_BYTES).map_err(|_| out_of_memory(vm))?;
        Ok(CompletedRun {
            returncode: child.status,
            stdout: vm.ctx.new_str(stdout),
            stderr,
            truncated,
        })
    }
}

fn out_of_memory(vm: &VirtualMachine) -> PyBaseExceptionRef {
    vm.new_memory_error("the script ran out of memory")
}

fn exception(vm: &VirtualMachine, class: PyTypeRef, message: &str) -> PyBaseExceptionRef {
    vm.new_exception_msg(class, message.to_owned().into())
}

#[cfg(test)]
mod shell_tests;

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
