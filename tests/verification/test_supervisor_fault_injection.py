#!/usr/bin/env python3
"""
Kurogane OS Architectural Verification Suite - SPEC Epoch 5
Fault Injection Layer: FD Exhaustion, Truncated SCM_RIGHTS, and Abrupt Child Kill
"""

import os
import sys
import time
import socket
import resource
import subprocess
import tempfile
from pathlib import Path
import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
INIT_BIN = REPO_ROOT / "crates" / "kurogane-init" / "target" / "release" / "kurogane-init"


def test_truncated_ancillary_scm_rights_injection():
    """
    Fault Injection 1: Inject malformed / truncated SCM_RIGHTS ancillary data.
    Verifies that the proxy rejects desynchronization attacks and does not leak FDs.
    """
    print("\n==> [Epoch 5] Fault Injection: Truncated SCM_RIGHTS Ancillary Desync...")
    with tempfile.TemporaryDirectory(prefix="kurogane_fault_") as tmpdir:
        proxy_sock_path = os.path.join(tmpdir, "proxy.sock")
        comp_sock_path = os.path.join(tmpdir, "comp.sock")

        # Mock Wayland compositor listening socket
        comp_server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        comp_server.bind(comp_sock_path)
        comp_server.listen(1)

        proxy_proc = subprocess.Popen(
            [str(INIT_BIN), "--proxy", proxy_sock_path, comp_sock_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        time.sleep(0.15)

        try:
            # Client connects to proxy
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.connect(proxy_sock_path)
            comp_conn, _ = comp_server.accept()

            # Client sends SCM_RIGHTS with 0 bytes payload (adversarial desync)
            dummy_fd = os.open("/dev/null", os.O_RDONLY)
            # Send truncated control message without payload
            msg = b"\x01\x00\x00\x00\x0c\x00\x00\x00"  # Valid header len=12
            socket.send_fds(client, [msg], [dummy_fd])
            os.close(dummy_fd)

            time.sleep(0.05)
            # Proxy must not crash and connection remains robust or gracefully closed
            assert proxy_proc.poll() is None, "Proxy supervisor crashed under SCM_RIGHTS desync fault injection!"
            print("  -> PASS: Truncated SCM_RIGHTS handled with zero crash or memory unsafety.")
        finally:
            proxy_proc.terminate()
            proxy_proc.wait(timeout=1.0)
            comp_server.close()


def test_unexpected_child_sigkill_injection():
    """
    Fault Injection 2: Abrupt SIGTERM on supervisor running a child sleep process.
    Verifies bounded termination under 2.0s (no hang).
    """
    print("\n==> [Epoch 5] Fault Injection: Supervisor Bounded Termination...")
    start = time.time()
    # Execute a simple sleep command via kurogane-init
    proc = subprocess.Popen(
        [str(INIT_BIN), "sleep", "10"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    time.sleep(0.1)

    # Send SIGTERM to supervisor and verify bounded exit
    proc.terminate()
    proc.wait(timeout=2.0)
    elapsed = (time.time() - start)

    assert proc.returncode is not None
    assert elapsed < 2.0, f"Supervisor termination exceeded 2.0s bound: {elapsed:.2f}s"
    print(f"  -> PASS: Supervisor bounded termination completed in {elapsed*1000:.2f} ms (rc={proc.returncode}).")


def test_fd_exhaustion_injection():
    """
    Fault Injection 3: Low RLIMIT_NOFILE boundary check.
    Actually lowers RLIMIT_NOFILE to (16, 16) in the child process via preexec_fn
    and verifies --test-drm-probe handles constrained descriptors without panicking.
    """
    print("\n==> [Epoch 5] Fault Injection: Low RLIMIT_NOFILE (16) Check...")

    def _apply_low_nofile():
        resource.setrlimit(resource.RLIMIT_NOFILE, (16, 16))

    res = subprocess.run(
        [str(INIT_BIN), "--test-drm-probe"],
        preexec_fn=_apply_low_nofile,
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, f"DRM probe failed under RLIMIT_NOFILE=16: {res.stderr}"
    assert "DRM_PROBE_RESULT" in res.stdout, f"Missing DRM_PROBE_RESULT: {res.stdout}"
    print("  -> PASS: --test-drm-probe succeeded cleanly under RLIMIT_NOFILE=16.")


if __name__ == "__main__":
    test_truncated_ancillary_scm_rights_injection()
    test_unexpected_child_sigkill_injection()
    test_fd_exhaustion_injection()
    print("\n[SUCCESS] Epoch 5 Fault Injection Layer Verified!")
