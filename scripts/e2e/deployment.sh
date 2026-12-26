#!/usr/bin/env bash
source scripts/e2e/linux-common.sh
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

# Keep the executable, configuration and sqlite state in this run's custody.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
cargo build --locked -p clipmesh-agent --bin clipmesh-agent >/dev/null 2>&1 ||
    fail 'agent build'
cargo build --locked -p clipmesh-hub-edge --bin clipmesh-hub --example validate_config >/dev/null 2>&1 ||
    fail 'hub build'

python3 - "$scratch" "$CARGO_TARGET_DIR/debug" <<'PY' |
import json
from pathlib import Path
import sys

root, binaries = map(Path, sys.argv[1:])
print(json.dumps({
    "CLIPMESH_HUB_BINARY": str(binaries / "clipmesh-hub"),
    "CLIPMESH_HUB_CONFIG_PATH": str(root / "config/clipmesh-hub.toml"),
    "CLIPMESH_HUB_LISTEN_ADDRESS": "100.64.0.7:4357",
    "CLIPMESH_HUB_STATE_DIRECTORY": str(root / "hub"),
    "CLIPMESH_SERVICE_USER": "nobody",
    "CLIPMESH_SERVICE_GROUP": "nogroup",
    "CLIPMESH_AGENT_BINARY": str(binaries / "clipmesh-agent"),
    "CLIPMESH_CONFIG_PATH": str(root / "config/clipmesh-agent.toml"),
    "CLIPMESH_HUB_URL": "ws://100.64.0.7:4357/v1/stream",
    "CLIPMESH_AGENT_PLATFORM": "linux-wayland",
    "CLIPMESH_STATE_PATH": str(root / "state.sqlite3"),
    "CLIPMESH_CONTROL_SOCKET": str(root / "control.sock"),
    "CLIPMESH_RETENTION_SECONDS": 604800,
    "CLIPMESH_HISTORY_MAX_ENTRIES": 500,
    "CLIPMESH_MAX_PAYLOAD_BYTES": 262144,
    "CLIPMESH_MAX_CONNECTIONS": 64,
    "CLIPMESH_MAX_CONNECTIONS_PER_PEER": 2,
    "CLIPMESH_PUBLISH_TOKENS_PER_MINUTE": 60,
    "CLIPMESH_PUBLISH_BURST": 10,
    "CLIPMESH_OUTBOUND_QUEUE_MESSAGES": 64,
    "CLIPMESH_OUTBOUND_QUEUE_BYTES": 2097152,
}))
PY
    scripts/render-r7-packaging.py "$scratch/config" >/dev/null 2>&1 || fail 'deployment render'
"$CARGO_TARGET_DIR/debug/examples/validate_config" "$scratch/config/clipmesh-hub.toml" 2>/dev/null ||
    fail 'rendered hub configuration'
# With no compositor the real agent initializes its state then exits before
# networking. Ensure it consumes the rendered paths and releases its socket.
if env -u WAYLAND_DISPLAY -u WAYLAND_SOCKET XDG_RUNTIME_DIR="$scratch" \
    "$CARGO_TARGET_DIR/debug/clipmesh-agent" --config "$scratch/config/clipmesh-agent.toml" \
    >/dev/null 2>"$scratch/startup"; then
    fail 'expected headless startup outcome'
fi
grep -qx adapter_unavailable "$scratch/startup" && [[ -s "$scratch/state.sqlite3" && ! -e "$scratch/control.sock" ]] ||
    fail 'rendered agent startup and cleanup'
# Enrollment is provided by Tailscale. Exercise admission using the native
# LocalAPI simulator and loopback listener without enrolling a live device.
run_hub_case rejects_unverified_peer_before_http_and_tailnet_bind_is_exact
run_hub_case owned_bind_and_accept_loop_succeeds_with_only_local_test_sockets
printf 'PASS deployment render, agent initialization and simulated peer admission\n'
