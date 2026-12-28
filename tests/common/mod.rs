use std::path::PathBuf;

pub(super) type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

pub(super) fn component() -> TestResult<PathBuf> {
    let path = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .filter(|value| !value.is_empty())
        .ok_or("DEKOPON_PROVIDER_COMPONENT must point at the freshly built component")?;
    Ok(path.into())
}
