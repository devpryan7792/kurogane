"""
Kurogane OS Image Composer.
Assembles multiple cartridges into a unified rootless multi-boot UEFI GPT disk image.
"""

import os
import re
import shutil
import subprocess
import tempfile
from typing import Any, Dict, List, Tuple

from . import schema, yaml

_CTRL_RE = re.compile(r"[\x00-\x1f\x7f]")


def _sanitize_boot_field(value: str, field_name: str) -> str:
    """Strip/reject control characters and newlines from systemd-boot config fields."""
    if not isinstance(value, str):
        raise ValueError(f"{field_name} must be a string")
    if _CTRL_RE.search(value):
        raise ValueError(f"{field_name} contains disallowed control characters or newlines")
    return value.strip()


def _escape_qemu_opt_value(value: str) -> str:
    """Escape commas in QEMU key=value option strings."""
    return value.replace(",", ",,")


def _align_size_to_mib_sectors(size: int, sector_size: int, sectors_per_mib: int, label: str) -> int:
    """Convert byte size to sectors rounded up to the nearest MiB boundary."""
    if isinstance(size, bool) or not isinstance(size, int) or size <= 0:
        raise ValueError(f"{label} size must be a positive integer number of bytes, got {size!r}")
    sectors = (size + sector_size - 1) // sector_size
    return ((sectors + sectors_per_mib - 1) // sectors_per_mib) * sectors_per_mib


def _dedupe_entry_name(raw_name: str, seen: set[str]) -> str:
    """Generate a unique, safe systemd-boot entry filename stem."""
    base = re.sub(r"[^a-z0-9_-]", "-", raw_name.lower()).strip("-") or "cartridge"
    candidate = base
    suffix = 2
    while candidate in seen:
        candidate = f"{base}-{suffix}"
        suffix += 1
    seen.add(candidate)
    return candidate


def _locate_boot_artifact(candidates: List[str], description: str) -> str:
    for path in candidates:
        if os.path.isfile(path):
            return path
    raise FileNotFoundError(f"{description} not found (checked: {', '.join(candidates)})")


def _run_checked(cmd: List[str], description: str, timeout: int = 300, **kwargs: Any) -> subprocess.CompletedProcess[str]:
    """Run subprocess capturing stderr on failure for actionable diagnostics."""
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, **kwargs)
    if res.returncode != 0:
        stderr = (res.stderr or "").strip()
        stdout = (res.stdout or "").strip()
        detail = stderr or stdout or f"exit code {res.returncode}"
        raise RuntimeError(f"{description} failed: {detail}")
    return res


def compute_partition_layout(
    esp_size: int,
    data_size: int,
    cartridge_sizes: List[Tuple[str, int]],
    ab_slots: bool = False,
    sector_size: int = 512,
    sectors_per_mib: int = 2048,
) -> Dict[str, Any]:
    """
    Compute 1 MiB-aligned GPT sector offsets for ESP, data, and cartridge slots
    (with optional dual A/B slots).
    """
    if sector_size <= 0 or sectors_per_mib <= 0:
        raise ValueError("sector_size and sectors_per_mib must be positive integers")

    current_sector = sectors_per_mib  # 1 MiB alignment

    esp_sectors = _align_size_to_mib_sectors(esp_size, sector_size, sectors_per_mib, "ESP")
    esp_start = current_sector
    current_sector += esp_sectors

    partitions = []
    for idx, (name, size) in enumerate(cartridge_sizes, 1):
        cart_sectors = _align_size_to_mib_sectors(size, sector_size, sectors_per_mib, f"Cartridge '{name}'")
        if ab_slots:
            partitions.append({"label": f"CART{idx}_A", "start": current_sector, "size": cart_sectors, "slot": "A", "name": name, "idx": idx})
            current_sector += cart_sectors
            partitions.append({"label": f"CART{idx}_B", "start": current_sector, "size": cart_sectors, "slot": "B", "name": name, "idx": idx})
            current_sector += cart_sectors
        else:
            partitions.append({"label": f"CART{idx}", "start": current_sector, "size": cart_sectors, "slot": None, "name": name, "idx": idx})
            current_sector += cart_sectors

    data_sectors = _align_size_to_mib_sectors(data_size, sector_size, sectors_per_mib, "DATA")
    data_start = current_sector
    current_sector += data_sectors

    total_sectors = current_sector + sectors_per_mib
    total_size_bytes = total_sectors * sector_size

    return {
        "esp": {"start": esp_start, "size": esp_sectors},
        "data": {"start": data_start, "size": data_sectors},
        "cartridges": partitions,
        "total_sectors": total_sectors,
        "total_size_bytes": total_size_bytes,
    }


