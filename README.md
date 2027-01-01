# Python for Dekopon

Gives a [Dekopon](https://github.com/dekopon-agents/dekopon) agent a `python` command for short
scripts: sums, dates, text, JSON, CSV and YAML. A script can also run the other commands the agent
already has, each checked as usual. If you grant it, a script can fetch from web hosts you name, or keep
a small SQLite database. It has no files, sockets or `pip`. The interpreter is
[RustPython](https://rustpython.github.io), so some of Python's standard library is missing.
`python --help` lists what's there.

## Install

These steps add it to Dekopon's [starter](https://github.com/dekopon-agents/dekopon#try-it). Run them in
the directory `render.py` made.

Use Dekopon 0.226.0 or later for the starter and the notes example. Upgrade the broker and clients
before the plugin.

1. Download the plugin and check it.

   ```sh
   cd providers
   base=https://github.com/dekopon-agents/dekopon-provider-python/releases/latest/download
   curl -fsSLO "$base/python-provider.wasm"
   curl -fsSLO "$base/python-provider.wasm.sha256"
   chmod go-w python-provider.wasm
   shasum -a 256 -c python-provider.wasm.sha256
   cd ..
   ```

   For a broker that stays up, [install it by digest](https://dekopon-agents.github.io/providers/ship/#install)
   instead. A new release can need the newest broker.

2. In `broker.yaml`, add this under `providers:`

   ```yaml
     - providers/python-provider.wasm
   ```

   and this under `capabilities:`, with its indentation.

   ```yaml
     python:
       capabilities:
         python.eval:
           constraints:
             timeoutMs: 30000
   ```

3. Add this to `policies.cedar`. It lets `alice` run scripts through the agent `starter`.

   ```cedar
   @id("starter-python")
   permit(principal == Dekopon::Principal::"alice",
          action == Dekopon::Action::"python.eval",
          resource == Dekopon::Provider::"python")
   when { context has via && context.via == "dekopon-gatewayd"
        && context has agent && context.agent == "starter" };
   ```

4. In `catalog.yaml`, the agent's `instructions` say it has one command
   and nothing else. Change both: it can also run
   `python`, starting with `python --help`.

5. Check the files, start the broker and the gateway as the starter shows, and ask.

   ```sh
   dekopon-brokerd check broker.yaml
   dekopon-gatewayd fauxlack post --from alice --in dalice 'Use python to add up the primes below 100.'
   ```

## Let it fetch

In `broker.yaml`, paste this directly below `timeoutMs: 30000` under `python.eval`.

```yaml
          http:
            allowedHosts: [crates.io]
            allowedMethods: [GET, HEAD]
            maxRequests: 5
            maxRequestBytes: 16384
            maxResponseBytes: 1048576
```

Don't bind a login to it: a script picks its own addresses on those hosts, and can print whatever comes back.

## Let it keep a database

`python sql` needs its own capability, `python.sqlite-eval`, with storage. The
[notes example](examples/personal-notes/) grants it and shares the database with the
[Turso plugin](https://github.com/dekopon-agents/dekopon-provider-turso-sql). It needs Bash, `jq`,
`dekopon-brokerd` and `dekopon-console`, and no model or chat account:

```sh
git clone --depth 1 https://github.com/dekopon-agents/dekopon-provider-python
cd dekopon-provider-python
for name in python turso-sql; do
  curl -fsSLO "https://github.com/dekopon-agents/dekopon-provider-$name/releases/latest/download/$name-provider.wasm"
done
DEKOPON_PROVIDER_COMPONENT=$PWD/python-provider.wasm \
DEKOPON_TURSO_COMPONENT=$PWD/turso-sql-provider.wasm bash examples/personal-notes/run.sh
```

It ends with one person's note, `[["water the fern"]]`, and another person's empty list, `[]`.

- With `scope: agent` instead of `instance`, everybody who may use the agent shares one set of rows.
- A different `scope` or `namespace` is a different database, which may already hold somebody's rows. The
  old rows stay in the old one.
- If a script is stopped partway, it can print nothing though its commit went through. Look at the rows
  before you run it again.

## Longer scripts

A script that runs out of time or fuel is stopped. For heavy work, set these in `broker.yaml` and raise
`timeoutMs` to match.

```yaml
hostLimits:
  fuel: 24000000000
  maxTimeoutMs: 300000
  maxInputBytes: 12582912
  maxOutputBytes: 12582912
```

These don't bound the broker's own memory. Compiled code and buffers come on top of what scripts use, so
measure it before you set a container's limit.

## What it leaves open

- Whatever a script prints reaches the model and your traces.
- `python … | fs put FILE` saves a file cut short at 4 MiB, and reports success unless the agent ran
  `set -o pipefail` first.
- A script can send what it knows to any host you allow, in the address it asks for. What it fetches can
  steer the agent.
- The missing modules aren't a wall. A script may find a way around them. What holds is what the broker
  grants.

## Licence

Our own code is [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), as you choose. The released
`python-provider.wasm` also contains four Malachite 0.9.2 packages under
[LGPL-3.0-only](LICENSE-LGPL-3.0), which builds on the [GPL](LICENSE-GPL-3.0). Their terms apply to that
file. `r-efi`, under [LGPL-2.1-or-later](LICENSE-LGPL-2.1), is in `Cargo.lock` but only UEFI builds use
it, so it isn't in the file. Accepting them was the project's own decision, not a lawyer's opinion.

The corresponding source is this repository at the release's tag, and each release carries a CycloneDX
list of every package inside. To build it with your own version of one, check out
[provider-workflows](https://github.com/dekopon-agents/provider-workflows) beside this repository and run
`bash ../provider-workflows/build.sh`. On a Mac, put
`AR_wasm32_unknown_unknown=/opt/homebrew/opt/llvm/bin/llvm-ar` in front, because Apple's `ar` makes an
empty archive.

RustPython is MIT-licensed. [Our fork](https://github.com/dekopon-agents/RustPython/blob/dekopon-0.5.0/DEKOPON.md)
and [our copy of its standard library](patches/rustpython-stdlib/README.dekopon.md) list what we changed.

Report a security hole [privately, in the main repository](https://github.com/dekopon-agents/dekopon/security/advisories/new),
not in a public issue.
Security fixes are accepted for the newest released minor line.
