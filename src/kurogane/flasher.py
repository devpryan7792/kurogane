"""
Kurogane OS Safe USB / Block Device Flasher Engine.
Enforces strict safety checks against host drive destruction even in --dry-run mode.
"""

import glob
import os
import re
import stat
import subprocess
import sys
import tempfile
from typing import List, Optional, Set

from . import composer


def _sysfs_parent_disk(dev_name: str) -> str:
    """Resolve the parent whole-disk kernel name for a block device or partition."""
    sys_path = f"/sys/class/block/{dev_name}"
    if os.path.exists(sys_path):
        real_sys = os.path.realpath(sys_path)
        if os.path.isfile(os.path.join(real_sys, "partition")):
            return os.path.basename(os.path.dirname(real_sys))
        return os.path.basename(real_sys)

    # Pure lexical fallback when sysfs is unavailable (e.g. unit tests)
    nvme_m = re.match(r"^(nvme\d+n\d+|mmcblk\d+|loop\d+|nbd\d+)p\d+$", dev_name)
    if nvme_m:
        return nvme_m.group(1)
    sd_m = re.match(r"^([a-z]+)\d+$", dev_name)
    if sd_m:
        return sd_m.group(1)
    return dev_name


def _related_block_names(dev_name: str) -> Set[str]:
    """Return kernel names covering the device, its parent disk, and sibling partitions/holders."""
    parent = _sysfs_parent_disk(dev_name)
    related = {dev_name, parent}

    parent_sys = f"/sys/block/{parent}"
    if os.path.isdir(parent_sys):
        for entry in os.listdir(parent_sys):
            sub = os.path.join(parent_sys, entry)
            if os.path.isdir(sub) and os.path.isfile(os.path.join(sub, "partition")):
                related.add(entry)
                holders_dir = os.path.join(sub, "holders")
                if os.path.isdir(holders_dir):
                    related.update(os.listdir(holders_dir))
        holders_dir = os.path.join(parent_sys, "holders")
        if os.path.isdir(holders_dir):
            related.update(os.listdir(holders_dir))
    return related


def _mount_entries() -> List[tuple[str, str]]:
    """Read (real_device_path, mountpoint) pairs from /proc/mounts."""
    entries: List[tuple[str, str]] = []
    try:
        with open("/proc/mounts", "r", encoding="utf-8") as f:
            for line in f:
                parts = line.split()
                if len(parts) >= 2:
                    entries.append((os.path.realpath(parts[0]), parts[1]))
    except OSError:
        pass
    return entries


def _mapper_slave_names(mapper_real_dev: str) -> Set[str]:
    """Resolve backing physical block device names for LVM/LUKS /dev/dm-* targets."""
    names: Set[str] = set()
    base = os.path.basename(mapper_real_dev)
    if not base.startswith("dm-"):
        return names
    stack = [base]
    seen: Set[str] = set()
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        names.add(cur)
        slaves_dir = f"/sys/class/block/{cur}/slaves"
        if os.path.isdir(slaves_dir):
            for slave in os.listdir(slaves_dir):
                names.add(slave)
                if slave.startswith("dm-"):
                    stack.append(slave)
    return names


def is_device_mounted(device: str, mounts: Optional[List[tuple[str, str]]] = None) -> bool:
    """
    Check if device, its parent disk, any sibling partition, or any LVM/LUKS holder
    is currently mounted. Avoids prefix collisions (e.g. /dev/sda1 vs /dev/sda10).
    """
    real_dev = os.path.realpath(device)
    target_name = os.path.basename(real_dev)
    related_names = _related_block_names(target_name)
    related_parents = {_sysfs_parent_disk(n) for n in related_names}

    for mount_dev, _mp in (mounts if mounts is not None else _mount_entries()):
        if not mount_dev.startswith("/dev/"):
            continue
        mount_name = os.path.basename(mount_dev)
        if mount_name == target_name or mount_name in related_names:
            return True
        if _sysfs_parent_disk(mount_name) in related_parents:
            return True
        if mount_name.startswith("dm-"):
            slave_names = _mapper_slave_names(mount_dev)
            if slave_names & related_names or {_sysfs_parent_disk(s) for s in slave_names} & related_parents:
                return True
    return False