def _collect_cartridge_entries(targets: List[str], build_dir: str) -> List[Tuple[str, str, str]]:
    """Resolve recipes or raw image paths into (unique_entry_stem, sanitized_title, img_path)."""
    cartridge_entries: List[Tuple[str, str, str]] = []
    seen_stems: set[str] = set()

    for target in targets:
        if target.endswith(".yaml") or target.endswith(".yml") or target.endswith(".json"):
            data = yaml.load(target)
            manifest = schema.validate_manifest(data)
            raw_name = manifest["appliance"]["name"]
            desc = manifest["appliance"].get("description", raw_name.capitalize())
            safe_desc = _sanitize_boot_field(desc, "appliance.description") or raw_name.capitalize()
            title = f"Kurogane OS — {safe_desc}"
            engine = manifest["runtime"]["engine"]
            candidates = [
                os.path.join(build_dir, f"cartridge_{raw_name}_{engine}.img"),
                os.path.join(build_dir, f"cartridge_{raw_name}.img"),
                os.path.join(build_dir, f"cartridge_{raw_name}_arch.img"),
                os.path.join(build_dir, f"cartridge_{raw_name}_alpine.img"),
            ]
            img_path = None
            for c in candidates:
                if os.path.isfile(c) and os.path.getsize(c) > 0:
                    img_path = c
                    break
            if not img_path:
                raise FileNotFoundError(
                    f"Cartridge image for recipe {target} not found. Run 'kurogane build {target}' first."
                )
            stem = _dedupe_entry_name(raw_name, seen_stems)
            cartridge_entries.append((stem, title, img_path))
        else:
            img_path = os.path.abspath(target)
            if not os.path.isfile(img_path) or os.path.getsize(img_path) == 0:
                raise FileNotFoundError(f"Cartridge image {target} not found or empty.")
            base = os.path.basename(img_path)
            raw_name = base.replace("cartridge_", "").replace(".img", "").split("_")[0]
            stem = _dedupe_entry_name(raw_name, seen_stems)
            safe_name = _sanitize_boot_field(raw_name.capitalize(), "image name")
            title = f"Kurogane OS — {safe_name}"
            cartridge_entries.append((stem, title, img_path))

    return cartridge_entries


