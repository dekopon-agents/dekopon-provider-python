//! Long lists fit the default limits, and a script that runs out of memory gets a `MemoryError`.
mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::{BrokerHostLimits, ChildScript, ComponentOutput, Harness};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::sync::{Mutex, PoisonError};

/// Invocations in one process share the host's aggregate memory budget, which these scripts fill.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn eval_with(
    script: &str,
    children: impl IntoIterator<Item = ChildScript>,
) -> TestResult<ComponentOutput> {
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let run = children.into_iter().fold(
        Harness::<PythonProvider>::get(component()?),
        |run, child| run.child(child),
    );
    Ok(run
        .call("python.eval", json!({"script": script}))
        .map_err(|error| format!("{script}: {error:?}"))?)
}

fn eval(script: &str) -> TestResult<Value> {
    let output = eval_with(script, [])?;
    assert_eq!(output.status, 0, "{script}: {}", output.stderr);
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn failure(script: &str) -> TestResult<ComponentOutput> {
    let output = eval_with(script, [])?;
    assert_eq!(output.status, 1, "{script}: {}", output.stderr);
    Ok(output)
}

#[test]
fn default_memory_is_64_mib_and_recursion_is_a_python_error() -> TestResult<()> {
    assert_eq!(
        BrokerHostLimits::default().max_memory_bytes,
        64 * 1024 * 1024
    );
    let body = failure("def f(): return f()\nf()")?;
    assert!(body.stderr.starts_with("RecursionError: "), "{body:?}");
    assert_eq!(Harness::<PythonProvider>::compiled_identities(), 1);
    Ok(())
}

#[test]
fn long_lists_finish_under_the_default_limits() -> TestResult<()> {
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
        let body = eval_with(script, [])?;
        assert_eq!(body.status, 0, "{script}: {}", body.stderr);
        assert_eq!(body.stdout, stdout.as_bytes(), "{script}");
    }
    Ok(())
}

#[test]
fn several_60_kb_child_answers_can_be_held_at_once() -> TestResult<()> {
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
            "import json, dekopon_subshell as s\nrows = []\nfor _ in range({ANSWERS}): rows += json.loads(s.run('gh pr list').stdout)\nprint(len(rows))"
        ),
        std::iter::repeat_n(child, ANSWERS),
    )?;
    assert_eq!(body.status, 0, "{}", body.stderr);
    assert_eq!(body.stdout, format!("{}\n", ANSWERS * ROWS).as_bytes());
    Ok(())
}

#[test]
fn five_4_mib_child_answers_can_be_read_in_a_row() -> TestResult<()> {
    const BYTES: usize = 4 * 1024 * 1024;
    let parse = "import json, dekopon_subshell as s\nfor _ in range(5):\n    r = s.run('fs cat big')\n    print(len(json.loads(r.stdout)[0]), r.truncated)";
    let measure = "import dekopon_subshell as s\nfor _ in range(5):\n    r = s.run('fs cat big')\n    print(len(r.stdout.encode()), r.truncated)";
    for (stdout, script, line) in [
        (
            format!("[\"{}\"]", "x".repeat(BYTES - 4)).into_bytes(),
            parse,
            "4194300 False\n",
        ),
        // The limit falls inside a character.
        (
            "é€".repeat(1024 * 1024).into_bytes(),
            measure,
            "4194302 True\n",
        ),
        // Nothing here is UTF-8, so each byte becomes three.
        (vec![0xff; BYTES], measure, "4194303 True\n"),
    ] {
        let child = ChildScript {
            script: "fs cat big".to_owned(),
            stdout,
            ..ChildScript::default()
        };
        let body = eval_with(script, std::iter::repeat_n(child, 5))?;
        assert_eq!(body.status, 0, "{}", body.stderr);
        assert_eq!(body.stdout, line.repeat(5).as_bytes());
    }
    Ok(())
}

#[test]
fn holding_too_many_4_mib_child_answers_is_a_memory_error() -> TestResult<()> {
    // Eight fit beside the interpreter. The testkit wants every child it is given to be run.
    const ANSWERS: usize = 9;
    for held in ["s.run('fs cat big')", "s.run('fs cat big').stdout"] {
        let child = ChildScript {
            script: "fs cat big".to_owned(),
            stdout: vec![b'x'; 4 * 1024 * 1024],
            ..ChildScript::default()
        };
        let body = eval_with(
            &format!(
                "import dekopon_subshell as s\nprint('before')\nheld = []\nwhile True: held.append({held})"
            ),
            std::iter::repeat_n(child, ANSWERS),
        )?;
        assert_eq!(body.status, 1, "{held}: {}", body.stderr);
        assert_eq!(body.stdout, b"before\n", "{held}");
        assert_eq!(
            body.stderr, "MemoryError: the script ran out of memory\n",
            "{held}"
        );
    }
    Ok(())
}

