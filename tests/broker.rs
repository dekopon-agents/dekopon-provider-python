//! Real-component, authorized invocation and pure CLI proposal witnesses.
mod common;
use common::{TestResult, component};
use dekopon_broker_host::{BrokerHostError, StorageRejection};
use dekopon_core::StorageInterface;
use dekopon_provider_sdk::{CapabilityNeed, CommandRunOutcome, provider};
use dekopon_provider_sdk_testkit::HarnessError;
use dekopon_provider_sdk_testkit::{Harness, Native, conformance};
use dekopon_python_provider::PythonProvider;
use serde_json::json;

fn eval(script: &str) -> TestResult<dekopon_provider_sdk_testkit::ComponentOutput> {
    Ok(Harness::<PythonProvider>::get(component()?)
        .call("python.eval", json!({"script":script}))?)
}

#[test]
fn prints_only_script_bytes_and_warns_only_for_a_silent_global_result() -> TestResult<()> {
    let hint = "nothing was printed; result is no longer returned, so use print(result)\n";
    for (script, stdout, stderr) in [
        ("print('a'); print('b')", "a\nb\n", ""),
        ("print('é', end='')", "é", ""),
        ("pass", "", ""),
        ("assert 'result' not in globals()", "", ""),
        ("def f(): result = 1\nf()", "", ""),
        ("result = 1", "", hint),
        ("result = None", "", hint),
        ("result = []; result.append(result)", "", hint),
        ("result = 1; print('x')", "x\n", ""),
        ("result = object(); print('x')", "x\n", ""),
    ] {
        let output = eval(script)?;
        assert_eq!(output.status, 0, "{script}: {}", output.stderr);
        assert_eq!(output.stdout, stdout.as_bytes(), "{script}");
        assert_eq!(output.stderr, stderr, "{script}");
    }
    Ok(())
}

#[test]
fn printed_lines_remain_addressable_in_large_output() -> TestResult<()> {
    let output = eval("for n in range(1, 3001): print('number', n)")?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(text.lines().count(), 3000);
    assert!(
        text.lines()
            .skip(1999)
            .take(11)
            .eq((2000..=2010).map(|n| format!("number {n}")))
    );
    Ok(())
}

#[test]
fn exceptions_preserve_stdout_and_exit_one() -> TestResult<()> {
    for (script, stdout) in [
        ("print('x'); raise ValueError('bad')", "x\n"),
        ("result = 1; raise ValueError('bad')", ""),
    ] {
        let output = eval(script)?;
        assert_eq!(output.status, 1);
        assert_eq!(output.stdout, stdout.as_bytes());
        assert_eq!(output.stderr, "ValueError: bad\n");
    }
    for (script, expected) in [
        ("{}[0]", "KeyError: 0\n"),
        ("assert False", "AssertionError\n"),
        (
            "class Bad(int):\n    def __str__(self): print('called')\n    def __repr__(self): print('called')\nraise ValueError(Bad())",
            "ValueError\n",
        ),
    ] {
        let output = eval(script)?;
        assert_eq!(output.status, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, expected);
    }
    let syntax = eval("pass\npass\nx = )")?;
    assert_eq!(syntax.status, 1);
    assert!(syntax.stdout.is_empty());
    assert!(
        syntax.stderr.starts_with("SyntaxError: ")
            && syntax.stderr.ends_with("(line 3, column 5)\n"),
        "{}",
        syntax.stderr
    );
    assert_eq!(syntax.stderr.lines().count(), 1);
    Ok(())
}

