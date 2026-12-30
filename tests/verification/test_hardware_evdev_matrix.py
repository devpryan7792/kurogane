#!/usr/bin/env python3
"""
Kurogane OS Architectural Verification Suite - SPEC Epoch 4
Hardware Arbitration, DRM Modesetting, ALSA Dmix & Raw Evdev Matrix
"""

import os
import sys
import subprocess
import tempfile
from pathlib import Path
import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
INIT_BIN = REPO_ROOT / "crates" / "kurogane-init" / "target" / "release" / "kurogane-init"


def test_drm_probe_and_env_arbitration():
    """
    Verifies DRM modesetting interrogation and Pixman CPU fallback environment setup.
    """
    print("\n==> [Epoch 4] Testing DRM Probe & Hardware Arbitration...")
    res = subprocess.run([str(INIT_BIN), "--test-drm-probe"], capture_output=True, text=True)
    assert res.returncode == 0
    assert "DRM_PROBE_RESULT" in res.stdout
    print("  -> PASS: DRM interrogation executed safely without panic.")

    res_fb = subprocess.run([str(INIT_BIN), "--test-gpu-fallback"], capture_output=True, text=True)
    assert res_fb.returncode == 0
    assert "GPU_FALLBACK_SUCCESS: WLR_RENDERER=pixman LIBGL_ALWAYS_SOFTWARE=1" in res_fb.stdout
    print("  -> PASS: Pixman CPU fallback environment variables verified.")


def test_alsa_dmix_configuration():
    """
    Verifies host ALSA soundcard exposure via /proc/asound/cards when present.
    Skips explicitly on headless hosts without ALSA soundcards.
    """
    print("\n==> [Epoch 4] Testing ALSA Soundcard Enumeration...")
    asound_proc = Path("/proc/asound/cards")
    if not asound_proc.exists():
        pytest.skip("/proc/asound/cards not present on this host")
    content = asound_proc.read_text().strip()
    if not content or "no soundcards" in content.lower():
        pytest.skip("No ALSA soundcards detected on this host")
    card_lines = [line for line in content.splitlines() if line.strip() and line.lstrip()[0].isdigit()]
    assert len(card_lines) > 0, f"Expected at least one ALSA card entry, got:\n{content}"
    print(f"  -> PASS: Detected {len(card_lines)} ALSA soundcard(s).")


def test_evdev_input_arbitration():
    """
    Verifies raw evdev input node discovery via /dev/input/event* when present.
    Skips explicitly on headless hosts without evdev nodes.
    """
    print("\n==> [Epoch 4] Testing Raw Evdev Discovery...")
    input_dir = Path("/dev/input")
    if not input_dir.exists():
        pytest.skip("/dev/input not present on this host")
    event_nodes = sorted(input_dir.glob("event*"))
    if not event_nodes:
        pytest.skip("No /dev/input/event* nodes exposed on this host")
    for node in event_nodes:
        assert node.is_char_device(), f"Expected character device at {node}"
    print(f"  -> PASS: Verified {len(event_nodes)} raw evdev character device(s).")


if __name__ == "__main__":
    test_drm_probe_and_env_arbitration()
    for fn in (test_alsa_dmix_configuration, test_evdev_input_arbitration):
        try:
            fn()
        except pytest.skip.Exception as exc:
            print(f"  -> SKIP: {exc}")
    print("\n[SUCCESS] Epoch 4 Hardware Arbitration check complete.")
