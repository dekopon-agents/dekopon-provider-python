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
    io::{self, ErrorKind, Read},
};

use crate::limits::{SCRIPT_BYTES, STDERR_BYTES, STDOUT_BYTES};

mod side_by_side;

/// A child script's end, with its stdout as raw bytes.
struct Child {
    status: u8,
    stdout: Vec<u8>,
    stderr: String,
}

/// Why there is no answer from a child script.
#[derive(Debug)]
enum SpawnFailure {
    NotGranted,
    Refused(String),
    Read(io::Error),
    OutOfMemory,
}

impl From<TryReserveError> for SpawnFailure {
    fn from(_: TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

/// What a script did, as text.
#[derive(Debug)]
struct Answer {
    status: u8,
    stdout: String,
    stderr: String,
    truncated: bool,
}

impl Answer {
    fn read(
        status: u8,
        stdout: &[u8],
        limit: usize,
        stderr: &str,
    ) -> Result<Self, TryReserveError> {
        let stdout = bounded_utf8(stdout, limit)?;
        Ok(Self {
            status,
            stderr: child_stderr(stderr, stdout.replaced)?,
            stdout: stdout.text,
            truncated: stdout.truncated,
        })
    }

    /// Drops at least `bytes` from the end of a longer stdout, all of a shorter one, and returns
    /// how many went.
    fn cut(&mut self, bytes: usize) -> usize {
        let before = self.stdout.len();
        let kept = self
            .stdout
            .floor_char_boundary(before.saturating_sub(bytes));
        self.stdout.truncate(kept);
        self.stdout.shrink_to_fit();
        self.truncated = true;
        before - kept
    }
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

pub(crate) fn can_spawn() -> bool {
    INVOCATION_SPAWN.with_borrow(Option::is_some)
}

pub(crate) fn with_spawn<R>(spawn: Spawn, f: impl FnOnce() -> R) -> R {
    INVOCATION_SPAWN.with(|slot| {
        assert!(slot.borrow().is_none(), "nested Python spawn invocation");
        *slot.borrow_mut() = Some(spawn);
    });
    let _clear = ClearSpawn;
    f()
}

const REPLACED: &str = "output was not UTF-8; some bytes were replaced";

#[derive(Debug, Eq, PartialEq)]
struct BoundedText {
    text: String,
    truncated: bool,
    /// `text` has a U+FFFD that stands for bytes that were not UTF-8.
    replaced: bool,
}

/// `raw` as text with U+FFFD for what is not UTF-8, cut at a character's edge. The text is sized
/// before it is made: replacements can triple a few megabytes.
fn bounded_utf8(raw: &[u8], limit: usize) -> Result<BoundedText, TryReserveError> {
    let pieces = || {
        raw.utf8_chunks().flat_map(|chunk| {
            let replacement = if chunk.invalid().is_empty() {
                ""
            } else {
                "\u{fffd}"
            };
            [(chunk.valid(), false), (replacement, true)]
        })
    };
    let length: usize = pieces().map(|(piece, _)| piece.len()).sum();
    let mut text = String::new();
    text.try_reserve_exact(length.min(limit))?;
    let mut replaced = false;
    for (piece, replacement) in pieces() {
        let kept = &piece[..piece.floor_char_boundary(limit - text.len())];
        text.push_str(kept);
        replaced |= replacement && !kept.is_empty();
        if kept.len() < piece.len() {
            break;
        }
    }
    Ok(BoundedText {
        text,
        truncated: length > limit,
        replaced,
    })
}

/// A child's stderr, and a last line when its stdout is not what the child wrote.
fn child_stderr(raw: &str, replaced: bool) -> Result<String, TryReserveError> {
    if !replaced {
        return Ok(bounded_utf8(raw.as_bytes(), STDERR_BYTES)?.text);
    }
    let mut text = bounded_utf8(raw.as_bytes(), STDERR_BYTES - REPLACED.len() - 1)?.text;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(REPLACED);
    Ok(text)
}

#[rustpython_vm::pymodule(name = "dekopon_subshell")]
pub(crate) mod subshell_module {
    use super::*;
    use rustpython_vm::{
        FromArgs, Py, PyObjectRef, TryFromObject,
        builtins::{PyModule, PyStr, PyStrRef, PyUtf8StrRef},
        class::PyClassImpl,
        function::ArgIterable,
        pyclass,
    };

    use crate::exception::{ExceptionClass, exception, immutable_exception_type};

    fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        module.set_attr("SubshellError", error(vm)?, vm)?;
        Inherit::make_static_type();
        module.set_attr("INHERIT", Inherit.into_ref(&vm.ctx), vm)?;
        Ok(())
    }

    fn error(vm: &VirtualMachine) -> PyResult<PyTypeRef> {
        thread_local! { static CLASS: ExceptionClass = const { ExceptionClass::new() }; }
        immutable_exception_type(
            &CLASS,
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
                return Err(vm.new_type_error(
                    r#"stdin must be None or dekopon_subshell.INHERIT. To give a command text, put it in the script: run("fs put NAME <<'END'\n" + text + "\nEND")"#,
                ));
            }
        };
        let child = spawn(script, stdin, STDOUT_BYTES).map_err(|failure| raised(&failure, vm))?;
        let answer = Answer::read(child.status, &child.stdout, STDOUT_BYTES, &child.stderr)
            .map_err(|failure| raised(&failure.into(), vm))?;
        Ok(completed(answer, vm))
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
        let answers = side_by_side::gather(&scripts, |script, limit| {
            spawn(script, ChildStdin::None, limit)
        })
        .map_err(|failure| raised(&failure, vm))?;
        Ok(answers
            .into_iter()
            .map(|answer| completed(answer, vm).into_pyobject(vm))
            .collect())
    }

    fn check_size(script: &str, vm: &VirtualMachine) -> PyResult<()> {
        if script.len() > SCRIPT_BYTES {
            return Err(exception(vm, error(vm), "script exceeds 65536 UTF-8 bytes"));
        }
        Ok(())
    }

    fn completed(answer: Answer, vm: &VirtualMachine) -> CompletedRun {
        CompletedRun {
            returncode: answer.status,
            stdout: vm.ctx.new_str(answer.stdout),
            stderr: answer.stderr,
            truncated: answer.truncated,
        }
    }

    fn raised(failure: &SpawnFailure, vm: &VirtualMachine) -> PyBaseExceptionRef {
        let message = match failure {
            SpawnFailure::OutOfMemory => {
                return vm.new_memory_error("the script ran out of memory");
            }
            SpawnFailure::NotGranted => "spawn not granted".to_owned(),
            SpawnFailure::Refused(refusal) => refusal.clone(),
            SpawnFailure::Read(cause) => format!("child stdout could not be read: {cause}"),
        };
        exception(vm, error(vm), message)
    }
}

/// Runs one child to its end and keeps `limit` bytes of its stdout, and one more if there was more.
fn spawn(script: &str, stdin: ChildStdin, limit: usize) -> Result<Child, SpawnFailure> {
    INVOCATION_SPAWN.with(|slot| {
        let handle = slot.borrow();
        let spawn = handle.as_ref().ok_or(SpawnFailure::NotGranted)?;
        let mut child = spawn
            .run(script, stdin)
            .map_err(|refusal| SpawnFailure::Refused(refusal.to_string()))?;
        let mut stdout = Vec::new();
        let read = (&mut child.stdout)
            .take(limit as u64 + 1)
            .read_to_end(&mut stdout);
        let exit = child.wait();
        read.map_err(|cause| match cause.kind() {
            ErrorKind::OutOfMemory => SpawnFailure::OutOfMemory,
            _ => SpawnFailure::Read(cause),
        })?;
        Ok(Child {
            status: exit.status,
            stdout,
            stderr: exit.stderr,
        })
    })
}

#[cfg(test)]
mod shell_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn text_is_cut_at_a_characters_edge_and_never_outgrows_the_limit() {
        for (raw, limit, text, truncated, replaced) in [
            (&b""[..], 4, "", false, false),
            (b"abcd", 4, "abcd", false, false),
            (b"abcde", 4, "abcd", true, false),
            ("ab€".as_bytes(), 5, "ab€", false, false),
            ("ab€".as_bytes(), 4, "ab", true, false),
            // Nothing follows the cut, though the last character would fit.
            (b"ab\xe2\x82\xac\xffc", 4, "ab", true, false),
            // Each byte that is not UTF-8 becomes three.
            (b"\xffab", 5, "\u{fffd}ab", false, true),
            (b"\xff\xff", 6, "\u{fffd}\u{fffd}", false, true),
            (b"\xff\xffa", 5, "\u{fffd}", true, true),
            // What was read ends inside a character, which is a cut and not a replacement.
            (b"abc\xe2\x82", 4, "abc", true, false),
            (b"ab\xf0\x9f\xa6", 4, "ab", true, false),
            // The child wrote this U+FFFD itself.
            ("\u{fffd}a".as_bytes(), 4, "\u{fffd}a", false, false),
        ] {
            assert_eq!(
                super::bounded_utf8(raw, limit).unwrap(),
                super::BoundedText {
                    text: text.to_owned(),
                    truncated,
                    replaced
                },
                "{raw:?} {limit}"
            );
        }
    }

    #[test]
    fn the_note_about_replaced_bytes_survives_a_full_stderr() {
        let limit = super::STDERR_BYTES;
        for (raw, replaced, text) in [
            (String::new(), false, String::new()),
            (String::new(), true, super::REPLACED.to_owned()),
            ("a\n".to_owned(), true, format!("a\n{}", super::REPLACED)),
            ("a".to_owned(), true, format!("a\n{}", super::REPLACED)),
            ("a".repeat(limit + 1), false, "a".repeat(limit)),
            (
                "a".repeat(limit),
                true,
                format!(
                    "{}\n{}",
                    "a".repeat(limit - super::REPLACED.len() - 1),
                    super::REPLACED
                ),
            ),
        ] {
            assert_eq!(super::child_stderr(&raw, replaced).unwrap(), text);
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
