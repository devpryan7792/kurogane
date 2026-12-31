"""
Unit tests for dm-verity hash tree generation via real veritysetup.
"""

import json
import os
import shutil
import subprocess
import tempfile

import pytest

from kurogane.builder import compute_verity_merkle_tree


def test_verity_empty_image_rejected():
    with tempfile.TemporaryDirectory() as tmpdir:
        empty = os.path.join(tmpdir, "empty.img")
        open(empty, "wb").close()
        with pytest.raises(ValueError, match="empty"):
            compute_verity_merkle_tree(empty)


@pytest.mark.skipif(not shutil.which("veritysetup"), reason="veritysetup not installed")
def test_verity_merkle_tree_verifies_with_veritysetup():
    with tempfile.TemporaryDirectory() as tmpdir:
        test_file = os.path.join(tmpdir, "test_cartridge.img")
        with open(test_file, "wb") as f:
            f.write(b"A" * 4096 + b"B" * 4096 + b"C" * 4096 + b"D" * 4096)

        meta = compute_verity_merkle_tree(test_file, block_size=4096)
        assert meta["format"] == "dm-verity"
        assert meta["data_blocks"] == 4
        assert meta["hash_offset"] == 16384
        assert len(meta["root_hash"]) == 64

        sidecar = test_file + ".verity.json"
        assert os.path.isfile(sidecar)
        with open(sidecar, "r", encoding="utf-8") as f:
            disk_meta = json.load(f)
        assert disk_meta == meta

        verify = subprocess.run(
            [
                "veritysetup",
                "verify",
                "--data-block-size",
                "4096",
                "--hash-block-size",
                "4096",
                "--data-blocks",
                "4",
                "--hash-offset",
                str(meta["hash_offset"]),
                test_file,
                test_file,
                meta["root_hash"],
            ],
            capture_output=True,
            text=True,
        )
        assert verify.returncode == 0, verify.stderr


@pytest.mark.skipif(not shutil.which("veritysetup"), reason="veritysetup not installed")
def test_verity_bit_flip_tamper_detection():
    with tempfile.TemporaryDirectory() as tmpdir:
        test_file = os.path.join(tmpdir, "cartridge.img")
        with open(test_file, "wb") as f:
            f.write(b"Z" * 8192)

        meta = compute_verity_merkle_tree(test_file, block_size=4096)

        # Flip a single byte in block 1 and verify veritysetup rejects it
        with open(test_file, "r+b") as f:
            f.seek(4096)
            f.write(b"Y")

        verify = subprocess.run(
            [
                "veritysetup",
                "verify",
                "--data-block-size",
                "4096",
                "--hash-block-size",
                "4096",
                "--data-blocks",
                "2",
                "--hash-offset",
                str(meta["hash_offset"]),
                test_file,
                test_file,
                meta["root_hash"],
            ],
            capture_output=True,
            text=True,
        )
        assert verify.returncode != 0


def test_verity_fails_loudly_without_veritysetup(monkeypatch):
    with tempfile.TemporaryDirectory() as tmpdir:
        test_file = os.path.join(tmpdir, "cartridge.img")
        with open(test_file, "wb") as f:
            f.write(b"X" * 4096)
        monkeypatch.setattr(shutil, "which", lambda _name: None)
        with pytest.raises(RuntimeError, match="veritysetup"):
            compute_verity_merkle_tree(test_file)