def is_host_root_device(device: str, mounts: Optional[List[tuple[str, str]]] = None) -> bool:
    """Return True if device shares a physical disk with the mounted host root filesystem."""
    real_dev = os.path.realpath(device)
    target_name = os.path.basename(real_dev)
    related_names = _related_block_names(target_name)
    related_parents = {_sysfs_parent_disk(n) for n in related_names}

    for mount_dev, mp in (mounts if mounts is not None else _mount_entries()):
        if mp != "/" or not mount_dev.startswith("/dev/"):
            continue
        root_name = os.path.basename(mount_dev)
        if root_name in related_names or _sysfs_parent_disk(root_name) in related_parents:
            return True
        if root_name.startswith("dm-"):
            slave_names = _mapper_slave_names(mount_dev)
            if slave_names & related_names or {_sysfs_parent_disk(s) for s in slave_names} & related_parents:
                return True
    return False


def is_internal_drive(device: str) -> bool:
    """Check if device is an internal fixed drive (NVMe, MMC, VirtIO, or non-removable SATA)."""
    real_dev = os.path.realpath(device)
    dev_name = os.path.basename(real_dev)
    parent_name = _sysfs_parent_disk(dev_name)
    if (
        parent_name.startswith("nvme")
        or parent_name.startswith("pmem")
        or parent_name.startswith("mmcblk")
        or parent_name.startswith("vd")
    ):
        return True

    removable_path = f"/sys/block/{parent_name}/removable"
    if os.path.isfile(removable_path):
        try:
            with open(removable_path, "r", encoding="utf-8") as f:
                return f.read().strip() == "0"
        except OSError:
            return True

    sys_block_dev = f"/sys/class/block/{dev_name}"
    if os.path.exists(sys_block_dev):
        real_sys = os.path.realpath(sys_block_dev)
        for rem in (
            os.path.join(real_sys, "removable"),
            os.path.join(os.path.dirname(real_sys), "removable"),
        ):
            if os.path.isfile(rem):
                try:
                    with open(rem, "r", encoding="utf-8") as f:
                        return f.read().strip() == "0"
                except OSError:
                    return True
    return False


def _get_block_size_bytes(device: str) -> Optional[int]:
    real_dev = os.path.realpath(device)
    dev_name = os.path.basename(real_dev)
    size_path = f"/sys/class/block/{dev_name}/size"
    if os.path.isfile(size_path):
        try:
            with open(size_path, "r", encoding="utf-8") as f:
                return int(f.read().strip()) * 512
        except (OSError, ValueError):
            pass
    try:
        res = subprocess.run(["blockdev", "--getsize64", real_dev], capture_output=True, text=True, timeout=10)
        if res.returncode == 0 and res.stdout.strip().isdigit():
            return int(res.stdout.strip())
    except (OSError, subprocess.SubprocessError):
        pass
    return None


def _validate_target_device(target_device: str, force_internal: bool, require_root: bool) -> Optional[int]:
    """Validate target block device safety invariants. Returns None if safe, else exit code 1."""
    if not os.path.exists(target_device):
        print(f"[kurogane] Error: Target device '{target_device}' does not exist!", file=sys.stderr)
        return 1

    try:
        st = os.stat(target_device)
    except OSError as exc:
        print(f"[kurogane] Error: Cannot stat '{target_device}': {exc}", file=sys.stderr)
        return 1

    if not stat.S_ISBLK(st.st_mode):
        print(f"[kurogane] Error: '{target_device}' is not a block device!", file=sys.stderr)
        return 1

    mounts = _mount_entries()
    if is_host_root_device(target_device, mounts=mounts):
        print(f"[kurogane] CRITICAL ERROR: '{target_device}' belongs to the active HOST ROOT disk!", file=sys.stderr)
        print("[kurogane] Flashing aborted to protect host system.", file=sys.stderr)
        return 1

    if is_device_mounted(target_device, mounts=mounts):
        print(f"[kurogane] Error: Device '{target_device}' (or a sibling/holder partition) is mounted!", file=sys.stderr)
        print("[kurogane] Unmount all partitions before flashing.", file=sys.stderr)
        return 1

    if is_internal_drive(target_device) and not force_internal:
        print(f"[kurogane] SAFETY ERROR: Device '{target_device}' appears to be an internal fixed drive!", file=sys.stderr)
        print("[kurogane] Restricted to removable USB storage to prevent catastrophic data loss.", file=sys.stderr)
        print("[kurogane] Use --force-internal if you genuinely intend to overwrite an internal disk.", file=sys.stderr)
        return 1

    if require_root and os.geteuid() != 0:
        print("[kurogane] Error: Writing to a raw block device requires root privileges (sudo).", file=sys.stderr)
        return 1

    return None


