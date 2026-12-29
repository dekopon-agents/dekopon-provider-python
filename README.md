# Dekopon Python provider

A WebAssembly component with broker-granted HTTP and child-script execution exposing
`python.eval` and a separately authorized `python.sqlite-eval`
(backed by `main.db` in the granted namespace). It embeds **RustPython 0.5.0 exactly**, creates a fresh interpreter per call,
and writes the script's printed text to stdout. A Dekopon shell
reaches it through the `python` command word. Version 0.10.1 adds `Connection.executemany` to `python sql`
and keeps a comment-led `execute` write pending until `commit()`; 0.10.0 added broker-entropy `random`
and `secrets`, invocation-clock UTC `datetime` and `statistics`. It exports `run-command` through
the current provider world.

[Try per-person notes with Python and Turso offline](#per-person-notes-with-python-and-turso).

> **Release status: owner-approved.** The owner accepted the exact LGPL dependencies for this
> standalone optional provider; this records a project policy choice, not attorney review. LGPL is
> satisfied by the public tagged source, the reproducible build in
> [`dekopon-agents/provider-workflows`](https://github.com/dekopon-agents/provider-workflows), and
> the CycloneDX SBOM the shared release workflow publishes. Publication runs through that shared
> workflow: pushing an annotated `v*` tag is the only trigger.

## Broker-granted HTTP

The component is **`python-provider.wasm`**, exposing **`python.eval`** and the
**`python.sqlite-eval`**, with command word **`python`**. Cargo feature `http` is default-on and keeps Dekopon-specific
HTTP code clearly separated; disabling defaults is a developer customization, not a supported
CI or distribution variant. Ordinary Cargo builds include `dekopon_requests`.
The component imports exactly `dekopon:stdio/streams@0.1.0`,
`dekopon:http/client@1.1.0`, `dekopon:clock/wall@1.1.0`,
`dekopon:clock/monotonic@1.1.0`, `dekopon:random/source@0.1.0`,
`dekopon:spawn/run@0.2.0`, and `dekopon:storage/durable-files@0.2.0`.
The broker must link all seven even for pure scripts,
which succeed without HTTP or child-script grants.
The SDK clocks back invocation-only `time` and UTC `datetime` readers. `random` and
`secrets` read broker OS entropy; the VM hash seed stays fixed. `statistics` is available. Bare empty-linker Wasmtime cannot instantiate the component.

For scripts that fetch data, configure `python.eval` with an explicit `http` grant:
`allowedHosts` (exact authorities, including effective nondefault port), `allowedMethods` (`GET`
and/or `HEAD`), `maxRequests`, `maxRequestBytes`, and `maxResponseBytes`; keep
`allowPlaintextLoopback: false` in production. Retain the fuel/memory/timeout/output profile below.
Do not attach credentials or secret-use bindings. The host enforces this **invocation grant on
every request**, including destinations computed by the script; there is no new Cedar decision,
nested proposal engine, or generic dispatch per call. Absent grants deny all calls. Host request
budget exhaustion stays exhausted even when Python catches its exception. Host DNS/IP validation,
HTTPS, byte/deadline limits, and redirect refusal remain authoritative. Plain HTTP is only available
for explicitly granted loopback authorities with explicit ports and the opt-in flag (used by tests).

```python
import dekopon_requests as requests

base = "https://example.test"
index = requests.get(base + "/index")
index.raise_for_status()
total = 0
for path in index.json():
    child = requests.get(base + path)
    child.raise_for_status()
    total += child.json()["value"]
print(total)
```

The native facade is intentionally not the pip `requests` package:

- Only `get(url)` and `head(url)`, with a UTF-8 string URL of at most 8,192 bytes; no optional
  arguments, custom request headers, body, credentials, cookies, sessions, proxies, retries, or redirect following.
- Every request carries the fixed `User-Agent: dekopon-provider-python/<version>`; public APIs
  such as crates.io refuse requests without one.
- A response `r` has `status_code`, `content` (bytes), `text` (UTF-8 with replacement) and
  `headers`. Header names ignore case in `r.headers["Link"]`, `r.headers.get("Link")` and
  `"Link" in r.headers`. Check Link for the next page. `r.headers.items()` lists all fields
  from the host with lowercase names and repeated values joined by `, `.
- `r.ok` is false and `r.raise_for_status()` raises `HTTPError` on 301, 302, 303, 307, 308
  and statuses of 400 or above. Inspect `r.headers.get("Location")` before requesting a redirect
  yourself. Both the header and the error hide the entire login as `[redacted]` and show
  controls and Unicode line or paragraph separators as `�`. Errors can include a JSON
  message and a wait in seconds from `Retry-After` or
  `X-RateLimit-Reset` with `X-RateLimit-Remaining: 0`. The script decides whether to retry.
- HEAD content is empty. A body over 128 KiB (131,072 bytes) is refused in full after the
  host's response check. `r.json()` checks strict JSON and the safe-value limits. For larger
  integers, deeper nesting or more values, try `import json` and `json.loads(r.text)`.
- `RequestException` is the common base; `HTTPError` and `JSONDecodeError` derive from it. Host
  failures expose only stable WIT codes such as `denied`, `host-call-limit`, or `response-too-large`,
  never host diagnostic text or URLs.

The shared workflow builds and reproduces this one combined component and generates its SBOM.
Provider-owned `tests/component_contract.rs` checks the decoded imports and rejects WASI. `tests/requests.rs` uses testkit real-component, broker-authorized HTTPS fixtures and native
execution to compare the deployed crates.io JSON GET. It does not test Cedar policy selection.

## Build

Required versions are Rust 1.100.1, target `wasm32-unknown-unknown`, wasm-tools 1.264.0 and Wasmtime 48.0.12. The
component is generated and ignored; it must never be committed. Build, lint, dependency-policy,
and component checks all run through the shared
[`dekopon-agents/provider-workflows`](https://github.com/dekopon-agents/provider-workflows) CI
(`ci / validate`), which `.github/workflows/ci.yml` calls. To build and test locally:

```console
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo deny --all-features check bans licenses sources advisories
AR_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/llvm-ar bash ../provider-workflows/build.sh
DEKOPON_PROVIDER_COMPONENT=$PWD/python-provider.wasm cargo test --locked --workspace
# For optional in-memory DataFusion queries, copy provider-workflows/build.sh and add `--all-features` to its `cargo build` line;
# test against that distinct artifact with cargo test --locked --workspace --all-features.
```

The `AR_wasm32_unknown_unknown` override is needed on macOS where Apple `ar` creates an empty
zstd Wasm archive; Linux CI runs the shared build without it. `../provider-workflows/build.sh`
is a sibling checkout of the shared workflows repository (see its
own README for the exact clone step CI uses); it writes `python-provider.wasm` and its checksum,
and componentizes it. The shared workflow validates it.

The interpreter is built from [`dekopon-agents/RustPython`](https://github.com/dekopon-agents/RustPython/tree/dekopon-0.5.0),
a public fork of RustPython 0.5.0 under RustPython's MIT license, pinned by commit in `Cargo.toml`. The fork's
[`DEKOPON.md`](https://github.com/dekopon-agents/RustPython/blob/32d6806e5c8852de9eead3aab4189af41977868f/DEKOPON.md)
lists every change:

- `rustpython-derive-impl` sorts `py_freeze!` module traversal and every map/set-backed macro token emission instead of
  compiling randomly seeded collection order, and `rustpython-vm`'s build script no longer freezes every visible build
  variable (paths, and potentially credentials) into `_sysconfigdata` or stamps the crate with `git describe`. With both, the
  shared workflow's byte-for-byte rebuild from a clean checkout matches.
- `rustpython-vm`'s native `_abc` subclass check reads the type's internal subclass list instead of calling the Python-visible
  `type.__subclasses__`, which the sandbox removes, so `isinstance`/`issubclass` against `collections.abc` and `numbers` ABCs
  keeps working without exposing that traversal to scripts.
- `rustpython-vm` counts references in 29 bits instead of 15 and raises `MemoryError` before an allocation fails.
- String precision and `zfill` count characters. With no separator, `split` and `rsplit` recognize all Python whitespace.

The other RustPython packages come from elsewhere. `rustpython-ruff_*` are on crates.io, as the fork's own manifest has them.
`build.rs` applies the provider overrides to the crates.io `rustpython-pylib` sources and follows imports from
`src/modules.rs` and interpreter startup to select the files to freeze.
The `rustpython-stdlib` copy in `patches/` includes fixes pending in the fork. It reads JSON numbers by
JSON's grammar, escapes every control character correctly, reads quoted CSV fields across lines and checks CSV escapes
([its notes](patches/rustpython-stdlib/README.dekopon.md)).

To move to another commit of the fork, change every `rev` for it in `Cargo.toml` together, then run `cargo check` to update
`Cargo.lock`.

The official Wasm is always distributed with a CycloneDX SBOM, generated by the shared release
workflow as a release asset rather than a local or tracked file. There is no local `scripts/`
directory or `build.sh` in this repository anymore.

## The `python` command word

In a Dekopon shell the provider is the `python` program. The script comes inline with `-c`, piped
with `-`, or piped with no flag at all, usually as a here-document:

```console
python -c 'print(sum(i * i for i in range(5)))'
python - <<'EOF' | grep retries
import yaml
print(yaml.safe_dump({"retries": 2}))
EOF
python <<'EOF'
print("first")
print("second")
EOF
python sql -c 'import sqlite3; print(sqlite3.connect().execute("SELECT 42").fetchone())'
python -c 'raise ValueError("bad")' || echo caught
```

`-c` proposes `{"script": CODE}`; bare and `-` propose `{"script":"","stdin_script":true}`.
The broker authorizes the proposal before the capability reads the script from stdin (at most
65,537 bytes read). The guest parses argv with clap and constructs no VM during proposal:

| argv | Answer |
|---|---|
| `--help`, `-h`, `--version`, `-V` | rendered on stdout, status 0 |
| `-c CODE` | proposes `{"script": CODE}`; piped stdin remains program data |
| `-` with piped input | proposes an invoke-time stdin-script marker |
| `-` with nothing piped | declined: `python -: nothing was piped in`, a usage error at status 2 |
| nothing, with piped input | proposes the same invoke-time marker as `-` |
| nothing, with nothing piped | declined usage error, status 2 |
| `-c` with `-`, a file name, extra arguments | clap's usage error on stderr, status 2 |

There is no `python FILE` and no `sys.argv`: the component has no filesystem and the capability
takes only a script, named by `-c`, `-`, or nothing at all when stdin is piped
in — `python <<'EOF' … EOF` matches CPython's own read of a non-tty stdin when given no file.
The script reader bounds bytes and validates UTF-8 only after authorization; `-c` retains stdin
as program data rather than interpreting it as script. `python sql -c CODE` (or `python sql -`
with piped input) proposes `python.sqlite-eval`, which requires durable files. Only this
capability can import `sqlite3`; `connect()` accepts no path or URI and uses the broker-owned
`main.db`. `execute(sql, tuple_of_parameters)` supports None, bool, integer, float, text and
bytes parameters; `executemany(sql, list_of_tuples)` runs one INSERT, UPDATE, DELETE or REPLACE
statement once per tuple, at most 256 tuples, each under `execute`'s limits, and is all-or-nothing:
every tuple is validated before the first write, and a row that fails undoes this call's rows
only (earlier pending writes stay pending), except that an `OR ROLLBACK` conflict clause makes
the engine roll back the whole transaction, which loses earlier pending writes and is reported as
such; a statement that returns rows is refused. `fetchone()` and `fetchall()` return bounded rows; `commit()`, `rollback()`,
and `close()` finish or discard pending writes. An uncommitted transaction is rolled back
at script end (including on an exception); close invalidates the connection and cursors.
Engine constraints raise `sqlite3.IntegrityError` and other engine failures raise
`sqlite3.OperationalError`. A closed connection raises `sqlite3.ProgrammingError`. All three
derive from `sqlite3.Error`, a `ValueError`. Provider limits raise `ValueError` directly.
The adapter checkpoints committed WAL frames on every invocation. If final rollback or
checkpoint returns an error, stdout ends with this warning after the script's output.

```text
[python sql: the script ran, and every commit() that returned is saved. Sending those writes again would do them twice.]
```

A refused multi-page write can stall inside the adapter until the broker stops it.
In that case stdout can be empty even after a successful commit. Check the rows before retrying.

## Per-person notes with Python and Turso

The [offline exercise](examples/personal-notes/run.sh) uses Bash, `jq` and these
releases, tested together on x86-64 Linux.

1. Extract the [Dekopon v0.226.0](https://github.com/dekopon-agents/dekopon/releases/tag/v0.226.0)
   archive for your platform and put its directory on `PATH` for `dekopon-brokerd` and
   `dekopon-console`. The exercise needs a console with the `run` subcommand.
2. Save `python-provider.wasm` from [Python v0.20.0](https://github.com/dekopon-agents/dekopon-provider-python/releases/tag/v0.20.0)
   and `turso-sql-provider.wasm` from [Turso SQL v0.12.0](https://github.com/dekopon-agents/dekopon-provider-turso-sql/releases/tag/v0.12.0)
   in the repository root. Python must declare `python.sqlite-eval` and import durable
   files. The [standard build](#build) includes SQL without the optional `tables` feature.

From the repository root, run the instance example unchanged.

```sh
DEKOPON_PROVIDER_COMPONENT="$PWD/python-provider.wasm" \
DEKOPON_TURSO_COMPONENT="$PWD/turso-sql-provider.wasm" \
bash examples/personal-notes/run.sh
```

Expect `ok` from `dekopon-brokerd check --materialized broker.yaml`, then an intentional
refusal for a copy with only Turso changed to `scope: agent`. The last two lines are
the rows returned by Turso for `reader-one` and `reader-two`, respectively.

```text
[["water the fern"]]
[]
```

The script copies the [broker configuration](examples/personal-notes/broker.yaml),
[Cedar policy](examples/personal-notes/notes.cedar), [agent](examples/personal-notes/agent.yaml)
and Wasm files into a private temporary directory and sets the console UID to yours.
It starts a disposable broker on a local socket. Both synthetic subjects can use both SQL
actions through the same `notebook` agent, with no space mapping. No model or chat service
is involved. The script removes the database on exit.

For `reader-one`, `python sql` creates a table, inserts the note and calls `commit()`.
A separate `turso 'SELECT body FROM note'` can now read it. The exercise issues
`CREATE TABLE IF NOT EXISTS` before each read so the second person gets an empty result
from a successful query. Run these commands separately. A child accessing the same database
could wait on Python's storage lock.

Copying just the namespace is insufficient. Both `python.sqlite-eval` and `turso.exec`
need Cedar permission and matching `durable-files`, `read-write` grants. Here both use
`namespace: notes`, `scope: instance` and `retention: {mode: keep}`. The broker keys the
database by namespace, agent and principal. It rejects conflicting scopes or retention.

- **Agent-wide notes** share rows across authorized principals on the same agent.
  To opt in, use a separate configuration with `scope: agent` and `namespace: turso`
  on **both** grants and matching retention. Changing scope selects a different store
  and moves no rows. The exercise checks for per-person isolation.
- **Python-local notes** use an omitted or null `namespace` on Python's storage grant.
  The provider name then selects the namespace, so Turso's default store is separate.

Keep `http` under `python.eval`, never at provider level where SQL would inherit it.
Neither SQL action gets HTTP or child execution. The check warns that `python.eval`
has no Cedar permit in this SQL-only example. Granting ordinary evaluation alone cannot
authorize SQL or make `sqlite3` available to `python -c`.

## Running it

Install the matching Dekopon 0.226.0 broker and clients before updating the component.
With only `python.eval` configured and no `http` grant, check the broker configuration and
run `python -c 'print(6 * 7)'` from the help. It should print `42`. The real-host smoke, protocol,
resource and HTTP-grant suites all exercise the same shipped component:

```console
DEKOPON_PROVIDER_COMPONENT=$PWD/python-provider.wasm cargo test --locked --test broker --test requests
```

`dekopon-provider-sdk-testkit::Harness` provides the real component host (including fuel,
deadline and memory limits). For example, a pure script needs no HTTP grant:

```rust
let output = Harness::<PythonProvider>::get("python-provider.wasm")
    .call("python.eval", json!({"script": "print(sum(i * i for i in range(5)))"}))?;
assert_eq!(output.stdout, b"30\n");
assert_eq!(output.status, 0);
```

The shared build uses Wasmtime's Wizer to save the interpreter after installing output capture
and import restrictions. Each `python.eval` call starts with its own copy. `python sql` discards
that copy and builds an interpreter with SQLite. `print(1)` fits immediate mode's 10,000,000-fuel
default. For longer scripts and SQL, name the dedicated profile above explicitly.

## API

Both capabilities use the same exact input shape:

```json
{"script": "Python 3 source"}
```

`script` is required, must be a string, and is limited to 65,536 UTF-8 bytes. The optional
`stdin_script` boolean is reserved for CLI proposals; when true, `script` must be empty and stdin
is read during the authorized invocation. Unknown fields are rejected before constructing a VM.

### Output and exit status

Both `python` and `python sql` execute the script in `Mode::Exec`. Use `print()` for output.
Apart from the SQL cleanup warning above, stdout contains exactly the printed text,
including any line breaks. What a script writes to `sys.stderr` goes to stderr. To pipe
structured data to another command, print it explicitly with `print(json.dumps(value))` after
`import json`.

- Success exits 0. The name `result` is no longer predeclared or returned. A successful
  script that leaves a global `result` and prints nothing writes this warning to stderr.

  ```text
  nothing was printed; result is no longer returned, so use print(result)
  ```

- `sys.exit()`, `exit()` and `raise SystemExit` end the script with the status `python3` gives:
  0 for no code or `None`, an integer cut to a byte, and 1 for anything else, which is written
  to stderr. When the status is not 0, stderr always ends in a newline, so it holds a single
  newline when the script wrote nothing there.

- A syntax error or uncaught exception exits 1. Earlier stdout survives. Stderr gets one
  line, `TypeName: message` (just the type without a printable argument). Syntax errors
  include line and column. The limit is 2,048 UTF-8 bytes before the newline, except for
  redirect addresses. If the whole address cannot fit on stderr, the line points to
  `r.headers["Location"]`. For example,
  `print('x'); raise ValueError('bad')` prints `x` and reports `ValueError: bad` on stderr.
  There is no traceback. Scripts can catch a Python `MemoryError`. Fuel exhaustion,
  timeouts and memory failures the interpreter cannot anticipate remain host errors.
- Printed text is kept up to 4 MiB (4,194,304 UTF-8 bytes), cut on a character boundary. When
  there was more, the call exits 1. If the script finished successfully, stderr says
  `[stdout truncated at 4194304 bytes; the script ran to its end, so running it again repeats its writes. Another python call can print the rest]`.
  On failure it says `[stdout truncated at 4194304 bytes; print the rest from another python call]` before the error.
  In a pipe such as `python … | fs put FILE` the first 4 MiB are still saved, and the
  pipe's status is the last command's unless the shell sets `pipefail`.
- Stderr holds 65,536 UTF-8 bytes. If a script writes more, its text is cut and followed by
  `[stderr truncated]`, then by the line that says why the script failed, or by the message it
  gave `sys.exit`. When the two do not fit together, at least 2,048 bytes are for that message.

### Child scripts (`dekopon_subshell`)

```python
import dekopon_subshell as s
r = s.run("gh pr list -R dekopon-agents/dekopon | rg x")
print(r.returncode, r.truncated)
print(r.stderr, r.stdout, sep="", end="")
```

`run(script, stdin=None|INHERIT)` executes a **Dekopon child shell script**, not an OS
subprocess, under the same agent, invocation grants, call budget and tree deadline. The host
must authorize child execution and every child capability call. No shell command or grant is
implicitly available: the example requires existing `gh` read and ripgrep grants and must not
be run against production without those grants. `run` accepts a UTF-8 script of at most 65,536
bytes, no `input=` bytes, and returns `CompletedRun(returncode, stdout, stderr, truncated)`.
Child stdout is decoded with UTF-8 replacement and kept up to 4 MiB (4,194,304 bytes), cut at a
character boundary; `truncated` reports that there was more. When bytes in the kept text were not
UTF-8 and had to be replaced, `stderr` ends with `output was not UTF-8; some bytes were replaced`:
saving that text back would damage the file. Child `stderr` keeps 65,536 bytes.
A nonzero exit is returned, not raised; a child panic reports status 70. Non-empty child output
ends with a newline. A failed child command's error text is in `stderr` or `stdout`, depending on the gateway's release, so show both.
Child `stderr` also says when the host dropped output past 8 MiB. `stdin=None` supplies no
stdin; `stdin=s.INHERIT` gives the child the **rest** of the parent's stdin. The host may read
ahead, so do not read parent stdin after an inherited run. This is not a way to pass arbitrary bytes to a child.
`SubshellError` reports unavailable spawn authority, busy/refused child execution or a
child-stdout read failure; invalid `stdin` types raise `TypeError`. No handle persists after
the invocation.

`run_all(scripts)` runs several child scripts side by side and returns their `CompletedRun` list in
the order given. It takes as long as the slowest, not all of them in turn:

```python
import json, dekopon_subshell as s
for r in s.run_all(["fs cat a.json", "fs cat b.json"]):
    whole = r.returncode == 0 and not r.truncated
    print(len(json.loads(r.stdout)) if whole else r.stderr[:500] + r.stdout[:500])
```

It sends one child script that starts a background job of the shell for each script while job slots
are free, waits for them, and prints what each did. With more scripts than free slots, the next
child starts the rest, so there is never a second live child. When a child can start none, because
no slot is free or a script does not parse, the first script runs as a child of its own.

- A failed script does not raise and does not hide the others: check each `returncode`. When the
  call budget runs out, the results that finished still come back.
- All the results together keep 4 MiB of stdout text. The largest output is cut first and has
  `truncated` set.
- No script is run twice. If the shell stops before a script's result comes back, that script has a
  nonzero `returncode`, the shell's last output as `stdout`, and a `stderr` that says so. It may
  have run. This happens when the scripts that run at the same time write more than the shell can
  hold, which is 256 MiB. Small results still come back.
- A script that needs more memory or time than the shell gives it has a nonzero `returncode` and the
  shell's reason as `stdout`. What it had printed is lost. The others are whole.
- If the parent script's time runs out first, scripts already started go on as background jobs.
- Each script has `run`'s size limit, and gets no stdin. Files and variables are its own. A plain
  string raises `TypeError`.

There is no `open`. Read a saved workspace file through `run`, which needs the same `fs` grant as
`fs cat` in the shell:

```python
import json, sys, dekopon_subshell as s
r = s.run("fs cat big.json")
if r.returncode:
    sys.exit(r.stderr + r.stdout)
rows = json.loads(r.stdout)
print(len(rows))
```

Print only what you need: what a script prints can reach the model.

### Supported modules

Only these exact public module names are compatibility promises; direct imports of private
submodules such as `re._parser` and `json.decoder` are denied:

- `json` — RustPython's frozen Python JSON module and native acceleration;
- `re` — RustPython's Python regular-expression module / `_sre` implementation;
- `yaml` — this provider's native constrained facade with exactly `safe_load(str)`,
  `safe_dump(safe_value)`, and `YAMLError`;
- `dekopon_requests` — bounded GET/HEAD under the invocation HTTP grant described above;
- `dekopon_subshell` — bounded child script execution through the invocation spawn handle;
- `time` — `time()` reports broker wall seconds; `monotonic()` reports invocation-relative
  seconds. Neither is available during metadata/description processing. UTC `gmtime`,
  `localtime` (an alias of `gmtime`), `strftime` and `struct_time` read the clock only when
  their time argument is omitted;
- `random`, `secrets` — broker OS entropy, seeded lazily on first use. Integer and float seeds
  are reproducible; string and byte seeds are refused. One `_urandom`/`token_bytes` draw, or
  one `getrandbits` call, is limited to 1 MiB (8,388,608 bits) and raises `ValueError` above it.
  `secrets.compare_digest` is unavailable;
- `datetime` — `now()`, `today()` and `utcnow()` read the invocation clock as naive UTC; there
  is no timezone database. `strptime` (on `datetime`, `date` and `time`) is unavailable: it
  imports `_strptime` at run time, which the sandbox denies;
- `statistics` — numeric statistics over the supported scalar types;
- `math`, `collections`, `itertools`, `functools`, `decimal`, `fractions`, `csv`, `io`,
  `base64` — bounded stdlib computation; `io` offers in-memory streams only, not file-backed open;
- `sys` — this provider's own small module with exactly `exit`, `stdout` and `stderr`. The
  interpreter's `sys`, with `modules`, `path`, `argv`, `stdin` and the rest, is out of reach;
- `dekopon_tables` (optional `tables` feature, default-off) — `query(sql, tables)` for one query-only SELECT over at most four supplied
  in-memory tables (256 input rows total, eight columns per table). At most 256 rows and 16 columns
  are projected; disk spill is disabled, the query pool is 8 MiB, and external sources, COPY,
  DDL and DML are refused;
- `dekopon_numeric` — bounded `vector_add`, `dot`, `matrix_multiply`, `column_means`,
  `normal_cdf`, `linear_regression`, and seeded `kmeans`. Exact lists/tuples of finite numbers
  are required; vectors have at most 4096 elements, matrices at most 64 × 64 and ML input at most
  128 rows × 8 features. The seed is explicit, not ambient entropy.

```python
# Requires the optional `tables` feature and its matching built component.
import dekopon_tables as tables
import dekopon_numeric as numeric

rows = tables.query("SELECT grp, SUM(score) AS total FROM scores GROUP BY grp",
                    {"scores": [{"grp": "a", "score": 2}, {"grp": "a", "score": 3}]})
print(rows["rows"], numeric.dot([2., 3.], [4., 5.]))
```

Example:

```python
import json
import re
import yaml

config = yaml.safe_load("name: dekopon\nretries: 2")
assert re.fullmatch(r"[a-z]+", config["name"])
print(json.dumps(config, sort_keys=True))
print(yaml.safe_dump(config))
```

The YAML subset rejects directives, anchors, aliases, tags, merges, duplicate/complex/non-string
keys, multiple documents, non-finite/out-of-range numbers, and excess size/depth/nodes before any
alias expansion. Timestamp-looking plain scalars such as `2025-02-03` remain strings.

This is RustPython 0.5.0 with the tested module/value subset, not CPython conformance, arbitrary
stdlib/package compatibility or pip. Only the separately granted `python.sqlite-eval`
can persist SQL in broker-owned `main.db`.

## Denied authority and determinism

The exact component contract allows only Dekopon stdio, HTTP 1.1, wall and monotonic clocks,
OS entropy, spawn 0.2, and `dekopon:storage/durable-files@0.2.0` (only for `python.sqlite-eval`). There is no WASI, JS/browser, host environment, filesystem, raw
socket, arbitrary filesystem storage, OS subprocess, dynamic loading, or generic provider dispatch. Entropy is a broker import; the clocks back `time` and UTC `datetime` only during invocation. Imports including `os`, `hashlib`, `hmac`, `socket`,
`ssl`, `subprocess`, `threading`, `ctypes`, `tkinter`, and `webbrowser` are denied.
The interpreter's `sys` is denied too: `import sys` gives only `exit`, `stdout` and `stderr`.
`open`, `input`, and `breakpoint` are absent; guest `compile`, `eval`, and `exec` are denied.

`random` and `secrets` read broker OS entropy; the VM hash seed stays fixed.
`random` seeds lazily on first use; integer seeds are reproducible, while string and byte seeds
are refused because no hash primitive is exposed. `secrets.compare_digest` is unavailable.
`datetime.now()` returns naive UTC by default and adds no timezone database. `statistics`
is available. Entropy and current-time readers fail closed outside an invocation.
No hashlib, hmac or ssl: do cryptography with credentials in a provider, not a script.
Anything a script prints reaches the model and the trace. Determinism does not make adversarial scripts safe: host fuel,
deadline, memory, admission, and container limits are mandatory.

## Limits and operations

See [SECURITY.md](SECURITY.md) for the complete provider/host split and
[docs/deployment-profile.md](docs/deployment-profile.md) for artifact size, import contract and broker memory evidence. Per-memory limits are not process
RSS; deployment limits remain the operator's decision. A script gets no generic
provider dispatch, registry lookup, proposal submission, arbitrary persistence, or privileged imports. Only a separately granted `python.sqlite-eval` script may persist bounded SQL. Child shell scripts are available only through the scoped spawn handle
and the host's existing authority.

## Validation

Formatting, clippy, `cargo deny`, the reproducible component build, and the test suite are all
gated by the shared `ci / validate` workflow rather than local scripts; see [Build](#build) for
the local build and test commands. Component tests require `DEKOPON_PROVIDER_COMPONENT` and fail
when it is unset; their contract assertions require `python3` and the pinned `wasm-tools`.
`tests/storage_shared.rs` also loads the Turso SQL v0.12.0 release component: with
`DEKOPON_TURSO_COMPONENT` unset it fetches the release asset with `curl` and fails unless its
SHA-256 matches the pinned sidecar digest. Set the variable to test an unreleased Turso build.

## License and corresponding source

Original source authored by this project remains **MIT OR Apache-2.0** (`LICENSE-MIT` and
`LICENSE-APACHE`). The distributed combined Wasm embeds four Malachite 0.9.2 packages under
**LGPL-3.0-only** and `r-efi` under **LGPL-2.1-or-later**; `deny.toml`'s named exceptions disclose
them. This does not relicense the original project source, but the embedded code and combined
distribution carry the applicable third-party terms. Verbatim GNU texts are in `LICENSE-LGPL-3.0`
and `LICENSE-GPL-3.0` (with `LICENSE-LGPL-2.1` for the locked `r-efi` source packages).

Corresponding source is the public tagged source tree itself, reproducibly rebuilt by the shared
`ci / validate` and release workflows; the CycloneDX SBOM published with each release lists every
embedded package. No `latest` tag is published.

### Sticky host HTTP refusals

Policy violations (including absent/wrong grants), malformed host requests,
and host byte/call-budget exhaustion mark the invocation rejected. Although `send` returns a typed
error to Python, the real broker checks that sticky state after guest execution and returns
`HostCallRejected` even if the script catches the exception.
Transport/protocol failures and provider-local JSON/status/body-limit errors do not replenish any
budget but are ordinary bounded guest exceptions. A `maxResponseBytes` host refusal is a host error;
the provider's smaller body cap is checked only after a host-accepted response.
