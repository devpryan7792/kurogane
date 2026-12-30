#!/usr/bin/env python3
"""
Kurogane v3.x - Wayland Relay Benchmark (SPEC Task 20)
Measures the latency overhead of the non-blocking epoll proxy relay
after initial capability negotiation handshake.
Target SLA: < 100 µs per buffer transfer.
"""

import os
import sys
import socket
import struct
import subprocess
import tempfile
import time

def serialize_wayland_string(s: str) -> bytes:
    raw = s.encode("utf-8") + b"\0"
    padded_len = (len(raw) + 3) & ~3
    padding = b"\0" * (padded_len - len(raw))
    return struct.pack("<I", len(raw)) + raw + padding

def serialize_registry_global(object_id: int, name: int, interface: str, version: int) -> bytes:
    str_bytes = serialize_wayland_string(interface)
    payload = struct.pack("<I", name) + str_bytes + struct.pack("<I", version)
    total_size = 8 + len(payload)
    header = struct.pack("<IHH", object_id, 0, total_size)
    return header + payload

def run_handoff_benchmark():
    print("=" * 65)
    print("KUROGANE v3.x WAYLAND ZERO-COPY HANDOFF BENCHMARK (SPEC TASK 20)")
    print("=" * 65)

    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "../.."))
    kurogane_bin = os.path.join(repo_root, "crates/kurogane-init/target/release/kurogane-init")

    with tempfile.TemporaryDirectory() as tmpdir:
        comp_sock_path = os.path.join(tmpdir, "wayland-comp.sock")
        proxy_sock_path = os.path.join(tmpdir, "wayland-proxy.sock")

        # 1. Start Mock Compositor Server
        comp_server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        comp_server.bind(comp_sock_path)
        comp_server.listen(1)

        # 2. Launch Kurogane Proxy in background
        proxy_proc = subprocess.Popen(
            [kurogane_bin, "--proxy", proxy_sock_path, comp_sock_path],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        time.sleep(0.1)

        # 3. Connect Client to Proxy
        client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        for _ in range(10):
            try:
                client.connect(proxy_sock_path)
                break
            except Exception:
                time.sleep(0.05)

        comp_conn, _ = comp_server.accept()

        # Step 1: Initial Handshake (emit 1 global to seal handshake)
        handshake_data = serialize_registry_global(2, 1, "wl_compositor", 4)
        comp_conn.sendall(handshake_data)

        # Client receives handshake
        client.settimeout(0.5)
        _ = client.recv(1024)

        time.sleep(0.05)  # Allow proxy state machine to settle

        # Step 2: High-throughput benchmark (50 simulated 16KB pixel buffer chunks)
        buffer_size = 16384
        header = struct.pack("<IHH", 1, 0, buffer_size)
        test_payload = header + (b"X" * (buffer_size - len(header)))
        latencies_ns = []
        iterations = 50

        def recv_exact(sock, n):
            buf = bytearray()
            while len(buf) < n:
                chunk = sock.recv(n - len(buf))
                if not chunk:
                    break
                buf.extend(chunk)
            return bytes(buf)

        for _ in range(iterations):
            start = time.perf_counter_ns()
            client.sendall(test_payload)
            received = recv_exact(comp_conn, buffer_size)
            elapsed_ns = time.perf_counter_ns() - start

            assert len(received) == buffer_size, f"Buffer size mismatch: expected {buffer_size}, got {len(received)}"
            latencies_ns.append(elapsed_ns)

        sorted_lat = sorted(latencies_ns)
        avg_latency_us = sum(latencies_ns) / len(latencies_ns) / 1000.0
        min_latency_us = sorted_lat[0] / 1000.0
        p95_latency_us = sorted_lat[int(len(sorted_lat) * 0.95)] / 1000.0
        p99_latency_us = sorted_lat[int(len(sorted_lat) * 0.99)] / 1000.0
        max_latency_us = sorted_lat[-1] / 1000.0

        client.close()
        comp_conn.close()
        comp_server.close()
        proxy_proc.terminate()
        proxy_proc.wait(timeout=1.0)

        print(f"Iterations:        {iterations} transfers (16 KB each)")
        print(f"Min Latency:       {min_latency_us:.2f} µs")
        print(f"Average Latency:   {avg_latency_us:.2f} µs")
        print(f"p95 Latency:       {p95_latency_us:.2f} µs")
        print(f"p99 Latency:       {p99_latency_us:.2f} µs")
        print(f"Max Latency:       {max_latency_us:.2f} µs")
        print("=" * 65)

        threshold_us = float(os.environ.get("KUROGANE_HANDOFF_SLA_US", "15.0"))
        if avg_latency_us < threshold_us:
            print(f"[PASS] Wayland Handoff Benchmark verified! Avg ({avg_latency_us:.2f} µs) < {threshold_us:.1f} µs SLA.")
            return 0
        print(f"[FAIL] Wayland Handoff Benchmark exceeded SLA! Avg ({avg_latency_us:.2f} µs) >= {threshold_us:.1f} µs (p99={p99_latency_us:.2f} µs, max={max_latency_us:.2f} µs).")
        return 1

def test_wayland_handoff_benchmark():
    assert run_handoff_benchmark() == 0

if __name__ == "__main__":
    sys.exit(run_handoff_benchmark())