#[test]
fn a_script_ends_with_the_status_and_streams_cpython_gives() -> TestResult<()> {
    // Each row is what `python3 -c` does, except that the SDK ends standard error with a newline
    // whenever the status is not 0.
    for (script, status, stdout, stderr) in [
        ("import sys; print(1); sys.exit()", 0, "1\n", ""),
        ("import sys; sys.exit(0)", 0, "", ""),
        ("import sys; sys.exit(None)", 0, "", ""),
        ("import sys; sys.exit(False)", 0, "", ""),
        ("import sys; print(1); sys.exit(3)", 3, "1\n", "\n"),
        ("import sys; sys.exit(True)", 1, "", "\n"),
        ("import sys; sys.exit(256)", 0, "", ""),
        ("import sys; sys.exit(257)", 1, "", "\n"),
        ("import sys; sys.exit(-1)", 255, "", "\n"),
        ("import sys; sys.exit(2 ** 40 + 5)", 5, "", "\n"),
        ("import sys; sys.exit(2 ** 64)", 255, "", "\n"),
        ("import sys; sys.exit('no rows')", 1, "", "no rows\n"),
        ("import sys; sys.exit('a\\nb\\n')", 1, "", "a\nb\n\n"),
        ("import sys; sys.exit('')", 1, "", "\n"),
        ("import sys; sys.exit(2.5)", 1, "", "2.5\n"),
        ("import sys; sys.exit((1, 2))", 1, "", "(1, 2)\n"),
        ("exit()", 0, "", ""),
        ("exit(4)", 4, "", "\n"),
        ("print(1); raise SystemExit(0)", 0, "1\n", ""),
        ("raise SystemExit", 0, "", ""),
        ("raise SystemExit(3)", 3, "", "\n"),
        ("raise SystemExit('no rows')", 1, "", "no rows\n"),
        ("raise SystemExit(1, 2)", 1, "", "(1, 2)\n"),
        (
            "class Why:\n    def __str__(self): return 'mine'\nraise SystemExit(Why())",
            1,
            "",
            "mine\n",
        ),
        (
            "class Why:\n    def __str__(self): raise ValueError('bad')\nraise SystemExit(Why())",
            1,
            "",
            "\n",
        ),
        (
            "import sys\ntry:\n    sys.exit(3)\nfinally:\n    print('last')",
            3,
            "last\n",
            "\n",
        ),
        (
            "import sys\ntry:\n    sys.exit(3)\nexcept Exception:\n    print('caught')",
            3,
            "",
            "\n",
        ),
        (
            "try:\n    raise SystemExit(3)\nexcept SystemExit as e:\n    print(e.code)",
            0,
            "3\n",
            "",
        ),
        (
            "from sys import exit, stderr, stdout\nprint('why', file=stderr)\nstdout.write('x')\nexit(1)",
            1,
            "x",
            "why\n",
        ),
        (
            "import sys; print('why', file=sys.stderr); sys.exit(1)",
            1,
            "",
            "why\n",
        ),
        (
            "import sys; sys.stderr.write('a: '); sys.exit('no rows')",
            1,
            "",
            "a: no rows\n",
        ),
        (
            "import sys; print('why', file=sys.stderr); print('x')",
            0,
            "x\n",
            "why\n",
        ),
        (
            "import sys; sys.stderr.write('why'); sys.stdout.writelines(['a', 'b'])",
            0,
            "ab",
            "why",
        ),
    ] {
        let output = eval(script)?;
        assert_eq!(output.status, status, "{script}: {}", output.stderr);
        assert_eq!(output.stdout, stdout.as_bytes(), "{script}");
        assert_eq!(output.stderr, stderr, "{script}");
    }
    Ok(())
}

#[test]
fn sys_is_a_small_module_and_the_interpreters_own_stays_out_of_reach() -> TestResult<()> {
    let output = eval(
        "import sys\nprint([name for name in dir(sys) if name[0] != '_'], sys.__name__)\nprint(sys.stdout.isatty(), sys.stderr.encoding, sys.stdout.flush())",
    )?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap(),
        "['exit', 'stderr', 'stdout'] sys\nFalse utf-8 None\n"
    );
    for name in ["modules", "_getframe", "path", "argv"] {
        assert_eq!(
            eval(&format!("import sys; sys.{name}"))?.stderr,
            format!(
                "AttributeError: module 'sys' has no attribute '{name}' here, only exit, stdout and stderr\n"
            )
        );
    }
    for (script, message) in [
        ("import os", "import of 'os' is not permitted"),
        (
            "from sys import modules",
            "cannot import name 'modules' from 'sys'",
        ),
        ("from sys import *", "import of 'sys.*' is not permitted"),
    ] {
        let denied = eval(script)?;
        assert_eq!(denied.status, 1);
        assert_eq!(denied.stderr, format!("ImportError: {message}\n"));
    }
    Ok(())
}

