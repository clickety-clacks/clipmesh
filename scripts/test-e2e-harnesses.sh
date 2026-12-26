#!/usr/bin/env bash
# Exercise revision selection, archive extraction and dispatch independently of native services.
set -euo pipefail
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fixture="$scratch/fixture"
mkdir -p "$fixture/scripts/e2e"
cp "$(dirname "$0")/build-e2e-harnesses" "$fixture/scripts/"
git -C "$fixture" init --quiet
journeys=(hub linux-agent deployment macos-agent ios ipados)
for journey in "${journeys[@]}"; do
    # A distinct receipt identifies the script that actually ran inside the archive.
    printf 'cat release\necho %s\nexit "${JOURNEY_STATUS:-0}"\n' "$journey" > "$fixture/scripts/e2e/$journey.sh"
done
echo selected > "$fixture/release"
git -C "$fixture" add .
commit_fixture() {
    git -C "$fixture" -c user.name=Fixture -c user.email=fixture@example.invalid commit --quiet -m "$1"
}
commit_fixture selected
revision=$(git -C "$fixture" rev-parse HEAD)
echo newer > "$fixture/release"
git -C "$fixture" add release
commit_fixture newer

bundle="$scratch/harnesses"
"$fixture/scripts/build-e2e-harnesses" "$bundle" --revision "$revision"
for journey in "${journeys[@]}"; do
    harness="$bundle/$journey/org-e2e"
    export ORG_E2E_INPUTS="$harness/inputs"
    [[ $(cat "$ORG_E2E_INPUTS/revision") == "$revision" ]]
    for expected_status in 0 23; do
        work="$scratch/run-$journey-$expected_status"
        mkdir "$work"
        status=0
        (cd "$work" && JOURNEY_STATUS=$expected_status bash "$harness/journey.sh") > "$work/receipt" || status=$?
        if [[ $status != "$expected_status" ]] || ! printf 'selected\n%s\n' "$journey" | cmp -s - "$work/receipt"; then
            echo "FAIL $journey archived revision, dispatch or exit status" >&2
            exit 1
        fi
    done
done
echo 'PASS all six packaged journey entry points'
