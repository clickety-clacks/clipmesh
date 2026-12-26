#!/usr/bin/env bash
source scripts/e2e/linux-common.sh
command -v sway >/dev/null || fail 'headless compositor dependency (sway)'
command -v jq >/dev/null || fail 'capture verifier dependency (jq)'
cargo build --locked -p clipmesh-agent-linux --example capture_wayland_adapter >/dev/null 2>&1 ||
    fail 'Wayland adapter build'

scratch=$(mktemp -d)
compositor=
cleanup() {
    if [[ -n $compositor ]]; then
        kill "$compositor" 2>/dev/null || true
        wait "$compositor" 2>/dev/null || true
    fi
    rm -rf -- "$scratch"
}
trap cleanup EXIT
unset WAYLAND_DISPLAY WAYLAND_SOCKET DISPLAY SWAYSOCK I3SOCK
export XDG_RUNTIME_DIR="$scratch"
export WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
printf 'xwayland disable\n' > "$scratch/sway.conf"
sway --unsupported-gpu -c "$scratch/sway.conf" >/dev/null 2>&1 &
compositor=$!
for ((attempt=0; attempt<100; attempt++)); do
    kill -0 "$compositor" 2>/dev/null || fail 'headless compositor startup'
    for socket in "$scratch"/wayland-*; do
        if [[ -S "$socket" ]]; then
            export WAYLAND_DISPLAY="${socket##*/}"
            break 2
        fi
    done
    sleep 0.1
done
[[ -n ${WAYLAND_DISPLAY:-} ]] || fail 'private Wayland display unavailable'
export CLIPMESH_WAYLAND_CAPTURE_ISOLATED=1
# The verifier checks both observed values and revisions. Never print its JSON.
if ! timeout 45s cargo run --locked --quiet -p clipmesh-agent-linux --example capture_wayland_adapter 2>/dev/null |
    scripts/sanitize-r4-wayland-fixture.sh 2>/dev/null | jq -es 'length == 1' >/dev/null; then
    fail 'isolated Wayland clipboard round trip'
fi
printf 'PASS Linux adapter observed local selection and applied remote selection\n'