def _write_image_to_block_device(image_path: str, target_device: str, force_internal: bool) -> int:
    """Revalidate safety checks immediately before opening device, verify capacity, write, and refresh partition table."""
    err = _validate_target_device(target_device, force_internal=force_internal, require_root=True)
    if err is not None:
        return err

    img_size = os.path.getsize(image_path)
    blk_size = _get_block_size_bytes(target_device)
    if blk_size is not None and img_size > blk_size:
        print(
            f"[kurogane] Error: Image size ({img_size} bytes) exceeds target device capacity ({blk_size} bytes)!",
            file=sys.stderr,
        )
        return 1

    flags = os.O_WRONLY | getattr(os, "O_EXCL", 0)
    fd = os.open(target_device, flags)
    try:
        # Final stat check on the opened descriptor to eliminate symlink swap TOCTOU
        fd_stat = os.fstat(fd)
        if not stat.S_ISBLK(fd_stat.st_mode):
            print(f"[kurogane] Error: Opened target '{target_device}' is no longer a block device!", file=sys.stderr)
            return 1
        print(f"[kurogane] Writing {img_size // (1024 * 1024)} MiB to {target_device}...")
        with open(image_path, "rb") as src:
            while True:
                chunk = src.read(4 * 1024 * 1024)
                if not chunk:
                    break
                view = memoryview(chunk)
                while view:
                    written = os.write(fd, view)
                    if written <= 0:
                        raise OSError("Short/zero write to block device")
                    view = view[written:]
        os.fsync(fd)
    finally:
        os.close(fd)

    # Best-effort partition table reload diagnostics
    for cmd in (["partprobe", target_device], ["udevadm", "settle"]):
        try:
            res = subprocess.run(cmd, capture_output=True, text=True, timeout=15)
            if res.returncode != 0:
                print(
                    f"[kurogane] [WARN] {' '.join(cmd)} returned {res.returncode}: {res.stderr.strip()}",
                    file=sys.stderr,
                )
        except FileNotFoundError:
            pass
        except subprocess.SubprocessError as exc:
            print(f"[kurogane] [WARN] {' '.join(cmd)} failed: {exc}", file=sys.stderr)
    return 0


def flash_device(
    target_device: str,
    recipes: List[str],
    dry_run: bool = False,
    force_internal: bool = False,
    workdir: Optional[str] = None,
) -> int:
    """Safely flash one or more cartridges to a target USB block device."""
    print("=" * 60)
    print("Kurogane OS — Bare-Metal USB Flashing Engine")
    print(f"Target Device: {target_device} | Dry Run: {dry_run}")
    print(f"Recipes/Images: {', '.join(recipes)}")
    print("=" * 60)

    if not recipes:
        print("[kurogane] Error: At least one recipe or cartridge image is required.", file=sys.stderr)
        return 1

    # Always enforce block-device, mount, root-disk, and internal-drive checks (even on --dry-run)
    err = _validate_target_device(target_device, force_internal=force_internal, require_root=not dry_run)
    if err is not None:
        return err

    print("[kurogane] -> Calculating GPT layout & partition offsets...")
    print("  Partition 1: ESP (128MB FAT32, PARTLABEL=CARTBOOT, Bootloader: systemd-boot)")
    for idx, r in enumerate(recipes, 1):
        print(f"  Partition {idx + 1}: Appliance Cartridge (EROFS, PARTLABEL=CART{idx}) -> {r}")
    print(f"  Partition {len(recipes) + 2}: Persistent Data (256MB ext4, PARTLABEL=CARTDATA)")
    print(f"[kurogane] -> Total calculated partition count: {len(recipes) + 2}")

    if dry_run:
        print("=" * 60)
        print("[kurogane] [DRY RUN SUCCESS] Safety checks passed. No data written.")
        print("=" * 60)
        return 0

    print("\nWARNING: ALL DATA ON THE TARGET DEVICE WILL BE PERMANENTLY ERASED!")
    print(f"Target: {target_device}")
    confirm = input("Type 'yes' to confirm writing: ").strip()
    if confirm != "yes":
        print("[kurogane] Flashing aborted by user.")
        return 1

    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    compose_parent = os.path.abspath(workdir) if workdir else os.path.join(repo_root, "build")
    os.makedirs(compose_parent, exist_ok=True)
    with tempfile.NamedTemporaryFile(suffix=".img", dir=compose_parent, delete=True) as tmp:
        temp_img = tmp.name
        print("[kurogane] Composing disk image...")
        composer.compose_disk(temp_img, recipes)
        rc = _write_image_to_block_device(temp_img, target_device, force_internal=force_internal)
        if rc != 0:
            return rc
    print(f"[kurogane] Flashing complete. Bootable Kurogane USB ready on {target_device}.")
    return 0


