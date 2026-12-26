# Sourced by the Linux journeys. Keep product output (including failed
# assertions, which can contain fixture values) out of runner diagnostics.
set -euo pipefail
umask 077

fail() {
    printf 'FAIL %s\n' "$1" >&2
    exit 1
}

run_hub_case() {
    local name="tests::$1" output
    output=$(cargo test --locked -p clipmesh-hub-edge --lib "$name" -- --exact 2>/dev/null) ||
        fail "hub case $1"
    # libtest exits successfully even when a stale filter selects zero tests.
    grep -Fqx "test $name ... ok" <<<"$output" || fail "hub case $1 missing"
}
