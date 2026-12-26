#!/usr/bin/env bash
set -euo pipefail
family=$1
scratch=$(mktemp -d)
device=''
cleanup() {
    local status=$?
    if [[ -n "$device" ]] && ! xcrun simctl delete "$device" >/dev/null 2>&1; then
        echo "FAIL $family: remove disposable simulator" >&2
        status=1
    fi
    rm -rf "$scratch" || status=1
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
stage='select compatible simulator'
trap 'echo "FAIL $family: $stage" >&2' ERR
xcrun simctl list runtimes --json >"$scratch/runtimes" 2>/dev/null
# Choose a supported device on the newest installed iOS runtime meeting the deployment target.
read -r runtime model < <(python3 - "$scratch/runtimes" "$family" <<'PY'
import json
import sys

with open(sys.argv[1]) as source:
    runtimes = json.load(source)["runtimes"]
def version(runtime):
    return tuple(int(n) for n in runtime["version"].split("."))
for runtime in sorted(runtimes, key=version, reverse=True):
    if not runtime["isAvailable"] or not runtime["name"].startswith("iOS ") or version(runtime) < (26,):
        continue
    for model in runtime["supportedDeviceTypes"]:
        if model["productFamily"] == sys.argv[2]:
            print(runtime["identifier"], model["identifier"])
            sys.exit(0)
sys.exit("Compatible simulator runtime and device required")
PY
)
stage='create disposable simulator'
device=$(xcrun simctl create "ClipMesh-$family-$(uuidgen)" "$model" "$runtime" 2>/dev/null)
if [[ -n "${MAC_TEST_SIMULATOR_REGISTRY:-}" ]]; then
    printf '%s\n' "$device" >>"$MAC_TEST_SIMULATOR_REGISTRY"
fi
stage='boot disposable simulator'
xcrun simctl bootstatus "$device" -b >/dev/null 2>&1
stage='seed disposable simulator clipboard'
marker="Local preview $(uuidgen)"
printf '%s' "$marker" | xcrun simctl pbcopy "$device" 2>/dev/null
stage='build and exercise offline connection settings'
# Do not launch Simulator.app or attach to an existing simulator pasteboard.
TEST_RUNNER_CLIPMESH_DISPOSABLE_SIMULATOR=1 xcodebuild -project mobile/ClipMesh/ClipMesh.xcodeproj -scheme ClipMesh \
    -destination "platform=iOS Simulator,id=$device" -derivedDataPath "$scratch/build" \
    -resultBundlePath "$scratch/result.xcresult" -parallel-testing-enabled NO \
    -only-testing:ClipMeshUITests/ExplicitClipboardUITests/testOfflineConnectionRejectsInvalidAddress \
    CODE_SIGNING_ALLOWED=NO test 2>&1 | awk '
        /error:/ && match($0, /ExplicitClipboardUITests[.]swift:[0-9]+/) {
            print "XCTest failure at " substr($0, RSTART, RLENGTH)
        }
    '
stage='verify one passing UI test'
xcrun xcresulttool get test-results summary --path "$scratch/result.xcresult" 2>/dev/null |
    python3 -c 'import json, sys; r = json.load(sys.stdin); sys.exit(0 if r["passedTests"] == r["totalTestCount"] == 1 else 1)'
stage='verify simulator clipboard preserved'
printf '%s' "$marker" >"$scratch/expected"
xcrun simctl pbpaste "$device" 2>/dev/null | cmp -s "$scratch/expected" -
echo "PASS $family invalid connection rejected and clipboard preserved"
