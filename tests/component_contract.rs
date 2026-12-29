//! Provider-specific authority checks run by the ordinary shared-workflow test suite.
use std::{path::PathBuf, process::Command};

#[test]
fn component_has_exact_combined_toolkit_authority() {
    let component = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at the built component");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let status = Command::new("bash")
        .arg(root.join("tests/component_contract/assert-component-contract.sh"))
        .arg(component)
        .status()
        .expect("bash and wasm-tools must be installed for component contract tests");
    assert!(
        status.success(),
        "component authority or WIT contract drift"
    );
    let bytes = std::fs::read(std::env::var_os("DEKOPON_PROVIDER_COMPONENT").unwrap())
        .expect("built component bytes");
    for module in ["asyncio.base_events", "tkinter.ttk", "unittest.case"] {
        assert!(
            !bytes
                .windows(module.len())
                .any(|window| window == module.as_bytes()),
            "component embeds unused frozen module {module}"
        );
    }
    #[cfg(not(feature = "tables"))]
    assert!(
        !bytes
            .windows(b"datafusion".len())
            .any(|window| window.eq_ignore_ascii_case(b"datafusion")),
        "default component embeds DataFusion"
    );
    #[cfg(feature = "tables")]
    assert!(
        bytes
            .windows(b"datafusion".len())
            .any(|window| window.eq_ignore_ascii_case(b"datafusion")),
        "tables component must embed DataFusion"
    );
}

/// The folder of the `rustpython-vm` that the component is compiled from.
fn rustpython_vm_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--locked", "--format-version", "1"])
        .args(["--filter-platform", "wasm32-unknown-unknown"])
        .arg("--manifest-path")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()?;
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let manifests: Vec<_> = metadata["packages"]
        .as_array()
        .ok_or("missing packages in cargo metadata")?
        .iter()
        .filter(|package| package["name"] == "rustpython-vm")
        .map(|package| {
            package["manifest_path"]
                .as_str()
                .map(PathBuf::from)
                .ok_or("missing rustpython-vm manifest_path")
        })
        .collect::<Result<_, _>>()?;
    let [manifest] = manifests.as_slice() else {
        return Err(format!("expected one rustpython-vm, found {manifests:?}").into());
    };
    Ok(manifest
        .parent()
        .ok_or("missing manifest folder")?
        .to_path_buf())
}

#[test]
fn rustpython_vm_build_script_never_freezes_the_environment() {
    let source = std::fs::read_to_string(
        rustpython_vm_dir()
            .expect("rustpython-vm metadata")
            .join("build.rs"),
    )
    .expect("the build script of the rustpython-vm Cargo fetched");
    assert!(source.contains("write!(f, \"sysvars! {{ }}\")"));
    assert!(!source.contains("env::vars"));
    assert!(!source.contains("Command::new(\"git\")"));
    for stamp in [
        "RUSTPYTHON_GIT_HASH=vendored",
        "RUSTPYTHON_GIT_TIMESTAMP=0",
        "RUSTPYTHON_GIT_TAG=0.5.0",
        "RUSTPYTHON_GIT_BRANCH=vendored",
    ] {
        assert!(source.contains(stamp), "missing constant stamp {stamp}");
    }
}
