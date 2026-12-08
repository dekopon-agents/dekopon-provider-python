//! Real-component, authorized invocation and pure CLI proposal witnesses.
use dekopon_broker_host::BrokerHostError;
use dekopon_provider_sdk::{CommandRunOutcome, provider};
use dekopon_provider_sdk_testkit::HarnessError;
use dekopon_provider_sdk_testkit::{Harness, Native, conformance};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::path::PathBuf;

fn component() -> PathBuf {
    std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at freshly built component")
        .into()
}
fn answer(output: &[u8]) -> Value {
    serde_json::from_slice(output).expect("bounded JSON on stdout")
}

#[test]
fn manifest_and_component_conform_to_typed_stdio() -> Result<(), Box<dyn std::error::Error>> {
    conformance::<PythonProvider>(component())?;
    let manifest = provider::manifest::<PythonProvider>()?;
    assert_eq!(manifest.id.as_str(), "python");
    assert_eq!(manifest.command_words, ["python"]);
    assert_eq!(manifest.capabilities.len(), 2);
    let read = &manifest.capabilities[0];
    let write = &manifest.capabilities[1];
    assert_eq!(read.id.as_str(), "python.eval");
    assert_eq!(write.id.as_str(), "python.sqlite-eval");
    assert_eq!(read.effect, dekopon_provider_sdk::EffectKind::ReadOnly);
    assert_eq!(write.effect, dekopon_provider_sdk::EffectKind::LocalWrite);
    assert_eq!(write.input_schema["additionalProperties"], false);
    Ok(())
}

#[test]
fn broker_component_and_native_keep_sandbox_and_script_streams() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let path = component();
            let source = b"print('hello')\nresult = 40 + 2\n";
            let input = json!({"script":"", "stdin_script":true});
            let real = Harness::<PythonProvider>::get(&path)
                .stdin(source.to_vec())
                .call("python.eval", input.clone())
                .expect("component invocation");
            assert_eq!(real.status, 0, "{}", real.stderr);
            let native = Native::<PythonProvider>::new().stdin(source.to_vec());
            let local = native.call("python.eval", &input.to_string());
            assert_eq!(local.status, 0, "{}", local.stderr);
            assert_eq!(answer(&real.stdout), answer(&local.stdout));
            assert_eq!(answer(&real.stdout)["result"], 42);
            assert_eq!(answer(&real.stdout)["stdout"], "hello\n");

            // -c is an inline proposal: piped stdin is program data, not replacement source.
            let CommandRunOutcome::Proposed {
                input: code,
                capability,
                ..
            } = provider::command::<PythonProvider>(&["-c".into(), "result = 7".into()], true)
            else {
                panic!("-c must propose")
            };
            assert_eq!(capability.as_str(), "python.eval");
            assert_eq!(code, json!({"script":"result = 7"}));
            let code_result = Harness::<PythonProvider>::get(&path)
                .stdin(b"raise RuntimeError('ignored')".to_vec())
                .call("python.eval", code)
                .expect("-c invocation");
            assert_eq!(answer(&code_result.stdout)["result"], 7);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn input_bound_and_invalid_input_are_rejected_before_vm_or_http() {
    let component = component();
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
}

#[test]
fn sql_grant_cannot_expand_old_eval_and_ungranted_storage_fails_closed() {
    let path = component();
    let old = Harness::<PythonProvider>::get(&path)
        .call("python.eval", json!({"script":"import sqlite3"}))
        .expect("old capability");
    assert_eq!(old.status, 0, "{}", old.stderr);
    assert_eq!(answer(&old.stdout)["error"]["type"], "ImportError");
    // The published testkit supplies no durable-files grant. A real component
    // must be rejected by its host rather than silently executing the script.
    assert!(matches!(
        Harness::<PythonProvider>::get(&path)
            .call("python.sqlite-eval", json!({"script":"import sqlite3"})),
        Err(HarnessError::Invocation(failure))
            if matches!(*failure.error, BrokerHostError::StorageCallRejected { reason: "disabled", .. })
    ));
    for input in [
        json!({"script":"", "filename":"main.db"}),
        json!({"script":null}),
        json!({"script":"", "unknown":1}),
        json!({"script":"result=1", "stdin_script":true}),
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
}

#[test]
fn bad_piped_sql_is_refused_before_disabled_storage_import() {
    let path = component();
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
}

#[test]
fn sandbox_remains_fresh_and_denies_effectful_builtins() {
    let path = component();
    for code in [
        "result = 'state' in globals()",
        "result = all(name not in __builtins__.__dict__ for name in ['open','input','eval','exec','compile'])",
        "import os",
    ] {
        let result = Harness::<PythonProvider>::get(&path)
            .call("python.eval", json!({"script":code}))
            .expect("component");
        assert_eq!(result.status, 0, "{}", result.stderr);
        let body = answer(&result.stdout);
        if code.contains("import os") {
            assert_eq!(body["ok"], false);
        } else if code.contains("state") {
            assert_eq!(body["result"], false);
        } else {
            assert_eq!(body["result"], true);
        }
    }
}

#[test]
fn repeated_evaluations_on_one_thread_close_guest_introspection_without_poisoning_next_vm() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let first = Native::<PythonProvider>::new()
                .call("python.eval", &json!({"script": "result = 41"}).to_string());
            assert_eq!(first.status, 0, "{}", first.stderr);
            assert_eq!(answer(&first.stdout)["result"], 41);
            let attack = Native::<PythonProvider>::new().call(
                "python.eval",
                &json!({"script": "object.__subclasses__()"}).to_string(),
            );
            assert_eq!(attack.status, 0, "{}", attack.stderr);
            assert_eq!(answer(&attack.stdout)["ok"], false);
            assert_eq!(answer(&attack.stdout)["error"]["type"], "AttributeError");
            let healthy = Native::<PythonProvider>::new().call(
                "python.eval",
                &json!({"script": "import json\nresult = json.loads('[42]')"}).to_string(),
            );
            assert_eq!(healthy.status, 0, "{}", healthy.stderr);
            assert_eq!(answer(&healthy.stdout)["result"], json!([42]));
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn dict_insertion_order_survives_the_result_and_yaml_boundaries() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let path = component();
            let run = |script: &str| {
                let out = Harness::<PythonProvider>::get(&path)
                    .call("python.eval", json!({ "script": script }))
                    .expect("component invocation");
                assert_eq!(out.status, 0, "{}", out.stderr);
                out.stdout
            };
            let stdout = run("result = {'b': 1, 'a': {'z': 0, 'y': 1}}");
            let text = std::str::from_utf8(&stdout).expect("utf-8 stdout");
            assert!(
                text.starts_with(r#"{"ok":true,"stdout":"","stdoutTruncated":false,"result":"#),
                "{text}"
            );
            assert!(text.contains(r#""result":{"b":1,"a":{"z":0,"y":1}}"#), "{text}");
            let stdout = run(
                "import yaml\nresult = [list(yaml.safe_load('b: 1\\na: 2')), yaml.safe_dump({'b': 1, 'a': 2}) == yaml.safe_dump({'a': 2, 'b': 1})]",
            );
            assert_eq!(answer(&stdout)["result"], json!([["b", "a"], true]));
        })
        .unwrap()
        .join()
        .unwrap();
}
