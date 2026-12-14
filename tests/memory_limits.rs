//! Long lists fit the default limits, and a script that runs out of memory gets a `MemoryError`.
use dekopon_provider_sdk_testkit::{BrokerHostLimits, ChildScript, Harness};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

/// Invocations in one process share the host's aggregate memory budget, which these scripts fill.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn component() -> PathBuf {
    std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("fresh component")
        .into()
}

fn eval_with(script: &str, children: impl IntoIterator<Item = ChildScript>) -> Value {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let run = children
        .into_iter()
        .fold(Harness::<PythonProvider>::get(component()), |run, child| {
            run.child(child)
        });
    let output = run
        .call("python.eval", json!({"script": script}))
        .unwrap_or_else(|error| panic!("{script}: {error:?}"));
    assert_eq!(output.status, 0, "{script}: {}", output.stderr);
    serde_json::from_slice(&output.stdout).expect("bounded envelope")
}

fn eval(script: &str) -> Value {
    eval_with(script, [])
}

#[test]
fn default_memory_is_64_mib_and_recursion_is_a_python_error() {
    assert_eq!(
        BrokerHostLimits::default().max_memory_bytes,
        64 * 1024 * 1024
    );
    let body = eval("def f(): return f()\nf()");
    assert_eq!(body["error"]["type"], "RecursionError", "{body}");
    assert_eq!(Harness::<PythonProvider>::compiled_identities(), 1);
}

#[test]
fn long_lists_finish_under_the_default_limits() {
    for (script, stdout) in [
        ("print(len([str(i) for i in range(20000)]))", "20000\n"),
        (
            "import json; print(len(json.dumps(list(range(20000)))))",
            "128890\n",
        ),
        ("print(len([str(i) for i in range(100000)]))", "100000\n"),
        (
            "import json; print(len(json.dumps(list(range(100000)))))",
            "688890\n",
        ),
        // One object held by more references than 15 bits can count.
        ("print(len([None] * 100000))", "100000\n"),
    ] {
        let body = eval(script);
        assert_eq!(body["ok"], true, "{script}: {body}");
        assert_eq!(body["stdout"], stdout, "{script}");
    }
}

#[test]
fn several_60_kb_child_answers_can_be_held_at_once() {
    const ANSWERS: usize = 8;
    const ROWS: usize = 1_000;
    let rows: Vec<Value> = (0..ROWS)
        .map(|n| json!({"number": n, "title": format!("row {n}"), "state": "open", "head": format!("sha{n}")}))
        .collect();
    let mut stdout = serde_json::to_vec(&rows).unwrap();
    assert!((50_000..65_000).contains(&stdout.len()), "{}", stdout.len());
    stdout.push(b'\n');
    let child = ChildScript {
        script: "gh pr list".to_owned(),
        stdout,
        ..ChildScript::default()
    };
    let body = eval_with(
        &format!(
            "import json, dekopon_subshell as s\nrows = []\nfor _ in range({ANSWERS}): rows += json.loads(s.run('gh pr list').stdout)\nresult = len(rows)"
        ),
        std::iter::repeat_n(child, ANSWERS),
    );
    assert_eq!(body["result"], ANSWERS * ROWS, "{body}");
}

