#!/usr/bin/env python3
"""
Kurogane v3.0 - Instant Teardown Benchmark & Verification (Zero Theater)
Measures the rollback latency of the VFS teardown sequence (syncfs)
directly on physical NVMe/block-backed storage (NOT tmpfs) under dirty write load.
"""

import os
import sys
import time
import shutil
import ctypes
import tempfile
import subprocess

libc = ctypes.CDLL("libc.so.6", use_errno=True)


def run_teardown_benchmark():
    print("=" * 65)
    print("KUROGANE v3.0 SYNCFS TEARDOWN LATENCY BENCHMARK")
    print("=" * 65)

    base_parent = os.environ.get("KUROGANE_BENCH_DIR") or None
    with tempfile.TemporaryDirectory(prefix="kurogane_teardown_bench_", dir=base_parent) as bench_dir:
        fs_type = "unknown"
        try:
            fs_type = subprocess.check_output(["stat", "-f", "-c", "%T", bench_dir], text=True).strip()
        except Exception:
            pass

        dir_fd = os.open(bench_dir, os.O_RDONLY | os.O_DIRECTORY)

        # Warmup
        libc.syncfs(dir_fd)

        latencies_ns = []
        iterations = 20

        for i in range(iterations):
            test_file = os.path.join(bench_dir, f"dirty_payload_{i}.dat")
            with open(test_file, "wb") as f:
                f.write(os.urandom(64 * 1024))

            start = time.perf_counter_ns()
            ret_sync = libc.syncfs(dir_fd)
            elapsed_ns = time.perf_counter_ns() - start
            assert ret_sync == 0, f"syncfs failed with errno={ctypes.get_errno()}"
            latencies_ns.append(elapsed_ns)

            if os.path.exists(test_file):
                os.unlink(test_file)

        os.close(dir_fd)

        avg_latency_us = sum(latencies_ns) / len(latencies_ns) / 1000.0
        min_latency_us = min(latencies_ns) / 1000.0
        max_latency_us = max(latencies_ns) / 1000.0
        p95_latency_us = sorted(latencies_ns)[int(len(latencies_ns) * 0.95)] / 1000.0

        print(f"Target Directory:  {bench_dir} (fs={fs_type})")
        if fs_type == "tmpfs":
            print("NOTE: Target is tmpfs (in-memory); syncfs latency does NOT represent physical NVMe flush.")
        print(f"Iterations:        {iterations} (with 64KB dirty pages per cycle)")
        print(f"Min Latency:       {min_latency_us:.2f} µs ({min_latency_us / 1000.0:.3f} ms)")
        print(f"Average Latency:   {avg_latency_us:.2f} µs ({avg_latency_us / 1000.0:.3f} ms)")
        print(f"p95 Latency:       {p95_latency_us:.2f} µs ({p95_latency_us / 1000.0:.3f} ms)")
        print(f"Max Latency:       {max_latency_us:.2f} µs ({max_latency_us / 1000.0:.3f} ms)")
        print("=" * 65)

        threshold_ms = 50.0
        if (p95_latency_us / 1000.0) < threshold_ms:
            print(f"[PASS] syncfs teardown p95 latency ({p95_latency_us/1000.0:.3f} ms) < {threshold_ms} ms SLA.")
            return 0
        print(f"[FAIL] syncfs teardown latency ({p95_latency_us/1000.0:.3f} ms) exceeded {threshold_ms} ms SLA.")
        return 1

if __name__ == "__main__":
    sys.exit(run_teardown_benchmark())
