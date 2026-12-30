mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::{BrokerHostLimits, Harness, HarnessError};
use dekopon_python_provider::PythonProvider;
use serde_json::json;
use std::time::{Duration, Instant};

#[test]
fn infinite_loop_and_backtracking_regex_cannot_outlive_host_deadline() -> TestResult<()> {
    let limits = BrokerHostLimits {
        fuel: 8_000_000_000,
        max_timeout: Duration::from_millis(250),
        ..BrokerHostLimits::default()
    };
    // Compile before the clock starts. The cache is keyed by the limits, so this shares the 250 ms
    // deadline, which a slow runner can miss; the module is compiled all the same.
    match Harness::<PythonProvider>::get(component()?)
        .host_limits(limits.clone())
        .call("python.eval", json!({"script":"pass"}))
    {
        Ok(warm) => assert_eq!(warm.status, 0, "{warm:?}"),
        Err(HarnessError::Invocation(failure))
            if format!("{:?}", failure.error).starts_with("Timeout {") => {}
        Err(error) => panic!("warm registry: {error:?}"),
    }
    for script in [
        "while True:\n    pass",
        "import re\nprint(bool(re.search('(a+)+$', 'a' * 20000 + '!')))",
    ] {
        let start = Instant::now();
        let outcome = Harness::<PythonProvider>::get(component()?)
            .host_limits(limits.clone())
            .call("python.eval", json!({"script":script}));
        if let Ok(ref output) = outcome {
            assert!(
                script.contains("import re"),
                "infinite loop completed: {output:?}"
            );
            assert_eq!(output.status, 0, "{output:?}");
        } else {
            let error = format!("{:?}", outcome.unwrap_err()).to_ascii_lowercase();
            assert!(
                error.contains("deadline") || error.contains("timeout") || error.contains("fuel"),
                "{error}"
            );
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "host took too long after deadline"
        );
    }
    assert_eq!(Harness::<PythonProvider>::compiled_identities(), 1);
    Ok(())
}
