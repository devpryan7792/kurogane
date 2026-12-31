#!/usr/bin/env bash
# ==============================================================================
# Kurogane OS Architectural Verification Suite - SPEC Task 21
# Seccomp-BPF Hardened Denylist + Argument-Filter Confinement Test Harness
# (Note: uses hardened denylist with clone/ioctl arg filters, NOT a full whitelist.)
# ==============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
INIT_BIN="${REPO_ROOT}/crates/kurogane-init/target/release/kurogane-init"

echo "================================================================="
echo "   [SPEC Task 21] Seccomp-BPF Hardened Denylist Confinement Test"
echo "================================================================="

if [[ ! -x "${INIT_BIN}" ]]; then
    echo "==> Building kurogane-init release binary..."
    cargo build --release --manifest-path "${REPO_ROOT}/crates/kurogane-init/Cargo.toml"
fi

echo "==> [1] Verifying Authorized Syscall Path..."
OUTPUT=$("${INIT_BIN}" --test-seccomp allowed)
if echo "${OUTPUT}" | grep -q "ALLOWED_SUCCESS"; then
    echo "  [PASS] Authorized syscalls executed cleanly without restriction."
else
    echo "  [FAIL] Authorized syscall failed: ${OUTPUT}"
    exit 1
fi

BANNED_SYSCALLS=("ptrace" "reboot" "keyctl" "bpf" "io_uring" "unshare" "setns" "userfaultfd" "mount" "process_vm_readv" "clone_newuser" "clone_newnet" "tiocsti" "tioclinux" "pidfd_getfd" "fsopen" "chroot")

STAGE_IDX=2
for sc in "${BANNED_SYSCALLS[@]}"; do
    echo "==> [${STAGE_IDX}] Verifying Banned Syscall/Arg Kill: ${sc}..."
    set +e
    "${INIT_BIN}" --test-seccomp "${sc}" >/dev/null 2>&1
    EXIT_CODE=$?
    set -e

    # Exit code 159 = 128 + 31 (SIGSYS). Do NOT accept SIGSEGV (139) or SIGABRT (134).
    if [[ ${EXIT_CODE} -eq 159 ]]; then
        echo "  [PASS] '${sc}' instantly killed process with SIGSYS (exit code ${EXIT_CODE})."
    else
        echo "  [FAIL] '${sc}' did not terminate with SIGSYS (159)! (exit code: ${EXIT_CODE})"
        exit 1
    fi
    STAGE_IDX=$((STAGE_IDX + 1))
done

echo "==> [${STAGE_IDX}] Verifying clone3 returns ENOSYS..."
CLONE3_OUT=$("${INIT_BIN}" --test-seccomp clone3)
if echo "${CLONE3_OUT}" | grep -q "CLONE3_ENOSYS_BLOCKED"; then
    echo "  [PASS] clone3 rejected with ENOSYS (forces fallback to inspected clone)."
else
    echo "  [FAIL] clone3 was not blocked with ENOSYS: ${CLONE3_OUT}"
    exit 1
fi

echo "================================================================="
echo "   [SUCCESS] Seccomp-BPF Hardened Denylist Confinement VERIFIED"
echo "================================================================="
