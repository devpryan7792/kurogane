"""
Targeted regression tests for builder, runner, and flasher invariants.
"""

import io
import json
import subprocess
import tarfile
from pathlib import Path
from unittest.mock import patch

import pytest

from kurogane import builder, flasher, runner

REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def test_builder_never_contains_setuid_sudo_wrapper():
    src = (REPO_ROOT / "src" / "kurogane" / "builder.py").read_text(encoding="utf-8")
    assert "0o4755" not in src
    assert "cartilage_sudo_" not in src
    assert "setuid(0)" not in src
    assert "/tmp/test_video.mp4" not in src
    assert "/var/lib/cartilage/rootfs" not in src
    assert "/etc/cartilage" not in src


def test_builder_alpine_fails_loudly():
    with pytest.raises(NotImplementedError, match="alpine"):
        builder.find_base_image("alpine", "/tmp/nonexistent_build")


def test_builder_find_base_image_resolves_symlink_before_mkfs(tmp_path):
    real_rootfs = tmp_path / "real_rootfs"
    (real_rootfs / "boot").mkdir(parents=True)
    (real_rootfs / "boot" / "vmlinuz-linux").write_bytes(b"kernel")
    build_dir = tmp_path / "repo" / "build"
    build_dir.mkdir(parents=True)
    link = tmp_path / "repo" / "rootfs"
    link.symlink_to(real_rootfs)

    called = {}

    def fake_run(cmd, **_kwargs):
        called["cmd"] = cmd
        open(cmd[3], "wb").close()
        return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    real_isfile = builder.os.path.isfile

    def fake_isfile(path):
        if str(path).startswith("/var/lib/kurogane/rootfs"):
            return False
        return real_isfile(path)

    with patch("kurogane.builder.os.path.isfile", side_effect=fake_isfile), patch(
        "kurogane.builder.subprocess.run", side_effect=fake_run
    ):
        builder.find_base_image("arch", str(build_dir))

    assert called["cmd"][0] == "mkfs.erofs"
    assert called["cmd"][-1] == str(real_rootfs.resolve())


def test_builder_rejects_archive_path_traversal(tmp_path):
    evil_tar = tmp_path / "evil.pkg.tar.gz"
    with tarfile.open(evil_tar, "w:gz") as tf:
        payload = b"pwned"
        info = tarfile.TarInfo(name="../escape.txt")
        info.size = len(payload)
        tf.addfile(info, io.BytesIO(payload))

    dest = tmp_path / "staging"
    dest.mkdir()
    with pytest.raises(ValueError, match="traversal"):
        builder._extract_tar_archive_safely(str(evil_tar), str(dest))


def test_builder_rejects_archive_absolute_path(tmp_path):
    evil_tar = tmp_path / "abs.pkg.tar.gz"
    with tarfile.open(evil_tar, "w:gz") as tf:
        payload = b"pwned"
        info = tarfile.TarInfo(name="/etc/passwd")
        info.size = len(payload)
        tf.addfile(info, io.BytesIO(payload))

    dest = tmp_path / "staging"
    dest.mkdir()
    with pytest.raises(ValueError, match="absolute"):
        builder._extract_tar_archive_safely(str(evil_tar), str(dest))


def test_builder_extracts_gzip_and_xz_cleanly(tmp_path):
    for ext, mode in ((".pkg.tar.gz", "w:gz"), (".pkg.tar.xz", "w:xz")):
        arch = tmp_path / f"ok{ext}"
        with tarfile.open(arch, mode) as tf:
            data = b"hello"
            info = tarfile.TarInfo(name="usr/bin/demo")
            info.size = len(data)
            info.mode = 0o755
            tf.addfile(info, io.BytesIO(data))
        dest = tmp_path / f"out_{ext.replace('.', '_')}"
        dest.mkdir()
        builder._extract_tar_archive_safely(str(arch), str(dest))
        assert (dest / "usr" / "bin" / "demo").read_bytes() == b"hello"


def test_builder_resolve_package_archives_never_globs_unrelated_cache(tmp_path):
    cache = tmp_path / "cache"
    cache.mkdir()
    (cache / "unrelated-1.0-1-x86_64.pkg.tar.zst").write_bytes(b"junk")
    with pytest.raises(FileNotFoundError):
        builder._resolve_package_archives(["helix"], str(tmp_path / "missing_pacman.conf"), str(tmp_path / "db"), str(cache))


def test_builder_env_file_rejects_newline_injection(tmp_path):
    env_file = tmp_path / "env"
    with pytest.raises(ValueError, match="newline"):
        builder._write_env_file(str(env_file), {"FOO": "bar\nINJECT=1"})
    with pytest.raises(ValueError, match="Invalid environment"):
        builder._write_env_file(str(env_file), {"BAD=KEY": "1"})


def test_builder_unified_kurogane_user_and_groups(tmp_path):
    etc_dir = tmp_path / "etc"
    builder._ensure_kurogane_user_and_groups(str(etc_dir), "/bin/bash")
    passwd = (etc_dir / "passwd").read_text(encoding="utf-8")
    group = (etc_dir / "group").read_text(encoding="utf-8")
    assert "kurogane:x:1000:1000:" in passwd
    assert "cartilage:" not in passwd
    assert "audio:x:995:kurogane" in group
    assert "video:x:983:kurogane" in group
    assert "input:x:992:kurogane" in group
    assert "seat:x:969:kurogane" in group
    assert "kurogane:x:1000:" in group


