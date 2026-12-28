//! `dekopon_subshell` runs child scripts only through the invocation's spawn import.
use dekopon_provider_sdk_testkit::{ChildInput, ChildScript, Harness, Native};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::path::PathBuf;

const CHILD_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const STDERR_BYTES: usize = 65_536;
const PIPELINE: &str = "gh pr list -R dekopon-agents/dekopon | rg x";

fn program(body: &str) -> Value {
    json!({"script": format!("import json, dekopon_subshell as s\n{body}")})
}

const FIELDS: &str = "fields = {'returncode': r.returncode, 'stdout': r.stdout, 'stderr': r.stderr, 'truncated': r.truncated}";

fn child(status: u8, stdout: &[u8]) -> ChildScript {
    ChildScript {
        script: PIPELINE.to_owned(),
        status,
        stdout: stdout.to_vec(),
        ..ChildScript::default()
    }
}

fn answer(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(bytes)
}

fn on_big_stack(
    f: impl FnOnce() -> serde_json::Result<()> + Send + 'static,
) -> std::io::Result<()> {
    let worker = std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(f)?;
    match worker.join() {
        Ok(result) => result.map_err(std::io::Error::from),
        Err(failure) => std::panic::resume_unwind(failure),
    }
}

fn native(native: &Native<PythonProvider>, body: &str) -> serde_json::Result<Value> {
    let output = native.call("python.eval", &program(body).to_string());
    assert_eq!(output.status, 0, "{}", output.stderr);
    answer(&output.stdout)
}

fn failure(native: &Native<PythonProvider>, body: &str) -> String {
    let output = native.call("python.eval", &program(body).to_string());
    assert_eq!(output.status, 1, "{body}: {}", output.stderr);
    output.stderr
}

#[test]
fn run_returns_completed_run_with_child_status_and_stdout() -> std::io::Result<()> {
    on_big_stack(|| {
        let local = Native::<PythonProvider>::new()
            .child(child(0, b"fix x\n"))
            .child(child(3, b""));
        let ok = native(
            &local,
            &format!(
                "r = s.run({PIPELINE:?})\n{FIELDS}\nr = s.run({PIPELINE:?})\nprint(json.dumps([fields, r.returncode, r.stdout]))"
            ),
        )?;
        assert_eq!(
            ok,
            json!([{"returncode": 0, "stdout": "fix x\n", "stderr": "", "truncated": false}, 3, ""]),
            "{ok}"
        );
        let children = local.children();
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].script, PIPELINE);
        assert_eq!(children[0].stdin, ChildInput::None);
        Ok(())
    })
}

#[test]
fn child_output_is_capped_on_a_utf8_boundary_and_flagged() -> std::io::Result<()> {
    on_big_stack(|| {
        // Three bytes a character, so neither cap falls on a character's edge.
        let local = Native::<PythonProvider>::new()
            .child(ChildScript {
                stderr: "€".repeat(STDERR_BYTES),
                ..child(0, "€".repeat(5 * 1024 * 1024 / 3).as_bytes())
            })
            .child(child(0, &vec![b'a'; CHILD_STDOUT_BYTES]))
            .child(child(0, &vec![b'a'; CHILD_STDOUT_BYTES + 1]));
        let output = native(
            &local,
            &format!(
                "r = s.run({PIPELINE:?})\nq = s.run({PIPELINE:?})\np = s.run({PIPELINE:?})\nprint(json.dumps([len(r.stdout.encode()), r.stdout == '€' * len(r.stdout), r.truncated, len(r.stderr.encode()), len(q.stdout), q.truncated, len(p.stdout), p.truncated]))"
            ),
        )?;
        assert_eq!(
            output,
            json!([
                CHILD_STDOUT_BYTES - 1,
                true,
                true,
                STDERR_BYTES - 1,
                CHILD_STDOUT_BYTES,
                false,
                CHILD_STDOUT_BYTES,
                true
            ]),
            "{output}"
        );
        Ok(())
    })
}

