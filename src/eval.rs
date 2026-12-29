use std::{cell::Cell, num::NonZeroU8, rc::Rc};

use dekopon_provider_sdk::provider::Code;
use num_traits::ToPrimitive;
use rustpython_common::rc::PyRc;
use rustpython_vm::{
    AsObject, Interpreter, PyResult, Settings, VirtualMachine,
    builtins::{PyBaseExceptionRef, PyInt},
    compiler::Mode,
    vm::PyGlobalState,
};

use crate::{
    PythonError, capture,
    limits::{DIAGNOSTIC_BYTES, HASH_SEED, PYTHON_RECURSION},
    policy,
};

#[derive(Debug)]
pub(crate) enum Completion {
    Done,
    SilentResult,
    /// The script ended itself with this status.
    Exited(NonZeroU8),
    /// The script ended itself with this text for standard error, which is status 1.
    ExitedSaying(capture::Captured),
}

pub(crate) struct Evaluation {
    pub(crate) streams: capture::Streams,
    pub(crate) completion: Result<Completion, PythonError>,
}

struct Prepared {
    // Drop before the interpreter. This restores the shared type for SQL setup.
    _closed: policy::ClosedIntrospection,
    interpreter: Interpreter,
}

thread_local! {
    static SNAPSHOT: Cell<Option<Result<Prepared, PythonError>>> = const { Cell::new(None) };
}

// Wizer runs this once, before any invocation handles exist. Each component
// instance gets its own copy, including any initialization diagnostic.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[unsafe(export_name = "wizer-initialize")]
extern "C" fn initialize() {
    SNAPSHOT.set(Some(crate::entropy::with_hash_seed(|| prepare(false))));
}

fn prepare(sql: bool) -> Result<Prepared, PythonError> {
    let interpreter = interpreter_with_sql(sql)?;
    let closed = interpreter.enter(|vm| {
        vm.recursion_limit.set(PYTHON_RECURSION);
        capture::install(vm)
            .and_then(|()| policy::install(vm, sql))
            .map_err(|exception| python_error(exception, vm))
    })?;
    Ok(Prepared {
        _closed: closed,
        interpreter,
    })
}

pub(crate) fn evaluate(script: &str) -> Evaluation {
    evaluate_with(script, SNAPSHOT.take().unwrap_or_else(|| prepare(false)))
}

pub(crate) fn evaluate_sql(script: &str) -> Evaluation {
    drop(SNAPSHOT.take());
    evaluate_with(script, prepare(true))
}

fn evaluate_with(script: &str, prepared: Result<Prepared, PythonError>) -> Evaluation {
    capture::take();
    let completion = prepared.and_then(|ready| ready.interpreter.enter(|vm| execute(script, vm)));
    Evaluation {
        streams: capture::take(),
        completion,
    }
}

#[cfg(test)]
pub(crate) fn interpreter() -> Interpreter {
    interpreter_with_sql(false).expect("initialize test interpreter")
}

fn interpreter_with_sql(sql: bool) -> Result<Interpreter, PythonError> {
    let mut settings = Settings::default();
    settings.isolated = true;
    settings.ignore_environment = true;
    settings.install_signal_handlers = false;
    settings.hash_seed = Some(HASH_SEED);
    settings.import_site = false;
    settings.user_site_directory = false;
    settings.write_bytecode = false;
    settings.safe_path = true;
    settings.allow_external_library = false;
    settings.path_list.clear();
    settings.argv = vec!["<python.eval>".to_owned()];
    settings.int_max_str_digits = 4_300;

    let builder = Interpreter::builder(settings);
    let mut definitions = rustpython_stdlib::stdlib_module_defs(&builder.ctx);
    definitions.extend([
        crate::capture::sys_module::module_def(&builder.ctx),
        crate::policy::policy_module::module_def(&builder.ctx),
        crate::numeric::numeric_module::module_def(&builder.ctx),
        crate::time::time_module::module_def(&builder.ctx),
        crate::entropy::entropy_module::module_def(&builder.ctx),
        crate::random::module_def(&builder.ctx),
        crate::yaml::yaml_module::module_def(&builder.ctx),
    ]);
    if sql {
        definitions.push(crate::sqlite::sqlite_module::module_def(&builder.ctx));
    }
    #[cfg(feature = "tables")]
    definitions.push(crate::tables::tables_module::module_def(&builder.ctx));
    #[cfg(feature = "http")]
    definitions.extend([
        crate::requests::requests_module::module_def(&builder.ctx),
        crate::subshell::subshell_module::module_def(&builder.ctx),
    ]);
    // The init hook cannot return an error. Require it to finish before entering guest code.
    let initialized = Rc::new(Cell::new(None));
    let ready = initialized.clone();
    let interpreter = builder
        .add_native_modules(&definitions)
        .init_hook(move |vm| ready.set(Some(disable_native_time(&mut vm.state))))
        .add_frozen_modules(rustpython_pylib::FROZEN_STDLIB)
        .add_frozen_modules(include!(concat!(env!("OUT_DIR"), "/invocation_frozen.rs")))
        .build();
    initialized
        .take()
        .ok_or_else(|| diagnostic("RuntimeError", "VM initialization hook did not run"))??;
    Ok(interpreter)
}

