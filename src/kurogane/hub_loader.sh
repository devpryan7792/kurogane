#!/usr/bin/ash
# ==============================================================================
# Kurogane OS — Dynamic Hub Bootstrap Loader & Provisioner
# Scans exFAT CARTRIDGES partition, renders TTY text boot menu,
# loop-mounts chosen cartridge, attaches sparse ext4 data persistence,
# and hands off execution to the appliance /init.
# ==============================================================================

export PATH="/usr/bin:/bin:/usr/sbin:/sbin"

# ------------------------------------------------------------------------------
# Mode A: Automated Hub Provisioning / Population Mode
# ------------------------------------------------------------------------------
if grep -Eq '(^|[[:space:]])(kurogane_populate|cartilage_populate)=1([[:space:]]|$)' /proc/cmdline; then
    echo "[hub-populator] Initializing Dynamic Hub exFAT payload..."
    mkdir -p /proc /sys /dev /run /host /mnt/target
    mountpoint -q /proc || mount -t proc proc /proc || { echo "[hub-populator] ERROR: failed to mount /proc" >&2; exit 1; }
    mountpoint -q /sys || mount -t sysfs sys /sys || { echo "[hub-populator] ERROR: failed to mount /sys" >&2; exit 1; }
    mountpoint -q /dev || mount -t devtmpfs devtmpfs /dev || { echo "[hub-populator] ERROR: failed to mount /dev" >&2; exit 1; }

    modprobe exfat 2>/dev/null || true
    modprobe 9p 2>/dev/null || true
    modprobe 9pnet_virtio 2>/dev/null || true

    echo "[hub-populator] Mounting host 9p staging filesystem..."
    if ! mount -t 9p -o trans=virtio,version=9p2000.L hosthub /host && \
       ! mount -t 9p -o trans=virtio hosthub /host; then
        echo "[hub-populator] ERROR: failed to mount hosthub 9p share" >&2
        exit 1
    fi

    # Discover exFAT target block device safely instead of hardcoding /dev/vda
    TARGET_DEV=""
    for i in $(seq 1 30); do
        if command -v blkid >/dev/null 2>&1; then
            TARGET_DEV=$(blkid -L CARTRIDGES 2>/dev/null || true)
            [ -n "$TARGET_DEV" ] && break
        fi
        for d in /dev/vd*[0-9] /dev/sd*[0-9] /dev/vd* /dev/sd*; do
            [ -b "$d" ] || continue
            if command -v blkid >/dev/null 2>&1; then
                fstype=$(blkid -s TYPE -o value "$d" 2>/dev/null || true)
                if [ "$fstype" = "exfat" ]; then
                    TARGET_DEV="$d"
                    break 2
                fi
            fi
        done
        sleep 0.1
    done

    if [ -z "$TARGET_DEV" ]; then
        echo "[hub-populator] ERROR: Could not discover target exFAT block device!" >&2
        umount /host || true
        exit 1
    fi

    echo "[hub-populator] Mounting target exFAT device (${TARGET_DEV})..."
    if ! mount -t exfat "$TARGET_DEV" /mnt/target && ! mount "$TARGET_DEV" /mnt/target; then
        echo "[hub-populator] ERROR: failed to mount ${TARGET_DEV}" >&2
        umount /host || true
        exit 1
    fi

    mkdir -p /mnt/target/cartridges /mnt/target/data || {
        echo "[hub-populator] ERROR: failed creating target directories" >&2
        umount /mnt/target || true
        umount /host || true
        exit 1
    }

    if [ -d /host/cartridges ]; then
        echo "[hub-populator] Copying cartridges from host staging..."
        set -- /host/cartridges/*
        if [ -e "$1" ]; then
            cp -a /host/cartridges/* /mnt/target/cartridges/ || {
                echo "[hub-populator] ERROR: failed copying cartridges" >&2
                sync
                umount /mnt/target || true
                umount /host || true
                exit 1
            }
        fi
    fi

    if [ -d /host/data ]; then
        echo "[hub-populator] Copying persistent data structures..."
        set -- /host/data/*
        if [ -e "$1" ]; then
            cp -a /host/data/* /mnt/target/data/ || {
                echo "[hub-populator] ERROR: failed copying persistent data" >&2
                sync
                umount /mnt/target || true
                umount /host || true
                exit 1
            }
        fi
    fi

    sync
    if ! umount /mnt/target; then
        echo "[hub-populator] ERROR: failed to cleanly unmount /mnt/target" >&2
        exit 1
    fi
    if ! umount /host; then
        echo "[hub-populator] ERROR: failed to cleanly unmount /host" >&2
        exit 1
    fi

    echo "[hub-populator] Payload sync complete. Powering off..."
    poweroff -f
fi

# ------------------------------------------------------------------------------
# Mode B: Runtime Hub Bootstrap & Interactive TTY Selection
# ------------------------------------------------------------------------------
TARGET_SYSROOT="${1:-/sysroot}"

if [ -z "${CALLED_AS_HOOK:-}" ]; then
    mkdir -p /proc /sys /dev /run /sysroot
    mountpoint -q /proc || mount -t proc proc /proc
    mountpoint -q /sys || mount -t sysfs sys /sys
    mountpoint -q /dev || mount -t devtmpfs devtmpfs /dev
    mountpoint -q /run || mount -t tmpfs -o mode=0755,nodev,nosuid tmpfs /run
fi

echo "[hub-loader] Probing block devices for CARTRIDGES partition..."

CARTRIDGES_DEV=""
for i in $(seq 1 50); do
    if command -v blkid >/dev/null 2>&1; then
        CARTRIDGES_DEV=$(blkid -L CARTRIDGES 2>/dev/null || true)
        if [ -n "$CARTRIDGES_DEV" ]; then
            break
        fi
    fi

    if [ -b "/dev/disk/by-label/CARTRIDGES" ]; then
        CARTRIDGES_DEV="/dev/disk/by-label/CARTRIDGES"
        break
    fi

    for d in /dev/vd*[0-9] /dev/sd*[0-9] /dev/nvme*n*p* /dev/vd* /dev/sd*; do
        if [ -b "$d" ]; then
            lbl=$(blkid -s LABEL -o value "$d" 2>/dev/null || true)
            if [ "$lbl" = "CARTRIDGES" ]; then
                CARTRIDGES_DEV="$d"
                break 2
            fi
        fi
    done

    sleep 0.1
done

fail_boot() {
    echo "[hub-loader] FATAL: $1" >&2
    if grep -qw "kurogane.debug_shell=1" /proc/cmdline 2>/dev/null; then
        echo "[hub-loader] kurogane.debug_shell=1 set; dropping to emergency shell..." >&2
        exec sh
    fi
    echo "[hub-loader] Halting appliance (set kurogane.debug_shell=1 for recovery shell)." >&2
    poweroff -f 2>/dev/null || reboot -f 2>/dev/null || exit 1
}

if [ -z "$CARTRIDGES_DEV" ]; then
    echo "[hub-loader] ERROR: Could not locate partition labeled 'CARTRIDGES'!" >&2
    echo "[hub-loader] Available block devices:" >&2
    blkid 2>/dev/null || ls -l /dev/sd* /dev/vd* 2>/dev/null || true
    fail_boot "missing CARTRIDGES partition"
fi

echo "[hub-loader] Found CARTRIDGES partition: ${CARTRIDGES_DEV}"

HUB_MNT="/run/hub"
mkdir -p "$HUB_MNT"
modprobe exfat 2>/dev/null || true

if ! mount -t exfat "$CARTRIDGES_DEV" "$HUB_MNT" 2>/dev/null && \
   ! mount "$CARTRIDGES_DEV" "$HUB_MNT" 2>/dev/null; then
    fail_boot "failed to mount ${CARTRIDGES_DEV} as exFAT"
fi

CARTRIDGE_DIR="${HUB_MNT}/cartridges"
if [ ! -d "$CARTRIDGE_DIR" ]; then
    fail_boot "cartridge directory ${CARTRIDGE_DIR} not found"
fi

set -- "$CARTRIDGE_DIR"/*.img
if [ ! -f "$1" ]; then
    echo "[hub-loader] Place at least one compiled cartridge into /cartridges/ on the exFAT drive." >&2
    fail_boot "no cartridge images (*.img) found in ${CARTRIDGE_DIR}"
fi

TOTAL_CARTRIDGES=$#
CHOSEN_IMG=""

TTY_DEV="/dev/console"
if [ -w "/dev/tty1" ]; then
    TTY_DEV="/dev/tty1"
elif [ -w "/dev/ttyS0" ]; then
    TTY_DEV="/dev/ttyS0"
fi

if [ "$TOTAL_CARTRIDGES" -eq 1 ]; then
    CHOSEN_IMG="$1"
    echo "[hub-loader] Single cartridge detected: $(basename "$CHOSEN_IMG") (auto-booting)" > "$TTY_DEV"
else
    {
        printf "\033[2J\033[H"
        printf "\033[1;36m============================================================\033[0m\n"
        printf "\033[1;37m                  KUROGANE OS — DYNAMIC HUB                 \033[0m\n"
        printf "\033[1;34m            Declarative Appliance Loopback Loader           \033[0m\n"
        printf "\033[1;36m============================================================\033[0m\n\n"
        printf "\033[1;33mAvailable Cartridges:\033[0m\n"

        idx=1
        for img in "$@"; do
            bname=$(basename "$img")
            appname=$(echo "$bname" | sed -e 's/cartridge_//' -e 's/\.img//' -e 's/_arch//' -e 's/_alpine//')
            printf "  \033[1;32m[%d]\033[0m %-22s (\033[0;37m%s\033[0m)\n" "$idx" "$appname" "$bname"
            idx=$((idx + 1))
        done

        printf "\n\033[1;36m------------------------------------------------------------\033[0m\n"
        printf "Select cartridge [1-%d] (default: 1 in 3s): " "$TOTAL_CARTRIDGES"
    } > "$TTY_DEV"

    CHOICE=""
    if read -t 3 -r CHOICE < "$TTY_DEV" 2>/dev/null; then
        :
    else
        CHOICE=""
    fi

    case "$CHOICE" in
        ''|*[!0-9]*) CHOICE=1 ;;
        *)
            if [ "$CHOICE" -lt 1 ] || [ "$CHOICE" -gt "$TOTAL_CARTRIDGES" ]; then
                CHOICE=1
            fi
            ;;
    esac

    cur=1
    for img in "$@"; do
        if [ "$cur" -eq "$CHOICE" ]; then
            CHOSEN_IMG="$img"
            break
        fi
        cur=$((cur + 1))
    done

    printf "\n[hub-loader] Booting cartridge [%s]: %s\n\n" "$CHOICE" "$(basename "$CHOSEN_IMG")" > "$TTY_DEV"
fi

mkdir -p "$TARGET_SYSROOT"
modprobe loop 2>/dev/null || true
modprobe erofs 2>/dev/null || true

ROOT_MOUNT_DEV="$CHOSEN_IMG"
ROOT_MOUNT_OPTS="loop,ro"
VERITY_SIDECAR="${CHOSEN_IMG}.verity.json"
if [ -f "$VERITY_SIDECAR" ]; then
    echo "[hub-loader] Verifying dm-verity sidecar: ${VERITY_SIDECAR}"
    if ! command -v veritysetup >/dev/null 2>&1; then
        fail_boot "dm-verity sidecar present but veritysetup binary is missing"
    fi
    ROOT_HASH="$(sed -n 's/.*"root_hash"[[:space:]]*:[[:space:]]*"\([0-9a-fA-F]\{64\}\)".*/\1/p' "$VERITY_SIDECAR" | head -n1)"
    HASH_OFFSET="$(sed -n 's/.*"hash_offset"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$VERITY_SIDECAR" | head -n1)"
    if [ -z "$ROOT_HASH" ] || [ -z "$HASH_OFFSET" ]; then
        fail_boot "invalid dm-verity sidecar ${VERITY_SIDECAR}"
    fi
    LOOP_DEV="$(losetup -f --show -r "$CHOSEN_IMG")" || fail_boot "failed to attach loop device for ${CHOSEN_IMG}"
    if ! veritysetup open "$LOOP_DEV" kurogane-root "$LOOP_DEV" "$ROOT_HASH" --hash-offset="$HASH_OFFSET"; then
        losetup -d "$LOOP_DEV" 2>/dev/null || true
        fail_boot "dm-verity verification failed for ${CHOSEN_IMG}"
    fi
    ROOT_MOUNT_DEV="/dev/mapper/kurogane-root"
    ROOT_MOUNT_OPTS="ro"