#[test]
fn a_1_mib_json_answer_parses_and_prints_whole() {
    let component = PathBuf::from(std::env::var_os("DEKOPON_PROVIDER_COMPONENT").unwrap());
    let rows: Vec<Value> = (0..16_000)
        .map(|n| json!({"number": n, "title": format!("row {n} é"), "state": "open", "head": format!("sha{n}")}))
        .collect();
    let mut stdout = serde_json::to_vec(&rows).unwrap();
    stdout.push(b'\n');
    assert!(stdout.len() > 1024 * 1024, "{}", stdout.len());
    let run = |body: &str| {
        let output = Harness::<PythonProvider>::get(&component)
            .child(child(0, &stdout))
            .call("python.eval", program(body))
            .expect("component invocation");
        assert_eq!(output.status, 0, "{}", output.stderr);
        output.stdout
    };
    let parsed = run(&format!(
        "r = s.run({PIPELINE:?})\nrows = json.loads(r.stdout)\nprint(json.dumps([len(r.stdout.encode()), r.truncated, len(rows), rows[-1]]))"
    ));
    assert_eq!(
        answer(&parsed).unwrap(),
        json!([stdout.len(), false, rows.len(), rows.last()])
    );
    let printed = run(&format!("print(s.run({PIPELINE:?}).stdout, end='')"));
    assert!(printed == stdout, "{} bytes", printed.len());
}

#[test]
fn a_childs_bytes_that_are_not_utf_8_are_reported_in_stderr() {
    let component = PathBuf::from(std::env::var_os("DEKOPON_PROVIDER_COMPONENT").unwrap());
    let note = "output was not UTF-8; some bytes were replaced";
    let run = |stdout: &[u8], stderr: &str| {
        let output = Harness::<PythonProvider>::get(&component)
            .child(ChildScript {
                stderr: stderr.to_owned(),
                ..child(0, stdout)
            })
            .call(
                "python.eval",
                program(&format!(
                    "r = s.run({PIPELINE:?})\nprint(json.dumps([r.stdout, r.stderr]))"
                )),
            )
            .expect("component invocation");
        assert_eq!(output.status, 0, "{}", output.stderr);
        answer(&output.stdout).unwrap()
    };
    assert_eq!(run(b"caf\xe9\n", ""), json!(["caf\u{fffd}\n", note]));
    assert_eq!(
        run(b"caf\xe9\n", "slow\n"),
        json!(["caf\u{fffd}\n", format!("slow\n{note}")])
    );
    for text in ["café\n", "caf\u{fffd}\n"] {
        assert_eq!(run(text.as_bytes(), ""), json!([text, ""]));
    }
}

#[test]
fn stdin_is_none_by_default_and_inherit_hands_over_the_rest() -> std::io::Result<()> {
    on_big_stack(|| {
        let local = Native::<PythonProvider>::new()
            .stdin(b"piped rows\n".to_vec())
            .child(child(0, b""))
            .child(child(0, b""));
        let output = native(
            &local,
            &format!(
                "s.run({PIPELINE:?}, stdin=None)\ns.run({PIPELINE:?}, stdin=s.INHERIT)\nprint(1)"
            ),
        )?;
        assert_eq!(output, 1);
        let children = local.children();
        assert_eq!(children[0].stdin, ChildInput::None);
        assert_eq!(
            children[1].stdin,
            ChildInput::Inherit(b"piped rows\n".to_vec())
        );
        let refused = failure(
            &Native::<PythonProvider>::new(),
            &format!("s.run({PIPELINE:?}, stdin=b'data')"),
        );
        assert!(refused.starts_with("TypeError: "), "{refused}");
        Ok(())
    })
}

