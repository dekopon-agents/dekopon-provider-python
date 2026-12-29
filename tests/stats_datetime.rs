//! Behaviour and public inventory observed through the built component, never Native read counts.
mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::Harness;
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

fn eval(capability: &str, script: &str) -> TestResult<Value> {
    eval_at(capability, script, 1_700_000_000)
}

fn eval_at(capability: &str, script: &str, seconds: u64) -> TestResult<Value> {
    let output = Harness::<PythonProvider>::get(component()?)
        .clock(UNIX_EPOCH + Duration::from_secs(seconds))
        .call(capability, json!({"script": script}))?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn each_call_gets_fresh_randomness_and_its_own_clock() -> TestResult<()> {
    let script = "import json, random, secrets, time\nprint(json.dumps([random.random(), secrets.token_hex(), time.time()]))";
    let first = eval_at("python.eval", script, 1_700_000_000)?;
    let second = eval_at("python.eval", script, 1_700_000_001)?;
    assert_ne!(first[0], second[0]);
    assert_ne!(first[1], second[1]);
    assert_eq!(first[2], 1_700_000_000.0);
    assert_eq!(second[2], 1_700_000_001.0);
    Ok(())
}

#[test]
fn failed_entropy_import_stops_the_script() -> wasmtime::Result<()> {
    use wasmtime::{
        Engine, Store,
        component::{Component, Linker, Resource, ResourceType},
    };

    // The testkit has no entropy override. Supply just the streams a silent script needs.
    let engine = Engine::default();
    let component = Component::from_file(&engine, component().unwrap())?;
    let mut linker = Linker::new(&engine);
    let mut streams = linker.instance("dekopon:stdio/streams@0.1.0")?;
    streams.resource("writer", ResourceType::host::<()>(), |_, _| Ok(()))?;
    streams.func_wrap("stdout", |_, ()| Ok((Resource::<()>::new_own(0),)))?;
    streams.func_wrap("write-stderr", |_, (text,): (String,)| {
        assert!(text.is_empty(), "{text}");
        Ok(())
    })?;
    linker.instance("dekopon:random/source@0.1.0")?.func_wrap(
        "get-random-bytes",
        |_, (_length,): (u32,)| -> wasmtime::Result<(Vec<u8>,)> {
            Err(wasmtime::Error::msg("OS entropy unavailable"))
        },
    )?;
    linker.define_unknown_imports_as_traps(&component)?;
    let run = |script: &str| -> wasmtime::Result<_> {
        let mut store = Store::new(&engine, ());
        let instance = linker.instantiate(&mut store, &component)?;
        let invoke =
            instance.get_typed_func::<(&str, &str), (Result<(), u8>,)>(&mut store, "invoke")?;
        let input = json!({"script": script}).to_string();
        invoke.call(&mut store, ("python.eval", &input))
    };
    assert_eq!(run("import random, secrets")?, (Ok(()),));
    for script in [
        "import random; random.random()",
        "import secrets; secrets.token_hex()",
    ] {
        let cause = run(script).unwrap_err();
        assert_eq!(cause.root_cause().to_string(), "OS entropy unavailable");
    }
    Ok(())
}

#[test]
fn component_random_secrets_datetime_and_statistics_work_in_eval() -> TestResult<()> {
    let capability = "python.eval";
    let random = "import random\nimport json; print(json.dumps(str(random.getrandbits(64))))";
    assert_ne!(eval(capability, random)?, eval(capability, random)?);
    let secrets = "import secrets\nimport json; print(json.dumps(secrets.token_bytes(16).hex()))";
    assert_ne!(eval(capability, secrets)?, eval(capability, secrets)?);
    let seeded = "import random\nrandom.seed(7)\nimport json; print(json.dumps([str(random.getrandbits(64)), random.random()]))";
    assert_eq!(eval(capability, seeded)?, eval(capability, seeded)?);
    let result = eval(
        capability,
        "import datetime as d, statistics as s\nn=d.datetime.now(d.UTC)\nimport json; print(json.dumps([n.timestamp(), str(d.date.today()), s.mean([1,2,3,4]), s.median([4,1,3,2])]))",
    )?;
    assert!(
        (result[0].as_f64().unwrap() - 1_700_000_000.0).abs() < 1.0,
        "{result}"
    );
    assert_eq!(result[1], "2023-11-14");
    assert_eq!(result[2], 2.5);
    assert_eq!(result[3], 2.5);
    Ok(())
}

#[test]
fn component_public_module_inventory_matches_fixture() -> TestResult<()> {
    let names = eval(
        "python.eval",
        r#"
import random, secrets, datetime, statistics, time
import json
names = {}
for module in [random, secrets, datetime, statistics, time]:
    names[module.__name__] = [name for name in dir(module) if not name.startswith('_')]
print(json.dumps(names))
"#,
    )?;
    let mut added_time_names = serde_json::Map::new();
    for name in names["time"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        let access = match name {
            "time" | "monotonic" => continue, // Existing facade, not additions.
            "gmtime" | "localtime" => "clock read only when seconds is omitted or None",
            "strftime" => "clock read only when tuple is omitted or None",
            "struct_time" => "no clock read",
            other => panic!("classify added time name {other}"),
        };
        added_time_names.insert(name.into(), json!(access));
    }
    let inventory = json!({"public_names": names, "added_time_names": added_time_names});
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stats-datetime-inventory.json");
    if std::env::var_os("UPDATE_PYTHON_INVENTORY").is_some() {
        std::fs::write(
            &fixture,
            format!("{}\n", serde_json::to_string_pretty(&inventory).unwrap()),
        )
        .unwrap();
    }
    let expected: Value =
        serde_json::from_slice(&std::fs::read(fixture).expect("test-generated inventory")).unwrap();
    assert_eq!(
        inventory, expected,
        "regenerate with UPDATE_PYTHON_INVENTORY=1 against the built component"
    );
    Ok(())
}

#[test]
fn component_survives_oversized_entropy_requests_and_keeps_drawing() -> TestResult<()> {
    let result = eval(
        "python.eval",
        r#"import random, secrets
errors = []
for draw in [lambda: secrets.token_bytes(10**9), lambda: random._urandom(2**31-1),
             lambda: random.getrandbits(2**31-1), lambda: secrets.token_bytes(2**63-1)]:
    try:
        draw()
        errors.append(None)
    except (ValueError, OverflowError) as error:
        errors.append(type(error).__name__)
import json
print(json.dumps([errors, len(secrets.token_bytes(1048576)), len(secrets.token_bytes(16)),
          random.getrandbits(8388608) >= 0]))
"#,
    )?;
    assert_eq!(
        result,
        json!([
            // 2**63-1 already overflows the 32-bit Wasm isize argument.
            ["ValueError", "ValueError", "ValueError", "OverflowError"],
            1_048_576,
            16,
            true
        ])
    );
    Ok(())
}

#[test]
fn component_sequence_and_mapping_checks_work_for_scripts() -> TestResult<()> {
    let result = eval(
        "python.eval",
        "import random, statistics, collections\nimport json; print(json.dumps([random.sample([1,2,3], 1)[0] in (1,2,3), statistics.mode([1,1,2]), dict(collections.Counter('aab'))]))",
    )?;
    assert_eq!(result, json!([true, 1, {"a": 2, "b": 1}]));
    Ok(())
}

#[test]
fn component_restores_random_state_and_rejects_malformed_vectors() -> TestResult<()> {
    let result = eval(
        "python.eval",
        r#"
import json, random
random.seed(7)
version, words, gaussian = random.getstate()
first = random.random()
random.setstate((version, words, gaussian))
errors = []
for state in [(), words[:-1] + (625,)]:
    try:
        random.setstate((version, state, gaussian))
    except ValueError as error:
        errors.append(str(error))
print(json.dumps([first == random.random(), errors]))
"#,
    )?;
    assert_eq!(
        result,
        json!([true, ["state vector is the wrong size", "invalid state"]])
    );
    Ok(())
}
