//! Bound startup and check host fuel exhaustion with the same compiled registry.
mod common;
use common::{TestResult, component};
use dekopon_provider_sdk_testkit::{BrokerHostLimits, Harness};
use dekopon_python_provider::PythonProvider;
use serde_json::json;

#[test]
fn short_script_fits_but_an_infinite_loop_cannot_catch_fuel_exhaustion() -> TestResult<()> {
    let limits = BrokerHostLimits {
        fuel: 10_000_000,
        ..BrokerHostLimits::default()
    };
    let output = Harness::<PythonProvider>::get(component()?)
        .host_limits(limits.clone())
        .call("python.eval", json!({"script": "print(1)"}))?;
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(output.stdout, b"1\n");

    let error = Harness::<PythonProvider>::get(component()?)
        .host_limits(limits)
        .call(
            "python.eval",
            json!({"script":"try:\n    while True: pass\nexcept Exception:\n    print('caught')"}),
        )
        .expect_err("fuel exhaustion is a host trap, not a Python exception");
    assert!(
        format!("{error:?}").to_ascii_lowercase().contains("fuel"),
        "{error:?}"
    );
    assert_eq!(Harness::<PythonProvider>::compiled_identities(), 1);
    Ok(())
}