#[test]
fn printed_text_is_whole_up_to_4_mib_and_a_cut_is_an_error_on_stderr() -> TestResult<()> {
    const LIMIT: usize = 4 * 1024 * 1024;
    let finished = "[stdout truncated at 4194304 bytes; the script ran to its end, so running it again repeats its writes. Another python call can print the rest]\n";
    let notice =
        "[stdout truncated at 4194304 bytes; print the rest from another python call]\n".to_owned();
    for (script, kept, last, status, stderr) in [
        (
            "print('x' * 1048576)",
            1024 * 1024 + 1,
            "x\n",
            0,
            String::new(),
        ),
        ("print('x' * 4194303)", LIMIT, "x\n", 0, String::new()),
        (
            "print('x' * 5242880); print('z')",
            LIMIT,
            "xx",
            1,
            finished.to_owned(),
        ),
        // The limit falls inside a character.
        (
            "print('é€' * 1048576)",
            LIMIT - 2,
            "€é",
            1,
            finished.to_owned(),
        ),
        (
            "import sys; print('x' * 4194304); print('why', file=sys.stderr); sys.exit(3)",
            LIMIT,
            "xx",
            1,
            format!("why\n{notice}"),
        ),
        (
            "print('x' * 4194304); raise ValueError('bad')",
            LIMIT,
            "xx",
            1,
            format!("{notice}ValueError: bad\n"),
        ),
    ] {
        let output = eval(script)?;
        assert_eq!(output.status, status, "{script}: {}", output.stderr);
        assert_eq!(output.stdout.len(), kept, "{script}");
        assert!(output.stdout.ends_with(last.as_bytes()), "{script}");
        assert_eq!(output.stderr, stderr, "{script}");
    }
    Ok(())
}

#[test]
fn a_full_stderr_still_says_why_the_script_failed() -> TestResult<()> {
    const LIMIT: usize = 65_536;
    let hint = "nothing was printed; result is no longer returned, so use print(result)\n";
    let fill = "import sys; sys.stderr.write('é' * 40000)";
    let whole = eval("import sys; sys.stderr.write('x' * 65536)")?;
    assert_eq!((whole.status, whole.stderr), (0, "x".repeat(LIMIT)));
    for (script, status, ending) in [
        (fill.to_owned(), 0, ""),
        (format!("{fill}; sys.exit(3)"), 3, ""),
        (format!("{fill}; sys.exit('no rows')"), 1, "no rows\n"),
        (format!("{fill}; exit('no rows')"), 1, "no rows\n"),
        (
            format!("{fill}; raise SystemExit('no rows')"),
            1,
            "no rows\n",
        ),
        (
            format!("{fill}; print('x' * 4194305); sys.exit('no rows')"),
            1,
            "no rows\n[stdout truncated at 4194304 bytes; print the rest from another python call]\n",
        ),
        // The message fills what the host keeps, or is one byte too long for it.
        (
            "import sys; sys.stderr.write('x' * 65529); sys.exit('no rows')".to_owned(),
            1,
            "no rows\n",
        ),
        ("import sys; sys.exit('x' * 65536)".to_owned(), 1, ""),
        (format!("{fill}; result = 1"), 0, hint),
        (
            format!("{fill}; raise ValueError('bad')"),
            1,
            "ValueError: bad\n",
        ),
        (
            "import sys; sys.stderr.write('x' * 65536); raise ValueError('bad')".to_owned(),
            1,
            "ValueError: bad\n",
        ),
        // One byte more than the host keeps, once the SDK has ended the line.
        (
            "import sys; sys.stderr.write('x' * 65536); sys.exit(1)".to_owned(),
            1,
            "",
        ),
    ] {
        let output = eval(&script)?;
        assert_eq!(output.status, status, "{script}");
        assert!(
            output
                .stderr
                .ends_with(&format!("\n[stderr truncated]\n{ending}")),
            "{script}"
        );
        assert!(
            (LIMIT - 1..=LIMIT).contains(&output.stderr.len()),
            "{script}"
        );
    }
    Ok(())
}

#[test]
fn an_exit_message_shares_stderr_with_what_the_script_wrote() {
    const LIMIT: usize = 65_536;
    const CUT: &str = "[stderr truncated]\n";
    let run = |written: usize, message: usize| {
        let output = eval(&format!(
            "import sys; sys.stderr.write('x' * {written}); sys.exit('y' * {message})"
        ))
        .unwrap();
        assert_eq!(output.status, 1);
        output.stderr
    };
    // Everything fits, to the last byte.
    for (written, message) in [(65_528, 7), (3, 65_532), (0, 65_535)] {
        assert_eq!(
            run(written, message),
            format!("{}{}\n", "x".repeat(written), "y".repeat(message))
        );
    }
    // A long message is cut, and what came before it stays.
    let kept = LIMIT - 3 - CUT.len() - 1;
    assert_eq!(run(3, 70_000), format!("xxx{}\n{CUT}", "y".repeat(kept)));
    // Both are too long: the message still has the room of an error line.
    let both = run(70_000, 70_000);
    assert_eq!(both.len(), LIMIT);
    let (written, message) = both.split_once(CUT).unwrap();
    assert!(written.trim_end().bytes().all(|byte| byte == b'x'));
    assert_eq!(
        message,
        format!("{}\n{CUT}", "y".repeat(2_048 - CUT.len() - 1))
    );
}