def compose_disk(output_img: str, targets: List[str], ab_slots: bool = False) -> str:
    """Compose a multi-boot UEFI disk image containing the specified cartridges."""
    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    build_dir = os.path.join(repo_root, "build")

    cartridge_entries = _collect_cartridge_entries(targets, build_dir)
    if not cartridge_entries:
        raise ValueError("At least one cartridge image or recipe is required to compose a disk.")

    kernel = _locate_boot_artifact(
        [
            "/var/lib/kurogane/rootfs/boot/vmlinuz-linux",
            "/boot/vmlinuz-linux",
            "/boot/vmlinuz-linux-lts",
            "/boot/vmlinuz-linux-zen",
        ],
        "vmlinuz-linux",
    )
    initrd = _locate_boot_artifact(
        [
            os.path.join(build_dir, "initramfs-linux.img"),
            "/var/lib/kurogane/rootfs/boot/initramfs-linux.img",
            "/boot/initramfs-linux.img",
        ],
        "initramfs-linux.img",
    )
    bootloader = _locate_boot_artifact(
        [
            "/var/lib/kurogane/rootfs/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
            "/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
        ],
        "systemd-bootx64.efi",
    )

    print("=" * 60)
    print(f"[kurogane] Composing Multi-Boot UEFI Disk: {output_img} (A/B slots: {ab_slots})")
    print(f"[kurogane] Kernel: {kernel} | Initrd: {initrd}")
    for idx, (_stem, title, path) in enumerate(cartridge_entries, 1):
        slot_desc = f"CART{idx}_A / CART{idx}_B" if ab_slots else f"CART{idx}"
        print(f"[kurogane] Cartridge {idx} (PARTLABEL={slot_desc}): {title} -> {os.path.basename(path)}")
    print("=" * 60)

    os.makedirs(build_dir, exist_ok=True)
    temp_dir = tempfile.mkdtemp(prefix="kurogane_compose_", dir=build_dir)
    try:
        esp_img = os.path.join(temp_dir, "esp.img")
        data_img = os.path.join(temp_dir, "data.img")
        raw_disk = os.path.join(temp_dir, "disk.raw")

        print("[kurogane] -> Formatting ESP (128MB FAT32)...")
        _run_checked(["mkfs.vfat", "-F", "32", "-n", "CARTBOOT", "-C", esp_img, "131072"], "mkfs.vfat")
        _run_checked(["mmd", "-i", esp_img, "::EFI", "::EFI/BOOT", "::loader", "::loader/entries"], "mmd")
        _run_checked(["mcopy", "-i", esp_img, bootloader, "::EFI/BOOT/BOOTX64.EFI"], "mcopy bootloader")
        _run_checked(["mcopy", "-i", esp_img, kernel, "::vmlinuz-linux"], "mcopy kernel")
        _run_checked(["mcopy", "-i", esp_img, initrd, "::initramfs-linux.img"], "mcopy initrd")

        startup_nsh = os.path.join(temp_dir, "startup.nsh")
        with open(startup_nsh, "w", encoding="utf-8") as f:
            f.write("\\EFI\\BOOT\\BOOTX64.EFI\n")
        _run_checked(["mcopy", "-i", esp_img, startup_nsh, "::startup.nsh"], "mcopy startup.nsh")

        loader_conf = os.path.join(temp_dir, "loader.conf")
        default_entry = f"{cartridge_entries[0][0]}_a.conf" if ab_slots else f"{cartridge_entries[0][0]}.conf"
        with open(loader_conf, "w", encoding="utf-8") as f:
            f.write(f"default {default_entry}\ntimeout 5\nconsole-mode max\n")
        _run_checked(["mcopy", "-i", esp_img, loader_conf, "::loader/loader.conf"], "mcopy loader.conf")

        for idx, (stem, title, _) in enumerate(cartridge_entries, 1):
            safe_title = _sanitize_boot_field(title, "boot entry title")
            if ab_slots:
                for slot_char, slot_desc in (("a", "Slot A - Active"), ("b", "Slot B - Fallback")):
                    slot_upper = slot_char.upper()
                    entry_path = os.path.join(temp_dir, f"{stem}_{slot_char}.conf")
                    with open(entry_path, "w", encoding="utf-8") as f:
                        f.write(
                            f"title {safe_title} ({slot_desc})\n"
                            f"linux /vmlinuz-linux\n"
                            f"initrd /initramfs-linux.img\n"
                            f"options root=PARTLABEL=CART{idx}_{slot_upper} rootfstype=erofs init=/init ro quiet loglevel=3 console=tty1 console=ttyS0 kurogane.slot={slot_upper} kurogane.tries=3\n"
                        )
                    _run_checked(
                        ["mcopy", "-i", esp_img, entry_path, f"::loader/entries/{stem}_{slot_char}.conf"],
                        f"mcopy entry {stem}_{slot_char}.conf",
                    )
            else:
                entry_file = os.path.join(temp_dir, f"{stem}.conf")
                with open(entry_file, "w", encoding="utf-8") as f:
                    f.write(
                        f"title {safe_title}\n"
                        f"linux /vmlinuz-linux\n"
                        f"initrd /initramfs-linux.img\n"
                        f"options root=PARTLABEL=CART{idx} rootfstype=erofs init=/init ro quiet loglevel=3 console=tty1 console=ttyS0\n"
                    )
                _run_checked(
                    ["mcopy", "-i", esp_img, entry_file, f"::loader/entries/{stem}.conf"],
                    f"mcopy entry {stem}.conf",
                )

        print("[kurogane] -> Formatting CARTDATA partition (256MB ext4)...")
        _run_checked(["truncate", "-s", "256M", data_img], "truncate CARTDATA")
        _run_checked(["mkfs.ext4", "-F", "-L", "CARTDATA", data_img], "mkfs.ext4 CARTDATA")

        cart_sizes = [(stem, os.path.getsize(path)) for stem, _, path in cartridge_entries]
        layout = compute_partition_layout(
            esp_size=os.path.getsize(esp_img),
            data_size=os.path.getsize(data_img),
            cartridge_sizes=cart_sizes,
            ab_slots=ab_slots,
        )

        total_size_bytes = layout["total_size_bytes"]
        print(f"[kurogane] -> Creating raw disk image ({total_size_bytes // (1024 * 1024)} MiB)...")
        _run_checked(["truncate", "-s", str(total_size_bytes), raw_disk], "truncate raw disk")

        esp_part = layout["esp"]
        data_part = layout["data"]
        sfdisk_script = (
            "label: gpt\n"
            f"label-id: {os.urandom(16).hex().upper()[:8]}-0000-4000-8000-000000000001\n\n"
            f"start={esp_part['start']}, size={esp_part['size']}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"CARTBOOT\"\n"
        )
        for part in layout["cartridges"]:
            sfdisk_script += (
                f"start={part['start']}, size={part['size']}, "
                f"type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=\"{part['label']}\"\n"
            )
        sfdisk_script += (
            f"start={data_part['start']}, size={data_part['size']}, "
            f"type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=\"CARTDATA\"\n"
        )

        _run_checked(["sfdisk", "--no-reread", raw_disk], "sfdisk GPT", input=sfdisk_script)

        print("[kurogane] -> Writing partition blocks into disk...")
        _run_checked(
            ["dd", f"if={esp_img}", f"of={raw_disk}", f"seek={esp_part['start']}", "bs=512", "conv=notrunc", "status=none"],
            "dd ESP",
        )
        for part in layout["cartridges"]:
            cart_idx = part["idx"] - 1
            src_path = cartridge_entries[cart_idx][2]
            _run_checked(
                ["dd", f"if={src_path}", f"of={raw_disk}", f"seek={part['start']}", "bs=512", "conv=notrunc", "status=none"],
                f"dd {part['label']}",
            )
        _run_checked(
            ["dd", f"if={data_img}", f"of={raw_disk}", f"seek={data_part['start']}", "bs=512", "conv=notrunc", "status=none"],
            "dd CARTDATA",
        )

        os.makedirs(os.path.dirname(os.path.abspath(output_img)), exist_ok=True)
        shutil.move(raw_disk, output_img)
        print(
            f"[kurogane] Multi-boot image composed successfully: {output_img} "
            f"({os.path.getsize(output_img) // (1024 * 1024)} MiB)"
        )
        return output_img
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