// Resolve time through our frozen UTC facade, never the ambient native module.
fn disable_native_time(state: &mut PyRc<PyGlobalState>) -> Result<(), PythonError> {
    let state = PyRc::get_mut(state).ok_or_else(|| {
        diagnostic(
            "RuntimeError",
            "cannot disable native time without exclusive VM access",
        )
    })?;
    state.module_defs.remove("time");
    Ok(())
}

fn execute(script: &str, vm: &VirtualMachine) -> Result<Completion, PythonError> {
    let error = |exception| python_error(exception, vm);
    let scope = vm.new_scope_with_builtins();
    let code = vm
        .compile(script, Mode::Exec, "<python.eval>".to_owned())
        .map_err(|error| {
            let mut message = error.to_string();
            if let Some(location) = error.location() {
                message.push_str(&format!(
                    " (line {}, column {})",
                    location.line, location.character_offset
                ));
            }
            diagnostic("SyntaxError", &message)
        })?;
    if let Err(exception) = vm.run_code_obj(code, scope.clone()) {
        if !exception.fast_isinstance(vm.ctx.exceptions.system_exit) {
            return Err(error(exception));
        }
        if let Some(completion) = exit(&exception, vm).map_err(error)? {
            return Ok(completion);
        }
    }

    if capture::nothing_printed()
        && scope
            .globals
            .get_item_opt("result", vm)
            .map_err(error)?
            .is_some()
    {
        Ok(Completion::SilentResult)
    } else {
        Ok(Completion::Done)
    }
}

/// How CPython ends on a `SystemExit`: an integer cut to a byte is the status, no code or `None` is
/// success (`None` here), and anything else is written to standard error with status 1.
fn exit(exit: &PyBaseExceptionRef, vm: &VirtualMachine) -> PyResult<Option<Completion>> {
    let args = exit.args();
    let text = match args.as_slice() {
        [] => return Ok(None),
        [code] if vm.is_none(code) => return Ok(None),
        [code] => {
            if let Some(code) = code.downcast_ref::<PyInt>() {
                let status = code.as_bigint().to_i64().unwrap_or(-1) as u8;
                return Ok(NonZeroU8::new(status).map(Completion::Exited));
            }
            code.str(vm)
        }
        _ => args.as_object().repr(vm),
    };
    // As CPython does, a value that cannot be shown still exits 1, and says nothing.
    let Ok(text) = text else {
        return Ok(Some(Completion::Exited(NonZeroU8::MIN)));
    };
    capture::exit_message(&text, vm).map(|message| Some(Completion::ExitedSaying(message)))
}

