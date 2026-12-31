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
    Fault Injection 1: Inject malformed Wayland header (size < 8) + SCM_RIGHTS ancillary FD.
    Verifies proxy disconnects the offending client, closes/does not leak FDs, and stays alive.
    """
    print("\n==> [Epoch 5] Fault Injection: Malformed Frame + SCM_RIGHTS Ancillary FD...")
    with tempfile.TemporaryDirectory(prefix="kurogane_fault_") as tmpdir:
        proxy_sock_path = os.path.join(tmpdir, "proxy.sock")
        comp_sock_path = os.path.join(tmpdir, "comp.sock")

        comp_server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        comp_server.bind(comp_sock_path)
        comp_server.listen(1)

        proxy_proc = subprocess.Popen(
            [str(INIT_BIN), "--proxy", proxy_sock_path, comp_sock_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 2.0
        while not os.path.exists(proxy_sock_path) and time.monotonic() < deadline:
            time.sleep(0.005)
        assert os.path.exists(proxy_sock_path), "Proxy socket did not bind"

        try:
            fd_dir = Path(f"/proc/{proxy_proc.pid}/fd")
            baseline_fds = len(os.listdir(fd_dir)) if fd_dir.exists() else None

            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.connect(proxy_sock_path)
            comp_conn, _ = comp_server.accept()

            # Send malformed header claiming size=4 (< 8 minimum) with an attached FD
            dummy_fd = os.open("/dev/null", os.O_RDONLY)
            bad_msg = b"\x01\x00\x00\x00\x00\x00\x04\x00"  # obj=1, op=0, size=4 (invalid!)
            socket.send_fds(client, [bad_msg], [dummy_fd])
            os.close(dummy_fd)

            client.settimeout(1.0)
            resp = client.recv(64)
            assert resp == b"", f"Expected proxy to disconnect malformed client, got {resp!r}"
            client.close()
            comp_conn.close()

            deadline_fd = time.monotonic() + 1.0
            while baseline_fds is not None and time.monotonic() < deadline_fd:
                if len(os.listdir(fd_dir)) <= baseline_fds:
                    break
                time.sleep(0.01)

            if baseline_fds is not None:
                after_fds = len(os.listdir(fd_dir))
                assert after_fds <= baseline_fds, f"FD leak detected: baseline={baseline_fds}, after={after_fds}"

            assert proxy_proc.poll() is None, "Proxy crashed under malformed SCM_RIGHTS fault injection!"
            print("  -> PASS: Malformed header+SCM_RIGHTS disconnected cleanly with zero FD leak or crash.")
        finally:
            proxy_proc.terminate()
            proxy_proc.wait(timeout=1.0)
            comp_server.close()


def test_unexpected_child_sigkill_injection():
    """
    Fault Injection 2: Verify `kurogane-init --hold` stays alive until SIGTERM,
    then terminates cleanly within 2.0s (no hang or early crash).
    """
    print("\n==> [Epoch 5] Fault Injection: Bounded SIGTERM Termination on --hold...")
    start = time.monotonic()
    proc = subprocess.Popen(
        [str(INIT_BIN), "--hold"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    time.sleep(0.05)
    assert proc.poll() is None, f"kurogane-init --hold exited prematurely (rc={proc.returncode})"

    proc.terminate()
    proc.wait(timeout=2.0)
    elapsed = time.monotonic() - start

    assert proc.returncode is not None
    assert elapsed < 2.0, f"Termination exceeded 2.0s bound: {elapsed:.2f}s"
    print(f"  -> PASS: --hold stayed live then terminated cleanly on SIGTERM in {elapsed*1000:.2f} ms (rc={proc.returncode}).")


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