def ensure_initramfs_hub(build_dir: str, repo_root: str) -> str:
    """Ensure build/initramfs-hub.img exists, generating it via mkinitcpio if missing."""
    target_initrd = os.path.join(build_dir, "initramfs-hub.img")
    if os.path.isfile(target_initrd) and os.path.getsize(target_initrd) > 0:
        return target_initrd

    if not shutil.which("mkinitcpio") or not os.path.isdir("/usr/lib/initcpio/install"):
        raise RuntimeError(
            "Generating initramfs-hub.img requires Arch Linux mkinitcpio and /usr/lib/initcpio."
        )

    print("[kurogane compose] Generating Dynamic Hub initramfs...")
    hookdir = tempfile.mkdtemp(prefix="initcpio_hub_")
    try:
        os.makedirs(os.path.join(hookdir, "install"), exist_ok=True)
        os.makedirs(os.path.join(hookdir, "hooks"), exist_ok=True)
        for item in os.listdir("/usr/lib/initcpio/install"):
            os.symlink(f"/usr/lib/initcpio/install/{item}", os.path.join(hookdir, "install", item))
        for item in os.listdir("/usr/lib/initcpio/hooks"):
            os.symlink(f"/usr/lib/initcpio/hooks/{item}", os.path.join(hookdir, "hooks", item))

        shutil.copy2(
            os.path.join(repo_root, "src", "kurogane", "initcpio", "install", "cartilage_hub"),
            os.path.join(hookdir, "install", "cartilage_hub"),
        )
        shutil.copy2(
            os.path.join(repo_root, "src", "kurogane", "initcpio", "hooks", "cartilage_hub"),
            os.path.join(hookdir, "hooks", "cartilage_hub"),
        )
        shutil.copy2(
            os.path.join(repo_root, "src", "kurogane", "hub_loader.sh"),
            os.path.join(hookdir, "hub_loader.sh"),
        )

        conf_file = os.path.join(build_dir, "mkinitcpio-hub.conf")
        if not os.path.isfile(conf_file):
            raise FileNotFoundError(f"mkinitcpio hub configuration missing: {conf_file}")
        cmd = ["mkinitcpio", "-D", hookdir, "-c", conf_file, "-g", target_initrd]
        _run_checked(cmd, "mkinitcpio hub initramfs")
        return target_initrd
    finally:
        shutil.rmtree(hookdir, ignore_errors=True)