fn python_error(exception: PyBaseExceptionRef, vm: &VirtualMachine) -> PythonError {
    // Keep the original safe extraction: never invoke a guest formatting hook.
    let args = exception.args();
    let class = exception.class();
    let name = class.name();
    let Some(value) = args.as_slice().first() else {
        return diagnostic(&name, "");
    };
    let class = value.class();
    let types = &vm.ctx.types;
    if class.is(types.str_type)
        && let Some(message) = value
            .downcast_ref::<rustpython_vm::builtins::PyStr>()
            .and_then(|s| s.to_str())
    {
        #[cfg(feature = "http")]
        if message.len() + name.len() + 2 > DIAGNOSTIC_BYTES
            && crate::requests::requests_module::is_redirect_error(&exception, message)
        {
            return PythonError::new(Code::new("script-failed"), format!("{name}: {message}"));
        }
        return diagnostic(&name, message);
    }
    if vm.is_none(value)
        || [
            types.bool_type,
            types.int_type,
            types.float_type,
            types.bytes_type,
        ]
        .iter()
        .any(|ty| class.is(*ty))
    {
        return match value.repr(vm) {
            Ok(text) => diagnostic(&name, &text.to_string_lossy()),
            Err(error) => diagnostic(
                &name,
                &format!("cannot display argument ({})", error.class().name()),
            ),
        };
    }
    diagnostic(&name, "")
}

fn diagnostic(type_name: &str, message: &str) -> PythonError {
    let name = &type_name[..type_name.floor_char_boundary(DIAGNOSTIC_BYTES - 2)];
    let remaining = DIAGNOSTIC_BYTES - name.len() - 2;
    let detail = &message[..message.floor_char_boundary(remaining)];
    let line = if detail.is_empty() {
        name.to_owned()
    } else {
        format!("{name}: {detail}")
    };
    PythonError::new(Code::new("script-failed"), line.replace(['\r', '\n'], " "))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::evaluate as evaluate_on_current_thread;
    use crate::limits::DIAGNOSTIC_BYTES;

    fn evaluate(script: &str) -> serde_json::Value {
        let script = script.to_owned();
        let evaluation = on_python_thread(move || evaluate_on_current_thread(&script));
        evaluation.completion.unwrap();
        serde_json::from_str(&evaluation.streams.stdout.text).unwrap()
    }

    fn failure(script: &str) -> String {
        let script = script.to_owned();
        on_python_thread(move || evaluate_on_current_thread(&script))
            .completion
            .unwrap_err()
            .to_string()
    }

    fn on_python_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        std::thread::Builder::new()
            .name("rustpython-test".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(f)
            .expect("spawn RustPython test thread")
            .join()
            .expect("RustPython test thread")
    }

    fn native(script: &str, entropy: Vec<u8>) -> (serde_json::Value, usize) {
        use dekopon_provider_sdk_testkit::Native;
        crate::entropy::READS.with(|r| r.set(0));
        let output = Native::<crate::PythonProvider>::new()
            .entropy(entropy)
            .clock(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .call("python.eval", &json!({"script": script}).to_string());
        assert_eq!(output.status, 0, "{}", output.stderr);
        let value = if output.stdout.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&output.stdout).unwrap()
        };
        (value, crate::entropy::READS.with(|r| r.get()))
    }

    #[test]
    fn native_time_is_removed_before_execution_and_shared_state_is_refused() {
        on_python_thread(|| {
            for sql in [false, true] {
                super::interpreter_with_sql(sql).unwrap().enter(|vm| {
                    assert!(!vm.state.module_defs.contains_key("time"));
                    let mut shared = vm.state.clone();
                    let error = super::disable_native_time(&mut shared).unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        "RuntimeError: cannot disable native time without exclusive VM access"
                    );
                });
            }
        });
    }

    #[test]
    fn random_install_import_command_and_describe_read_no_entropy() {
        on_python_thread(|| {
            let (_, reads) = native("import random", vec![]);
            assert_eq!(reads, 0);
            let (_, reads) = native("", vec![]);
            assert_eq!(reads, 0);
            dekopon_provider_sdk::provider::manifest::<crate::PythonProvider>().unwrap();
            let proposed = dekopon_provider_sdk::provider::command::<crate::PythonProvider>(
                &["-c".into(), "import random".into()],
                false,
            );
            assert!(matches!(
                proposed,
                dekopon_provider_sdk::CommandRunOutcome::Proposed { .. }
            ));
            assert_eq!(crate::entropy::READS.with(|r| r.get()), 0);
        });
    }

    #[test]
    fn random_is_lazy_and_integer_seeds_repeat_without_entropy() {
        on_python_thread(|| {
            let script = "import random\nimport json; print(json.dumps([str(random.getrandbits(64)), random.random(), random.randrange(100)]))";
            let (first, reads) = native(script, vec![1; 32]);
            assert_eq!(reads, 1);
            let (second, reads) = native(script, vec![2; 32]);
            assert_eq!(reads, 1);
            assert_ne!(first, second);
            let script = "import random\nrandom.seed(7)\nimport json; print(json.dumps([str(random.getrandbits(64)), random.random()]))";
            let (first, reads) = native(script, vec![]);
            assert_eq!(reads, 0);
            let (second, reads) = native(script, vec![]);
            assert_eq!(reads, 0);
            assert_eq!(first, second);
            let (_, reads) = native(
                "import statistics as s\nimport json; print(json.dumps(s.NormalDist().samples(3)))",
                vec![3; 32],
            );
            assert_eq!(reads, 1);
        });
    }

    #[test]
    fn explicit_datetime_conversions_do_not_need_an_invocation_clock() {
        let output = evaluate(
            "import datetime as d, time\nimport json; print(json.dumps([d.datetime.fromtimestamp(0).isoformat(), d.datetime.utcfromtimestamp(0).isoformat(), str(d.date.fromtimestamp(0)), time.strftime('%Y', time.gmtime(0))]))",
        );
        assert_eq!(
            output,
            json!([
                "1970-01-01T00:00:00",
                "1970-01-01T00:00:00",
                "1970-01-01",
                "1970"
            ]),
            "{output}"
        );
    }

    #[test]
    fn re_positional_arguments_and_bracket_classes_match_cpython() {
        let output = evaluate(
            r#"import re
import json; print(json.dumps([re.sub(r'\s+', ' ', 'a  b  c', 1), list(re.subn('a', 'b', 'aaa', 2)), re.split(',', 'a,b,c', 1), re.sub('A', 'x', 'aA', 0, re.I), re.findall(r'[[\]]', 'x[y]z'), re.sub(r'[a-z--]', '', 'ab-c')]))"#,
        );
        assert_eq!(
            output,
            json!(["a b  c", ["bba", 2], ["a", "b,c"], "xx", ["[", "]"], ""]),
            "{output}"
        );
    }

    #[test]
    fn secrets_system_random_and_urandom_each_read_the_broker() {
        on_python_thread(|| {
            let (tokens, reads) = native(
                "import secrets\nimport json; print(json.dumps([secrets.token_bytes(16).hex() for _ in range(3)]))",
                (0..48).collect(),
            );
            assert_eq!(reads, 3);
            assert_eq!(
                tokens,
                json!([
                    "000102030405060708090a0b0c0d0e0f",
                    "101112131415161718191a1b1c1d1e1f",
                    "202122232425262728292a2b2c2d2e2f",
                ])
            );
            let (result, reads) = native(
                "import random\nimport json; print(json.dumps([random._urandom(3).hex(), random.SystemRandom().random()]))",
                (0..10).collect(),
            );
            assert_eq!(reads, 2);
            assert_eq!(result[0], "000102");
            assert!(result[1].as_f64().is_some_and(|n| n > 0.0 && n < 1.0));
        });
    }

    const OVERSIZED_ENTROPY: &str = r#"import random, secrets
