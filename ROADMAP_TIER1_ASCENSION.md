# Kurogane Systems Hardening Roadmap

This document tracks the engineering roadmap to harden Kurogane toward production systems standards. Status tags reflect **actual verified state** on local `x86_64-unknown-linux-gnu` builds (no unverified Tier-1 or zero-mutant claims).

> **Current Verified Baseline:** `cargo test` passes **112/112** tests, `tests/verification/` passes **21 passed, 3 skipped, 0 failed**, and the stripped release binary is **551,616 bytes (`538.7 KiB`)** dynamically linked against `glibc` (`x86_64-unknown-linux-musl` is installed and verified to produce a `651,984`-byte static-pie binary). Items requiring elevated root/`CAP_SYS_ADMIN`, `dm-log-writes`, or full `cargo-mutants` 0-mutant coverage are marked honestly below.

---

## Executive Architectural Review: The Tier-1 Standard

To achieve Tier-1 standing, Kurogane must transition across five fundamental dimensions:

| Dimension | Current Baseline | Tier-1 Industrial Target (TigerBeetle / Firecracker Standard) |
| :--- | :--- | :--- |
| **Memory Allocation** | Dynamic `Vec<u8>` in hot Wayland message paths; heap-allocated buffers. | **100% Zero-Allocation in steady-state**: Pre-allocated stack buffers and circular static ring buffers with fixed max capacities. |
| **Kernel Fault Resilience** | Hardcoded limits (`800MB`), implicit assumptions, `unwrap_or_default()` in select paths. | **Fail-Closed Defensive Machine**: Dynamic Landlock ABI v1–v5 negotiation, multi-stage UID/GID/Capability verification, zero silent error swallowing. |
| **Crash & Power-Loss Safety** | ext4 `data=journal` with default non-interactive `fsck`. | **Hardware Power-Cut Invariant Proofs**: `dm-log-writes` power-loss testing, split-block torn-write protection, direct I/O checksum verification. |
| **Observability & Diagnostics** | Blocking ANSI `println!` directly to `/dev/console` stdout. | **Lock-Free Binary Flight Recorder**: Circular in-memory trace buffer (`/dev/shm/kurogane_trace.bin`) with zero-allocation microsecond spans. |
| **Verification Rigor** | Python integration scripts launching QEMU with example assertions. | **Deterministic Simulation Testing (DST)**, continuous AFL++ fuzzing, and mutation testing (`cargo-mutants`) with 0 surviving mutants. |

---

## Epoch Breakdown Overview

```
 ┌─────────────────────────────────────────────────────────────────────────────┐
 │  EPOCH 1: Zero-Allocation Wayland IPC & Wire Armor                          │
 │  (Frame reassembly, static ring buffers, bijective FD tracking, AFL++ fuzz)│
 └──────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
 ┌─────────────────────────────────────────────────────────────────────────────┐
 │  EPOCH 2: Invariant-Strict PID 1 Micro-Supervisor Core                      │
 │  (Zero-blocking flight recorder, dynamic cgroups, Landlock v1-v5, Seccomp)  │
 └──────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
 ┌─────────────────────────────────────────────────────────────────────────────┐
 │  EPOCH 3: Power-Loss Crash Consistency & Storage Atomicity (Domain 2)      │
 │  (dm-log-writes power cuts, 4KB direct I/O, dual-root A/B verity engine)    │
 └──────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
 ┌─────────────────────────────────────────────────────────────────────────────┐
 │  EPOCH 4: Hardware Arbitration & Headless Chaos Matrix                      │
 │  (Full DRM/KMS CRTC enumeration, lock-free ALSA dmix, raw evdev hotplug)   │
 └──────────────────────────────────────┬──────────────────────────────────────┘
                                        ▼
 ┌─────────────────────────────────────────────────────────────────────────────┐
 │  EPOCH 5: Deterministic Simulation Testing (DST) & Mutation Verification     │
 │  (Virtual-time event loop runner, fault injection, cargo-mutants gate)      │
 └─────────────────────────────────────────────────────────────────────────────┘
```

---

## EPOCH 1: Zero-Allocation Wayland IPC & Wire Armor

*Objective*: Eliminate all heap allocations in the message forwarding path, enforce bijective file descriptor mapping, and harden the Wayland wire parser against hostile input via continuous fuzzing.

### Phase 1.1: Bounded Wire Frame Buffer Architecture [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/wayland_engine.rs`
* **Description**: Enforces `MAX_WAYLAND_FRAME_BYTES = 65_535` (matching Wayland `u16` max length) and returns an error (`EPROTO` disconnect) on violations.

### Phase 1.2: Circular Static Ring-Buffer for Socket Ingestion [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/wayland_wire.rs`
* **Description**: Circular byte buffer handling fragmented and wrapped frames up to `CAPACITY` with lazy overflow scratch, returning explicit `Err` instead of deadlocking.

