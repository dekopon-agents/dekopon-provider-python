mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::{Harness, Native, conformance};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::time::{Duration, UNIX_EPOCH};

fn run(script: &str) -> TestResult<dekopon_provider_sdk_testkit::ComponentOutput> {
    Ok(Harness::<PythonProvider>::get(component()?)
        .call("python.eval", json!({"script":script}))?)
}

fn failure(script: &str) -> TestResult<String> {
    let output = run(script)?;
    assert_eq!(output.status, 1, "{script}: {}", output.stderr);
    Ok(output.stderr)
}

fn eval(script: &str) -> TestResult<Value> {
    let output = run(script)?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(feature = "tables")]
#[test]
fn broker_runs_combined_python_sql_numeric_and_denials() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
    let joined = eval(
        r#"
import dekopon_tables as t
import json; print(json.dumps(t.query('SELECT p.grp, SUM(s.score) AS total, ROW_NUMBER() OVER (ORDER BY SUM(s.score) DESC) AS rank FROM people p JOIN scores s ON p.id = s.id GROUP BY p.grp ORDER BY total DESC', {'people':[{'id':1,'grp':'a'},{'id':2,'grp':'a'},{'id':3,'grp':'b'}], 'scores':[{'id':1,'score':10},{'id':2,'score':20},{'id':3,'score':30}]})))
"#,
    ).unwrap();

    assert_eq!(joined["columns"], json!(["grp", "total", "rank"]));
    assert_eq!(joined["rows"].as_array().unwrap().len(), 2);
    let empty = eval(
        "import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT id FROM t WHERE id < 0', {'t':[{'id':1}]})))",
    ).unwrap();
    assert_eq!(empty, json!({"columns":["id"],"rows":[]}));
    let clock = eval(
        "import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT CURRENT_TIMESTAMP AS ts, now() AS n, uuid() AS id FROM t', {'t':[{'id':1},{'id':2},{'id':3}]})))",
    ).unwrap();

    let rows = clock["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|row| row[0] == rows[0][0]
            && row[1] == rows[0][0]
            && row[2]
                .as_str()
                .is_some_and(|id| id.len() == 36 && id.as_bytes()[14] == b'4')),
        "{clock}"
    );
    let numeric = eval(
        r#"
import dekopon_numeric as n
import json; print(json.dumps({'sum':n.vector_add([1.,2.],[3.,4.]), 'dot':n.dot((1.,2.),(3.,4.)), 'product':n.matrix_multiply([[1.,2.],[3.,4.]],[[1.,0.],[0.,1.]]), 'means':n.column_means([[1.,2.],[3.,4.]]), 'cdf':n.normal_cdf(0.,0.,1.), 'prediction':n.linear_regression([[1.,1.],[2.,1.],[3.,1.],[4.,1.]],[3.,5.,7.,9.]), 'labels':n.kmeans([[0.,0.],[0.,1.],[10.,10.],[10.,11.]],2,42)}))
"#,
    ).unwrap();

    assert_eq!(numeric["dot"], 11.0);
    assert_eq!(numeric["cdf"], 0.5);
    assert_eq!(
        numeric["labels"][0],
        numeric["labels"][1]
    );
    for script in [
        "import os",
        "import sys\nsys.modules",
        "import hashlib",
        "import socket",
        "import json.decoder",
        "import dekopon_tables as t\nt.query('SELECT * FROM t; DROP TABLE t', {'t':[{'id':1}]})",
        "import dekopon_tables as t\nt.query('SELECT * FROM t', {'t':[{'id':1},{'id':'bad'}]})",
        "import dekopon_tables as t\nt.query('SELECT * FROM t', {'t':[{'id':1}]*257})",
        "import dekopon_numeric as n\nn.dot([1.],[1.,2.])",
        "import dekopon_numeric as n\nn.matrix_multiply([[1.,2.]],[[3.]])",
        "import dekopon_numeric as n\nn.normal_cdf(0.,0.,0.)",
        "import dekopon_numeric as n\nn.column_means([[1.],[1.,2.]])",
        "import dekopon_numeric as n\nn.kmeans([[1.],[1.]],2,42)",
        "import dekopon_numeric as n\nn.vector_add([1.]*4097,[1.]*4097)",
        "import dekopon_numeric as n\nn.vector_add([1e309],[1.])",
        "import dekopon_numeric as n\nn.normal_cdf(True,0.,1.)",
    ] {
        let denial = failure(script).unwrap();
        assert!(!denial.is_empty(), "{script}");
    }
    for script in [
        r#"import dekopon_tables as t
t.query("COPY t TO '/tmp/x'", {'t':[{'id':1}]})"#,
        r#"import dekopon_tables as t
t.query("SELECT * FROM read_csv('/tmp/x')", {'t':[{'id':1}]})"#,
    ] {
        let denial = failure(script).unwrap();
        assert!(!denial.is_empty(), "{script}");
        assert!(denial.starts_with("ValueError: "), "{script}: {denial}");
    }
    let command = Native::<PythonProvider>::new()
        .call("python.eval", &json!({"script":"pass"}).to_string());
    assert_eq!(command.status, 0, "{}", command.stderr);
        })
        .expect("combined test thread")
        .join()
        .expect("combined test invocation");
}

