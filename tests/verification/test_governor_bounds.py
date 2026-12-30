#!/usr/bin/env python3
"""
Kurogane v3.0 - Glass Box Memory Governor Verification
Inspects the active /sys/fs/cgroup/kurogane memory.max limit when running inside
a Kurogane appliance or delegated cgroup hierarchy. Skips explicitly when the
runtime cgroup subtree is not present (never emits a fake PASS).
"""

import os
import sys
import pytest

TARGET_QUOTA_MB = 800
TARGET_QUOTA_BYTES = TARGET_QUOTA_MB * 1024 * 1024


def test_cgroup_spec():
    print("=" * 65)
    print("KUROGANE v3.0 MEMORY GOVERNOR BOUNDS & CGROUP V2 VERIFICATION")
    print("=" * 65)

    cgroup2_path = "/sys/fs/cgroup"
    if not os.path.exists(cgroup2_path):
        pytest.skip("Host does not expose /sys/fs/cgroup")

    controllers_file = os.path.join(cgroup2_path, "cgroup.controllers")
    if not os.path.exists(controllers_file):
        pytest.skip("cgroup.controllers not exposed on this host")

    with open(controllers_file, "r") as f:
        controllers = f.read().strip().split()
    print(f"[INFO] Available root controllers: {', '.join(controllers)}")

    kurogane_cg = os.path.join(cgroup2_path, "kurogane")
    if not os.path.exists(kurogane_cg):
        pytest.skip(
            "Subtree /sys/fs/cgroup/kurogane not active outside a running Kurogane PID 1 appliance"
        )

    mem_max_file = os.path.join(kurogane_cg, "memory.max")
    assert os.path.exists(mem_max_file), f"Missing {mem_max_file}"
    with open(mem_max_file, "r") as f:
        val = f.read().strip()
    assert val.isdigit(), f"Expected numeric memory.max in {mem_max_file}, got {val!r}"
    assert int(val) <= TARGET_QUOTA_BYTES, (
        f"Active kurogane cgroup memory.max ({val}) exceeds {TARGET_QUOTA_BYTES} bytes"
    )
    print(f"[PASS] Active kurogane cgroup memory.max = {val} bytes (<= {TARGET_QUOTA_BYTES})")


if __name__ == "__main__":
    try:
        test_cgroup_spec()
    except pytest.skip.Exception as exc:
        print(f"[SKIP] {exc}")
        sys.exit(0)
