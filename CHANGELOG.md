# Changelog

## [Unreleased]

## [0.26.0] - 2027-01-01

- Make the README’s HTTP grant paste directly below the Python timeout (#77)

## [0.25.0] - 2026-12-30

- Make the README the starting point for installing Python in Dekopon (#76)

## [0.24.0] - 2026-12-29

- Keep python.eval usable without an HTTP grant (#74)

## [0.23.0] - 2026-12-29

- Freeze only the Python library files used at startup (#75)

## [0.22.0] - 2026-12-29

### Changed

- `python` starts in a few milliseconds from a fresh copy of the interpreter prepared at build time. Fuel in old and new traces cannot be compared because startup moved out of the call. `python sql` still builds its own interpreter.

## [0.21.0] - 2026-12-29

- Show Python and Turso sharing a per-person database offline (#72)

## [0.20.0] - 2026-12-29

- fix: show how to pass text and read piped input in Python (#71)

## [0.19.0] - 2026-12-29

- Expose HTTP redirects, pagination and waits, and preserve SQL failure details (#70)

## [0.18.0] - 2026-12-28

- Propagate Python build and initialization failures under the shared panic checks (#69)

## [0.17.0] - 2026-12-27

- Reject CSV quoting without a quote character after dialect overrides (#68)

## [0.16.0] - 2026-12-27

- Preserve quoted CSV identifiers and distinguish empty rows from empty fields (#67)

## [0.15.0] - 2026-12-27

- Preserve multiline CSV fields and cut Unicode text safely (#66)

## [0.14.0] - 2026-12-26

- Follow the shared workflows at main (#61)
- build: move to Dekopon 0.133.0, with spawn and durable-files at 0.2.0 (#64)
- Clarify which Python capability can write the shared database (#65)
- Release from main, without a pull request (#63)

## [0.13.0] - 2026-12-25

### Added

- `dekopon_subshell.run_all` runs several scripts side by side and returns their results in the order given.

### Changed

- A script's exit status, `sys.stderr` and `sys.exit` work as in `python3`, and printed text arrives whole up to 4 MiB (65,536 bytes before). Text over that is cut, with a line on stderr and status 1.
- The interpreter is built from the dekopon-agents fork of RustPython instead of vendored copies.

### Fixed

- `json.loads` raises `JSONDecodeError` on a broken number, such as `[1-2]`, `1e` or a bare date, instead of ending in a host trap that lost the script's output. It also refuses `1.` and `01`, which it used to read as numbers.
- `json.dumps` writes U+000B and U+001B as `\u000b` and `\u001b`. Each was missing its last digit, so no JSON reader took the text.

## [0.12.0] - 2026-12-23

### Changed

- `dekopon_subshell.run` keeps up to 4 MiB of a command's output (65,536 bytes before), cut at a character's edge. `truncated` still says when there was more.

### Fixed

- Running out of memory while `run` reads or decodes output raises `MemoryError` instead of ending in a host trap or a misleading `SubshellError`.

## [0.11.0] - 2026-12-22

### Changed

- **Breaking:** `python` and `python sql` print what the script printed, with no JSON around it. A global `result` is no longer returned: use `print(result)`. A script that leaves `result` without printing gets a warning on stderr.
- An uncaught error exits 1 with one line on stderr, such as `ValueError: bad`, and keeps what was already printed. Output over 65,536 bytes ends with `[stdout truncated at 65536 bytes]`.

### Fixed

- Scripts can hold long lists. More than about 18,000 live strings, or 32,767 references to any one object, aborted the interpreter.
- A script that runs out of memory gets a `MemoryError` it can catch instead of a host trap, except in a few built-in calls on very large values.

## [0.10.4] - 2026-12-08

### Fixed

- Dicts crossing into and out of python keep their insertion order instead of being sorted by key.
- `re` runs its warning paths without importing `warnings`.

### Changed

- Bump serde_json to 1.0.157 to clear RUSTSEC-2026-0649, -0650 and -0659.
- Use the current shared release-cut workflow and replace yanked chacha20 0.10.1 with 0.10.2.

## [0.10.3] - 2026-12-06

### Fixed

- Preserve literal object keys when decoding HTTP JSON responses.

### Changed

- Update Dekopon dependencies and Wasmtime, and build releases with wasm-tools 1.264.0.

## [0.10.2] - 2026-11-20

### Changed

- The deployment profile and security notes describe the profiled broker limits without naming a private deployment.

## [0.10.1] - 2026-11-04

### Fixed

- `python sql` scripts can call `Connection.executemany(sql, list_of_tuples)`; it writes up to 256 rows all or nothing instead of raising `AttributeError`.
- `python sql` `execute` keeps a write that starts with a SQL comment pending until `commit()`.

## [0.10.0] - 2026-10-28

### Added

- Broker-backed `random` and `secrets`, invocation-clock `datetime`, and `statistics` for Python scripts.

## [0.9.0] - 2026-10-16

### Added

- `python sql -c CODE` and `python sql -` run bounded pathless SQLite under a separately granted local-write `python.sqlite-eval` and share persisted rows with turso-sql; `python.eval` stays read-only.
- `math`, `collections` (no `namedtuple`), `itertools`, `functools`, `decimal`, `fractions`, `csv`, in-memory `io` (`StringIO`/`BytesIO`, no `open`) and `base64` are importable; `--help` names them.
- `time.time()` and `time.monotonic()` read the broker's invocation wall and monotonic clocks; `--help` and the capability description name the imports actually built.

### Changed

- The default component no longer includes in-memory `dekopon_tables` SQL (DataFusion); build with the `tables` feature to retain it.
- The component imports `dekopon:storage/durable-files@0.1.1` (seven imports); existing `python.eval` grants are unchanged and cannot reach storage.

### Fixed

- Inline Python scripts preserve piped stdin for authorized child scripts.
- Build with patched rustls 0.23.46 and Wasmtime 49.0.3.

## [0.8.0] - 2026-10-04

### Added

- Add `dekopon_subshell.run(script, stdin=None|INHERIT)` under the invocation's spawn authority. Return bounded child stdout and a `CompletedRun` status envelope; do not grant OS subprocess or new provider authority.

### Changed

- Pin SDK and testkit to 0.33.0; the component imports HTTP 1.1.0 and spawn 0.1.0. Document inherited stdin consumption and child exit semantics.

## [0.7.0] - 2026-10-03

### Added

- Bring the in-memory `dekopon_tables` SQL and `dekopon_numeric` toolkit to the typed stdio Python provider, with broker-provided OS entropy and clocks for the DataFusion component. Keep the closed Python sandbox and existing invocation limits.

## [0.6.3] - 2026-10-03

### Changed

- Migrate the deployed 0.6 Python provider to the published Dekopon SDK 0.31.0 typed stdio and broker-granted HTTP interfaces. Keep `python.eval`, `python -c`, and piped script input with the existing sandbox and HTTP authority.
- Scope RustPython introspection restrictions to each invocation so later evaluations start with an intact interpreter type state.

## [0.6.2] - 2026-09-25

### Fixed

- Send a fixed `User-Agent: dekopon-provider-python/<version>` on every `dekopon_requests` call.
  crates.io answered 403 to every request because none was sent. Scripts still set no headers.

## [0.6.1] - 2026-09-21

### Fixed

- Compile the component once per integration-test binary using a shared, process-local testkit
  cache. Coordinate broker loading to avoid concurrent cache publishers while preserving parallel
  invocations, independent host limits, and all sandbox and HTTP-grant coverage.

## [0.6.0] - 2026-09-20

### Changed

- Move to SDK 0.18.0 and HTTP 1.1.0; Python commands and buffered GET/HEAD behavior are unchanged.

## [0.5.0]

### Added

- Update real-host test dependency rustls to 0.23.45 for RUSTSEC-2026-0285.
- Ship one full HTTP `python-provider.wasm`: default-on `http` feature, `python.eval`, and
  `python` command, with native bounded `dekopon_requests` GET/HEAD and real-host grants.
  Keep exact import/WIT validation as provider-owned tests under the shared CI/release workflows;
  remove runtime variants. Pure scripts need no HTTP grant; empty-linker instantiation is refused.
- Merge #6's reusable workflow migration and RustPython VM build-environment patch. CI and release
  call provider-workflows v3 by immutable SHA; no local build/release/source-bundle pipeline remains.
- Move to `dekopon-provider-sdk` 0.15.0 and `dekopon-provider-sdk-testkit` 0.15.0.
  `CommandInvocation` gains `secret_use`, always `None` here: this provider proposes no secret use.
- Bare `python <<'EOF'` with something piped now proposes `python.eval` exactly like `python -`,
  matching CPython's own read of a non-tty stdin when given no file: `{"script": <piped value>}`.
  Bare argv with nothing piped, or an empty pipe, is still the same usage error as before.
- Delete the stale one-shot `release-recovery.yml` workflow left over from the v0.1.0 recovery;
  `ci.yml` and `release.yml` are unaffected.

## 0.3.0 - Unreleased

- Add the `python` command word, exported through `run-command` from
  `dekopon:provider/provider-cli@0.3.0`. `python -c CODE` and `python - <<'EOF'` propose
  `python.eval` with exactly `{"script": ...}`, authorized like a direct call; `python --help` and
  `--version` render at status 0 and usage errors at status 2, in the guest and without a VM.
  `python -` with nothing piped is declined as a usage error. `invoke` and its input are unchanged.
- Dekopon is removing every agent-facing way to reach a provider except its command word, and will
  refuse to boot a provider that declares capabilities and no word, so 0.2.0 stops loading there.
  0.13.0 hosts already dispatch this word.
- clap 4.6.6, through the SDK's `clap` feature, joins the component graph and the
  corresponding-source archive (MIT OR Apache-2.0). The provider now generates its own
  `wit-bindgen` 0.62.0 bindings for the `provider-cli` world of the unchanged, byte-pinned
  `wit/provider.wit`.

## 0.2.0 - 2026-09-12

- Move to `dekopon-provider-sdk` 0.13.0 and `dekopon:provider@0.3.0`. The retired `idempotency`
  capability classification is gone from the manifest, so an 0.11-era host will not load this
  component and an 0.13 host will not load the 0.1.0 one.
- Build on Rust 1.98.1 with wasm-tools 1.259.0 and verify against Wasmtime 48.0.2.
- Retire `dekopon-run`, which stops at 0.11.1 and requires the removed manifest field. Protocol,
  sandbox, YAML-policy, and host-termination coverage now runs against the real broker host
  through `dekopon-provider-sdk-testkit`'s `FakeBroker` in `tests/broker.rs`.
- Derive the release version from `Cargo.toml` and the pushed tag throughout the release workflow
  and the asset, bundle, and OCI-manifest scripts, instead of pinning them to one shipped release.
- Delete the package-visibility flip from publication and rollback. It called a GHCR endpoint that
  does not exist, and only stayed dormant through 0.1.0 because both packages were created by that
  run. A version is now publicly resolvable between its push and its authentication; cleanup
  deleting this run's version by digest is what bounds a failed authentication.

## 0.1.0 - 2026-08-24

- Add the import-free `python.eval` capability with a fresh exact RustPython 0.5.0 VM per call.
- Guarantee bounded stdout and safe JSON-shaped results, structured script errors, `json`, `re`,
  and constrained native YAML.
- Add zero-import/resource/component host gates and a mechanically interlocked release workflow.
- Close Python introspection recovery of import/eval/compile callables, test the selected 64 MiB
  profile during guest allocation, and make OCI version publication run-owned and rollback-safe.
- Record the owner's acceptance of the exact LGPL Malachite/r-efi graph for this standalone
  provider while retaining MIT OR Apache-2.0 on original project source.
- Add verbatim LGPL/GPL texts, prominent notices, deterministic complete corresponding-source and
  CycloneDX SBOM generation, and a clean offline test that modifies Malachite and relinks a valid
  import-free component.
- Publish the deliberately expanded compliance asset set through the GitHub Release and a linked
  public version-only source OCI artifact while preserving the provider OCI as one Wasm layer.

The license-policy decision is complete. Publication still requires the repository variable,
immutable annotated tag, remote, and all transactional release gates in `RELEASE_COMPLIANCE.md`.