#[test]
fn subshell_errors_and_closed_imports() -> std::io::Result<()> {
    on_big_stack(|| {
        let local = Native::<PythonProvider>::new();
        let refused = failure(&local, "s.run('x' * 65537)");
        assert_eq!(refused, "SubshellError: script exceeds 65536 UTF-8 bytes\n");
        let bad_input = failure(&local, &format!("s.run({PIPELINE:?}, input=b'data')"));
        assert!(bad_input.starts_with("TypeError: "), "{bad_input}");
        let oversized = failure(&local, "s.run_all(['true', 'x' * 65537])");
        assert_eq!(
            oversized,
            "SubshellError: script exceeds 65536 UTF-8 bytes\n"
        );
        // Each letter would otherwise run as a script.
        assert_eq!(
            failure(&local, "s.run_all('gh pr list')"),
            "TypeError: run_all takes a list of scripts: run_all([script])\n"
        );
        for scripts in ["['true', 1]", "None"] {
            let refused = failure(&local, &format!("s.run_all({scripts})"));
            assert!(refused.starts_with("TypeError: "), "{refused}");
        }
        for module in ["subprocess", "os", "socket", "ctypes"] {
            let denied = failure(&local, &format!("import {module}"));
            assert!(denied.starts_with("ImportError: "), "{module}: {denied}");
        }
        assert!(local.children().is_empty());
        Ok(())
    })
}

#[test]
fn offline_pipeline_fixture_prints_child_fields() -> std::io::Result<()> {
    on_big_stack(|| {
        let local = Native::<PythonProvider>::new().child(child(0, b"x #123 fix\n"));
        let output = native(
            &local,
            &format!("r = s.run({PIPELINE:?})\n{FIELDS}\nprint(json.dumps(fields))"),
        )?;
        assert_eq!(
            output,
            json!({"returncode": 0, "stdout": "x #123 fix\n", "stderr": "", "truncated": false})
        );
        assert_eq!(local.children()[0].script, PIPELINE);
        Ok(())
    })
}

#[test]
fn component_and_native_subshell_agree() -> std::io::Result<()> {
    let component: PathBuf = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at freshly built component")
        .into();
    on_big_stack(move || {
        let body = format!(
            "r = s.run({PIPELINE:?}, stdin=s.INHERIT)\n{FIELDS}\nq = s.run({PIPELINE:?})\nfields['big'] = [len(q.stdout), q.truncated]\nprint(json.dumps(fields))"
        );
        let real = Harness::<PythonProvider>::get(&component)
            .stdin(b"rows\n".to_vec())
            .child(child(1, b"x\n"))
            .child(child(0, &vec![b'y'; 5 * 1024 * 1024]))
            .call("python.eval", program(&body))
            .expect("component invocation");
        assert_eq!(real.status, 0, "{}", real.stderr);
        let local = Native::<PythonProvider>::new()
            .stdin(b"rows\n".to_vec())
            .child(child(1, b"x\n"))
            .child(child(0, &vec![b'y'; 5 * 1024 * 1024]));
        let native_output = native(&local, &body)?;
        assert_eq!(answer(&real.stdout)?, native_output);
        assert_eq!(
            native_output,
            json!({"returncode": 1, "stdout": "x\n", "stderr": "", "truncated": false, "big": [CHILD_STDOUT_BYTES, true]}),
            "{native_output}"
        );
        assert_eq!(real.children, local.children());
        assert_eq!(
            real.children[0].stdin,
            ChildInput::Inherit(b"rows\n".to_vec())
        );
        assert_eq!(real.children[1].stdin, ChildInput::None);
        Ok(())
    })
}

#[test]
fn subshell_reports_the_failing_python_components_status_and_text() -> serde_json::Result<()> {
    let component = PathBuf::from(std::env::var_os("DEKOPON_PROVIDER_COMPONENT").unwrap());
    let code = "print('x'); raise ValueError('bad')";
    let child = Harness::<PythonProvider>::get(&component)
        .call("python.eval", json!({"script":code}))
        .unwrap();
    // The testkit scripts the spawn import. Feed it the component's actual streams and status.
    let script = format!("python -c \"{code}\"");
    let parent = Harness::<PythonProvider>::get(&component)
        .child(ChildScript {
            script: script.clone(),
            status: child.status,
            stdout: child.stdout,
            stderr: child.stderr,
            ..ChildScript::default()
        })
        .call(
            "python.eval",
            program(&format!(
                "r = s.run({script:?})\nprint(json.dumps([r.returncode, r.stdout, r.stderr]))"
            )),
        )
        .unwrap();
    assert_eq!(parent.status, 0, "{}", parent.stderr);
    assert_eq!(
        answer(&parent.stdout)?,
        json!([1, "x\n", "ValueError: bad\n"])
    );
    Ok(())
}