errors = []
for draw in [lambda: secrets.token_bytes(10**9), lambda: secrets.token_bytes(2**63-1),
             lambda: random._urandom(2**31-1), lambda: random.getrandbits(2**31-1),
             lambda: random.randbytes(2**31)]:
    try:
        draw()
        errors.append(None)
    except ValueError as error:
        errors.append(str(error))
import json; print(json.dumps([errors, secrets.token_bytes(4).hex(), random.getrandbits(8) < 256]))
"#;

    #[test]
    fn oversized_entropy_requests_raise_and_the_invocation_keeps_working() {
        on_python_thread(|| {
            let (result, reads) = native(OVERSIZED_ENTROPY, (0..64).collect());
            let errors = result[0].as_array().unwrap();
            assert_eq!(errors.len(), 5, "{result}");
            for error in errors {
                assert!(
                    error.as_str().is_some_and(|e| e.contains("exceeds")),
                    "{result}"
                );
            }
            assert_eq!(result[1], "00010203");
            assert_eq!(result[2], true);
            assert_eq!(reads, 2);
        });
    }

    #[test]
    fn out_of_invocation_entropy_fails_closed_before_sizing_a_buffer() {
        // Each length would abort the process if allocated; the refusal must come first.
        for script in [
            "import random\nrandom._urandom(2**62)",
            "import secrets\nsecrets.token_bytes(2**63-1)",
            "import random\nrandom.getrandbits(2**62)",
        ] {
            let output = failure(script);
            assert!(output.starts_with("RuntimeError: "), "{script}: {output}");
        }
    }

    #[test]
    fn container_abc_checks_work_after_subclasses_is_closed() {
        on_python_thread(|| {
            let (result, _) = native(
                "import random, statistics, collections\nimport json; print(json.dumps([random.sample([1,2,3], 1)[0] in (1,2,3), sorted(random.sample((1,2), 2)), statistics.mode([1,1,2]), statistics.multimode('aab'), statistics.mode('ééa'), statistics.mode(range(3)), statistics.mode({1: 0}), statistics.mode(x for x in [3]), dict(collections.Counter('aab')), dict(collections.Counter({'a': 1})), dict(collections.Counter(collections.Counter('a')))]))",
                vec![5; 32],
            );
            assert_eq!(
                result,
                json!([true, [1, 2], 1, ["a"], "\u{e9}", 0, 1, 3, {"a": 2, "b": 1}, {"a": 1}, {"a": 1}])
            );
            let (result, _) = native(
                "import random\ntry:\n    random.sample({1, 2}, 1)\n    print('null')\nexcept TypeError:\n    print('\"TypeError\"')",
                vec![5; 32],
            );
            assert_eq!(result, "TypeError");
        });
        let output = evaluate(
            "import collections, statistics\nimport json; print(json.dumps([hasattr(collections, 'namedtuple'), hasattr(statistics, 'namedtuple'), collections.Counter('abb').most_common(1)]))",
        );
        assert_eq!(output, json!([false, false, [["b", 2]]]), "{output}");
        // A script's own iterable, and a registration that invalidates every negative ABC cache.
        let output = evaluate(
            "import collections, statistics\nclass Bag:\n    def __iter__(self):\n        return iter([2, 2, 1])\ncollections.abc.Sequence.register(Bag)\nimport json; print(json.dumps([sorted(collections.Counter(Bag()).items()), statistics.mode([4, 4, 1.5]), isinstance(5, collections.abc.Iterable)]))",
        );
        assert_eq!(output, json!([[[1, 1], [2, 2]], 4, false]), "{output}");
    }

    #[test]
    fn strptime_is_unavailable_as_documented() {
        for call in [
            "datetime.strptime('2020', '%Y')",
            "date.strptime('2020', '%Y')",
            "time.strptime('1', '%H')",
        ] {
            let output = failure(&format!(
                "from datetime import date, datetime, time\n{call}"
            ));
            assert!(output.starts_with("ImportError: "), "{call}: {output}");
        }
    }

    #[test]
    fn new_modules_expose_no_os_sys_or_hash_attributes_and_refuse_byte_seeds() {
        let result = evaluate(
            "import random, secrets, datetime, statistics\nimport json; print(json.dumps([hasattr(random, '_os'), hasattr(random, '_sha512'), hasattr(secrets, 'compare_digest'), hasattr(statistics, 'sys'), hasattr(datetime.datetime.now.__func__, '__globals__') and 'sys' in datetime.datetime.now.__func__.__globals__]))",
        );
        assert_eq!(
            result,
            json!([false, false, false, false, false]),
            "{result}"
        );
        for seed in ["'text'", "b'bytes'", "bytearray(b'bytes')"] {
            let output = failure(&format!("import random\nrandom.seed({seed})"));
            assert!(output.starts_with("TypeError: "), "{output}");
            assert!(output.contains("no hash primitives"));
        }
    }

    #[test]
    fn entropy_and_datetime_fail_closed_outside_invocation() {
        for script in [
            "import random\nrandom.random()",
            "import random\nrandom.getrandbits(0)",
            "import random\nrandom.seed(7)\nrandom.random()",
            "import random\nrandom._random.Random().random()",
            "import random\nrandom.SystemRandom().random()",
            "import random\nrandom._urandom(1)",
            "import secrets\nsecrets.token_bytes(16)",
            "import datetime\ndatetime.datetime.now()",
            "import datetime\ndatetime.date.today()",
            "import datetime\ndatetime.datetime.today()",
            "import datetime\ndatetime.datetime.utcnow()",
            "import time\ntime.gmtime()",
            "import time\ntime.localtime()",
            "import time\ntime.strftime('%Y')",
        ] {
            let output = failure(script);
            assert!(output.starts_with("RuntimeError: "), "{script}: {output}");
            assert!(
                output.contains("unavailable outside invocation"),
                "{output}"
            );
        }
    }

    #[test]
    fn datetime_uses_invocation_utc_and_statistics_works() {
        on_python_thread(|| {
            let (result, reads) = native(
                "import datetime as d, statistics as s, time\nn=d.datetime.now()\nimport json; print(json.dumps([n.isoformat(), str(d.date.today()), n.tzinfo is None, s.mean([1,2,3,4]), s.median([4,1,3,2]), time.strftime('%Y-%m-%d %H:%M:%S %Z', time.gmtime(0)), str(n.astimezone().tzinfo)]))",
                vec![],
            );
            assert_eq!(reads, 0);
            assert_eq!(
                result,
                json!([
                    "2023-11-14T22:13:20",
                    "2023-11-14",
                    true,
                    2.5,
                    2.5,
                    "1970-01-01 00:00:00 UTC",
                    "UTC"
                ])
            );
        });
    }

    #[test]
    fn clocks_refuse_outside_invocation_instead_of_reading_during_metadata() {
        for script in ["import time\ntime.time()", "import time\ntime.monotonic()"] {
            assert_eq!(
                failure(script),
                "RuntimeError: clock unavailable outside invocation"
            );
        }
    }

    #[test]
    fn requests_import_matches_the_compiled_authority_contract() {
        #[cfg(feature = "http")]
        assert_eq!(
            evaluate(
                "import dekopon_requests as requests\nimport json; print(json.dumps([hasattr(requests, 'get'), hasattr(requests, 'head'), hasattr(requests, 'post'), issubclass(requests.HTTPError, requests.RequestException)]))"
            ),
            json!([true, true, false, true]),
        );
        #[cfg(not(feature = "http"))]
        assert!(failure("import dekopon_requests").starts_with("ImportError: "));
    }

    #[test]
    fn evaluates_python_three_with_supported_modules_and_native_yaml() {
        let output = evaluate(
            r#"
import json
import re
import yaml
document = yaml.safe_load("name: dekopon\nwhen: 2025-02-03")
print(json.dumps({
    "greeting": "héllo",
    "sum": sum(i * i for i in range(5)),
    "json": json.loads('{"ok": true}'),
    "match": re.search(r"d.ko", document["name"]).group(0),
    "yaml": document,
    "dumped": yaml.safe_dump({"a": [1, 2]}),
}))
"#,
        );
        assert_eq!(output["greeting"], "héllo");
        assert_eq!(output["sum"], 30);
        assert_eq!(output["json"], json!({"ok": true}));
        assert_eq!(output["match"], "deko");
        assert_eq!(output["yaml"]["when"], "2025-02-03");
    }

    #[test]
    fn isolates_state_and_uses_a_deterministic_hash_policy() {
        let first =
            evaluate("state = 41\nimport json; print(json.dumps(hash('dekopon') % 1000000))");
        let second = evaluate(
            "import json; print(json.dumps(('state' in globals(), hash('dekopon') % 1000000)))",
        );
        assert_eq!(second[0], false);
        assert_eq!(second[1], first);
    }

    #[test]
    fn denies_ambient_modules_and_removed_builtins() {
        for script in [
            "import os",
            "import sys.modules",
            "from sys import modules",
            "from sys import *",
            "import hashlib",
            "import hmac",
            "import ssl",
            "import socket",
            "import subprocess",
            "import ctypes",
            "import re._parser",
            "import warnings",
            "import json.decoder",
            "open('/etc/passwd')",
            "input()",
            "breakpoint()",
            "eval('1 + 1')",
            "exec('x = 1')",
            "compile('1', 'guest', 'eval')",
        ] {
            let output = failure(script);
            assert!(!output.starts_with("SyntaxError: "), "{script}: {output}");
        }
    }

    #[test]
    fn denies_privileged_callable_and_module_recovery_by_introspection() {
        let output = evaluate(
            r#"
import json
import re
checks = []

# The reviewed exploit must not reach enum.sys.modules or the policy module.
try:
    checks.append(re.enum.sys.modules.get("_dekopon_policy") is None)
except (AttributeError, KeyError):
    checks.append(True)

# Module metadata must not lead back to frozen importlib loaders, and function globals and
# transitive modules must not retain denied module objects.
for module in (json, re, re.search.__globals__["_compiler"]):
    checks.append(not hasattr(module, "__loader__"))
    checks.append(not hasattr(module, "__spec__"))
for namespace in (
    re.search.__globals__,
    re.RegexFlag.__new__.__globals__,
    json.loads.__globals__,
    json.JSONDecoder.decode.__globals__,
):
    checks.append("sys" not in namespace)
    checks.append("_original_import" not in namespace)
    checks.append("_original_eval" not in namespace)
    checks.append("_original_compile" not in namespace)

builtins_view = re.search.__globals__["__builtins__"]
if type(builtins_view) is dict:
    checks.extend(name not in builtins_view for name in ("eval", "exec", "compile", "open"))
else:
    checks.extend(not hasattr(builtins_view, name) for name in ("eval", "exec", "compile", "open"))

# Even a residual reference to sys must see only the closed public registry, and importlib loader
# classes must not be recoverable through the classic object-subclass traversal.
flag_globals = re.RegexFlag.__new__.__globals__
checks.append(flag_globals.get("sys") is None)
try:
    subclasses = object.__subclasses__()
except AttributeError:
    checks.append(True)
else:
    recovered = False
    for loader in subclasses:
        if loader.__name__ in ("BuiltinImporter", "FrozenImporter"):
            try:
                loader.load_module("sys")
            except Exception:
                pass
            else:
                recovered = True
    checks.append(not recovered)
print(json.dumps(checks))
"#,
        );
        let checks = output.as_array().expect("check array");
        assert!(!checks.is_empty());
        assert!(checks.iter().all(|check| check == true), "{output}");
    }

    #[test]
    fn yaml_dump_still_enforces_safe_value_limits_without_guest_hooks() {
        for script in [
            "x = 10 ** 100",
            "x = float('nan')",
            "x = {1: 'bad'}",
            "x = object()",
            "x = []; x.append(x)",
            "x = None\nfor _ in range(33): x = [x]",
            "x = [None] * 10001",
            "class Custom(list):\n    def __iter__(self): raise AssertionError()\nx = Custom([1])",
        ] {
            let text = failure(&format!("import yaml\n{script}\nyaml.safe_dump(x)"));
            assert!(text.starts_with("YAMLError: "), "{script}: {text}");
        }
    }

    #[test]
    fn uncaught_arguments_use_only_exact_builtin_types() {
        for (argument, message) in [
            ("42", "42"),
            ("-1.25", "-1.25"),
            ("False", "False"),
            ("None", "None"),
            ("b'abc'", "b'abc'"),
        ] {
            assert_eq!(
                failure(&format!("raise ValueError({argument}, 'other')")),
                format!("ValueError: {message}")
            );
        }
        let text = failure("pass\npass\nx = )");
        assert!(text.ends_with("(line 3, column 5)"), "{text}");
    }

    #[test]
    fn diagnostics_are_single_line_and_bounded_on_utf8_boundaries() {
        for (script, name) in [
            ("if:", "SyntaxError"),
            ("raise RuntimeError('boom')", "RuntimeError"),
            (
                "import yaml\nyaml.safe_load('a: &x [1]\\nb: *x')",
                "YAMLError",
            ),
            ("raise ValueError('é' * 4096)", "ValueError"),
            ("raise type('A\\nB', (Exception,), {})('one\\rtwo')", "A B"),
        ] {
            let text = failure(script);
            assert!(text.starts_with(&format!("{name}: ")), "{text}");
            assert!(!text.contains(['\r', '\n']), "{text}");
            assert!(text.len() <= DIAGNOSTIC_BYTES);
        }
        assert_eq!(failure("raise ValueError('a\\nb')"), "ValueError: a b");
    }
}