#[test]
fn default_component_has_numeric_time_and_denies_tables_and_escape() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
    let instant = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let output = Harness::<PythonProvider>::get(component().unwrap())
        .clock(instant)
        .call("python.eval", json!({"script":"import time, dekopon_numeric as n\nimport json; print(json.dumps([time.time(), time.monotonic(), n.dot([2.,3.],[4.,5.])]))"}))
        .expect("controlled component invocation");
    assert_eq!(output.status, 0, "{}", output.stderr);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(result[0], 1_700_000_000.0);
    assert!(
        result[1]
            .as_f64()
            .is_some_and(|v| (0.0..60.0).contains(&v)),
        "{result}"
    );
    assert_eq!(result[2], 23.0);
    // The real-component host measures elapsed invocation time; the published native
    // fixture supplies an exact nonzero monotonic value that a constant-zero facade fails.
    let native = Native::<PythonProvider>::new()
        .clock(instant)
        .monotonic(12_500_000_000)
        .call(
            "python.eval",
            &json!({"script":"import time\nimport json; print(json.dumps([time.time(), time.monotonic()]))"}).to_string(),
        );
    assert_eq!(native.status, 0, "{}", native.stderr);
    let native_result: Value = serde_json::from_slice(&native.stdout).unwrap();
    assert_eq!(native_result[0], result[0]);
    assert_eq!(native_result[1], 12.5);

    #[cfg(not(feature = "tables"))]
    {
        let denied = failure("import dekopon_tables").unwrap();
        assert_eq!(denied, "ImportError: import of 'dekopon_tables' is not permitted\n");
    }
    #[cfg(feature = "tables")]
    assert_eq!(
        eval("import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT id FROM t', {'t':[{'id':7}]})))").unwrap()
            ["rows"],
        json!([[7]])
    );

        })
        .expect("component test thread")
        .join()
        .expect("component test invocation");
}

