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

echo "[INFO] Running cargo-mutants on critical modules..."
cargo mutants \
    --file src/wayland_wire.rs \
    --file src/storage.rs \
    --file src/sandbox.rs \
    --file src/seccomp.rs \
    --baseline=skip

echo "================================================================="
echo "   [PASS] Mutation Testing Gate completed with 0 missed mutants"
echo "================================================================="