def compose_hub_disk(output_img: str, targets: List[str]) -> str:
    """Compose a Mode 2 Dynamic Hub UEFI GPT disk image with exFAT payload partition."""
    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    build_dir = os.path.join(repo_root, "build")

    cartridge_entries = _collect_cartridge_entries(targets, build_dir)
    if not cartridge_entries:
        raise ValueError("At least one cartridge image or recipe is required to compose a hub disk.")

    kernel = _locate_boot_artifact(
        [
            "/var/lib/kurogane/rootfs/boot/vmlinuz-linux",
            "/boot/vmlinuz-linux",
            "/boot/vmlinuz-linux-lts",
            "/boot/vmlinuz-linux-zen",
        ],
        "vmlinuz-linux",
    )
    initrd = ensure_initramfs_hub(build_dir, repo_root)
    bootloader = _locate_boot_artifact(
        [
            "/var/lib/kurogane/rootfs/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
            "/usr/lib/systemd/boot/efi/systemd-bootx64.efi",
        ],
        "systemd-bootx64.efi",
    )

    print("=" * 60)
    print(f"[kurogane] Composing Mode 2 Dynamic Hub Disk: {output_img}")
    print(f"[kurogane] Kernel: {kernel} | Initrd: {initrd}")
    for idx, (_stem, title, path) in enumerate(cartridge_entries, 1):
        print(f"[kurogane] Cartridge {idx}: {title} -> {os.path.basename(path)}")
    print("=" * 60)

    os.makedirs(build_dir, exist_ok=True)
    temp_dir = tempfile.mkdtemp(prefix="kurogane_hub_compose_", dir=build_dir)
    try:
        esp_img = os.path.join(temp_dir, "esp.img")
        exfat_img = os.path.join(temp_dir, "exfat.img")
        raw_disk = os.path.join(temp_dir, "disk.raw")
        stage_dir = os.path.join(temp_dir, "staging")
        os.makedirs(os.path.join(stage_dir, "cartridges"), exist_ok=True)
        os.makedirs(os.path.join(stage_dir, "data"), exist_ok=True)

        print("[kurogane] -> Formatting ESP (256MB FAT32)...")
        _run_checked(["mkfs.vfat", "-F", "32", "-n", "CARTBOOT", "-C", esp_img, "262144"], "mkfs.vfat ESP")
        _run_checked(["mmd", "-i", esp_img, "::EFI", "::EFI/BOOT", "::loader", "::loader/entries"], "mmd ESP")
        _run_checked(["mcopy", "-i", esp_img, bootloader, "::EFI/BOOT/BOOTX64.EFI"], "mcopy bootloader")
        _run_checked(["mcopy", "-i", esp_img, kernel, "::vmlinuz-linux"], "mcopy kernel")
        _run_checked(["mcopy", "-i", esp_img, initrd, "::initramfs-hub.img"], "mcopy initrd")

        startup_nsh = os.path.join(temp_dir, "startup.nsh")
        with open(startup_nsh, "w", encoding="utf-8") as f:
            f.write("\\EFI\\BOOT\\BOOTX64.EFI\n")
        _run_checked(["mcopy", "-i", esp_img, startup_nsh, "::startup.nsh"], "mcopy startup.nsh")

        loader_conf = os.path.join(temp_dir, "loader.conf")
        with open(loader_conf, "w", encoding="utf-8") as f:
            f.write("default hub.conf\ntimeout 3\nconsole-mode max\n")
        _run_checked(["mcopy", "-i", esp_img, loader_conf, "::loader/loader.conf"], "mcopy loader.conf")

        entry_file = os.path.join(temp_dir, "hub.conf")
        with open(entry_file, "w", encoding="utf-8") as f:
            f.write(
                "title Kurogane OS — Dynamic Cartridge Hub\n"
                "linux /vmlinuz-linux\n"
                "initrd /initramfs-hub.img\n"
                "options init=/init quiet loglevel=3 console=tty1 console=ttyS0\n"
            )
        _run_checked(["mcopy", "-i", esp_img, entry_file, "::loader/entries/hub.conf"], "mcopy hub.conf")

        print("[kurogane] -> Preparing exFAT payload structure...")
        total_cart_bytes = 0
        for _, _, path in cartridge_entries:
            shutil.copy2(path, os.path.join(stage_dir, "cartridges", os.path.basename(path)))
            total_cart_bytes += os.path.getsize(path)

        data_img = os.path.join(stage_dir, "data", "data.img")
        _run_checked(["truncate", "-s", "512M", data_img], "truncate data.img")
        _run_checked(["mkfs.ext4", "-F", "-L", "CARTDATA", data_img], "mkfs.ext4 data.img")

        exfat_size_bytes = total_cart_bytes + (512 * 1024 * 1024) + (128 * 1024 * 1024)
        exfat_size_mb = (exfat_size_bytes + 1048575) // (1024 * 1024)
        print(f"[kurogane] -> Formatting exFAT partition ({exfat_size_mb}MB)...")
        _run_checked(["truncate", "-s", f"{exfat_size_mb}M", exfat_img], "truncate exfat.img")
        _run_checked(["mkfs.exfat", "-n", "CARTRIDGES", exfat_img], "mkfs.exfat")

        print("[kurogane] -> Populating exFAT volume via micro-kernel...")
        pop_cmd = ["qemu-system-x86_64"]
        if os.path.exists("/dev/kvm") and os.access("/dev/kvm", os.R_OK | os.W_OK):
            pop_cmd.extend(["-enable-kvm", "-cpu", "host"])
        else:
            pop_cmd.extend(["-cpu", "qemu64"])
        pop_cmd.extend([
            "-m", "512M",
            "-no-reboot",
            "-kernel", kernel,
            "-initrd", initrd,
            "-drive", f"file={_escape_qemu_opt_value(exfat_img)},format=raw,if=virtio",
            "-virtfs", f"local,path={_escape_qemu_opt_value(stage_dir)},mount_tag=hosthub,security_model=none,readonly=on",
            "-append", "console=ttyS0 quiet kurogane_populate=1",
            "-display", "none",
            "-serial", "stdio",
        ])
        _run_checked(pop_cmd, "QEMU exFAT hub population", timeout=180)

        sector_size = 512
        sectors_per_mib = 2048
        current_sector = sectors_per_mib

        esp_sectors = _align_size_to_mib_sectors(os.path.getsize(esp_img), sector_size, sectors_per_mib, "ESP")
        esp_start = current_sector
        current_sector += esp_sectors

        exfat_sectors = _align_size_to_mib_sectors(os.path.getsize(exfat_img), sector_size, sectors_per_mib, "exFAT")
        exfat_start = current_sector
        current_sector += exfat_sectors

        total_sectors = current_sector + sectors_per_mib
        total_size_bytes = total_sectors * sector_size

        print(f"[kurogane] -> Writing GPT partition table ({total_size_bytes // (1024 * 1024)} MiB)...")
        _run_checked(["truncate", "-s", str(total_size_bytes), raw_disk], "truncate hub raw disk")

        sfdisk_script = (
            "label: gpt\n"
            f"label-id: {os.urandom(16).hex().upper()[:8]}-0000-4000-8000-000000000002\n\n"
            f"start={esp_start}, size={esp_sectors}, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=\"CARTBOOT\"\n"
            f"start={exfat_start}, size={exfat_sectors}, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name=\"CARTRIDGES\"\n"
        )
        _run_checked(["sfdisk", "--no-reread", raw_disk], "sfdisk hub GPT", input=sfdisk_script)

        print("[kurogane] -> Writing partition blocks into raw disk...")
        _run_checked(
            ["dd", f"if={esp_img}", f"of={raw_disk}", f"seek={esp_start}", "bs=512", "conv=notrunc", "status=none"],
            "dd hub ESP",
        )
        _run_checked(
            ["dd", f"if={exfat_img}", f"of={raw_disk}", f"seek={exfat_start}", "bs=512", "conv=notrunc", "status=none"],
            "dd hub exFAT",
        )

        os.makedirs(os.path.dirname(os.path.abspath(output_img)), exist_ok=True)
        shutil.move(raw_disk, output_img)
        print(
            f"[kurogane] Dynamic Hub image composed successfully: {output_img} "
            f"({os.path.getsize(output_img) // (1024 * 1024)} MiB)"
        )
        return output_img
    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)
