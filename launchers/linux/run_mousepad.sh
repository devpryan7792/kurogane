#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build"
CARTRIDGE_IMG="${BUILD_DIR}/cartridge_mousepad_arch.img"

if [[ ! -f "${CARTRIDGE_IMG}" ]]; then
    if [[ -f "${BUILD_DIR}/cartridge_mousepad.img" ]]; then
        CARTRIDGE_IMG="${BUILD_DIR}/cartridge_mousepad.img"
    else
        echo "Error: Mousepad cartridge image not found in ${BUILD_DIR}." >&2
        exit 1
    fi
fi

KERNEL=""
INITRD=""
for cand in "${BUILD_DIR}/initramfs-linux.img" "/var/lib/kurogane/rootfs/boot/initramfs-linux.img" "/boot/initramfs-linux.img"; do
    if [[ -f "${cand}" ]]; then
        INITRD="${cand}"
        break
    fi
done
for cand in "/var/lib/kurogane/rootfs/boot/vmlinuz-linux" "/boot/vmlinuz-linux"; do
    if [[ -f "${cand}" ]]; then
        KERNEL="${cand}"
        break
    fi
done

if [[ -z "${KERNEL}" || -z "${INITRD}" ]]; then
    echo "Error: Kernel or initramfs not found." >&2
    exit 1
fi

if [[ $EUID -eq 0 && -n "${SUDO_USER:-}" ]]; then
    SUDO_UID=$(id -u "${SUDO_USER}")
    export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/${SUDO_UID}}"
fi

KVM_FLAGS=()
if [[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]]; then
    KVM_FLAGS=(-enable-kvm -cpu host)
else
    KVM_FLAGS=(-cpu qemu64)
fi

ESCAPED_IMG="${CARTRIDGE_IMG//,/,,}"

echo "============================================================"
echo "Starting Kurogane OS — Text Editor (Mousepad - Arch glibc)"
echo "Cartridge: ${CARTRIDGE_IMG}"
echo "Kernel:    ${KERNEL}"
echo "Initrd:    ${INITRD}"
echo "============================================================"

exec qemu-system-x86_64 \
    "${KVM_FLAGS[@]}" \
    -kernel "${KERNEL}" \
    -initrd "${INITRD}" \
    -drive "file=${ESCAPED_IMG},format=raw,if=virtio,readonly=on" \
    -vga virtio \
    -netdev user,id=net0 \
    -device virtio-net-pci,netdev=net0 \
    -append "console=tty1 console=ttyS0 root=/dev/vda rootfstype=erofs init=/init" \
    -usb -device usb-tablet \
    -m 1024M \
    -display gtk \
    -serial stdio