#[test]
fn running_out_of_memory_is_a_readable_python_error() {
    for script in [
        // One request larger than the memory.
        "bytearray(100000000)",
        "'x' * 100000000",
        "[0] * 100000000",
        "a = [1]\na *= 100000000",
        "1 << 1000000000",
        "10 ** 1000000000",
        "import io\ns = io.StringIO()\ns.seek(100000000)\ns.write('x')",
        // Growth, one bytecode or one native step at a time.
        "a = []\nwhile True: a.append(bytearray(500))",
        "[bytearray(500) for i in range(10000000)]",
        "list(range(100000000))",
        "a = [0] * 1000000\nwhile True: a += a",
        "a = [0] * 1000000\nwhile True: a.extend(a)",
        "a = [0] * 1000000\nwhile True: a = a + a",
        "a = [0] * 1000000\nwhile True: a *= 2",
        "a = [0]\na += range(100000000)",
        // Lists large enough that copying one to free it, or to collect garbage, does not fit.
        "a = [0] * 4500000\nwhile True: a += a",
        "a = [0] * 2100000\nb = []\nwhile True: b.append(list(a))",
        "a = [0] * 2500000\nb = []\nwhile True: b.append([bytearray(300)])",
        "d = {}\ni = 0\nwhile True:\n    d[i] = i\n    i += 1",
        "dict.fromkeys(range(100000000))",
        "{i for i in range(100000000)}",
        "a = 'x'\nwhile True: a += a",
        "def f():\n    a = 'x' * 1000000\n    while True: a += 'y' * 1000000\nf()",
        "a = b'x'\nwhile True: a += a",
        "','.join(['x' * 1000000] * 100)",
        "b','.join([b'x' * 1000000] * 100)",
        "import io\ns = io.BytesIO()\nwhile True: s.write(b'x' * 100000)",
        "import json\njson.loads('[' + ','.join(['{\"a\":[1,2,3]}'] * 200000) + ']')",
    ] {
        let body = eval(&format!("print('before')\n{script}"));
        assert_eq!(body["ok"], false, "{script}: {body}");
        assert_eq!(body["stdout"], "before\n", "{script}");
        assert_eq!(
            body["error"],
            json!({"kind": "runtime", "type": "MemoryError", "message": "the script ran out of memory"}),
            "{script}"
        );
    }
}

#[test]
fn a_script_can_catch_the_memory_error_but_not_outlast_it() {
    let body = eval(
        "try:\n    bytearray(100000000)\nexcept MemoryError as error:\n    first = str(error)\na = []\ntry:\n    while True: a.append(bytearray(500))\nexcept MemoryError:\n    a = None\nresult = [first, len([str(i) for i in range(100000)])]",
    );
    assert_eq!(
        body["result"],
        json!(["the script ran out of memory", 100_000]),
        "{body}"
    );
    let body = eval(
        "a = []\nwhile True:\n    try: a.append(bytearray(50000))\n    except MemoryError: pass",
    );
    assert_eq!(body["error"]["type"], "MemoryError", "{body}");
}

#[test]
fn large_exponents_that_need_no_memory_still_work() {
    let body = eval("result = [1 ** 10**18, (-1) ** (10**18 + 1), 0 ** 10**18, 2 ** 10]");
    assert_eq!(body["result"], json!([1, -1, 0, 1024]), "{body}");
}

#[test]
fn list_repetition_and_concatenation_keep_their_elements() {
    let body = eval(
        "a = [1, 2]\na *= 3\nb = [1, 2]\nb *= 1\nc = [1, 2]\nc *= 0\nd = [1]\nd += (2, 3)\nd += range(2)\ne = bytearray(b'ab')\ne *= 3\nresult = [a, b, c, d, [1] + [2, 3], [1, 2] * 2, e.decode()]",
    );
    assert_eq!(
        body["result"],
        json!([
            [1, 2, 1, 2, 1, 2],
            [1, 2],
            [],
            [1, 2, 3, 0, 1],
            [1, 2, 3],
            [1, 2, 1, 2],
            "ababab"
        ]),
        "{body}"
    );
}

#[test]
fn a_small_script_claims_no_memory_it_does_not_use() {
    // The interpreter's own memory leaves less than the 4 MiB reserve under this limit, as a busy
    // host's shared budget can. The loop hands out enough for several checks.
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let output = Harness::<PythonProvider>::get(component())
        .host_limits(BrokerHostLimits {
            max_memory_bytes: 23 * 1024 * 1024,
            ..BrokerHostLimits::default()
        })
        .call(
            "python.eval",
            json!({"script": "for i in range(2000): bytearray(5000)\nresult = 'done'"}),
        )
        .expect("the interpreter fits");
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["result"], "done", "{body}");
}

#[test]
fn garbage_cycles_are_still_collected() {
    // 100 MB in all: it only fits if the cycles are freed along the way.
    let body = eval(
        "for i in range(10000):\n    cycle = [bytearray(10000)]\n    cycle.append(cycle)\nresult = len(cycle)",
    );
    assert_eq!(body["result"], 2, "{body}");
}