#[test]
fn stderr_arrives_when_the_reader_of_stdout_has_gone() -> TestResult<()> {
    for (ending, status) in [("", 141), ("; sys.exit(3)", 141)] {
        let output = Harness::<PythonProvider>::get(component()?)
            .close_stdout_after(2)
            .call(
                "python.eval",
                json!({"script": format!("import sys; print('x' * 4000000); print('why', file=sys.stderr){ending}")}),
            )
            .expect("component invocation");
        assert_eq!(output.status, status, "{}", output.stderr);
        assert_eq!(output.stderr, "why\n");
    }
    Ok(())
}

#[test]
fn manifest_and_component_conform_to_typed_stdio() -> Result<(), Box<dyn std::error::Error>> {
    conformance::<PythonProvider>(component()?)?;
    let manifest = provider::manifest::<PythonProvider>()?;
    assert_eq!(manifest.id.as_str(), "python");
    assert_eq!(manifest.command_words, ["python"]);
    assert_eq!(manifest.capabilities.len(), 2);
    let eval = &manifest.capabilities[0];
    let sql = &manifest.capabilities[1];
    assert_eq!(eval.id.as_str(), "python.eval");
    assert!(eval.needs.is_empty(), "{:?}", eval.needs);
    assert_eq!(sql.id.as_str(), "python.sqlite-eval");
    assert_eq!(
        sql.needs,
        [CapabilityNeed::Storage(StorageInterface::DurableFiles)]
    );
    assert_eq!(sql.input_schema["additionalProperties"], false);
    Ok(())
}

#[test]
fn broker_component_and_native_keep_sandbox_and_script_streams() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let path = component().unwrap();
            let source = b"print('hello')\nprint(40 + 2)\n";
            let input = json!({"script":"", "stdin_script":true});
            let real = Harness::<PythonProvider>::get(&path)
                .stdin(source.to_vec())
                .call("python.eval", input.clone())
                .expect("component invocation");
            assert_eq!(real.status, 0, "{}", real.stderr);
            let native = Native::<PythonProvider>::new().stdin(source.to_vec());
            let local = native.call("python.eval", &input.to_string());
            assert_eq!(local.status, 0, "{}", local.stderr);
            assert_eq!(real.stdout, local.stdout);
            assert_eq!(real.stdout, b"hello\n42\n");

            // -c is an inline proposal: piped stdin is program data, not replacement source.
            let CommandRunOutcome::Proposed {
                input: code,
                capability,
                ..
            } = provider::command::<PythonProvider>(&["-c".into(), "print(7)".into()], true)
            else {
                panic!("-c must propose")
            };
            assert_eq!(capability.as_str(), "python.eval");
            assert_eq!(code, json!({"script":"print(7)"}));
            let code_result = Harness::<PythonProvider>::get(&path)
                .stdin(b"raise RuntimeError('ignored')".to_vec())
                .call("python.eval", code)
                .expect("-c invocation");
            assert_eq!(code_result.stdout, b"7\n");
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn input_bound_and_invalid_input_are_rejected_before_vm_or_http() -> TestResult<()> {
    let component = component()?;
    let oversized = json!({"script":"x".repeat(65_537)});
    let result = Harness::<PythonProvider>::get(&component)
        .call("python.eval", oversized)
        .expect("host invokes component");
    assert_ne!(result.status, 0);
    let input = json!({"script":"", "stdin_script":true});
    let result = Harness::<PythonProvider>::get(&component)
        .stdin(vec![b'x'; 65_537])
        .call("python.eval", input)
        .expect("host invokes component");
    assert_ne!(result.status, 0);
    for invalid in [json!({"script":1}), json!({"script":"", "extra":true})] {
        let result = Harness::<PythonProvider>::get(&component)
            .call("python.eval", invalid)
            .expect("invalid input reported");
        assert_ne!(result.status, 0);
    }
    Ok(())
}

