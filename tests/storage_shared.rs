//! Two real components, one owner-selected agent namespace, distinct invocations.
mod common;
use common::{TestResult, component};
use dekopon_broker::{
    Broker, BrokerBuildError, BrokerLimits, ConstraintCatalog, ConstraintSet, IdentityDirectory,
    PolicyEngine, PolicyWorld,
};
use dekopon_broker_host::{
    BrokerHostLimits, BrokerHostOptions, BrokerProviderRegistry, CompiledCacheMode, Streams,
    asset::AssetInputs,
};
use dekopon_capability::{
    EffectKind, ExecutionConstraints, ProposedInvocation, StorageAccess, StorageConstraints,
    StorageInterface, StorageScope, broker::AuthorizationGate,
};
use dekopon_core::{Actor, AgentId, CapabilityId, InvocationId, ProviderId, RiskLevel, TraceId};
use dekopon_storage_host::{StorageGrant, StorageGrantRequest, StorageHost, StorageLimits};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
static INVOCATION: AtomicU64 = AtomicU64::new(0);

// Turso SQL's release workflow builds and attests this asset; the digest is its .sha256 sidecar.
const TURSO_RELEASE_URL: &str = "https://github.com/dekopon-agents/dekopon-provider-turso-sql/releases/download/v0.7.0/turso-sql-provider.wasm";
const TURSO_RELEASE_SHA256: &str =
    "5242f5441f41db7e84a763bcaffcb8e5b02e03035ca548d671a549a6a3fd2f40";

fn sha256_hex(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(std::fs::read(path)?);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn turso_component() -> TestResult<std::path::PathBuf> {
    static RELEASED: std::sync::OnceLock<std::io::Result<std::path::PathBuf>> =
        std::sync::OnceLock::new();
    if let Some(path) = std::env::var_os("DEKOPON_TURSO_COMPONENT") {
        return Ok(path.into());
    }
    RELEASED
        .get_or_init(|| {
            let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("turso-sql-release");
            std::fs::create_dir_all(&dir)?;
            let cached = dir.join(format!("{TURSO_RELEASE_SHA256}.wasm"));
            if sha256_hex(&cached).is_ok_and(|digest| digest == TURSO_RELEASE_SHA256) {
                return Ok(cached);
            }
            let partial = dir.join(format!("download-{}.part", std::process::id()));
            let status = std::process::Command::new("curl")
                .args([
                    "-fsSL",
                    "--retry",
                    "3",
                    "--proto",
                    "=https",
                    "--tlsv1.2",
                    "-o",
                ])
                .arg(&partial)
                .arg(TURSO_RELEASE_URL)
                .status()
                .map_err(|error| {
                    std::io::Error::new(error.kind(), format!("fetch Turso SQL with curl: {error}"))
                })?;
            assert!(status.success(), "curl {TURSO_RELEASE_URL}: {status}");
            let digest = sha256_hex(&partial)?;
            assert_eq!(
                digest, TURSO_RELEASE_SHA256,
                "released Turso SQL component digest"
            );
            std::fs::rename(&partial, &cached)?;
            Ok(cached)
        })
        .as_ref()
        .cloned()
        .map_err(|error| format!("load released Turso SQL component: {error}").into())
}

fn grant(
    host: &StorageHost,
    id: InvocationId,
    capability: CapabilityId,
    provider: ProviderId,
) -> TestResult<StorageGrant> {
    grant_in_namespace(host, id, capability, provider, Some("turso".parse()?))
}

fn grant_in_namespace(
    host: &StorageHost,
    id: InvocationId,
    capability: CapabilityId,
    provider: ProviderId,
    namespace: Option<ProviderId>,
) -> TestResult<StorageGrant> {
    Ok(host.grant(
        StorageGrantRequest::new(
            id,
            capability,
            provider,
            StorageInterface::DurableFiles,
            StorageAccess::ReadWrite,
            StorageScope::Agent,
            "storage-test-agent".parse::<AgentId>()?,
            "slack",
            "testkit-transport",
            "c0123abc",
            "c0123abc:1712345678.000100",
        )
        .with_shared_namespace(namespace),
    )?)
}

// Every physical data token must correspond to one of the fixed database or its
// engine-managed WAL sidecars. vfs_stat resolves names without creating a file.
fn namespace_objects(host: &StorageHost, root: &std::path::Path) -> TestResult<Vec<String>> {
    fn data_files(path: &std::path::Path, found: &mut Vec<String>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if entry.file_name() == "data" {
                    for file in std::fs::read_dir(entry.path())? {
                        found.push(file?.file_name().to_string_lossy().into_owned());
                    }
                } else {
                    data_files(&entry.path(), found)?;
                }
            }
        }
        Ok(())
    }
    let id: InvocationId =
        format!("inspect-sql-{}", INVOCATION.fetch_add(1, Ordering::Relaxed)).parse()?;
    let mut handle = host.begin(grant(host, id, "turso.exec".parse()?, "turso".parse()?)?)?;
    let names = ["main.db", "main.db-wal", "main.db-shm"];
    let mut allowed = 0;
    for name in names {
        if handle.vfs_stat(name)?.is_some() {
            allowed += 1;
        }
    }
    handle.abort();
    let mut found = Vec::new();
    data_files(&root.join("namespaces"), &mut found)?;
    found.sort();
    assert_eq!(
        found.len(),
        allowed,
        "unexpected durable object beside fixed main.db/WAL sidecars: {found:?}"
    );
    assert!(handle_main_exists(host)?, "main.db must have been opened");
    Ok(found)
}

