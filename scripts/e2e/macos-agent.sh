#!/usr/bin/env bash
set -euo pipefail
if [[ $(uname -s) != Darwin ]]; then
    echo 'macOS pasteboard services are required' >&2
    exit 1
fi
# Shared Mac allocations start with an empty home and may have no Rust toolchain.
if ! command -v cargo >/dev/null; then
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    case $(uname -m) in
        arm64) arch=aarch64; digest=20ef5516c31b1ac2290084199ba77dbbcaa1406c45c1d978ca68558ef5964ef5 ;;
        x86_64) arch=x86_64; digest=9c331076f62b4d0edeae63d9d1c9442d5fe39b37b05025ec8d41c5ed35486496 ;;
        *) echo 'Install Rust for this Mac architecture' >&2; exit 1 ;;
    esac
    installer="$scratch/rustup-init"
    stage='fetch Rust installer'
    trap 'echo "FAIL macOS: $stage" >&2' ERR
    curl -fsL "https://static.rust-lang.org/rustup/archive/1.28.2/$arch-apple-darwin/rustup-init" -o "$installer"
    stage='verify Rust installer'
    actual=$(shasum -a 256 "$installer")
    [[ ${actual%% *} == "$digest" ]]
    stage='prepare task-local Rust toolchain'
    chmod 700 "$installer"
    export RUSTUP_HOME="$scratch/rustup" CARGO_HOME="$scratch/cargo"
    "$installer" -y --no-modify-path --profile minimal --default-toolchain stable >/dev/null 2>&1
    export PATH="$CARGO_HOME/bin:$PATH"
    trap - ERR
fi
# The test target is macOS-only. Require its pass count as well as Cargo's exit status.
if cargo test --locked -p clipmesh-agent --test macos_local_copy 2>/dev/null |
    grep -E '^test result: ok\. 1 passed;' >/dev/null; then
    echo 'PASS macOS local-only copy and persistent outbox'
else
    echo 'FAIL macOS local-only copy and persistent outbox (requires Rust and native pasteboard services)' >&2
    exit 1
fi