def init_hub(
    target_device: str,
    dry_run: bool = False,
    force_internal: bool = False,
    workdir: Optional[str] = None,
) -> int:
    """Format and initialize a USB drive as a Dynamic Cartridge Hub (Mode 2)."""
    print("=" * 60)
    print("Kurogane OS — Dynamic Hub Initializer (Mode 2)")
    print(f"Target Device: {target_device} | Dry Run: {dry_run}")
    print("=" * 60)

    err = _validate_target_device(target_device, force_internal=force_internal, require_root=not dry_run)
    if err is not None:
        return err

    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    build_dir = os.path.join(repo_root, "build")

    print("[kurogane] -> Calculating GPT layout & partition offsets...")
    print("  Partition 1: ESP (256MB FAT32, PARTLABEL=CARTBOOT, Type=EF00, Bootloader: systemd-boot)")
    print("  Partition 2: Hub Storage (exFAT, PARTLABEL=CARTRIDGES, Type=0700, Remainder of drive)")
    print("[kurogane] -> Dynamic Hub Payload Structure:")
    print("  /cartridges/           (Drop-in directory for *.img EROFS cartridges)")
    print("  /data/data.img         (Sparse 512MB ext4 loop filesystem for POSIX persistence)")

    if dry_run:
        print("=" * 60)
        print("[kurogane] [DRY RUN SUCCESS] Safety checks passed and Hub layout calculated. No data written.")
        print("=" * 60)
        return 0

    cart_candidates = [
        os.path.join(build_dir, "cartridge_workstation-dev_arch.img"),
        os.path.join(build_dir, "cartridge_foot_arch.img"),
        os.path.join(build_dir, "cartridge_vlc_arch.img"),
    ]
    cartridges = [c for c in cart_candidates if os.path.isfile(c) and os.path.getsize(c) > 0]
    if not cartridges:
        cartridges = [c for c in sorted(glob.glob(os.path.join(build_dir, "cartridge_*.img"))) if os.path.getsize(c) > 0]
    if not cartridges:
        print(
            f"[kurogane] Error: No built cartridge images found in {build_dir}. "
            "Run './kurogane build recipes/<recipe>.yaml' before init-hub.",
            file=sys.stderr,
        )
        return 1

    print("\nWARNING: ALL DATA ON THE TARGET DEVICE WILL BE PERMANENTLY ERASED!")
    print(f"Target: {target_device}")
    confirm = input("Type 'yes' to confirm writing: ").strip()
    if confirm != "yes":
        print("[kurogane] Operation aborted by user.")
        return 1

    compose_parent = os.path.abspath(workdir) if workdir else build_dir
    os.makedirs(compose_parent, exist_ok=True)
    with tempfile.NamedTemporaryFile(suffix=".img", dir=compose_parent, delete=True) as tmp:
        temp_img = tmp.name
        print("[kurogane] Composing Dynamic Hub disk image...")
        composer.compose_hub_disk(temp_img, cartridges)
        rc = _write_image_to_block_device(temp_img, target_device, force_internal=force_internal)
        if rc != 0:
            return rc
    print(f"[kurogane] Flashing complete. Dynamic Hub USB drive ready on {target_device}.")
    return 0
