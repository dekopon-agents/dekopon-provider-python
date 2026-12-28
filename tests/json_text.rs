//! `json` in the built component refuses what isn't JSON with an error a script can catch, and
//! writes only JSON. The expected values are CPython 3.15's.
mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::Harness;
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};

fn printed(script: &str) -> TestResult<String> {
    let output = Harness::<PythonProvider>::get(component()?)
        .call("python.eval", json!({"script": script}))
        .map_err(|error| format!("{script}: {error:?}"))?;
    assert_eq!(output.status, 0, "{script}: {}", output.stderr);
    Ok(String::from_utf8(output.stdout)?)
}

fn eval(script: &str) -> TestResult<Value> {
    Ok(serde_json::from_str(&printed(script)?)?)
}

#[test]
fn a_broken_number_is_an_error_a_script_can_catch() -> TestResult<()> {
    for (text, error) in [
        ("-", "Expecting value: line 1 column 1 (char 0)"),
        ("--help", "Expecting value: line 1 column 1 (char 0)"),
        ("1e", "Extra data: line 1 column 2 (char 1)"),
        ("1E+", "Extra data: line 1 column 2 (char 1)"),
        ("1.", "Extra data: line 1 column 2 (char 1)"),
        ("1.e5", "Extra data: line 1 column 2 (char 1)"),
        ("1.5e", "Extra data: line 1 column 4 (char 3)"),
        ("1-2", "Extra data: line 1 column 2 (char 1)"),
        ("01", "Extra data: line 1 column 2 (char 1)"),
        ("-01", "Extra data: line 1 column 3 (char 2)"),
        ("2026-12-24T00:23", "Extra data: line 1 column 5 (char 4)"),
        ("192.0.2.1", "Extra data: line 1 column 6 (char 5)"),
        ("[-]", "Expecting value: line 1 column 2 (char 1)"),
        ("[1-2]", "Expecting ',' delimiter: line 1 column 3 (char 2)"),
        ("[1e", "Expecting ',' delimiter: line 1 column 3 (char 2)"),
        (
            "{\"é\": 1E+}",
            "Expecting ',' delimiter: line 1 column 8 (char 7)",
        ),
    ] {
        let script = format!(
            "import json\nprint('before')\ntry:\n    print(json.loads({text:?}))\nexcept json.JSONDecodeError as e:\n    print(e)"
        );
        assert_eq!(printed(&script)?, format!("before\n{error}\n"), "{text}");
    }
    Ok(())
}

#[test]
fn numbers_read_as_before() -> TestResult<()> {
    let output = eval(
        r#"import json
texts = ['0', '-0', '-0.0', '1.5e-3', '1E+2', '1e5', '-12.50', '1234567890123456789012345678901234567890', '-Infinity']
print(json.dumps([[repr(json.loads(t)), repr(json.loads('[%s ]' % t)[0])] for t in texts]))"#,
    )?;
    let expected = [
        "0",
        "0",
        "-0.0",
        "0.0015",
        "100.0",
        "100000.0",
        "-12.5",
        "1234567890123456789012345678901234567890",
        "-inf",
    ]
    .map(|number| [number, number]);
    assert_eq!(output, json!(expected));
    Ok(())
}

#[test]
fn number_hooks_get_the_text_of_the_number_alone() -> TestResult<()> {
    let output = eval(
        r#"import json
seen = []
def hook(kind):
    return lambda text: seen.append([kind, text])
def loads(text):
    try:
        json.loads(text, parse_int=hook('int'), parse_float=hook('float'))
    except json.JSONDecodeError:
        pass
for text in ['[-0, 1.50, 1E+2]', '1e', '1.5e+', '1-2']:
    loads(text)
print(json.dumps(seen))"#,
    )?;
    assert_eq!(
        output,
        json!([
            ["int", "-0"],
            ["float", "1.50"],
            ["float", "1E+2"],
            ["int", "1"],
            ["float", "1.5"],
            ["int", "1"]
        ])
    );
    Ok(())
}

#[test]
fn every_control_character_survives_a_round_trip() -> TestResult<()> {
    let output = eval(
        r#"import json
bad = [[i, ascii_only] for i in range(32) for ascii_only in (True, False)
       if json.loads(json.dumps(chr(i), ensure_ascii=ascii_only)) != chr(i)]
print(json.dumps([bad, json.dumps('\x0b\x1b[31m'), json.dumps({'\x1b': 1})]))"#,
    )?;
    assert_eq!(
        output,
        json!([[], r#""\u000b\u001b[31m""#, r#"{"\u001b": 1}"#])
    );
    Ok(())
}
