"""
Kurogane OS QEMU Appliance Runner.
Inspects appliance recipes or cartridge images and launches QEMU with matched flags.
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import threading
from typing import Any, Dict, List, Optional, Tuple

from . import schema, yaml

_KNOWN_TEST_SUITES = {"golden", "stress", "verify_app", "verify_debug_console", "audio"}
_CTRL_OR_WS_RE = re.compile(r"[\s\x00-\x1f\x7f]")
_HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def _escape_qemu_opt_value(value: str) -> str:
    """Escape commas inside QEMU key=value option strings."""
    return value.replace(",", ",,")


def _validate_cmdline_token(value: str, name: str) -> str:
    """Reject whitespace/control characters in single kernel cmdline parameter values."""
    if not value or _CTRL_OR_WS_RE.search(value):
        raise ValueError(f"Invalid characters or whitespace in kernel cmdline parameter '{name}': {value!r}")
    return value


def find_kernel_and_initramfs() -> Tuple[str, str]:
    """Locate Linux kernel and initramfs, preferring /var/lib/kurogane/rootfs/boot/."""
    kernel_candidates = [
        "/var/lib/kurogane/rootfs/boot/vmlinuz-linux",
        "/boot/vmlinuz-linux",
        "/boot/vmlinuz-linux-lts",
        "/boot/vmlinuz-linux-zen",
    ]
    kernel = None
    for c in kernel_candidates:
        if os.path.isfile(c):
            kernel = c
            break
    if not kernel:
        raise FileNotFoundError(
            "Could not locate Linux kernel image (checked /var/lib/kurogane/rootfs/boot/ and /boot/)"
        )

    initrd_candidates = [
        "build/initramfs-linux.img",
        "/var/lib/kurogane/rootfs/boot/initramfs-linux.img",
        "/boot/initramfs-linux.img",
        "/boot/initramfs-linux-fallback.img",
    ]
    initrd = None
    for c in initrd_candidates:
        if os.path.isfile(c):
            initrd = c
            break
    if not initrd:
        raise FileNotFoundError(
            "Could not locate initramfs image (checked build/, /var/lib/kurogane/rootfs/boot/, and /boot/)"
        )

    return os.path.abspath(kernel), os.path.abspath(initrd)


def ensure_cartdata_image(path: str = "build/cartdata.img", size_mb: int = 256) -> str:
    """Create a persistent ext4 CARTDATA image if it does not exist."""
    path = os.path.abspath(path)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    if not os.path.exists(path) or os.path.getsize(path) == 0:
        print(f"[kurogane] Initializing persistent CARTDATA disk: {path} ({size_mb}MB)...")
        subprocess.run(["truncate", "-s", f"{size_mb}M", path], check=True)
        subprocess.run(["mkfs.ext4", "-F", "-L", "CARTDATA", path], check=True, stdout=subprocess.DEVNULL)
    return path


def _validate_test_suite_arg(extra_cmdline: Optional[str]) -> Optional[str]:
    """Extract and validate kurogane.test= (or legacy kurogane_test=/cartilage_test=) suite name."""
    if not extra_cmdline:
        return None
    if any(c in extra_cmdline for c in ("\x00", "\r", "\n")):
        raise ValueError("extra_cmdline must not contain NUL or newline characters")
    m = re.search(r"(?:^|\s)(?:kurogane\.test|kurogane_test|cartilage_test)=([^\s]+)", extra_cmdline)
    if not m:
        return None
    suite_name = m.group(1)
    if suite_name not in _KNOWN_TEST_SUITES:
        raise ValueError(
            f"Unknown or unsupported test suite: '{suite_name}'. "
            f"Valid test suites: {', '.join(sorted(_KNOWN_TEST_SUITES))}"
        )
    return suite_name


def _create_run_log_path() -> str:
    """Create a private temporary serial console log path safely."""
    fd, path = tempfile.mkstemp(prefix="kurogane_run_", suffix=".log")
    os.close(fd)
    return path


def run_appliance(
    target: str,
    test_mode: bool = False,
    url: Optional[str] = None,
    extra_cmdline: Optional[str] = None,
    data_image: Optional[str] = None,
    efi_mode: bool = False,
    verbose: bool = False,
    compositor: Optional[str] = None,
    accel: bool = False,
    force_software_render: bool = False,
    verify_verity: bool = False,
    enforce_seals: bool = False,
) -> int:
    """Launch an appliance in QEMU based on recipe or image."""
    manifest: Optional[Dict[str, Any]] = None
    cartridge_img = None

    if target.endswith(".yaml") or target.endswith(".yml") or target.endswith(".json"):
        manifest_data = yaml.load(target)
        manifest = schema.validate_manifest(manifest_data)
        app_name = manifest["appliance"]["name"]
        engine = manifest["runtime"]["engine"]

        candidates = [
            f"build/cartridge_{app_name}_{engine}.img",
            f"build/cartridge_{app_name}.img",
            f"build/cartridge_{app_name}_arch.img",
            f"build/cartridge_{app_name}_alpine.img",
        ]
        for c in candidates:
            if os.path.isfile(c) and os.path.getsize(c) > 0:
                cartridge_img = os.path.abspath(c)
                break
        if not cartridge_img:
            print(f"[kurogane] Cartridge image not found for recipe '{target}'.")
            print(f"[kurogane] Run: kurogane build {target}")
            return 1
    else:
        cartridge_img = os.path.abspath(target)
        if not os.path.isfile(cartridge_img):
            print(f"[kurogane] Error: Image not found at {cartridge_img}", file=sys.stderr)
            return 1

    # Early validation of test suite and cmdline parameters before locating kernel/initramfs
    try:
        explicit_suite = _validate_test_suite_arg(extra_cmdline) if test_mode else None
        if url is not None:
            _validate_cmdline_token(url, "url")
        if compositor is not None:
            if manifest:
                schema.validate_compositor_override(manifest, compositor)
            elif compositor not in schema.ALLOWED_COMPOSITORS:
                raise ValueError(f"Invalid compositor '{compositor}'. Allowed: {list(schema.ALLOWED_COMPOSITORS)}")
            _validate_cmdline_token(compositor, "compositor")
        if extra_cmdline and any(c in extra_cmdline for c in ("\x00", "\r", "\n")):
            raise ValueError("extra_cmdline must not contain NUL or newline characters")
    except ValueError as exc:
        print(f"[kurogane] Error: {exc}", file=sys.stderr)
        return 1

    is_combined = "combined" in os.path.basename(cartridge_img) or "hub" in os.path.basename(cartridge_img) or efi_mode

    ram = "1024M"
    cores = 2
    network_enabled = True
    audio_enabled = True
    storage_mode = "persistent"
    quota_raw = "256M"
    quota_mb = 256
    accel_mode = "auto"
    disp_mode = "desktop"
    proxy_backend = "cage"

    if manifest:
        ram = manifest["hardware"].get("memory", "1024M")
        cores = manifest["hardware"].get("cores", 2)
        network_enabled = manifest["hardware"].get("network", False)
        audio_enabled = manifest["hardware"].get("audio", False)
        storage_mode = manifest["storage"].get("mode", "persistent")
        accel_mode = manifest["hardware"].get("acceleration", "auto")
        disp_mode = manifest["display"].get("mode", "desktop")
        proxy_backend = manifest["display"].get("proxy_backend", "cage")
        quota_raw = manifest["storage"].get("quota", "256M")
        m = re.match(r"^([1-9][0-9]*)([KMGkmg]?)$", str(quota_raw))
        if m:
            val, unit = int(m.group(1)), m.group(2).upper()
            if unit == "G":
                quota_mb = val * 1024
            elif unit == "K":
                quota_mb = max(1, val // 1024)
            else:
                quota_mb = val
    elif "chromium" in os.path.basename(cartridge_img).lower():
        ram = "2048M"
        cores = 2
        network_enabled = True
        audio_enabled = True

    if storage_mode == "host-access":
        print(
            "[kurogane] Error: storage.mode 'host-access' is not yet implemented in the QEMU runner "
            "or kurogane-init mount path. Use 'ephemeral' or 'persistent'.",
            file=sys.stderr,
        )
        return 1

    qemu_cmd = ["qemu-system-x86_64"]

    if os.path.exists("/dev/kvm") and os.access("/dev/kvm", os.R_OK | os.W_OK):
        qemu_cmd.extend(["-enable-kvm", "-cpu", "host"])
    else:
        qemu_cmd.extend(["-cpu", "qemu64"])

    qemu_cmd.extend(["-m", str(ram), "-smp", str(cores)])

    if force_software_render:
        accel_mode = "software"
        use_virgl = False
    elif accel_mode == "software":
        use_virgl = False
    else:
        use_virgl = False if test_mode else (
            accel
            or (accel_mode in ("virtio-gpu", "intel", "amd"))
            or (os.environ.get("KUROGANE_VIRGL", os.environ.get("CARTILAGE_VIRGL", "0")) == "1")
        )

    run_log_path: Optional[str] = None
    if test_mode:
        qemu_cmd.extend(["-device", "virtio-vga", "-display", "none", "-serial", "stdio"])
    else:
        if use_virgl:
            qemu_cmd.extend(["-device", "virtio-vga-gl", "-display", "gtk,gl=on,zoom-to-fit=on,show-cursor=on"])
        else:
            qemu_cmd.extend(["-device", "virtio-vga", "-display", "gtk,zoom-to-fit=on,show-cursor=on"])

        if verbose:
            qemu_cmd.extend(["-serial", "stdio"])
        else:
            run_log_path = _create_run_log_path()
            qemu_cmd.extend(["-serial", f"file:{_escape_qemu_opt_value(run_log_path)}"])

    qemu_cmd.extend([
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-tablet,bus=xhci.0",
        "-device", "usb-kbd,bus=xhci.0",
        "-device", "virtio-tablet-pci",
        "-device", "virtio-keyboard-pci",
    ])

    if audio_enabled:
        uid = os.getuid()
        audio_driver = "none" if test_mode else "pa"
        if not test_mode:
            if os.path.exists(f"/run/user/{uid}/pipewire-0"):
                audio_driver = "pipewire"
            elif os.path.exists(f"/run/user/{uid}/pulse/native"):
                audio_driver = "pa"
        qemu_cmd.extend([
            "-audiodev", f"id=snd0,driver={audio_driver}",
            "-device", "virtio-sound-pci,audiodev=snd0",
        ])

    if network_enabled or not manifest:
        qemu_cmd.extend([
            "-netdev", "user,id=net0",
            "-device", "virtio-net-pci,netdev=net0",
        ])
    else:
        qemu_cmd.extend(["-net", "none"])

    cmdline_parts: List[str] = []
    if is_combined:
        ovmf_candidates = [
            "/usr/share/edk2/x64/OVMF_CODE.4m.fd",
            "/usr/share/edk2/x64/OVMF.4m.fd",
            "/usr/share/edk2-ovmf/x64/OVMF_CODE.fd",
            "/usr/share/ovmf/x64/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_CODE.fd",
        ]
        for c in ovmf_candidates:
            if os.path.exists(c):
                qemu_cmd.extend(["-drive", f"if=pflash,format=raw,readonly=on,file={_escape_qemu_opt_value(c)}"])
                break
        qemu_cmd.extend(["-drive", f"file={_escape_qemu_opt_value(cartridge_img)},format=raw,if=virtio"])
    else:
        kernel, initrd = find_kernel_and_initramfs()
        qemu_cmd.extend(["-kernel", kernel, "-initrd", initrd])

        qemu_cmd.extend(["-drive", f"file={_escape_qemu_opt_value(cartridge_img)},format=raw,if=virtio,readonly=on"])

        if storage_mode == "persistent":
            cartdata = data_image or ensure_cartdata_image(size_mb=quota_mb)
            drive_opt = f"file={_escape_qemu_opt_value(cartdata)},format=raw,if=virtio"
            if test_mode and not data_image:
                drive_opt += ",snapshot=on"
            qemu_cmd.extend(["-drive", drive_opt])

        cmdline_parts = [
            "root=/dev/vda",
            "rootfstype=erofs",
            "init=/init",
            "ro",
            "quiet",
            "loglevel=3",
            "console=tty1",
            "console=ttyS0",
            f"kurogane.storage={storage_mode}",
            f"kurogane.quota={quota_raw}",
        ]

        if url:
            cmdline_parts.append(f"url={url}")
        if compositor:
            cmdline_parts.append(f"kurogane.compositor={compositor}")
            if compositor == "proxy":
                cmdline_parts.append(f"kurogane.proxy_backend={proxy_backend}")
        if accel_mode:
            cmdline_parts.append(f"kurogane.accel={accel_mode}")
        if disp_mode:
            cmdline_parts.append(f"kurogane.mode={disp_mode}")
        if use_virgl:
            cmdline_parts.append("kurogane.virgl=1")
        if force_software_render:
            cmdline_parts.append("kurogane.software_render=1")
            cmdline_parts.append("WLR_RENDERER=pixman")
        if verify_verity:
            verity_json_path = cartridge_img + ".verity.json"
            if not os.path.isfile(verity_json_path):
                print(
                    f"[kurogane run] Error: dm-verity metadata missing at {verity_json_path}. "
                    "Build the image with veritysetup installed first.",
                    file=sys.stderr,
                )
                return 1
            with open(verity_json_path, "r", encoding="utf-8") as f:
                v_data = json.load(f)
            root_hash = v_data.get("root_hash")
            hash_offset = v_data.get("hash_offset")
            if (
                not isinstance(root_hash, str)
                or not _HEX64_RE.match(root_hash)
                or isinstance(hash_offset, bool)
                or not isinstance(hash_offset, int)
                or hash_offset < 0
            ):
                print(
                    f"[kurogane run] Error: Invalid dm-verity metadata in {verity_json_path} "
                    "(requires 64-hex root_hash and non-negative integer hash_offset).",
                    file=sys.stderr,
                )
                return 1
            cmdline_parts.append(f"kurogane.verity_root={root_hash}")
            cmdline_parts.append(f"kurogane.verity_hash_offset={hash_offset}")
            print(f"[kurogane run] Enforcing dm-verity root hash: {root_hash} (offset {hash_offset})")

        cmdline_parts.append(f"kurogane.seals={'enforce' if enforce_seals else 'auto'}")

        if test_mode and not explicit_suite:
            cmdline_parts.append("kurogane.test=verify_app")
        if extra_cmdline:
            cmdline_parts.append(extra_cmdline)

        qemu_cmd.extend(["-append", " ".join(cmdline_parts)])

    print("=" * 60)
    print(f"[kurogane] Launching appliance: {os.path.basename(cartridge_img)}")
    print(f"[kurogane] RAM: {ram} | Cores: {cores} | Network: {network_enabled} | Audio: {audio_enabled}")
    if not test_mode:
        print("[kurogane] Appliance window active (Close window or press Ctrl+C to exit)")
        if run_log_path:
            print(f"[kurogane] Guest console log: {run_log_path} (use -v for live stream)")
    print("=" * 60)

    test_timeout = 35
    if is_combined:
        test_timeout = 15
    elif extra_cmdline:
        stress_m = re.search(r"(?:kurogane\.stress_duration|kurogane_stress_duration|cartilage_stress_duration)=(\d+)", extra_cmdline)
        if stress_m:
            test_timeout = int(stress_m.group(1)) + 30
        elif explicit_suite == "stress":
            test_timeout = 60

    if test_mode:
        output_buffer: List[str] = []
        proc = subprocess.Popen(
            qemu_cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )

        def reader() -> None:
            assert proc.stdout is not None
            for line in iter(proc.stdout.readline, ""):
                output_buffer.append(line)
                sys.stdout.write(line)
                sys.stdout.flush()

        reader_thread = threading.Thread(target=reader, daemon=True)
        reader_thread.start()

        try:
            exit_code = proc.wait(timeout=test_timeout)
            reader_thread.join(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            print(f"\n[kurogane] Error: Guest appliance execution timed out after {test_timeout}s!", file=sys.stderr)
            return 1
        except KeyboardInterrupt:
            proc.kill()
            proc.wait()
            print("\n[kurogane] QEMU terminated by user.")
            return 1

        full_output = "".join(output_buffer)
        test_log_path = _create_run_log_path()
        try:
            with open(test_log_path, "w", encoding="utf-8") as f:
                f.write(full_output)
        except OSError:
            pass

        effective_suite = explicit_suite or ("verify_app" if not is_combined else None)
        if effective_suite == "golden":
            if "[GOLDEN-MASTER-PASS]" in full_output and "[GOLDEN-MASTER-FAIL]" not in full_output:
                return 0
            print("\n[kurogane] Error: Golden Master test failed or did not emit [GOLDEN-MASTER-PASS]!", file=sys.stderr)
            return 1
        if effective_suite in ("verify_app", "verify_debug_console"):
            if "[TEST-PASS]" in full_output and "[TEST-FAIL]" not in full_output:
                return 0
            print("\n[kurogane] Error: Appliance verification failed or did not emit [TEST-PASS]!", file=sys.stderr)
            return 1
        if effective_suite == "stress":
            if "RESULT: ROCK SOLID" in full_output and "RESULT: UNSTABLE" not in full_output:
                return 0
            print("\n[kurogane] Error: Appliance torture stress test failed or did not report ROCK SOLID!", file=sys.stderr)
            return 1
        return exit_code

    try:
        proc = subprocess.run(qemu_cmd)
        return proc.returncode
    except KeyboardInterrupt:
        print("\n[kurogane] QEMU terminated by user.")
        return 0
