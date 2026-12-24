use dekopon_provider_sdk_testkit::{Harness, Native, conformance};
use dekopon_python_provider::PythonProvider;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

fn component() -> PathBuf {
    PathBuf::from(std::env::var_os("DEKOPON_PROVIDER_COMPONENT").expect("built component path"))
}

fn run(script: &str) -> dekopon_provider_sdk_testkit::ComponentOutput {
    Harness::<PythonProvider>::get(component())
        .call("python.eval", json!({"script":script}))
        .expect("broker invocation")
}

fn failure(script: &str) -> String {
    let output = run(script);
    assert_eq!(output.status, 1, "{script}: {}", output.stderr);
    output.stderr
}

fn eval(script: &str) -> Value {
    let output = run(script);
    assert_eq!(output.status, 0, "{}", output.stderr);
    serde_json::from_slice(&output.stdout).expect("JSON response")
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
    );

    assert_eq!(joined["columns"], json!(["grp", "total", "rank"]));
    assert_eq!(joined["rows"].as_array().unwrap().len(), 2);
    let empty = eval(
        "import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT id FROM t WHERE id < 0', {'t':[{'id':1}]})))",
    );
    assert_eq!(empty, json!({"columns":["id"],"rows":[]}));
    let clock = eval(
        "import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT CURRENT_TIMESTAMP AS ts, now() AS n, uuid() AS id FROM t', {'t':[{'id':1},{'id':2},{'id':3}]})))",
    );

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
    );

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
        let denial = failure(script);
        assert!(!denial.is_empty(), "{script}");
    }
    for script in [
        r#"import dekopon_tables as t
t.query("COPY t TO '/tmp/x'", {'t':[{'id':1}]})"#,
        r#"import dekopon_tables as t
t.query("SELECT * FROM read_csv('/tmp/x')", {'t':[{'id':1}]})"#,
    ] {
        let denial = failure(script);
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
    let output = Harness::<PythonProvider>::get(component())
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
        let denied = failure("import dekopon_tables");
        assert!(denied.starts_with("ImportError: "), "{denied}");
    }
    #[cfg(feature = "tables")]
    assert_eq!(
        eval("import dekopon_tables as t\nimport json; print(json.dumps(t.query('SELECT id FROM t', {'t':[{'id':7}]})))")
            ["rows"],
        json!([[7]])
    );

    for script in [
        "open('/tmp/escape')",
        "import socket",
        "import os",
        "import sys\nsys.modules",
        "import json.decoder",
        "().__class__.__base__.__subclasses__()",
    ] {
        let denied = failure(script);
        assert!(!denied.is_empty(), "{script}");
    }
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
            let built = eval(script);
            assert_eq!(built, expected, "{built}");
            let decimal_tuple = eval("import decimal\nt=decimal.Decimal('1.5').as_tuple()\nimport json; print(json.dumps([t.sign, list(t.digits), t.exponent]))");
            assert_eq!(decimal_tuple, json!([0, [1, 5], -1]), "{decimal_tuple}");
            let re = eval("import re\nimport json; print(json.dumps([re.split(',', 'a,b,c', 1), re.findall(r'[[\\]]', 'x[y]z')]))");
            assert_eq!(re, json!([["a", "b,c"], ["[", "]"]]), "{re}");
            for (script, kind) in [
                ("from collections import namedtuple", "ImportError"),
                ("import collections\ncollections.namedtuple", "AttributeError"),
            ] {
                let denied = failure(script);
                assert!(denied.starts_with(&format!("{kind}: ")), "{script}: {denied}");
            }
            for (script, kind, message) in [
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
                let output = failure(script);
                assert_eq!(output, format!("{kind}: {message}\n"), "{script}");
            }
            for script in ["import hashlib", "import hmac", "import ssl"] {
                let output = failure(script);
                assert!(output.starts_with("ImportError: "), "{script}: {output}");
            }
            for name in ["os", "socket", "subprocess"] {
                let output = failure(&format!("import {name}"));
                assert!(output.starts_with("ImportError: "), "{output}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn component_has_exact_toolkit_authority() {
    conformance::<PythonProvider>(component())
        .expect("typed declaration matches decoded imports and manifest");
}
