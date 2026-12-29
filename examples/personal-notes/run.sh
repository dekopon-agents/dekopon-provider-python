#!/usr/bin/env bash
set -euo pipefail
umask 077

here=$(dirname "$0")
work=$(mktemp -d /tmp/personal-notes.XXXXXXXX)
broker_pid=
cleanup() {
    if [[ -n ${broker_pid:-} ]]; then
        kill "$broker_pid" 2>/dev/null || true
        wait "$broker_pid" || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT

sed "s/uid: 1000/uid: $(id -u)/" "$here/broker.yaml" > "$work/broker.yaml"
install -m 600 "$here/notes.cedar" "$here/agent.yaml" "$work/"
install -m 600 "${DEKOPON_PROVIDER_COMPONENT:?Set the local Python component path}" "$work/python-provider.wasm"
install -m 600 "${DEKOPON_TURSO_COMPONENT:?Set the local Turso component path}" "$work/turso-sql-provider.wasm"
cd -P "$work"
# Keep the console and broker independent of any configured services or telemetry.
local_env=(env -i PATH="$PATH" HOME="$PWD" TMPDIR="$PWD")

"${local_env[@]}" dekopon-brokerd check --materialized broker.yaml
sed '/^  turso:/,$s/scope: instance/scope: agent/' broker.yaml > mismatch.yaml
if "${local_env[@]}" dekopon-brokerd check --materialized mismatch.yaml > refusal.log 2>&1; then
    echo 'Unexpectedly accepted different scopes for notes' >&2
    exit 1
fi
grep -F 'storage namespace notes is shared by python.sqlite-eval (Instance) turso.exec (Agent)' refusal.log ||
    { cat refusal.log >&2; exit 1; }

"${local_env[@]}" dekopon-brokerd --config broker.yaml > broker.log &
broker_pid=$!
for ((i=0; i<600; i++)); do
    [[ -S broker.sock ]] && break
    kill -0 "$broker_pid" 2>/dev/null || break
    sleep 0.1
done
[[ -S broker.sock ]] || { cat broker.log >&2; exit 1; }

run_as() {
    "${local_env[@]}" dekopon-console run --socket "$PWD/broker.sock" --config agent.yaml \
        --agent notebook --subject "drn:slack:user:t0000000:$1" "$2"
}

run_as u0000001 - <<'SCRIPT'
python sql -c 'import sqlite3
c = sqlite3.connect()
c.execute("CREATE TABLE note(body TEXT)")
c.execute("INSERT INTO note VALUES (?)", ("water the fern",))
c.commit()'
SCRIPT

read_notes="turso 'CREATE TABLE IF NOT EXISTS note(body TEXT)' 'SELECT body FROM note'"
check_rows() {
    local rows
    rows=$(run_as "$1" "$read_notes" | jq -ce '.results[1].rows')
    printf '%s\n' "$rows"
    [[ "$rows" == "$2" ]] || { echo "Expected $2 for $1" >&2; exit 1; }
}
check_rows u0000001 '[["water the fern"]]'
check_rows u0000002 '[]'