fn handle_main_exists(host: &StorageHost) -> TestResult<bool> {
    let id: InvocationId = format!(
        "inspect-main-{}",
        INVOCATION.fetch_add(1, Ordering::Relaxed)
    )
    .parse()?;
    let mut handle = host.begin(grant(host, id, "turso.exec".parse()?, "turso".parse()?)?)?;
    let exists = handle.vfs_stat("main.db")?.is_some();
    handle.abort();
    Ok(exists)
}

async fn call(
    registry: &BrokerProviderRegistry,
    host: &StorageHost,
    provider: &str,
    capability: &str,
    input: Value,
) -> TestResult<Value> {
    call_in_namespace(
        registry,
        host,
        provider,
        capability,
        input,
        Some("turso".parse()?),
    )
    .await
}

async fn call_in_namespace(
    registry: &BrokerProviderRegistry,
    host: &StorageHost,
    provider: &str,
    capability: &str,
    input: Value,
    namespace: Option<ProviderId>,
) -> TestResult<Value> {
    let output = invoke(registry, host, provider, capability, input, namespace).await?;
    if output.status != 0 || !output.stderr.is_empty() {
        return Err(format!("unexpected provider output: {output:?}").into());
    }
    if output.stdout.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}").into())
}

#[derive(Debug)]
struct Output {
    status: u8,
    stdout: Vec<u8>,
    stderr: String,
}

async fn invoke(
    registry: &BrokerProviderRegistry,
    host: &StorageHost,
    provider: &str,
    capability: &str,
    input: Value,
    namespace: Option<ProviderId>,
) -> TestResult<Output> {
    let id: InvocationId = format!(
        "shared-sql-test-{}",
        INVOCATION.fetch_add(1, Ordering::Relaxed)
    )
    .parse()?;
    let capability: CapabilityId = capability.parse()?;
    let provider: ProviderId = provider.parse()?;
    let agent: AgentId = "storage-test-agent".parse()?;
    let scope = StorageScope::Agent;
    let grant = grant_in_namespace(
        host,
        id.clone(),
        capability.clone(),
        provider.clone(),
        namespace.clone(),
    )?;
    let proposed = ProposedInvocation::new(
        id,
        capability,
        Actor::Agent { agent },
        TraceId::new(*b"dekopon-testkit!")?,
        input,
    );
    let constraints = ExecutionConstraints {
        asset: None,
        timeout_ms: BrokerHostLimits::default().max_timeout.as_millis() as u64,
        http: None,
        storage: Some(StorageConstraints {
            interface: StorageInterface::DurableFiles,
            access: StorageAccess::ReadWrite,
            scope,
            retention: Default::default(),
            namespace,
            isolation: Default::default(),
        }),
        secret_use: None,
    };
    let authorized = AuthorizationGate::new()
        .authorize(proposed, provider, constraints)
        .map_err(|e| format!("authorize: {e}"))?;
    let (writer, reader) = std::os::unix::net::UnixStream::pair()?;
    let captured = std::thread::Builder::new().spawn(move || {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        reader
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    })?;
    let assets = AssetInputs {
        streams: Some(Streams {
            stdin: None,
            stdout: writer.into(),
        }),
        ..Default::default()
    };
    let invoked = registry
        .invoke_with_storage(authorized, None, Some(grant), Default::default(), assets)
        .await;
    let bytes = match captured.join() {
        Ok(bytes) => bytes?,
        Err(failure) => std::panic::resume_unwind(failure),
    };
    let (status, stderr) = match invoked {
        Ok(output) => (0, output.stderr),
        Err(failure) => match *failure.error {
            dekopon_broker_host::BrokerHostError::ProviderFailure { status, stderr, .. } => {
                (status, stderr)
            }
            error @ dekopon_broker_host::BrokerHostError::StorageCallRejected { .. } => {
                (1, error.to_string())
            }
            error => return Err(format!("invoke: {error}").into()),
        },
    };
    Ok(Output {
        status,
        stdout: bytes,
        stderr,
    })
}

fn storage_set(
    provider: &str,
    interface: StorageInterface,
    scope: StorageScope,
    namespace: Option<&str>,
) -> TestResult<ConstraintSet> {
    Ok(ConstraintSet {
        provider: provider.parse()?,
        effect: EffectKind::LocalWrite,
        risk: if provider == "python" {
            RiskLevel::High
        } else {
            RiskLevel::Medium
        },
        egress_profile: None,
        constraints: ExecutionConstraints {
            storage: Some(StorageConstraints {
                interface,
                access: StorageAccess::ReadWrite,
                scope,
                retention: Default::default(),
                namespace: namespace.map(str::parse).transpose()?,
                isolation: Default::default(),
            }),
            ..Default::default()
        },
    })
}

