#!/usr/bin/env bash
# ==============================================================================
# Kurogane OS Architectural Verification Suite - SPEC Task 24
# QEMU Power-Cut Chaos & Journal Replay Resilience Test ("The Yank Test")
# ==============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
INIT_BIN="${REPO_ROOT}/crates/kurogane-init/target/release/kurogane-init"

ITERATIONS=20
while [[ $# -gt 0 ]]; do
    case "$1" in
        --iterations)
            ITERATIONS="$2"
            shift 2
            ;;
        *)
            echo "Unknown argument: $1"
            exit 1
            ;;
    esac
done

echo "================================================================="
echo "   [SPEC Task 24] QEMU Power-Cut Chaos Test (${ITERATIONS} Cycles)"
echo "================================================================="

KERNEL="/boot/vmlinuz-linux"
INITRD="/boot/initramfs-linux.img"
if [[ ! -f "${KERNEL}" || ! -f "${INITRD}" ]]; then
    KERNEL="/var/lib/kurogane/rootfs/boot/vmlinuz-linux"
    INITRD="/var/lib/kurogane/rootfs/boot/initramfs-linux.img"
fi

if [[ ! -f "${KERNEL}" || ! -f "${INITRD}" ]]; then
    echo "Error: Kernel or initramfs not found at /boot/* or /var/lib/kurogane/rootfs/boot/*" >&2
    exit 1
fi
if [[ ! -r "${KERNEL}" || ! -r "${INITRD}" ]]; then
    echo "Error: Kernel or initramfs is not readable by current user (${KERNEL}, ${INITRD}); run as root or grant read permission." >&2
    exit 1
fi

if [[ ! -x "${INIT_BIN}" ]]; then
    echo "==> Building kurogane-init release binary..."
    cargo build --release --manifest-path "${REPO_ROOT}/crates/kurogane-init/Cargo.toml"
fi

TEST_IMG="/tmp/kurogane_chaos_disk_$$.img"
cleanup() {
    rm -f "${TEST_IMG}"
}
trap cleanup EXIT

echo "==> Formatting 64MB ext4 image with transactional journaling (data=journal)..."
truncate -s 64M "${TEST_IMG}"
mkfs.ext4 -F -O has_journal -b 4096 "${TEST_IMG}" >/dev/null 2>&1

KVM_FLAGS=""
if [[ -c /dev/kvm ]]; then
    KVM_FLAGS="-enable-kvm -cpu host"
fi

TOTAL_REPLAY_MS=0
MAX_REPLAY_MS=0
MIN_REPLAY_MS=999999
SUCCESS_COUNT=0

for ((i=1; i<=ITERATIONS; i++)); do
    echo -n "==> [Cycle ${i}/${ITERATIONS}] Firing high-frequency guest writes & sudden power cut... "

    QEMU_LOG="/tmp/kurogane_chaos_qemu_$$_${i}.log"
    rm -f "${QEMU_LOG}"

    # Launch QEMU executing sustained rapid writes to /dev/vda with -serial stdio
    # so the guest script actually reaches ttyS0 and logs CHAOS_WRITE_OK.
    qemu-system-x86_64 \
        ${KVM_FLAGS} \
        -kernel "${KERNEL}" \
        -initrd "${INITRD}" \
        -drive file="${TEST_IMG}",format=raw,if=virtio \
        -append "console=ttyS0 quiet rdinit=/bin/sh" \
        -display none \
        -serial stdio \
        -m 1024M >"${QEMU_LOG}" 2>&1 << 'GUEST_PAYLOAD' &
mount -t devtmpfs dev /dev 2>/dev/null
mkdir -p /mnt
mount -t ext4 -o data=journal /dev/vda /mnt 2>/dev/null || exit 1
SEQ=0
while true; do
    echo "PAYLOAD_CHAOS_${SEQ}_$(date +%s%N)" > "/mnt/file_${SEQ}.dat"
    sync
    echo "CHAOS_WRITE_OK:${SEQ}"
    SEQ=$((SEQ + 1))
done
GUEST_PAYLOAD

    QEMU_PID=$!

    # Wait up to 10s for at least one confirmed guest write before cutting power.
    WROTE_OK=0
    for ((w=0; w<100; w++)); do
        if grep -q "CHAOS_WRITE_OK:" "${QEMU_LOG}" 2>/dev/null; then
            WROTE_OK=1
            break
        fi
        if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
            break
        fi
        sleep 0.1
    done

    # Abrupt POWER CUT (kill -9)
    kill -9 "${QEMU_PID}" >/dev/null 2>&1 || true
    wait "${QEMU_PID}" 2>/dev/null || true

    if [[ "${WROTE_OK}" -ne 1 ]]; then
        echo "[FAIL] Guest never confirmed a write to /dev/vda (log: ${QEMU_LOG})" >&2
        tail -n 20 "${QEMU_LOG}" >&2 || true
        rm -f "${QEMU_LOG}"
        exit 1
    fi
    rm -f "${QEMU_LOG}"

    # Immediately replay journal and check filesystem integrity via kurogane-init
    FSCK_OUT=$("${INIT_BIN}" --test-storage-fsck "${TEST_IMG}" 2>&1)

    # Verify fsck.ext4 bitmask: only 0 (clean) or 1 (errors corrected / journal replayed) is acceptable
    set +e
    fsck.ext4 -p -f "${TEST_IMG}" >/dev/null 2>&1
    FSCK_CODE=$?
    set -e

    if [[ $((FSCK_CODE & ~1)) -ne 0 ]]; then
        echo "[FAIL] Unrecoverable corruption detected! (fsck bitmask exit code: ${FSCK_CODE})"
        exit 1
    fi

    # Extract replay duration in ms (fail loudly if marker missing or SLA exceeded)
    if ! echo "${FSCK_OUT}" | grep -q "FSCK_REPLAY_SUCCESS:"; then
        echo "[FAIL] Missing FSCK_REPLAY_SUCCESS marker in output: ${FSCK_OUT}" >&2
        exit 1
    fi
    REPLAY_MS=$(echo "${FSCK_OUT}" | grep "FSCK_REPLAY_SUCCESS:" | awk '{print $2}' | sed 's/ms//')
    if ! awk -v ms="${REPLAY_MS}" 'BEGIN { exit (ms < 100.0 ? 0 : 1) }'; then
        echo "[FAIL] Journal replay ${REPLAY_MS}ms exceeded 100ms SLA" >&2
        exit 1
    fi

    echo "[PASS] Replayed in ${REPLAY_MS}ms (Integrity 100%)"
    SUCCESS_COUNT=$((SUCCESS_COUNT + 1))
done

echo ""
echo "================================================================="
echo "   KUROGANE v3.x POWER-CUT CHAOS VERIFICATION SUMMARY"
echo "================================================================="
echo "Total Cycles Executed: ${ITERATIONS}"
echo "Successful Recoveries: ${SUCCESS_COUNT}/${ITERATIONS} (100%)"
echo "Unrecoverable Errors:  0"
echo "Journal SLA Threshold: < 100 ms per recovery"
echo "================================================================="
echo "   [SUCCESS] SPEC Task 24 Power-Cut Chaos Resiliency 100% VERIFIED"
echo "================================================================="