#[test]
fn printing_4_mib_beside_a_scripts_data_fits_or_is_a_memory_error() -> TestResult<()> {
    const LIMIT: usize = 4 * 1024 * 1024;
    // One piece, and many small ones that make the captured text grow.
    for print in [
        "print(line * 65536, end='')",
        "for _ in range(65536): print(line, end='')",
    ] {
        let body = eval_with(
            &format!("held = 'x' * 24000000\nline = 'y' * 64\n{print}"),
            [],
        )?;
        assert_eq!(body.status, 0, "{print}: {}", body.stderr);
        assert!(body.stdout == vec![b'y'; LIMIT], "{print}");
    }
    // Every script here has filled the memory before it prints, by a different amount.
    for left in [0, 1, 2, 4, 6, 8] {
        let body = failure(&format!(
            "print('before')\nline = 'y' * 1000000\nheld = []\ntry:\n    while True: held.append(bytearray(100000))\nexcept MemoryError:\n    pass\ndel held[:{left} * 10]\nwhile True:\n    print(line)\n    held.append(bytearray(100000))"
        ))?;
        assert!(body.stdout.starts_with(b"before\n"), "{left}");
        assert_eq!(
            body.stderr, "MemoryError: the script ran out of memory\n",
            "{left}"
        );
    }
    Ok(())
}

#[test]
fn running_out_of_memory_is_a_readable_python_error() -> TestResult<()> {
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
        // One native copy of something large.
        "a = [0] * 6000000\na.copy()",
        "a = [0] * 6000000\na[:]",
        "a = [0] * 6000000\na[::-1]",
        "a = (0,) * 6000000\na[1:]",
        "a = [0] * 6000000\nstr(a)",
        "a = [0] * 6000000\na.sort(key=str)",
        "a = [0] * 3000000\nwhile True: a[len(a):] = a",
        "''.join(['x' * 24000000, 'y'])",
        "b''.join([b'x' * 24000000, b'y'])",
        "a = 'x' * 24000000\na[1:]",
        "a = 'x' * 24000000\nf'{a}!'",
        "import io\na = io.StringIO()\nfor i in range(15): a.write('x' * 1000000)\nb = a.getvalue()\na.getvalue()",
        "import io\na = 'x' * 24000000\nio.StringIO(a)",
        "import io\na = b'x' * 24000000\nio.BytesIO(a)",
        "a = bytearray()\nwhile True: a.extend(b'x' * 1000000)",
        "a = bytearray()\nwhile True: a += b'x' * 1000000",
        "a = bytearray()\nwhile True: a[len(a):] = b'x' * 1000000",
        "a = bytearray()\na.resize(100000000)",
        "a = bytearray(24000000)\na.copy()",
        "a = bytearray(24000000)\nbytes(a)",
        // One native call that makes many small objects.
        "('ab ' * 1000000).split()",
        "('ab,' * 1000000).split(',')",
        "('ab,' * 1000000).rsplit(',')",
        "('éa ' * 1000000).split()",
        "('ab\\n' * 1000000).splitlines()",
        "(b'ab ' * 1000000).split()",
        "(b'ab\\n' * 1000000).splitlines()",
    ] {
        let body = failure(&format!("print('before')\n{script}"))?;
        assert_eq!(body.stdout, b"before\n", "{script}");
        assert_eq!(
            body.stderr, "MemoryError: the script ran out of memory\n",
            "{script}"
        );
    }
    Ok(())
}

#[test]
fn collecting_garbage_needs_no_memory_for_what_lists_hold() -> TestResult<()> {
    // Each script starts a collection while its lists hold over 4 million items, about 16 MiB.
    for (script, stdout) in [
        ("print(len([[0] * 8193 for _ in range(500)]))", "500\n"),
        ("print(len([[0] * 10000 for _ in range(500)]))", "500\n"),
        ("print(len([[0] * 2501 for _ in range(2501)]))", "2501\n"),
        ("print(len([(0,) * 2501 for _ in range(2501)]))", "2501\n"),
    ] {
        let body = eval_with(script, [])?;
        assert_eq!(body.status, 0, "{script}: {}", body.stderr);
        assert_eq!(body.stdout, stdout.as_bytes(), "{script}");
    }
    for slots in [4_500_000, 9_000_000] {
        let body = failure(&format!(
            "a = [0] * {slots}\nb = []\nwhile True: b.append([bytearray(300)])"
        ))?;
        assert!(
            body.stderr.starts_with("MemoryError: "),
            "{slots}: {body:?}"
        );
    }
    Ok(())
}

#[test]
fn large_globals_are_not_converted_but_yaml_still_bounds_values() -> TestResult<()> {
    for script in [
        "result = 'x' * 25000000",
        "result = ['x' * 60000] * 1000",
        "result = {'x' * 25000000: 1}",
    ] {
        let output = eval_with(&format!("{script}\nprint('ok')"), [])?;
        assert_eq!(output.status, 0, "{script}: {}", output.stderr);
        assert_eq!(output.stdout, b"ok\n");
        let error = failure(&format!("import yaml\n{script}\nyaml.safe_dump(result)"))?;
        assert_eq!(
            error.stderr,
            "YAMLError: encoded value exceeds 131072 bytes\n"
        );
    }
    Ok(())
}