### Phase 1.3: Bijective File Descriptor RAII Queue Guard [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/wayland_engine.rs`
* **Description**: Tracks incoming `SCM_RIGHTS` FDs with `MSG_CTRUNC` checks and atomic batch rollback so failed seal checks close staged FDs cleanly.

### Phase 1.4: Strict Stateful Object Registry Filter [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/wayland_engine.rs`
* **Description**: `StaticObjectRegistry<512>` and `StaticArraySet` fail closed (`EPROTO`) on table exhaustion, evict destroyed objects, and drop forbidden globals (`wlr_screencopy_v1`, `zwp_virtual_keyboard_v1`, `ext_data_control_v1`) symmetrically.

### Phase 1.5: Fuzz Harness & Deterministic Stress Test [PARTIAL]
* **Target**: `crates/kurogane-init/fuzz/` and `crates/kurogane-init/tests/test_fuzz_stress.rs`
* **Description**: Deterministic PRNG stress test runs locally in `cargo test`. The `cargo-fuzz` libFuzzer crate lacks `fuzz/Cargo.lock` and requires `cargo-fuzz` + network access (not run offline).

### Phase 1.6: Wayland Latency Benchmark Gate [PARTIAL]
* **Target**: `tests/verification/test_wayland_handoff_bench.py` and `crates/kurogane-init/tests/test_wayland_perf_sla.rs`
* **Description**: Measures 100 one-way 16 KiB transfers over Unix sockets (no `SCM_RIGHTS` FDs, warmup excluded). Latest local measurement: `Min 11.45 µs`, `Avg 11.81 µs`, `p95 12.22 µs`, `p99 16.68 µs`, `Max 16.68 µs` (passes `< 250 µs` gate; does NOT meet a `12 µs` p99 SLA).

---

## EPOCH 2: PID 1 Micro-Supervisor Core [IMPLEMENTED; USERNS CI-GATED]

*Objective*: Transform the boot supervisor into a lock-free, zero-blocking, zero-silent-failure kernel orchestrator.

### Phase 2.1: Shared-Memory Binary Flight Recorder [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/lib.rs`, `crates/kurogane-init/src/tracing.rs`
* **Description**: Circular ring-buffer with `[AtomicU64; 6]` seqlock slots, wrap-overwrite guard, contiguous `committed_index` advance, and `O_NOFOLLOW` + `flock` init.
* **Verification Gate**: Unit tests exercise 8 concurrent writers + 2 readers and symlink rejection.

### Phase 2.2: Dynamic RAM & Topology Memory Governor [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/main.rs`
* **Description**: Queries available RAM via `sysinfo(2)` / `/proc/meminfo` with bounded calculation helpers; cgroup verification is skipped locally when `/sys/fs/cgroup/kurogane` is absent.

### Phase 2.3: Atomic Fail-Closed Privilege Dropping Pipeline [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/sandbox.rs`
* **Description**: Drops privileges to UID/GID 1000 (`kurogane`) with `setgroups(0, NULL)`, `setresgid`, `setresuid`, `PR_SET_DUMPABLE=0`, `PR_CAPBSET_DROP`, and `capset`/`capget` verification.

### Phase 2.4: Adaptive Landlock LSM ABI v1–v5 Filesystem Negotiator [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/sandbox.rs`
* **Description**: Probes host kernel Landlock ABI version (v1–v5). `handled_access_net` stays `0` until explicit TCP port rules exist. Live `unshare(CLONE_NEWUSER)` tests skip/require host userns support.

### Phase 2.5: Multi-Arch Seccomp-BPF Compiler (x86_64 & aarch64) [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/seccomp.rs`
* **Description**: Runtime enforces the hardened `BANNED_SYSCALLS` denylist (plus `clone3` -> `ENOSYS`, `clone(CLONE_NEWUSER)` and `ioctl(TIOCSTI)` blocked) and fails closed if `filter.len() > u16::MAX`. `STANDARD_GRAPHICAL_WHITELIST` remains an opt-in x86_64 helper.

---

## EPOCH 3: Storage Atomicity & Crash Recovery [PARTIAL]

*Objective*: Attain TigerBeetle / Domain 2 grade storage resilience. Prove that pulling power at any microsecond never corrupts user state or leaves an unbootable disk.

### Phase 3.1: Userspace Dual-Slot Torn-Write Simulation [IMPLEMENTED; kernel `dm-log-writes` NOT wired]
* **Target**: `tests/verification/test_power_loss_log_writes.py`
* **Description**: Simulates partial/torn writes and single-bit payload corruption on a temporary ledger file in `/tmp`, verifying dual-slot fallback recovery and CRC32C rejection. Real kernel `dm-log-writes` block replay is not yet implemented.
* **Verification Gate**: Passed 3/3 userspace torn-write simulation tests.

