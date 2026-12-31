<div align="center">

# Kurogane (黒鉄)

**A Rust micro-supervisor and immutable appliance engine for Linux (Alpha).**<br>
Compiles desktop and kiosk workloads into read-only EROFS appliances with pre-exec Landlock/Seccomp sandboxing and opt-in decoupled Wayland mediation.

[![CI](https://github.com/devpryan7792/kurogane/actions/workflows/ci.yml/badge.svg)](https://github.com/devpryan7792/kurogane/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange.svg)](https://www.rust-lang.org)
[![Interactive Portal](https://img.shields.io/badge/Website-Interactive_Portal-00f0ff.svg)](https://devpryan7792.github.io/kurogane/)

<br />

<img src="assets/cartilage_demo.gif" alt="Kurogane Cold Boot Demo" width="85%" />

<br />

[Interactive Web Portal](https://devpryan7792.github.io/kurogane/) • [Quickstart](#quickstart) • [Architecture](#architecture) • [Appliance Recipes](#appliance-recipes) • [Benchmarks](#benchmarks) • [Verification](#verification)

</div>

---

## What is Kurogane?

General-purpose Linux distributions carry open-ended mutable state: systemd service dependency trees, `/etc` drift, unmanaged background daemons, and non-deterministic shutdown phases.

Kurogane replaces this stack for dedicated appliances (developer workstations, kiosks, air-gapped terminals, and embedded silicon):

* **Immutable Root Filesystem**: Target environments compile into compressed, read-only EROFS blocks (`mkfs.erofs -z lz4hc,12`).
* **Rust PID 1 (`kurogane-init`)**: A stripped **551,616-byte (`538.7 KiB`)** micro-supervisor running a single-threaded `epoll(7)` event core with `signalfd(2)` signal routing and non-blocking `waitpid` orphan reaping. On standard GNU hosts it is **dynamically linked against `glibc`** (`/lib64/ld-linux-x86-64.so.2`, `libc.so.6`, `libgcc_s.so.1`); static/Alpine builds require installing the `x86_64-unknown-linux-musl` target.
* **Decoupled Wayland Mediation (Opt-In)**: When configured with `compositor: "proxy"`, `kurogane-init` launches the backend compositor (`display.proxy_backend`, default `cage`) in `/run/kurogane-comp` and runs the sandboxed proxy child (UID 1000, `kurogane`) on `/run/user/1000/wayland-0`.
* **Pre-Exec Sandboxing**: Landlock LSM (filesystem ABI v1–v5; network rules disabled until per-port policies are added) and Seccomp-BPF (`BANNED_SYSCALLS` denylist plus `clone3` -> `ENOSYS`, `clone(CLONE_NEWUSER)` and `ioctl(TIOCSTI)` blocked) are applied via raw direct syscalls inside `pre_exec` before dropping privileges.
* **Transactional Persistence**: User state mounts on ext4 with `data=journal`, verified by pre-mount `fsck.ext4` bitmask gating. Note: `storage.mode: host-access` and `runtime.engine: alpine` are currently unimplemented in the local builder/runner and fail loudly. `kurogane test-golden` and `kurogane stress` emit `kurogane.test=golden` / `kurogane.test=stress` (`kurogane.stress_duration=`), which require guest-side test hooks (only `kurogane.test=verify_app` is wired in `kurogane-init`/`stages/workstation-session`).

---

## Quickstart

### Prerequisites
* Linux host (x86_64, kernel 6.1+ recommended)
* Python 3.10+ (CLI tooling)
* QEMU (`qemu-system-x86_64`) and KVM enabled (`/dev/kvm`)
* `erofs-utils` (`mkfs.erofs`)

### 1. Validate an Appliance Recipe

```bash
./kurogane validate recipes/terminal-foot.yaml
# [validate] Checking recipes/terminal-foot.yaml...
# [validate] [PASS] recipes/terminal-foot.yaml is valid.
```

### 2. Build the EROFS Appliance

```bash
./kurogane build recipes/terminal-foot.yaml
# [kurogane build] Generating rootfs for terminal-foot (arch)...
# [kurogane build] Compiling EROFS image with lz4hc compression...
# [kurogane build] Appliance ready: build/cartridge_foot_arch.img (519.2 MB)
```

### 3. Boot in QEMU

```bash
./kurogane run recipes/terminal-foot.yaml
```

To run automated headless verification with CPU rasterization fallback:
```bash
./kurogane run recipes/terminal-foot.yaml --test --force-software-render
```

### 4. Multi-Appliance USB Composition

```bash
# Combine multiple appliances into a bootable GPT image
./kurogane compose -o build/kurogane_multiboot.img \
  recipes/terminal-foot.yaml \
  recipes/browser-chromium.yaml

# Flash safely to target block device
sudo ./kurogane flash --target /dev/sdX \
  recipes/terminal-foot.yaml \
  recipes/browser-chromium.yaml
```

---

## Architecture

```
┌───────────────────────────────────────────────────────────────────────────┐
│                      APPLIANCE RUNTIME (UID 1000)                         │
│             Foot Terminal, Chromium, MPV, or Stacking Desktop             │
└─────────────────────────────────────┬─────────────────────────────────────┘
                                      │ Wayland Protocol (UNIX Domain Socket)
                                      ▼
┌───────────────────────────────────────────────────────────────────────────┐
│              UNPRIVILEGED GRAPHICS PROXY REACTOR (UID 1000)               │
│   • Non-blocking epoll(7) relay (<20µs latency)                           │
│   • Schema-aware SCM_RIGHTS FD mapping (prevents descriptor drift)        │
│   • Capability filtering: drops wlr_screencopy & zwp_virtual_keyboard      │
│   • Symmetric global removal tracking (suppresses orphan global_remove)   │
└─────────────────────────────────────┬─────────────────────────────────────┘
                                      │ Supervisor Management Interface
                                      ▼
┌───────────────────────────────────────────────────────────────────────────┐
│                     PID 1 MICRO-SUPERVISOR (kurogane-init)                │
│   • Single-threaded event core (signalfd + timerfd, zero mutexes)         │
│   • Non-blocking waitpid(-1, WNOHANG) zombie reaper                       │
│   • Async-signal-safe pre_exec (stack-only Landlock LSM + Seccomp BPF)    │
│   • Two-phase teardown: SIGTERM -> 100ms drain -> syncfs -> umount        │
└──────────────┬──────────────────────┬──────────────────────┬──────────────┘
               │                      │                      │
               ▼                      ▼                      ▼
┌──────────────────────────┐ ┌──────────────────┐ ┌─────────────────────────┐
│    STORAGE CONTROLLER    │ │  DRM ARBITRATOR  │ │    AUDIO MULTIPLEXER    │
│ • ext4 data=journal      │ │ • card0..2 probe │ │ • ALSA kernel dmix      │
│ • Strict fsck gating     │ │ • Pixman fallback│ │ • 48kHz direct stream   │
│ • syncfs < 3ms on NVMe   │ │ • seatd VT switch│ │ • Zero audio daemons    │
└──────────────────────────┘ └──────────────────┘ └─────────────────────────┘
                                      │
                                      ▼
┌───────────────────────────────────────────────────────────────────────────┐
│                     LINUX KERNEL 6.12+ (EROFS / KMS)                      │
└───────────────────────────────────────────────────────────────────────────┘
```

### Core Invariants

* **Bijective `SCM_RIGHTS` FD Mapping**: In Wayland wire messaging, descriptors do not carry length fields in the 8-byte framing header. Kurogane resolves expected descriptors per opcode schema (`resolve_expected_fds`), preventing non-FD events (e.g. `wl_surface.enter`) from stealing descriptors meant for subsequent events (e.g. `wl_keyboard.keymap`).
* **Symmetric Global Censorship**: Dropping privileged interfaces on `wl_registry.global` without dropping their subsequent `wl_registry.global_remove` crashes client toolkits. Kurogane tracks suppressed names in a stateful table and censors both events symmetrically.
* **Async-Signal-Safe Child Setup**: POSIX prohibits heap allocations between `fork(2)` and `execve(2)`. Kurogane pre-allocates null-terminated paths and BPF bytecodes before fork, executing `apply_landlock_sandbox_raw` and `apply_seccomp_filter_raw` with zero heap allocations in `pre_exec`.
* **Zero Blast Radius**: Graphics proxying is isolated from PID 1. If an appliance or proxy helper encounters a protocol desync or memory spike, PID 1 reaps the process cleanly without triggering a kernel panic (`Attempted to kill init!`).

---

## Appliance Recipes

Appliances are defined declaratively in YAML. Each recipe specifies the base engine, compositor, dependencies, and persistence paths:

```yaml
appliance:
  name: foot
  version: "1.0.0"
  description: "Minimalist Wayland Terminal Station"
  author: "Kurogane Project"

runtime:
  engine: arch            # arch supported locally; alpine/musl planned
  packages:
    - foot
    - cage
    - seatd
  environment:
    XDG_CURRENT_DESKTOP: Wayland

display:
  compositor: cage        # cage, labwc, dwl, sway, proxy, or none
  mode: desktop
  entrypoint: /usr/bin/foot
  args: []

storage:
  mode: persistent        # ephemeral or persistent (host-access not yet wired)
  quota: "512M"
  mount_point: /data

hardware:
  network: true
  audio: false
  acceleration: auto
  memory: "1024M"
  cores: 2
```

### Pre-Configured Appliances

| Recipe | Base | Compositor | Idle RAM | Cartridge Size | Description |
| :--- | :--- | :--- | :---: | :---: | :--- |
| [`recipes/terminal-foot.yaml`](recipes/terminal-foot.yaml) | Arch | `cage` | 85 MiB | 519.2 MB | Minimal fullscreen GPU terminal kiosk |
| [`recipes/editor-mousepad.yaml`](recipes/editor-mousepad.yaml) | Arch | `cage` | 262 MiB *(Arch)* | 1.14 GB *(Arch)* | GUI text editor (`44.8 MB` / `57.6 MiB` cited in `BENCHMARKS.md` is a prior Alpine/`musl` capture) |
| [`recipes/browser-chromium.yaml`](recipes/browser-chromium.yaml) | Arch | `cage` | 552 MiB | 741 MB | Chromium kiosk on Wayland Ozone |
| [`recipes/media-vlc.yaml`](recipes/media-vlc.yaml) | Arch | `cage` | 340 MiB | 716.3 MB | VLC media appliance with direct ALSA `dmix` |
| [`recipes/experimental/workstation-dev.yaml`](recipes/experimental/workstation-dev.yaml) | Arch | `labwc` | — | — | Stacking desktop workstation (Foot + Dillo on `labwc`; `dwl` `264 MiB` row in `BENCHMARKS.md` was an earlier capture) |
| [`recipes/experimental/workstation-i3.yaml`](recipes/experimental/workstation-i3.yaml) | Arch | `sway` | 324 MiB | 672.0 MB | i3-compatible tiling development workstation |

### Community Recipe Catalog

Anyone can contribute a single-purpose, instant-on Linux appliance in under 15 minutes! Check out [`recipes/community/`](recipes/community/) for community-contributed appliances (Helix, Cmus, WeeChat) and our [Starter Template](recipes/community/template.yaml).

---

## Benchmarks

All metrics recorded on real runs under QEMU x86_64 with KVM acceleration, Linux 6.12+ shared kernel, and EROFS images.

### Cold Boot & Memory Footprint

| System Configuration | Cold Boot (Kernel to GUI) | Idle RAM (1 GB VM) | Available RAM | Rootfs Size |
| :--- | :---: | :---: | :---: | :---: |
| **Kurogane Alpine (Mousepad)** | **4.29 s** | **57.6 MiB** | **757.7 MiB** | **44.8 MB** |
| **Kurogane Arch (Foot Terminal)**| **~1.8 s** | **85 MiB** | **860 MiB** | 519.2 MB |
| **Kurogane Arch (Dev Tiling Duo)**| **~2.2 s** | **264 MiB** | **688 MiB** | 656.8 MB |
| **Kurogane Arch (Chromium Kiosk)**| **5.63 s** | **552 MiB** | 1.4 GiB (of 2G) | 741 MB |
| Standard Ubuntu Server 24.04 *(unverified baseline est.)* | ~18.4 s | ~382 MB | ~570 MB | ~3.2 GB |
| Standard Arch Linux (systemd + GUI) *(unverified baseline est.)* | ~14.2 s | ~460 MB | ~492 MB | ~2.8 GB |

*Note: Kurogane rows align with [BENCHMARKS.md](BENCHMARKS.md); the two baseline distro rows are illustrative estimates without capture scripts in this repo.*

### Teardown & Syncfs Latency

Representative figures reported by the author (no automated NVMe/systemd comparison harness is included in this repository):

| Metric | Kurogane (`syncfs` + journal) | Standard `systemd` Shutdown *(est.)* |
| :--- | :---: | :---: |
| **NVMe host capture (`/dev/nvme0n1p4`, unverified in CI)** | 1.22 ms min / 2.71 ms avg | ~1,840 ms |
| **RAM Overlay / tmpfs** | 0.016 ms avg | ~820 ms |
| **Power-Loss Recovery (QEMU script)** | See `scripts/test_power_cut_chaos.sh` | Variable fsck |

*Full methodology and logs available in [BENCHMARKS.md](BENCHMARKS.md).*

---

## Verification

Kurogane includes automated unit, property, and verification checks across Rust and Python:

```bash
./tests/verification/run_all_verification.sh
```

```text
Verified local checks (read-only/offline):
  cargo fmt --check                                       -> [PASS]
  cargo clippy --all-targets -- -D warnings               -> [PASS] (0 errors, 0 warnings)
  cargo test                                              -> [PASS] (112/112 passed)
  pytest tests/verification/                              -> [PASS] (21 passed, 3 skipped, 0 failed)
  PYTHONPATH=src pytest tests/unit                        -> [PASS] (102/102 passed; 82 passed, 20 skipped without PyYAML)

Note: `unshare(CLONE_NEWUSER)` user-namespace tests, kernel `dm-log-writes`, and QEMU boot tests
require host capabilities not enabled in standard unprivileged sandboxes.
```

---

## Storage & Partition Model

Kurogane uses a standards-compliant GPT partition scheme on USB or disk:

```
┌───────────┬───────────────┬───────────────────┬─────────────────────────────────┐
│ Partition │ Filesystem    │ PARTLABEL         │ Purpose                         │
├───────────┼───────────────┼───────────────────┼─────────────────────────────────┤
│ Part 1    │ FAT32 (128 MB)│ CARTBOOT          │ ESP, shared kernel & initramfs  │
│ Part 2    │ EROFS (varies)│ CART1             │ Immutable terminal rootfs       │
│ Part 3    │ EROFS (varies)│ CART2             │ Immutable web kiosk rootfs      │
│ Part N    │ ext4 (rest)   │ CARTDATA          │ Persistent /data (data=journal) │
└───────────┴───────────────┴───────────────────┴─────────────────────────────────┘
```

* **Ephemeral Mode**: Mounts EROFS root with in-memory `tmpfs` and `zram` (`zstd`). Zero disk writes; state vaporizes on power-off.
* **Persistent Mode**: Mounts the secondary `CARTDATA` ext4 partition with `data=journal` to `/data`. Superblock replay runs pre-mount.
* **Host Interop Mode**: Safely inspects internal host disks. Protects Windows NTFS volumes against corruption by rejecting Fast Startup / hibernated partitions.

---

## Technical Documentation

* [SPEC.md](SPEC.md) — Formal specification (Tasks 1–25)
* [ARCHITECTURE.md](ARCHITECTURE.md) — Micro-supervisor, VFS, and graphics proxy internals
* [BENCHMARKS.md](BENCHMARKS.md) — Benchmarking methodology and raw test logs
* [docs/FLASHING_GUIDE.md](docs/FLASHING_GUIDE.md) — Flash a Kurogane `.img` to a USB drive on macOS or Windows

---

## License

MIT License. See [LICENSE](LICENSE) and [ATTRIBUTION.md](ATTRIBUTION.md) for details.