#[test]
fn large_values_that_fit_can_be_changed_in_place_and_sliced() -> TestResult<()> {
    // None of these may be refused for memory it does not need.
    let body = eval(
        "a = [0] * 4000000\na[:] = a\na[0:2] = [1, 2]\nb = 'x' * 10000000\nimport json; print(json.dumps([len(a), a[:3], len(b[1:]), len(a[::2])]))",
    )?;
    assert_eq!(
        body,
        json!([4_000_000, [1, 2, 0], 9_999_999, 2_000_000]),
        "{body}"
    );
    Ok(())
}

#[test]
fn splits_slices_and_bytearrays_keep_their_elements() -> TestResult<()> {
    let body = eval(
        "a = bytearray(b'ab')\na += b'cd'\na.extend(b'ef')\na.append(103)\na.insert(0, 48)\na[1:3] = b'xyz'\na.resize(9)\nb = [1, 2, 3, 4]\nb[1:3] = [9]\nb[1:1] = b\nc = ' a b  c '\nimport json; print(json.dumps([a.decode(), bytes(a.copy())[::-2].decode(), b, b.copy()[::-1], str([1, 'x']), c.split(), c.rsplit(None, 1), c.split(' ', 2), 'é,è'.split(','), 'a\\r\\nb\\n'.splitlines(True), [x.decode() for x in b'a b\\nc'.split()], [x.decode() for x in b'a\\nb'.splitlines()], f'{1}-{c}']))",
    )?;
    assert_eq!(
        body,
        json!([
            "0xyzcdefg",
            "gecy0",
            [1, 1, 9, 4, 9, 4],
            [4, 9, 4, 9, 1, 1],
            "[1, 'x']",
            ["a", "b", "c"],
            [" a b", "c"],
            ["", "a", "b  c "],
            ["é", "è"],
            ["a\r\n", "b\n"],
            ["a", "b", "c"],
            ["a", "b"],
            "1- a b  c "
        ]),
        "{body}"
    );
    Ok(())
}

#[test]
fn a_script_can_catch_the_memory_error_but_not_outlast_it() -> TestResult<()> {
    let body = eval(
        "try:\n    bytearray(100000000)\nexcept MemoryError as error:\n    first = str(error)\na = []\ntry:\n    while True: a.append(bytearray(500))\nexcept MemoryError:\n    a = None\nimport json; print(json.dumps([first, len([str(i) for i in range(100000)])]))",
    )?;
    assert_eq!(
        body,
        json!(["the script ran out of memory", 100_000]),
        "{body}"
    );
    let body = failure(
        "a = []\nwhile True:\n    try: a.append(bytearray(50000))\n    except MemoryError: pass",
    )?;
    assert!(body.stderr.starts_with("MemoryError: "), "{body:?}");
    Ok(())
}

#[test]
fn large_exponents_that_need_no_memory_still_work() -> TestResult<()> {
    let body = eval(
        "import json; print(json.dumps([1 ** 10**18, (-1) ** (10**18 + 1), 0 ** 10**18, 2 ** 10]))",
    )?;
    assert_eq!(body, json!([1, -1, 0, 1024]), "{body}");
    Ok(())
}

#[test]
fn list_repetition_and_concatenation_keep_their_elements() -> TestResult<()> {
    let body = eval(
        "a = [1, 2]\na *= 3\nb = [1, 2]\nb *= 1\nc = [1, 2]\nc *= 0\nd = [1]\nd += (2, 3)\nd += range(2)\ne = bytearray(b'ab')\ne *= 3\nimport json; print(json.dumps([a, b, c, d, [1] + [2, 3], [1, 2] * 2, e.decode()]))",
    )?;
    assert_eq!(
        body,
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
    Ok(())
}

#[test]
fn a_small_script_claims_no_memory_it_does_not_use() -> TestResult<()> {
    // The interpreter's own memory leaves less than the 4 MiB reserve under this limit, as a busy
    // host's shared budget can. The loop hands out enough for several checks.
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let output = Harness::<PythonProvider>::get(component()?)
        .host_limits(BrokerHostLimits {
            max_memory_bytes: 23 * 1024 * 1024,
            ..BrokerHostLimits::default()
        })
        .call(
            "python.eval",
            json!({"script": "for i in range(2000): bytearray(5000)\nprint('done')"}),
        )
        .expect("the interpreter fits");
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(output.stdout, b"done\n");
    Ok(())
}

#[test]
fn garbage_cycles_are_still_collected() -> TestResult<()> {
    // 100 MB in all: it only fits if the cycles are freed along the way.
    let body = eval(
        "for i in range(10000):\n    cycle = [bytearray(10000)]\n    cycle.append(cycle)\nimport json; print(json.dumps(len(cycle)))",
    )?;
    assert_eq!(body, 2, "{body}");
    Ok(())
}