#[test]
fn sql_grant_cannot_expand_old_eval_and_ungranted_storage_fails_closed() -> TestResult<()> {
    let path = component()?;
    let old = Harness::<PythonProvider>::get(&path)
        .call("python.eval", json!({"script":"import sqlite3"}))
        .expect("old capability");
    assert_eq!(old.status, 1, "{}", old.stderr);
    assert_eq!(
        old.stderr,
        "ImportError: import of 'sqlite3' is not permitted\n"
    );
    // The published testkit supplies no durable-files grant. A real component
    // must be rejected by its host rather than silently executing the script.
    assert!(matches!(
        Harness::<PythonProvider>::get(&path)
            .call("python.sqlite-eval", json!({"script":"import sqlite3"})),
        Err(HarnessError::Invocation(failure))
            if matches!(*failure.error, BrokerHostError::StorageCallRejected { reason: StorageRejection::Disabled, .. })
    ));
    for input in [
        json!({"script":"", "filename":"main.db"}),
        json!({"script":null}),
        json!({"script":"", "unknown":1}),
        json!({"script":"pass", "stdin_script":true}),
    ] {
        let rejected = Harness::<PythonProvider>::get(&path)
            .call("python.sqlite-eval", input)
            .expect("schema refusal precedes the unavailable storage call");
        assert_eq!(rejected.status, 2);
    }
    // The published native testkit cannot install a storage handle, but it can
    // check that input schema refusal is dispatched before acquiring Needs.
    let native = Native::<PythonProvider>::new();
    let rejected = native.call("python.sqlite-eval", &json!({"script":null}).to_string());
    assert_eq!(rejected.status, 2);
    let needs_component = native.call("python.sqlite-eval", &json!({"script":"pass"}).to_string());
    assert_eq!(
        needs_component.status,
        provider::Code::COMPONENT_HARNESS_REQUIRED.status().get()
    );
    Ok(())
}

#[test]
fn bad_piped_sql_is_refused_before_disabled_storage_import() -> TestResult<()> {
    let path = component()?;
    for pipe in [None, Some(vec![b'x'; 65_537]), Some(vec![0xff])] {
        let mut run = Harness::<PythonProvider>::get(&path);
        if let Some(pipe) = pipe {
            run = run.stdin(pipe);
        }
        let output = run
            .call(
                "python.sqlite-eval",
                json!({"script":"", "stdin_script":true}),
            )
            .expect("invalid-input wins over rejected storage call");
        assert_eq!(output.status, 2, "{}", output.stderr);
    }
    Ok(())
}

#[test]
fn each_script_gets_clean_modules_and_introspection_stays_closed() -> TestResult<()> {
    let script = r#"
def check():
    assert not hasattr(type, '__subclasses__')
    assert not hasattr(object, '__subclasses__')
    for name in ('open', 'input', 'breakpoint', 'compile', 'eval', 'exec'):
        assert not hasattr(__builtins__, name), name
check()
import json, collections, io
assert 'state' not in globals()
state = json.loads('42')
print(state)
json.loads = None
assert not hasattr(collections, 'namedtuple')
assert not any(hasattr(io, name) for name in ('open', 'open_code', 'FileIO'))
check()
"#;
    for _ in 0..2 {
        let output = eval(script)?;
        assert_eq!(output.status, 0, "{}", output.stderr);
        assert_eq!(output.stdout, b"42\n");
    }
    Ok(())
}

#[test]
fn repeated_evaluations_on_one_thread_close_guest_introspection_without_poisoning_next_vm() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let first = Native::<PythonProvider>::new()
                .call("python.eval", &json!({"script": "print(41)"}).to_string());
            assert_eq!(first.status, 0, "{}", first.stderr);
            assert_eq!(first.stdout, b"41\n");
            let attack = Native::<PythonProvider>::new().call(
                "python.eval",
                &json!({"script": "object.__subclasses__()"}).to_string(),
            );
            assert_eq!(attack.status, 1, "{}", attack.stderr);
            assert!(attack.stdout.is_empty());
            assert!(attack.stderr.starts_with("AttributeError: "));
            let healthy = Native::<PythonProvider>::new().call(
                "python.eval",
                &json!({"script": "import json\nprint(json.loads('[42]'))"}).to_string(),
            );
            assert_eq!(healthy.status, 0, "{}", healthy.stderr);
            assert_eq!(healthy.stdout, b"[42]\n");
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn dict_insertion_order_survives_print_and_yaml() -> TestResult<()> {
    let output = eval("print({'b': 1, 'a': {'z': 0, 'y': 1}})")?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(output.stdout, b"{'b': 1, 'a': {'z': 0, 'y': 1}}\n");
    let output = eval(
        "import yaml\nprint(list(yaml.safe_load('b: 1\\na: 2')), yaml.safe_dump({'a': 2, 'b': 1}) == yaml.safe_dump({'b': 1, 'a': 2}))",
    )?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(output.stdout, b"['b', 'a'] True\n");
    Ok(())
}