def test_flasher_dry_run_rejects_non_block_device(tmp_path):
    regular = tmp_path / "not_a_blk"
    regular.write_bytes(b"x")
    assert flasher.flash_device(str(regular), ["recipes/terminal-foot.yaml"], dry_run=True) == 1
    assert flasher.init_hub(str(regular), dry_run=True) == 1
    assert flasher.flash_device("/dev/null", ["recipes/terminal-foot.yaml"], dry_run=True) == 1


def test_flasher_is_device_mounted_avoids_prefix_collision():
    mounts = [("/dev/sda10", "/mnt/other")]
    assert flasher.is_device_mounted("/dev/sda1", mounts=mounts) is True  # sibling partition on sda
    assert flasher.is_device_mounted("/dev/sdb1", mounts=mounts) is False
    # Exact check with lexical fallback: sda1 is NOT confused with sda10 root check on another disk
    assert flasher.is_host_root_device("/dev/sdb1", mounts=[("/dev/sdb10", "/")]) is True
    assert flasher.is_host_root_device("/dev/sdc1", mounts=[("/dev/sdb10", "/")]) is False


def test_flasher_init_hub_checks_empty_cartridges_before_prompt(monkeypatch):
    monkeypatch.setattr(flasher, "_validate_target_device", lambda *_a, **_k: None)
    monkeypatch.setattr(flasher.glob, "glob", lambda _pat: [])
    with patch("builtins.input", side_effect=AssertionError("input() must not be prompted before checks")):
        rc = flasher.init_hub("/dev/fakeusb", dry_run=False)
    assert rc == 1


def test_runner_escape_and_cmdline_validation():
    assert runner._escape_qemu_opt_value("/tmp/a,b.img") == "/tmp/a,,b.img"
    with pytest.raises(ValueError):
        runner._validate_cmdline_token("https://ok.test evil=1", "url")
    with pytest.raises(ValueError):
        runner._validate_test_suite_arg("kurogane.test=nonexistent")
    assert runner._validate_test_suite_arg("kurogane.test=golden") == "golden"


def test_runner_rejects_host_access_and_missing_verity(tmp_path):
    recipe = tmp_path / "host.yaml"
    recipe.write_text(
        """
appliance:
  name: host-test
  version: "1.0.0"
runtime:
  engine: arch
display:
  entrypoint: /bin/true
storage:
  mode: host-access
hardware: {}
""",
        encoding="utf-8",
    )
    img = tmp_path / "dummy.img"
    img.write_bytes(b"img")
    assert runner.run_appliance(str(img), verify_verity=True) == 1

    # Invalid sidecar without hash_offset rejected cleanly
    (tmp_path / "dummy.img.verity.json").write_text(json.dumps({"root_hash": "a" * 64}), encoding="utf-8")
    assert runner.run_appliance(str(img), verify_verity=True) == 1


def test_runner_prefers_kurogane_rootfs_boot_over_host_boot(tmp_path):
    calls = []

    def fake_isfile(path):
        calls.append(path)
        return path in (
            "/var/lib/kurogane/rootfs/boot/vmlinuz-linux",
            "/var/lib/kurogane/rootfs/boot/initramfs-linux.img",
        )

    with patch("kurogane.runner.os.path.isfile", side_effect=fake_isfile):
        k, i = runner.find_kernel_and_initramfs()
    assert k == "/var/lib/kurogane/rootfs/boot/vmlinuz-linux"
    assert i == "/var/lib/kurogane/rootfs/boot/initramfs-linux.img"


def test_tar_validator_rejects_fifo_suid_and_delimiter_spoof(tmp_path):
    import io
    import tarfile
    from kurogane import builder

    dest = tmp_path / "dest"
    dest.mkdir()

    def make_tar(name, customize):
        path = tmp_path / name
        with tarfile.open(path, "w") as tf:
            customize(tf)
        return str(path)

    # FIFO rejected
    fifo_tar = make_tar(
        "fifo.tar",
        lambda tf: tf.addfile(
            (lambda ti: (setattr(ti, "type", tarfile.FIFOTYPE), ti)[1])(tarfile.TarInfo("usr/pipe"))
        ),
    )
    with pytest.raises(ValueError, match="FIFO|Special"):
        builder._validate_archive_members(fifo_tar, str(dest))

    # SUID bit stripped after safe extraction (Arch packages such as krb5 ship 0o4755 usr/bin/ksu)
    def add_suid(tf):
        ti = tarfile.TarInfo("usr/bin/helper")
        ti.mode = 0o4755
        ti.size = 1
        tf.addfile(ti, io.BytesIO(b"x"))

    suid_tar = make_tar("suid.tar", add_suid)
    assert builder._validate_archive_members(suid_tar, str(dest)) == ["usr/bin/helper"]
    builder._extract_tar_archive_safely(suid_tar, str(dest))
    extracted = dest / "usr" / "bin" / "helper"
    assert (extracted.stat().st_mode & 0o6000) == 0

    # Hardlink with " link to " delimiter spoofing traversal rejected
    def add_hardlink_escape(tf):
        ti = tarfile.TarInfo("usr/foo link to bar")
        ti.type = tarfile.LNKTYPE
        ti.linkname = "../../etc/hosts"
        tf.addfile(ti)

    hl_tar = make_tar("hl.tar", add_hardlink_escape)
    with pytest.raises(ValueError, match="hardlink"):
        builder._validate_archive_members(hl_tar, str(dest))