// Keep fixture errors separate from the broker rejections asserted below.
fn broker_load(
    registry: BrokerProviderRegistry,
    python: ConstraintSet,
    turso: ConstraintSet,
) -> TestResult<Result<Broker, BrokerBuildError>> {
    let world = PolicyWorld::new(
        ["test-peer".parse()?],
        registry
            .capabilities()
            .map(|(provider, capability)| (capability.id.clone(), provider.clone())),
    )?;
    Ok(Broker::new(
        registry,
        "test-broker".parse()?,
        PolicyEngine::new("", &world)?,
        ConstraintCatalog::new([
            ("python.sqlite-eval".parse()?, python),
            ("turso.exec".parse()?, turso),
        ])?,
        IdentityDirectory::empty(),
        BrokerLimits::default(),
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn broker_config_load_checks_local_null_invalid_and_conflicting_namespaces() -> TestResult<()>
{
    let root = tempfile::tempdir().unwrap();
    let host = StorageHost::open(
        root.path().canonicalize().unwrap().join("storage"),
        StorageLimits::default(),
    )
    .unwrap();
    let sources = [component()?, turso_component()?];
    let compiled = BrokerHostOptions {
        cwasm_dir: Some(root.path().canonicalize().unwrap().join("cwasm")),
        compiled_cache_mode: CompiledCacheMode::Publisher,
        ..BrokerHostOptions::default()
    };
    let load = || {
        BrokerProviderRegistry::load_with_options(
            sources.clone(),
            BrokerHostLimits::default(),
            Some(host.clone()),
            &compiled,
        )
    };
    let options = |namespace: Value| {
        serde_json::from_value::<StorageConstraints>(json!({
        "interface":"durable-files", "access":"read-write", "scope":"agent", "namespace":namespace,
    })).unwrap()
    };
    let absent: StorageConstraints = serde_json::from_value(json!({
        "interface":"durable-files", "access":"read-write", "scope":"agent",
    }))
    .unwrap();
    assert_eq!(absent.namespace, None);
    assert_eq!(options(Value::Null).namespace, None);
    for malformed in [json!(42), json!(""), json!("bad namespace")] {
        assert!(serde_json::from_value::<StorageConstraints>(json!({
            "interface":"durable-files", "access":"read-write", "scope":"agent", "namespace":malformed,
        })).is_err(), "invalid owner namespace must not parse");
    }
    assert!(
        broker_load(
            load().await.unwrap(),
            storage_set(
                "python",
                StorageInterface::DurableFiles,
                StorageScope::Agent,
                None
            )?,
            storage_set(
                "turso",
                StorageInterface::DurableFiles,
                StorageScope::Agent,
                None
            )?,
        )?
        .is_ok(),
        "both provider-local configurations load"
    );
    let python = |scope, interface| storage_set("python", interface, scope, Some("turso"));
    assert!(
        matches!(
            broker_load(
                load().await.unwrap(),
                python(
                    StorageScope::SharedConversation,
                    StorageInterface::DurableFiles
                )?,
                storage_set(
                    "turso",
                    StorageInterface::DurableFiles,
                    StorageScope::Agent,
                    None
                )?,
            )?,
            Err(BrokerBuildError::ConflictingStorageNamespaces { .. })
        ),
        "named namespace at conversation scope must refuse at broker load"
    );
    assert!(
        matches!(
            broker_load(
                load().await.unwrap(),
                python(StorageScope::Agent, StorageInterface::Workspace)?,
                storage_set(
                    "turso",
                    StorageInterface::DurableFiles,
                    StorageScope::Agent,
                    None
                )?,
            )?,
            Err(BrokerBuildError::ConflictingStorageNamespaces { .. })
        ),
        "named namespace on a workspace must refuse at broker load"
    );
    let python_script = |script: &str| json!({"script":script});
    let registry = load().await.unwrap();
    let written = call_in_namespace(&registry, &host, "python", "python.sqlite-eval",
        python_script("import sqlite3\nc=sqlite3.connect()\nc.execute('CREATE TABLE local_note(v TEXT)')\nc.execute(\"INSERT INTO local_note VALUES ('provider-local')\")\nc.commit()\nc.close()"), absent.namespace.clone()).await.unwrap();
    assert_eq!(written, Value::Null, "{written}");
    let read_null = call_in_namespace(&registry, &host, "python", "python.sqlite-eval",
        python_script("import sqlite3\nc=sqlite3.connect()\nimport json; print(json.dumps(c.execute('SELECT v FROM local_note').fetchone()))\nc.close()"), options(Value::Null).namespace).await.unwrap();
    assert_eq!(read_null, json!(["provider-local"]), "{read_null}");
    let turso_read = call(
        &registry,
        &host,
        "turso",
        "turso.exec",
        json!({"statements":["SELECT name FROM sqlite_master WHERE name='local_note'"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        turso_read["results"][0]["rows"],
        json!([]),
        "null/absent unexpectedly shared Turso storage: {turso_read}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn built_python_and_turso_cross_read_persisted_rows_both_directions() -> TestResult<()> {
    let root = tempfile::tempdir().unwrap();
    let host = StorageHost::open(
        root.path().canonicalize().unwrap().join("storage"),
        StorageLimits::default(),
    )
    .unwrap();
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?, turso_component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await
    .expect("the host loads both components");
    let python = |script: &str| json!({"script":script});
    let python_run = |capability, input| {
        invoke(
            &registry,
            &host,
            "python",
            capability,
            input,
            Some("turso".parse().unwrap()),
        )
    };
    for (script, stdout, stderr) in [
        (
            "import sqlite3; print(sqlite3.connect().execute('SELECT 42').fetchone())",
            "(42,)\n",
            "",
        ),
        (
            "result = 1",
            "",
            "nothing was printed; result is no longer returned, so use print(result)\n",
        ),
        ("result = 1; print('x')", "x\n", ""),
    ] {
        let output = python_run("python.sqlite-eval", python(script))
            .await
            .unwrap();
        assert_eq!(output.status, 0, "{output:?}");
        assert_eq!(output.stdout, stdout.as_bytes());
        assert_eq!(output.stderr, stderr);
    }
    for (ending, status, stderr) in [
        ("sys.exit()", 0, ""),
        ("raise SystemExit(3)", 3, "\n"),
        ("sys.exit('no rows')", 1, "no rows\n"),
        ("print('why', file=sys.stderr)", 0, "why\n"),
        (
            "sys.modules",
            1,
            "AttributeError: module 'sys' has no attribute 'modules' here, only exit, stdout and stderr\n",
        ),
    ] {
        let output = python_run(
            "python.sqlite-eval",
            python(&format!("import sqlite3, sys\nprint(1)\n{ending}")),
        )
        .await
        .unwrap();
        assert_eq!(output.status, status, "{output:?}");
        assert_eq!(output.stdout, b"1\n");
        assert_eq!(output.stderr, stderr);
    }
    let output = python_run(
        "python.sqlite-eval",
        python("import sqlite3, sys\nsys.stderr.write('x' * 65536)\nsys.exit('no rows')"),
    )
    .await
    .unwrap();
    assert_eq!(output.status, 1);
    assert!(output.stderr.ends_with("x\n[stderr truncated]\nno rows\n"));
    let turso = |statements: &[&str]| json!({"statements":statements});
    let run = |provider, capability, input| call(&registry, &host, provider, capability, input);
    let p = run("python", "python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nc.execute('CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)')\nc.execute('INSERT INTO note (body) VALUES (?)', ('from python',))\nc.commit()\nc.close()"))
        .await.expect("Python creates and writes");
    assert_eq!(p, Value::Null, "{p}");
    let t = run(
        "turso",
        "turso.exec",
        turso(&["SELECT body FROM note WHERE id=1"]),
    )
    .await
    .expect("Turso reopens Python WAL");
    assert_eq!(t["results"][0]["rows"][0][0], "from python", "{t}");
    let t = run(
        "turso",
        "turso.exec",
        turso(&["INSERT INTO note (body) VALUES ('from turso')"]),
    )
    .await
    .expect("Turso writes");
    assert!(t["results"].is_array(), "{t}");
    let p = run("python", "python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nimport json; print(json.dumps(c.execute('SELECT body FROM note ORDER BY id').fetchall()))\nc.close()"))
        .await.expect("Python reopens Turso WAL");
    assert_eq!(p, json!([["from python"], ["from turso"]]), "{p}");
    let bind = run("python", "python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nc.execute('CREATE TABLE bindings (flag, count, ratio, label, blob, absent)')\nc.execute('INSERT INTO bindings VALUES (?,?,?,?,?,?)', (True, 7, 1.25, 'label', b'blob', None))\nc.commit()\nrow=c.execute('SELECT flag, count, ratio, label, hex(blob), absent FROM bindings').fetchone()\nc.execute('INSERT INTO bindings (label) VALUES (?)', ('rolled back',))\nc.rollback()\nimport json; print(json.dumps([row, c.execute('SELECT count(*) FROM bindings').fetchone()]))\nc.close()"))
        .await.expect("bounded scalar binding and rollback");
    assert_eq!(
        bind,
        json!([[1, 7, 1.25, "label", "626C6F62", null], [1]]),
        "{bind}"
    );
    // Without checkpoints, accumulated 64 KiB WAL frames exceed the host's per-call read
    // ceiling; reopen can silently miss frames, so assert the row count, not just success.
    for index in 0..8 {
        let p = run("python", "python.sqlite-eval", python(&format!("import sqlite3\nc=sqlite3.connect()\nc.execute('INSERT INTO note (body) VALUES (?)', ('checkpoint-{index}',))\nc.commit()\nc.close()")))
            .await.expect("checkpointed Python write");
        assert_eq!(p, Value::Null, "{p}");
    }
    let reopened = run("turso", "turso.exec", turso(&["SELECT count(*) FROM note"]))
        .await
        .expect("WAL does not accumulate past the read ceiling");
    assert_eq!(reopened["results"][0]["rows"][0][0], 10, "{reopened}");
    // The VM error and stdout must survive cleanup; the next built Turso invocation
    // must reopen successfully with no uncommitted row or stranded WAL frames.
    let failed = python_run("python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nc.execute(\"INSERT INTO note (body) VALUES ('discard after error')\")\nprint('before division')\n1/0"))
        .await.expect("Python exception after write");
    assert_eq!(failed.status, 1, "{failed:?}");
    assert_eq!(failed.stderr, "ZeroDivisionError: division by zero\n");
    assert_eq!(failed.stdout, b"before division\n");
    let after_error = run("turso", "turso.exec", turso(&["SELECT count(*) FROM note"]))
        .await
        .expect("Turso reopens after Python exception");
    assert_eq!(after_error["results"][0]["rows"][0][0], 10, "{after_error}");
    let forgotten = run("python", "python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nc.execute(\"INSERT INTO note (body) VALUES ('kept commit')\")\nc.commit()\nc.execute(\"INSERT INTO note (body) VALUES ('discard at exit')\")\nimport json; print(json.dumps('complete'))"))
        .await.expect("normal exit with forgotten commit");
    assert_eq!(forgotten, "complete", "{forgotten}");
    let after_exit = run(
        "turso",
        "turso.exec",
        turso(&[
            "SELECT body FROM note ORDER BY id DESC LIMIT 1",
            "SELECT count(*) FROM note",
        ]),
    )
    .await
    .expect("Turso reopens committed frame after implicit rollback");
    assert_eq!(
        after_exit["results"][0]["rows"][0][0], "kept commit",
        "{after_exit}"
    );
    assert_eq!(after_exit["results"][1]["rows"][0][0], 11, "{after_exit}");
    let sql_subset = run("python", "python.sqlite-eval", python("import sqlite3\nc=sqlite3.connect()\nimport json; print(json.dumps(c.execute('SELECT 1 -- ; comment').fetchone()))\nc.close()\nc.close()"))
        .await.expect("SQL parser comment and idempotent close");
    assert_eq!(sql_subset, json!([1]), "{sql_subset}");
    let extra = python_run(
        "python.sqlite-eval",
        python("import sqlite3\nc=sqlite3.connect()\nc.execute('SELECT 1; SELECT 2')"),
    )
    .await
    .expect("two SQL statements refused");
    assert_eq!(extra.status, 1, "{extra:?}");
    assert!(extra.stderr.starts_with("ValueError: "), "{extra:?}");
    let denied = python_run("python.eval", python("import sqlite3"))
        .await
        .expect("old capability executes without SQL import");
    assert_eq!(denied.status, 1, "{denied:?}");
    assert!(denied.stderr.starts_with("ImportError: "), "{denied:?}");
    for invalid in [
        json!({"script":null}),
        json!({"script":"pass", "filename":"main.db"}),
        json!({"script":"pass", "unknown":1}),
    ] {
        assert_eq!(
            python_run("python.sqlite-eval", invalid)
                .await
                .unwrap()
                .status,
            2,
            "unknown/null input must refuse"
        );
    }
    let storage_root = root.path().canonicalize().unwrap().join("storage");
    for (name, arg) in [
        ("path", "'main.db'"),
        ("null", "None"),
        ("uri", "'file:main.db?mode=rw'"),
        ("memory", "':memory:'"),
    ] {
        let before = namespace_objects(&host, &storage_root)?;
        let p = python_run("python.sqlite-eval", python(&format!(
            "import sqlite3\nc=sqlite3.connect({arg})\nc.execute('CREATE TABLE refused_{name}(v)')\nc.execute(\"INSERT INTO note (body) VALUES ('refused')\")\nc.commit()",
        ))).await.unwrap();
        assert_eq!(p.status, 1, "{p:?}");
        assert!(p.stderr.starts_with("TypeError: "), "{p:?}");
        assert_eq!(
            namespace_objects(&host, &storage_root)?,
            before,
            "{name} created a durable object"
        );
        let unchanged = run(
            "turso",
            "turso.exec",
            turso(&[
                "SELECT count(*) FROM note",
                &format!("SELECT count(*) FROM sqlite_master WHERE name='refused_{name}'"),
            ]),
        )
        .await
        .unwrap();
        assert_eq!(
            unchanged["results"][0]["rows"][0][0], 11,
            "{name}: {unchanged}"
        );
        assert_eq!(
            unchanged["results"][1]["rows"][0][0], 0,
            "{name}: {unchanged}"
        );
    }
    let before = namespace_objects(&host, &storage_root)?;
    let closed = python_run("python.sqlite-eval", python(
        "import sqlite3\nc=sqlite3.connect()\nc.close()\nc.execute('CREATE TABLE refused_closed(v)')\nc.execute(\"INSERT INTO note (body) VALUES ('refused')\")",
    )).await.unwrap();
    assert_eq!(closed.status, 1, "{closed:?}");
    assert!(
        closed.stderr.starts_with("ProgrammingError: "),
        "{closed:?}"
    );
    assert_eq!(
        namespace_objects(&host, &storage_root)?,
        before,
        "use-after-close created a durable object"
    );
    let unchanged = run(
        "turso",
        "turso.exec",
        turso(&[
            "SELECT count(*) FROM note",
            "SELECT count(*) FROM sqlite_master WHERE name='refused_closed'",
        ]),
    )
    .await
    .unwrap();
    assert_eq!(unchanged["results"][0]["rows"][0][0], 11, "{unchanged}");
    assert_eq!(unchanged["results"][1]["rows"][0][0], 0, "{unchanged}");
    for script in [
        "cursor=c.execute('SELECT 1')\nc.close()\ncursor.fetchone()",
        "c.execute('SELECT 1; SELECT 2')",
        "c.execute('SELECT ?', (object(),))",
    ] {
        let p = python_run(
            "python.sqlite-eval",
            python(&format!("import sqlite3\nc=sqlite3.connect()\n{script}")),
        )
        .await
        .unwrap();
        assert_eq!(p.status, 1, "{script}: {p:?}");
    }
    Ok(())
}

include!("../src/modules.rs");

#[tokio::test(flavor = "multi_thread")]
async fn both_interpreters_load_every_allowed_module_and_its_dependencies() -> TestResult<()> {
    let root = tempfile::tempdir()?;
    let host = StorageHost::open(
        root.path().canonicalize()?.join("storage"),
        StorageLimits::default(),
    )?;
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await?;
    for (capability, extra) in [("python.eval", ""), ("python.sqlite-eval", ", sqlite3")] {
        let script = format!(
            r#"import sys, {}{extra}
match = re.fullmatch(r'a \s+ b  # gap', 'a b', re.VERBOSE)
try:
    json.loads('[')
except json.JSONDecodeError as error:
    pos = error.pos
with decimal.localcontext() as ctx:
    ctx.prec = 3
    ratio = str(decimal.Decimal(1) / 7)
rows = list(csv.reader(['x\ty'], dialect='excel-tab'))
text = [s.encode(codec).decode(codec) for s, codec in [('a', 'ascii'), ('é', 'latin-1'), ('€', 'utf8')]]
print(json.dumps([match.group(), pos, ratio, rows, text]))"#,
            ALLOWED_MODULES.join(", ")
        );
        let result = call(
            &registry,
            &host,
            "python",
            capability,
            json!({"script": script}),
        )
        .await?;
        assert_eq!(
            result,
            json!(["a b", 1, "0.143", [["x", "y"]], ["a", "é", "€"]])
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_eval_supports_broker_entropy_utc_datetime_and_statistics() -> TestResult<()> {
    let root = tempfile::tempdir().unwrap();
    let host = StorageHost::open(
        root.path().canonicalize().unwrap().join("storage"),
        StorageLimits::default(),
    )
    .unwrap();
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await
    .unwrap();
    let script = "import random, secrets, datetime as d, statistics as s\nimport json; print(json.dumps([str(random.getrandbits(64)), secrets.token_bytes(16).hex(), d.datetime.now(d.UTC).timestamp(), s.mean([1,2,3,4]), s.median([4,1,3,2])]))";
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let first = call(
        &registry,
        &host,
        "python",
        "python.sqlite-eval",
        json!({"script": script}),
    )
    .await
    .unwrap();
    let second = call(
        &registry,
        &host,
        "python",
        "python.sqlite-eval",
        json!({"script": script}),
    )
    .await
    .unwrap();
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert_ne!(first[0], second[0]);
    assert_ne!(first[1], second[1]);
    for result in [&first, &second] {
        assert!(
            (before..=after).contains(&result[2].as_f64().unwrap()),
            "{result}"
        );
        assert_eq!(result[3], 2.5);
        assert_eq!(result[4], 2.5);
    }
    let seeded = json!({"script": "import random\nrandom.seed(7)\nimport json; print(json.dumps([str(random.getrandbits(64)),random.random()]))"});
    let first = call(
        &registry,
        &host,
        "python",
        "python.sqlite-eval",
        seeded.clone(),
    )
    .await
    .unwrap();
    let second = call(&registry, &host, "python", "python.sqlite-eval", seeded)
        .await
        .unwrap();
    assert_eq!(first, second);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn executemany_writes_all_or_nothing_and_turso_reads_the_rows() -> TestResult<()> {
    let root = tempfile::tempdir().unwrap();
    let host = StorageHost::open(
        root.path().canonicalize().unwrap().join("storage"),
        StorageLimits::default(),
    )
    .unwrap();
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?, turso_component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await
    .unwrap();
    let python = |script: &str| {
        let registry = &registry;
        let host = &host;
        let script = format!("import sqlite3\nc=sqlite3.connect()\n{script}");
        async move {
            call(
                registry,
                host,
                "python",
                "python.sqlite-eval",
                json!({"script": script}),
            )
            .await
            .unwrap()
        }
    };
    let count = || async {
        let t = call(
            &registry,
            &host,
            "turso",
            "turso.exec",
            json!({"statements":["SELECT count(*), coalesce(sum(square),0) FROM mac_check"]}),
        )
        .await
        .unwrap();
        t["results"][0]["rows"][0].clone()
    };
    let created = python("c.execute('CREATE TABLE mac_check (n INTEGER, square INTEGER)')\nc.executemany('INSERT INTO mac_check VALUES (?, ?)', [(n, n * n) for n in range(1, 6)])\nc.commit()\nimport json; print(json.dumps(c.execute('SELECT count(*), sum(square) FROM mac_check').fetchone()))").await;
    assert_eq!(created, json!([5, 55]), "{created}");
    let t = call(
        &registry,
        &host,
        "turso",
        "turso.exec",
        json!({"statements":["INSERT INTO mac_check VALUES (6, 36)"]}),
    )
    .await
    .unwrap();
    assert!(t["results"].is_array(), "{t}");
    let back =
        python("import json; print(json.dumps(c.execute('SELECT count(*), sum(square) FROM mac_check').fetchone()))").await;
    assert_eq!(back, json!([6, 91]), "{back}");
    // The script catches each refusal and commits, so an unchanged table proves nothing was written.
    let refuse = |sql: &str, rows: &str| {
        python(&format!(
            "try:\n    c.executemany({sql:?}, {rows})\nexcept Exception as e:\n    import json; print(json.dumps(type(e).__name__))\nelse:\n    import json; print(json.dumps('no error'))\nc.commit()"
        ))
    };
    for (name, rows, error) in [
        ("bad type", "[(7, 49), (8, object())]", "TypeError"),
        ("wrong count", "[(7, 49), (8,)]", "ValueError"),
        ("oversize value", "[(7, 49), (8, 'x' * 4097)]", "ValueError"),
        ("not a tuple", "[(7, 49), [8, 64]]", "TypeError"),
        ("over the cap", "[(n, n) for n in range(257)]", "ValueError"),
    ] {
        let p = refuse("INSERT INTO mac_check VALUES (?, ?)", rows).await;
        assert_eq!(p, error, "{name}: {p}");
        assert_eq!(count().await, json!([6, 91]), "{name} wrote rows");
    }
    let p = refuse("INSERT INTO mac_check VALUES (?, ?)", "[]").await;
    assert_eq!(p, "no error", "{p}");
    assert_eq!(count().await, json!([6, 91]));
    let p = refuse(
        "-- batch\n/* of one */ INSERT INTO mac_check VALUES (?, ?)",
        "[(7, 49)]",
    )
    .await;
    assert_eq!(p, "no error", "{p}");
    assert_eq!(count().await, json!([7, 140]));
    let p = refuse("/* only a comment */", "[]").await;
    assert_eq!(p, "ValueError", "{p}");
    let at_cap = python("c.executemany('INSERT INTO mac_check VALUES (?, ?)', [(n, 0) for n in range(100, 356)])\nc.commit()").await;
    assert_eq!(at_cap, Value::Null, "{at_cap}");
    assert_eq!(count().await, json!([263, 140]));
    let p = python("c.execute('CREATE TABLE uniq (k INTEGER PRIMARY KEY)')\nc.execute('INSERT INTO uniq VALUES (1)')\ntry:\n    c.executemany('INSERT INTO uniq VALUES (?)', [(2,), (3,), (2,)])\nexcept ValueError:\n    pass\nimport json; print(json.dumps(c.execute('SELECT k FROM uniq ORDER BY k').fetchall()))\nc.commit()").await;
    assert_eq!(p, json!([[1]]), "{p}");
    let p = python("c.execute('CREATE TABLE keep (n INTEGER PRIMARY KEY)')\nc.commit()\nc.execute('INSERT INTO keep VALUES (99)')\ntry:\n    c.executemany('INSERT INTO keep VALUES (?)', [(1,), (1,)])\nexcept ValueError:\n    pass\nimport json; print(json.dumps(c.execute('SELECT n FROM keep ORDER BY n').fetchall()))\nc.commit()").await;
    assert_eq!(p, json!([[99]]), "{p}");
    let p = python("c.execute('INSERT INTO keep VALUES (98)')\ntry:\n    c.executemany('INSERT OR ROLLBACK INTO keep VALUES (?)', [(1,), (1,)])\nexcept sqlite3.IntegrityError as e:\n    message=str(e)\nimport json; print(json.dumps([message, c.execute('SELECT n FROM keep ORDER BY n').fetchall()]))").await;
    assert_eq!(
        p,
        json!([
            "UNIQUE constraint failed: keep.n; executemany failed and the engine rolled back the whole transaction: earlier pending writes were lost",
            [[99]]
        ]),
        "{p}"
    );
    let p = python("c.execute('CREATE TABLE empty_t (n INTEGER)')\nc.commit()").await;
    assert_eq!(p, Value::Null, "{p}");
    for (name, sql, rows) in [
        (
            "insert returning",
            "INSERT INTO uniq VALUES (?) RETURNING k",
            "[(10,), (11,)]",
        ),
        (
            "update returning on an empty table",
            "UPDATE empty_t SET n = ? RETURNING n",
            "[(1,)]",
        ),
        ("select", "SELECT ?", "[(1,)]"),
    ] {
        let p = refuse(sql, rows).await;
        assert_eq!(p, "ValueError", "{name}: {p}");
    }
    let t = call(
        &registry,
        &host,
        "turso",
        "turso.exec",
        json!({"statements":["SELECT count(*) FROM uniq"]}),
    )
    .await
    .unwrap();
    assert_eq!(t["results"][0]["rows"][0][0], 1, "{t}");
    let p = python("c.execute('CREATE TABLE pending_t (n INTEGER)')\nc.commit()\nc.execute('/* write */ INSERT INTO pending_t VALUES (1)')").await;
    assert_eq!(p, Value::Null, "{p}");
    let t = call(
        &registry,
        &host,
        "turso",
        "turso.exec",
        json!({"statements":["SELECT count(*) FROM pending_t"]}),
    )
    .await
    .unwrap();
    assert_eq!(t["results"][0]["rows"][0][0], 0, "{t}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn engine_errors_and_provider_limits_are_distinct() -> TestResult<()> {
    let root = tempfile::tempdir()?;
    let host = StorageHost::open(
        root.path().canonicalize()?.join("storage"),
        StorageLimits::default(),
    )?;
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await?;
    let script = r#"
import sqlite3
c = sqlite3.connect()
assert issubclass(sqlite3.ProgrammingError, sqlite3.Error)
assert issubclass(sqlite3.OperationalError, sqlite3.Error)
c.execute("CREATE TABLE keys (k INTEGER PRIMARY KEY)")
c.execute("INSERT INTO keys VALUES (1)")
c.commit()
for cls in (sqlite3.IntegrityError, sqlite3.Error, ValueError):
    try:
        c.execute("INSERT INTO keys VALUES (1)")
    except cls as e:
        print(type(e).__name__, e)
    else:
        raise AssertionError("duplicate was accepted")
try:
    c.execute("SELECT FROM")
except sqlite3.OperationalError as e:
    assert "syntax" in str(e).lower() or "parse" in str(e).lower(), str(e)
else:
    raise AssertionError("invalid SQL was accepted")
for sql, params in [
    ("SELECT 1; SELECT 2", ()),
    ("SELECT 1" + " " * 4089, ()),
    ("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<257) SELECT i FROM n", ()),
    ("SELECT " + ",".join(["1"] * 33), ()),
    ("SELECT zeroblob(131073)", ()),
    ("SELECT ?", ("é" * 2049,)),
    ("SELECT ?", (b"x" * 4097,)),
    ("SELECT ?", (1,) * 65),
]:
    try:
        c.execute(sql, params)
    except ValueError as e:
        print(type(e).__name__, e)
    else:
        raise AssertionError("limit was ignored")
c.execute("SELECT absent FROM keys")
"#;
    let output = invoke(
        &registry,
        &host,
        "python",
        "python.sqlite-eval",
        json!({"script": script}),
        None,
    )
    .await?;
    assert_eq!(output.status, 1, "{output:?}");
    assert!(
        output.stderr.starts_with("OperationalError: ") && output.stderr.contains("absent"),
        "{}",
        output.stderr
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "{}{}",
            "IntegrityError UNIQUE constraint failed: keys.k\n".repeat(3),
            "ValueError one statement only
ValueError SQL statement exceeds 4096 bytes (got 4097)
ValueError SQL result exceeds 256 rows (got 257)
ValueError SQL result exceeds 32 columns (got 33)
ValueError SQL result exceeds 131072 bytes (got 131073)
ValueError SQL text parameter exceeds 4096 bytes (got 4098)
ValueError SQL blob parameter exceeds 4096 bytes (got 4097)
ValueError SQL statement exceeds 64 parameters (got 65)
"
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_refusal_preserves_output_and_warns_against_repeating_commits() -> TestResult<()>
{
    let root = tempfile::tempdir()?;
    let host = StorageHost::open(
        root.path().canonicalize()?.join("storage"),
        StorageLimits {
            max_file_bytes: 400 * 1024,
            ..StorageLimits::default()
        },
    )?;
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await?;
    let run = |script: &str| {
        invoke(
            &registry,
            &host,
            "python",
            "python.sqlite-eval",
            json!({"script": format!("import sqlite3\nc = sqlite3.connect()\n{script}")}),
            None,
        )
    };
    // Fill six 64 KiB pages. The padding separates the next new page from
    // the modified ones so the refused write is a single-page checkpoint I/O.
    for setup in [
        "c.execute('CREATE TABLE data (v BLOB)')\n\
         c.execute('CREATE TABLE pad (v BLOB)')",
        "c.executemany('INSERT INTO pad VALUES (?)', [(b'x' * 3800,)] * 48)\nc.commit()",
    ] {
        let written = run(setup).await?;
        assert_eq!(written.status, 0, "{written:?}");
        assert!(written.stdout.is_empty());
    }
    let output = run("print('before')\n\
         c.execute('INSERT INTO data VALUES (zeroblob(66000)), (zeroblob(32))')\n\
         c.commit()\nprint('committed', end='')")
    .await?;
    assert_eq!(output.status, 1, "{output:?}");
    assert!(
        output.stderr.contains("rejected storage call quota"),
        "{output:?}"
    );
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "before\ncommitted\n[python sql: the script ran, and every commit() that returned is saved. Sending those writes again would do them twice.]\n"
    );
    // Give the checkpoint room on reopen and verify the saved rows without retrying.
    drop(registry);
    drop(host);
    let host = StorageHost::open(
        root.path().canonicalize()?.join("storage"),
        StorageLimits::default(),
    )?;
    let registry = BrokerProviderRegistry::load_with_storage(
        [component()?],
        BrokerHostLimits::default(),
        Some(host.clone()),
    )
    .await?;
    let count = call_in_namespace(
        &registry, &host, "python", "python.sqlite-eval",
        json!({"script": "import sqlite3\nprint(sqlite3.connect().execute('SELECT count(*) FROM data').fetchone()[0])"}),
        None,
    ).await?;
    assert_eq!(count, 2);
    Ok(())
}