#[test]
fn bounded_stdlib_computes_in_built_component() {
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let script = r#"
import math, collections, itertools, functools, decimal, fractions, csv, io, base64
stream = io.StringIO('a,b\n1,2\n')
import json
print(json.dumps([math.sqrt(4), collections.deque([1,2]).pop(),
          list(itertools.islice(itertools.count(), 3)),
          functools.reduce(lambda a,b: a+b, [1,2,3]),
          str(decimal.Decimal('0.1') + decimal.Decimal('0.2')),
          str(fractions.Fraction(1, 3) + fractions.Fraction(1, 6)),
          list(csv.reader(stream)), io.BytesIO(b'xy').getvalue().decode(),
          base64.b64decode(base64.b64encode(b'xy')).decode()]))
"#;
            let expected = json!([
                2.0,
                2,
                [0, 1, 2],
                6,
                "0.3",
                "1/2",
                [["a", "b"], ["1", "2"]],
                "xy",
                "xy"
            ]);
            let built = eval(script).unwrap();
            assert_eq!(built, expected, "{built}");
            let decimal_tuple = eval("import decimal\nt=decimal.Decimal('1.5').as_tuple()\nimport json; print(json.dumps([t.sign, list(t.digits), t.exponent]))").unwrap();
            assert_eq!(decimal_tuple, json!([0, [1, 5], -1]), "{decimal_tuple}");
            let re = eval("import re\nimport json; print(json.dumps([re.split(',', 'a,b,c', 1), re.findall(r'[[\\]]', 'x[y]z')]))").unwrap();
            assert_eq!(re, json!([["a", "b,c"], ["[", "]"]]), "{re}");
            for (script, kind, message) in [
                (
                    "from collections import namedtuple",
                    "ImportError",
                    "cannot import name 'namedtuple' from 'collections'",
                ),
                (
                    "import collections\ncollections.namedtuple",
                    "AttributeError",
                    "module 'collections' has no attribute 'namedtuple'",
                ),
                (
                    "().__class__.__base__.__subclasses__()",
                    "AttributeError",
                    "type object 'object' has no attribute '__subclasses__'",
                ),
                (
                    "type.__subclasses__",
                    "AttributeError",
                    "type object 'type' has no attribute '__subclasses__'",
                ),
                (
                    "import io\nio.open('x')",
                    "AttributeError",
                    "module '_io' has no attribute 'open'",
                ),
                (
                    "import io\nio.open_code('x')",
                    "AttributeError",
                    "module '_io' has no attribute 'open_code'",
                ),
                (
                    "import io\nio.FileIO('x')",
                    "AttributeError",
                    "module '_io' has no attribute 'FileIO'",
                ),
                ("open('x')", "NameError", "name 'open' is not defined"),
            ] {
                let output = failure(script).unwrap();
                assert_eq!(output, format!("{kind}: {message}\n"), "{script}");
            }
            for name in [
                "hashlib", "hmac", "ssl", "os", "socket", "subprocess", "ctypes",
                "pathlib", "threading", "tkinter", "webbrowser", "_dekopon_policy",
                "sys.modules", "warnings", "json.decoder", "re._parser",
            ] {
                assert_eq!(
                    failure(&format!("import {name}")).unwrap(),
                    format!("ImportError: import of '{name}' is not permitted\n"),
                );
            }
            for name in ["input", "breakpoint", "eval", "exec", "compile"] {
                assert_eq!(
                    failure(&format!("{name}()")).unwrap(),
                    format!("NameError: name '{name}' is not defined\n"),
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn component_has_exact_toolkit_authority() -> TestResult<()> {
    conformance::<PythonProvider>(component()?)
        .expect("typed declaration matches decoded imports and manifest");
    Ok(())
}

fn cpython(script: &str) -> TestResult<Value> {
    let output = std::process::Command::new("python3")
        .args(["-I", "-c", script])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn compare_with_cpython(script: &str) -> TestResult<()> {
    let expected = cpython(script)?;
    let actual = eval(script)?;
    let expected = expected
        .as_array()
        .ok_or("expected CPython results array")?;
    let actual = actual
        .as_array()
        .ok_or("expected component results array")?;
    assert_eq!(actual.len(), expected.len());
    for (index, (got, want)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(got, want, "case {index}");
    }
    Ok(())
}

#[test]
fn csv_random_tables_match_cpython() -> TestResult<()> {
    // Keep the seed and stride of the original seven-dialect sample. Its
    // default group has 76 tables with embedded newlines and four without.
    let tables = cpython(
        r#"import json, random
rng = random.Random(7)
alphabet = ['a', 'b', ' ', ',', '"', '\n', '\t', ';', '1', 'é', "'", '\r\n', '']
def cell():
    return ''.join(rng.choice(alphabet) for _ in range(rng.randint(0, 4)))
tables = [[[cell() for _ in range(3)] for _ in range(3)] for _ in range(560)]
print(json.dumps([tables[i::7] for i in range(4)]))"#,
    )?;
    for (index, options) in [
        "{}",
        r"{'delimiter':'\t'}",
        "{'delimiter':';'}",
        "{'skipinitialspace':True}",
    ]
    .iter()
    .enumerate()
    {
        compare_with_cpython(&format!(
            r#"import csv, io, json
options = {options}
results = []
for table in {}:
    stream = io.StringIO(newline='')
    csv.writer(stream, **options).writerows(table)
    text = stream.getvalue()
    reader = csv.reader(io.StringIO(text, newline=''), **options)
    results.append([text, list(reader), reader.line_num])
print(json.dumps(results))"#,
            tables[index]
        ))?;
    }
    Ok(())
}

#[test]
fn csv_nonnumeric_fields_match_cpython() -> TestResult<()> {
    compare_with_cpython(
        r#"import csv, json
lines = ['"001",2.5,7', '"two\n', 'lines",,"3.50"', 'bad,1', '1,bad', '2,""']
reader = csv.reader(lines, quoting=csv.QUOTE_NONNUMERIC)
results = []
while True:
    try:
        row = next(reader)
    except StopIteration:
        break
    except ValueError as error:
        results.append(type(error).__name__)
    else:
        results.append([[type(x).__name__, x] for x in row])
print(json.dumps(results))"#,
    )?;
    Ok(())
}

// Only CPython produces the input bytes for the reader comparison.
fn csv_quoting_cases() -> TestResult<Value> {
    cpython(
        r#"import csv, io, json, sys
rows = [['001', 2.5, 7, None, ''], [], [''], ['a', 'b,c']]
cases = {}
for mode in ['default', 'QUOTE_MINIMAL', 'QUOTE_NONNUMERIC', 'QUOTE_ALL', 'QUOTE_STRINGS', 'QUOTE_NOTNULL']:
    # CPython 3.15 fixtures for interpreters without the newer reader modes.
    if sys.version_info < (3, 13) and mode == 'QUOTE_STRINGS':
        text = '"001",2.5,7,,""\r\n\r\n""\r\n"a","b,c"\r\n'
        values = [['001', 2.5, 7.0, None, ''], [], [''], ['a', 'b,c']]
    elif sys.version_info < (3, 13) and mode == 'QUOTE_NOTNULL':
        text = '"001","2.5","7",,""\r\n\r\n""\r\n"a","b,c"\r\n'
        values = [['001', '2.5', '7', None, ''], [], [''], ['a', 'b,c']]
    else:
        options = {} if mode == 'default' else {'quoting': getattr(csv, mode)}
        stream = io.StringIO(newline='')
        csv.writer(stream, **options).writerows(rows)
        text = stream.getvalue()
        stream.seek(0)
        values = list(csv.reader(stream, **options))
    cases[mode] = {'text': text, 'typed': [[[type(x).__name__, x] for x in row] for row in values]}
print(json.dumps(cases))"#,
    )
}

#[test]
fn csv_quoting_reader_matches_cpython() -> TestResult<()> {
    for (mode, case) in csv_quoting_cases()?.as_object().unwrap() {
        let actual = eval(&format!(
            r#"import csv, io, json
options = {{}} if '{mode}' == 'default' else {{'quoting': csv.{mode}}}
rows = csv.reader(io.StringIO({}, newline=''), **options)
print(json.dumps([[[type(x).__name__, x] for x in row] for row in rows]))"#,
            case["text"]
        ))?;
        assert_eq!(actual, case["typed"], "{mode}");
    }
    Ok(())
}

#[test]
fn csv_quoting_writer_matches_cpython() -> TestResult<()> {
    for (mode, case) in csv_quoting_cases()?.as_object().unwrap() {
        let output = run(&format!(
            r#"import csv, sys
rows = [['001', 2.5, 7, None, ''], [], [''], ['a', 'b,c']]
options = {{}} if '{mode}' == 'default' else {{'quoting': csv.{mode}}}
for row in rows:
    print('before writerow')
    csv.writer(sys.stdout, **options).writerow(row)
    print('after writerow')
print('before writerows')
csv.writer(sys.stdout, **options).writerows(rows)
print('after writerows')"#
        ))?;
        assert_eq!(output.status, 0, "{mode}: {}", output.stderr);
        let text = case["text"].as_str().unwrap();
        let mut expected = String::new();
        for row in text.split_inclusive('\n') {
            expected.push_str(&format!("before writerow\n{row}after writerow\n"));
        }
        expected.push_str(&format!("before writerows\n{text}after writerows\n"));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            expected,
            "{mode}"
        );
    }
    Ok(())
}

#[test]
fn csv_quoting_dialect_overrides_match_cpython() -> TestResult<()> {
    compare_with_cpython(
        r#"import csv, io, json
class NoQuote(csv.excel):
    quotechar = None

csv.register_dialect('plain', quotechar=None, quoting=csv.QUOTE_NONE, escapechar='\\')
minimal = {'quoting': csv.QUOTE_MINIMAL}
quoted = {'quoting': csv.QUOTE_MINIMAL, 'quotechar': '"'}
results = []
def check_constructors(*args, **options):
    for constructor in (csv.reader, csv.writer):
        try:
            constructor(io.StringIO(), *args, **options)
        except TypeError:
            results.append('TypeError')
        else:
            results.append('accepted')

check_constructors(NoQuote)
check_constructors(NoQuote, quotechar='"')
check_constructors('excel', quotechar=None)
check_constructors(quotechar=None, **minimal)
for dialect in ('plain', csv.get_dialect('plain')):
    check_constructors(dialect, **minimal)
    for options, record in [({}, 'a,b\\,c\r\n'), (quoted, 'a,"b,c"\r\n')]:
        stream = io.StringIO(newline='')
        csv.writer(stream, dialect, **options).writerow(['a', 'b,c'])
        results.append(stream.getvalue())
        results.append(list(csv.reader([record], dialect, **options)))
print(json.dumps(results))"#,
    )?;
    Ok(())
}

#[test]
fn csv_record_boundaries_and_errors_match_cpython() -> TestResult<()> {
    compare_with_cpython(
        r#"import csv, json
results = []
def read(lines, **options):
    reader = csv.reader(lines, **options)
    while True:
        try:
            row = next(reader)
        except StopIteration:
            break
        except csv.Error as error:
            row = str(error)
        results.append([row, reader.line_num])
read(['', '\r\n', '  ,  "  é,  x ""y""\r\n', '\n', '  z ",  a  ,   '], skipinitialspace=True)
read(['"no', 'newline",end', 'a"b', '"unclosed\n'])
read(['"bad"x', 'next', '"open\n', 'still open'], strict=True)
read(['"a\nb",c\n', 'bad\nrow', 'ok'])
read(['"a\n', 'b",c'], quoting=csv.QUOTE_NONE)
read(['"a\\"\n', 'b",x', 'one\\\n', 'two\n'], escapechar='\\')
read(["  ' a;  b\n", "c ';  d  "], quotechar="'", delimiter=';', skipinitialspace=True)
read(['"a\n', 'b",c'], quotechar=None)
read(['"' + 'é' * 1100 + '\n', '🚀"' + ',x' * 20])
csv.field_size_limit(3)
read(['"é\n', '🚀"', '"ab\n', 'cd"', 'ok'])
print(json.dumps(results))"#,
    )?;
    Ok(())
}

#[test]
fn csv_unescapable_fields_match_cpython() -> TestResult<()> {
    compare_with_cpython(
        r#"import csv, io, json
results = []
escaped = csv.writer(io.StringIO(), escapechar='\\').dialect
for options in [{}, {'delimiter':';', 'lineterminator':'!'}, {'quotechar':None},
                {'escapechar':'\\'}, {'delimiter':' ', 'skipinitialspace':True},
                {'dialect':escaped, 'escapechar':None, 'lineterminator':'\r\n'}]:
    stream = io.StringIO(newline='')
    writer = csv.writer(stream, quoting=csv.QUOTE_NONE, **options)
    for value in [',', ';', '!', '"', '\n', '\r', 'a\\b', 'é', None]:
        try:
            writer.writerow(['first', value])
        except csv.Error as error:
            results.append(str(error))
    try:
        writer.writerow([''])
    except csv.Error as error:
        results.append(str(error))
    writer.writerow(['ok', 'end'])
    results.append(stream.getvalue())
print(json.dumps(results))"#,
    )?;
    Ok(())
}

#[test]
fn unicode_precision_and_padding_match_cpython() -> TestResult<()> {
    compare_with_cpython(
        r#"import json
texts = ['é', 'e\u0301', 'a\u200fb', 'a\u202eb', '👩\u200d💻', '🙂', '🇳🇴',
         'a\xa0b', 'a\u2028b', 'a\x85b', 'a\u3000b', '\ufeffa', '\ufffd', '日本', 'İi', 'ß',
         'naïve café', 'Ship it 🚀 now', '日本語', '+é', '-🚀']
results = []
for t in texts:
    for n in range(max(11, len(t) + 2)):
        results.append([f"{t:.{n}}", "{:.{}}".format(t, n), t.zfill(n)])
print(json.dumps(results))"#,
    )?;
    Ok(())
}

#[test]
fn every_python_whitespace_splits_in_both_directions() -> TestResult<()> {
    let spaces = cpython(
        "import json, sys\nprint(json.dumps([i for i in range(sys.maxunicode + 1) if chr(i).isspace()]))",
    )?;
    compare_with_cpython(&format!(
        r#"import json
results = []
for code in {spaces}:
    space = chr(code)
    t = space + 'a' + space * 2 + 'é' + space + 'b' + space
    results.append([t.split(), t.rsplit(), t.split(None, 1), t.rsplit(None, 1)])
print(json.dumps(results))"#
    ))?;
    Ok(())
}