fi

echo "[hub-loader] Mounting $(basename "$CHOSEN_IMG") to ${TARGET_SYSROOT} (EROFS, ro)..."
if ! mount -t erofs -o "$ROOT_MOUNT_OPTS" "$ROOT_MOUNT_DEV" "$TARGET_SYSROOT"; then
    fail_boot "failed to mount ${ROOT_MOUNT_DEV} to ${TARGET_SYSROOT}"
fi

PERSIST_IMG="${HUB_MNT}/data/data.img"
if [ -f "$PERSIST_IMG" ]; then
    echo "[hub-loader] Found persistent data loop file: ${PERSIST_IMG}"
    mkdir -p "${TARGET_SYSROOT}/data"
    if mountpoint -q "${TARGET_SYSROOT}/data" 2>/dev/null; then
        echo "[hub-loader] ${TARGET_SYSROOT}/data already mounted; skipping re-mount."
    else
        modprobe ext4 2>/dev/null || true
        if mount -t ext4 -o loop,rw "$PERSIST_IMG" "${TARGET_SYSROOT}/data" 2>/dev/null; then
            echo "[hub-loader] Mounted persistent storage: ${TARGET_SYSROOT}/data (ext4, rw)"
        else
            echo "[hub-loader] WARNING: Failed to mount ${PERSIST_IMG} to ${TARGET_SYSROOT}/data!" >&2
        fi
    fi
fi

echo "[hub-loader] Appliance rootfs preparation complete."

if [ -z "${CALLED_AS_HOOK:-}" ]; then
    echo "[hub-loader] Handing off PID 1 via switch_root..."
    exec switch_root "$TARGET_SYSROOT" /init
fi