### Phase 3.2: 4KB Aligned Sector Checksum Ledger (Page-Cache I/O) [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/storage.rs`
* **Description**: Built 4096-byte aligned `LedgerBlock` with Castagnoli `crc32c` checksumming and dual-slot ping-pong `StorageStateLedger` alternating between Slot 0 and Slot 1 using `sync_data()` (note: uses standard page-cache I/O, not `O_DIRECT`).
* **Verification Gate**: Verified via unit tests (`test_crc32c_deterministic_checksum`, `test_ledger_block_verification_and_torn_write_rejection`, `test_storage_state_ledger_ping_pong_persistence`).

### Phase 3.3: Dual-Root A/B Verity Rollback Engine [IMPLEMENTED]
* **Target**: `src/kurogane/composer.py`, `src/kurogane/builder.py`, `crates/kurogane-init/src/storage.rs`
* **Description**: Supports dual-slot `CART{idx}_A` / `CART{idx}_B` layout via `kurogane compose --ab-slots`, real `veritysetup format` hash tree generation (when `veritysetup` is installed), and `kurogane.verity_root=` / `kurogane.verity_hash_offset=` cmdline wiring.

### Phase 3.4: Bounded Non-Interactive Self-Healing State Machine [IMPLEMENTED]
* **Target**: `crates/kurogane-init/src/storage.rs`
* **Description**: Uses `fsck.ext4` bitmask exit-code decoding and fail-closed `quarantine_and_mount_ephemeral` (returns error when `mount_ephemeral` fails, e.g. non-root `EPERM`).

---

## EPOCH 4: Hardware Arbitration & Headless Matrix [IMPLEMENTED]

*Objective*: Ensure rock-solid hardware discovery and device mediation without relying on systemd-udevd or background seat daemons.

### Phase 4.1: Direct DRM/KMS CRTC and Plane Enumeration [COMPLETED]
* **Target**: `crates/kurogane-init/src/hardware.rs`
* **Description**: Engineered direct sysfs DRM connector interrogation (`DrmConnectorInfo`, `DrmManager::enumerate_connectors()`), scanning physical cards and active modes without external tools. Verified Intel, AMD, Nvidia, and VirtIO PCI vendor detection and automated Pixman CPU fallback (`WLR_RENDERER=pixman`).
* **Verification Gate**: Verified via `test_drm_connector_enumeration_safety` and `test_hardware_evdev_matrix.py`.

### Phase 4.2: Lock-Free ALSA Audio Dmix Multiplexer Engine [COMPLETED]
* **Target**: `crates/kurogane-init/src/hardware.rs`
* **Description**: Built `AlsaManager` dynamically discovering soundcard hardware via `/proc/asound/cards` and synthesizing low-latency 48kHz S16_LE dmix configuration (`generate_dmix_conf`), enabling multi-client shared playback without requiring heavy sound daemons.
* **Verification Gate**: Verified via `test_alsa_soundcard_detection_and_dmix_generation` and `test_hardware_evdev_matrix.py`.

### Phase 4.3: Raw Evdev Device Discovery & Session Hotplugging [IMPLEMENTED; standalone module]
* **Target**: `crates/kurogane-init/src/input.rs`
* **Description**: Implemented pure-kernel evdev device enumeration/classification (Keyboard, Mouse, Touchpad, Touchscreen) and `InputHotplugWatcher` asynchronous Linux inotify engine monitoring `/dev/input/event*` nodes (currently standalone/tested via unit tests and not yet wired into PID 1's main event loop; `poll_events()` allocates per event).
* **Verification Gate**: Verified via `test_device_classification`, `test_input_hotplug_watcher_lifecycle`, and `test_evdev_input_arbitration`.

---

## EPOCH 5: Deterministic Simulation Testing (DST) & Mutation Verification [PARTIAL]

### Phase 5.1: Virtual-Time Deterministic Simulation Harness [IMPLEMENTED]
* **Target**: `crates/kurogane-init/tests/dst_simulation.rs`
* **Description**: Deterministic simulation harness running randomized virtual steps exercising overflow, wrap, and torn-ledger invariants.

### Phase 5.2: Fault Injection Layer [IMPLEMENTED]
* **Target**: `tests/verification/test_supervisor_fault_injection.py`
* **Description**: Exercises malformed `SCM_RIGHTS` disconnect with zero FD leak and live `--hold` child `SIGTERM` teardown.

### Phase 5.3: Mutation Testing Coverage Gate (`cargo-mutants`) [NOT RUN LOCALLY]
* **Target**: `.github/workflows/ci.yml`, `scripts/run_mutants.sh`
* **Description**: `scripts/run_mutants.sh` covers all 14 `src/*.rs` modules and is wired into CI, but `cargo-mutants` is **not installed locally** — zero-mutant compliance has NOT been measured on this host.

