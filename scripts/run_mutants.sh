#!/usr/bin/env bash
# KUROGANE OS - Zero-Theater Mutation Testing Gate
# Requires `cargo-mutants` to be installed; refuses to emit a fake pass when missing.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CRATE_DIR="${REPO_ROOT}/crates/kurogane-init"

echo "================================================================="
echo "   KUROGANE TIER-1 MUTATION TESTING COVERAGE GATE"
echo "================================================================="

cd "${CRATE_DIR}"

if ! command -v cargo-mutants >/dev/null 2>&1; then
    echo "[ERROR] cargo-mutants is not installed on PATH." >&2
    echo "[ERROR] Install with: cargo install cargo-mutants" >&2
    exit 1
fi

echo "[INFO] Running cargo-mutants across all kurogane-init modules..."
cargo mutants \
    --file src/lib.rs \
    --file src/main.rs \
    --file src/event_loop.rs \
    --file src/signals.rs \
    --file src/timer.rs \
    --file src/sandbox.rs \
    --file src/seccomp.rs \
    --file src/wayland_wire.rs \
    --file src/wayland_engine.rs \
    --file src/wayland_proxy.rs \
    --file src/storage.rs \
    --file src/hardware.rs \
    --file src/input.rs \
    --file src/tracing.rs \
    --baseline=skip

echo "================================================================="
echo "   [PASS] Mutation Testing Gate completed with 0 missed mutants"
echo "================================================================="
