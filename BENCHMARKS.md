# KUROGANE OS — Benchmark Report

Historical manual benchmark captures (see caveat below).

All historical metrics below were recorded by the author under QEMU x86_64 with KVM acceleration and EROFS cartridges. Note: the cited QEMU commands use `-device virtio-gpu-pci` (2D display, not 3D hardware VirGL acceleration) and Sway notes use `--unsupported-gpu` (Pixman CPU fallback). No automated full-boot benchmark harness reproduces every row in CI.

---

## 1. Summary Comparison Table

> **Measurement Caveat:** Summary figures below reflect historical captures without an automated CI reproduction script. Local `kurogane-init` currently links dynamically against `glibc` (`551,616 bytes` / `538.7 KiB`, `x86_64-unknown-linux-gnu`); the Alpine `musl` column is a prior capture (`runtime.engine: alpine` is not currently implemented in `builder.py`). Illustrative baseline distro comparisons and host NVMe teardown numbers cited in earlier README drafts are unscripted estimates.

| Metric | Mousepad (Alpine) | Foot (Arch) | Dillo (Arch) | MPV (Arch) | VLC (Arch) | Chromium (Arch) | Workstation Dev (Arch) | Workstation i3 (Arch) |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Runtime Target** | Alpine v3.20 | Arch Linux | Arch Linux | Arch Linux | Arch Linux | Arch Linux | Arch Linux | Arch Linux |
| **C Library / Init** | `musl` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` | `glibc` / custom `/init` |
| **Display Mode** | Pure Wayland (`cage`) | Pure Wayland (`cage`) | Xwayland (`cage`) | Pure Wayland (`cage`) | Qt5 Wayland (`cage`) | Ozone Wayland (`cage`) | Tiling Wayland (`dwl`) | i3-Tiling Wayland (`sway`) |
| **Cartridge Size** | **44.8 MB** | 519.2 MB | 1.06 GB | 773.0 MB | 716.3 MB | 741 MB | 656.8 MB | 672.0 MB |
| **Cold Boot Latency** | **4.29s** | **~1.8s** | 36.36s | ~5.5s – 7.5s | ~2.8s | **5.63s** | **~2.2s** | **~2.2s** |
| **Idle RAM (Used)** | **57.6 MiB** | **85 MiB** | 285 MiB | 344 MiB | 340 MiB | 552 MiB | **264 MiB** (Dual Apps) | **324 MiB** (Dual Apps) |
| **Idle RAM (Avail)** | **757.7 MiB** (of 1G) | **860 MiB** (of 1G) | 666 MiB (of 1G) | 607 MiB (of 1G) | 611 MiB (of 1G) | 1.4 GiB (of 2G) | **688 MiB** (of 1G) | **628 MiB** (of 1G) |
| **Audio Subsystem** | N/A | N/A | N/A | ALSA `dmix` | ALSA `dmix` | PulseAudio shim | ALSA `dmix` | ALSA `dmix` |

---

## 2. Head-to-Head: Alpine (`musl`) vs. Arch (`glibc`) for `mousepad`

Building the identical GUI text editing application (`mousepad`) under KUROGANE OS's dual-runtime framework demonstrates the massive impact of the lightweight Alpine engine:

| Attribute | Arch Linux Runtime | Alpine Linux Runtime | Impact / Gain |
| :--- | :--- | :--- | :--- |
| **Cartridge Disk Footprint** | 1,220,939,776 bytes (1.14 GB) | **47,063,040 bytes (44.8 MB)** | **96.1% size reduction** |
| **Idle RAM Consumption** | 262 MB | **57.6 MB** | **78.0% memory reduction** |
| **Cold Boot-to-App Latency**| 30.21s | **4.29s** | **85.8% latency reduction** |
| **Hermetic Build Time** | 48s | **20s** | **58.3% build speedup** |

---

## 3. Detailed Benchmark Profiles

### 3.1 Cartridge: Mousepad (Alpine Lightweight Runtime)
- **Runtime**: Alpine Linux v3.20 (`musl` libc, `apk`, `eudev`, `seatd`, `cage`)
- **Cartridge File Size**: 47,063,040 bytes (44.8 MB) — compressed with `mkfs.erofs -C 65536 -z lz4hc,12`
- **Boot-to-App Latency**: **4.29s** (Monotonic kernel uptime at compositor ready)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM):
  ```
                total        used        free      shared  buff/cache   available
  Mem:         952.5M       57.6M      815.9M        2.4M       79.0M      757.7M
  Swap:             0           0           0
  ```
- **Measurement Command**:
  ```bash
  qemu-system-x86_64 -enable-kvm -cpu host \
    -kernel /var/lib/kurogane/rootfs/boot/vmlinuz-linux \
    -initrd build/initramfs-linux.img \
    -drive file=build/cartridge_mousepad_alpine.img,format=raw,if=virtio \
    -device virtio-gpu-pci \
    -append "console=ttyS0 root=/dev/vda rootfstype=erofs init=/init kurogane_benchmark=1" \
    -display none -serial stdio -m 1024M
  ```

### 3.2 Cartridge: Chromium (Modern Web Kiosk)
- **Runtime**: Arch Linux (`glibc`, `seatd`, `cage`, Chromium Ozone Wayland Kiosk, V8 engine)
- **Cartridge File Size**: 777,035,776 bytes (741 MB)
- **Boot-to-App Latency**: **5.63s** (Monotonic kernel uptime at Ozone Wayland attach)
- **Idle RAM Usage** (measured 10s post-launch in 2048MB VM):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           1.9Gi       552Mi       859Mi        60Mi       796Mi       1.4Gi
  Swap:             0B          0B          0B
  ```
- **Measurement Command**:
  ```bash
  qemu-system-x86_64 -enable-kvm -cpu host \
    -kernel /var/lib/kurogane/rootfs/boot/vmlinuz-linux \
    -initrd build/initramfs-linux.img \
    -drive file=build/cartridge_chromium_arch.img,format=raw,if=virtio \
    -device virtio-gpu-pci -netdev user,id=net0 -device virtio-net-pci,netdev=net0 \
    -append "console=ttyS0 root=/dev/vda rootfstype=erofs init=/init kurogane_benchmark=1" \
    -display none -serial stdio -m 2048M
  ```

### 3.3 Cartridge: Mousepad (Arch Linux Runtime)
- **Runtime**: Arch Linux (`glibc`, `systemd-udevd`, `seatd`, `cage`)
- **Cartridge File Size**: 1,220,939,776 bytes (1.14 GB)
- **Boot-to-App Latency**: **30.21s** (average of 3 cold boots: 30.32s, 30.80s, 29.52s)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi       262Mi       557Mi        12Mi       320Mi       690Mi
  Swap:             0B          0B          0B
  ```

### 3.4 Cartridge: Dillo (Arch Linux Runtime)
- **Runtime**: Arch Linux (`glibc`, `Xwayland`, `seatd`, `cage`)
- **Cartridge File Size**: 1,143,693,312 bytes (1.06 GB)
- **Boot-to-App Latency**: **36.36s** (average of 3 cold boots: 45.12s, 32.24s, 31.71s)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi       285Mi       541Mi        12Mi       319Mi       666Mi
  Swap:             0B          0B          0B
  ```

### 3.5 Cartridge: VLC (Universal Media Player)
- **Runtime**: Arch Linux (`glibc`, Qt5 Wayland, `seatd`, `cage`, ALSA `dmix`)
- **Cartridge File Size**: 751,091,712 bytes (716.3 MB)
- **Boot-to-App Latency**: **~2.8s** (Monotonic uptime at Qt GUI rendering)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi       340Mi       335Mi        41Mi       450Mi       611Mi
  Swap:          511Mi          0B       511Mi
  ```

### 3.6 Cartridge: Foot (Minimalist Wayland Terminal)
- **Runtime**: Arch Linux (`glibc`, `seatd`, `cage`, `foot` terminal)
- **Cartridge File Size**: 544,473,088 bytes (519.2 MB)
- **Boot-to-App Latency**: **~1.8s** (Monotonic uptime at prompt ready)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi        85Mi       810Mi         8Mi        57Mi       860Mi
  Swap:          511Mi          0B       511Mi
  ```

### 3.7 Cartridge: Workstation Dev Duo (Foot + Dillo on dwl Tiling Compositor)
- **Runtime**: Arch Linux (`glibc`, `seatd`, `dwl` 0.9 C-based Wayland compositor, `foot` terminal, `dillo` browser, ALSA `dmix`)
- **Cartridge File Size**: 688,906,240 bytes (656.8 MB) — compressed with `mkfs.erofs -C 65536 -z lz4hc,12`
- **Boot-to-App Latency**: **~2.2s** (Monotonic uptime at dwl compositor launch & terminal prompt ready)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM with both foot and dillo active):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi       264Mi       486Mi        18Mi       202Mi       688Mi
  Swap:          511Mi          0B       511Mi
  ```
- **Architectural Notes**:
  - `dwl` (dwm for Wayland) consumes <15 MB of RAM compared to heavyweight desktop environments (>600 MB).
  - Terminal spawns on Tag 1 (`Alt+1`); browser opens on Tag 2 (`Alt+2`).
  - Allows full simultaneous local terminal workflow + web browsing inside an appliance under 264 MB active RAM.
---

### 3.8 Cartridge: Workstation i3 (Foot + Dillo on Sway i3-Compatible Tiling Compositor)
- **Runtime**: Arch Linux (`glibc`, `seatd`, `sway` 1.12 i3-compatible Wayland compositor, `foot` terminal, `dillo` browser, ALSA `dmix`)
- **Cartridge File Size**: ~704,643,072 bytes (672 MB) — compressed with `mkfs.erofs -C 65536 -z lz4hc,12`
- **Boot-to-App Latency**: **~2.2s** (Monotonic uptime at sway compositor launch & terminal prompt ready)
- **Idle RAM Usage** (measured 10s post-launch in 1024MB VM with both foot and dillo active):
  ```
                 total        used        free      shared  buff/cache   available
  Mem:           952Mi       324Mi       426Mi        20Mi       202Mi       628Mi
  Swap:          511Mi          0B       511Mi
  ```
- **Architectural Notes**:
  - `sway` provides full i3 configuration compatibility for users migrating from X11 tiling workflows.
  - Workspace 1 (`$mod+1`) opens `foot` terminal; Workspace 2 (`$mod+2`) opens `dillo` browser.
  - Uses vim-key focus navigation (`$mod+h/j/k/l`).
  - 60 MB higher RAM than `dwl` (324 MB vs 264 MB) due to sway's IPC server, wlroots full compositor stack, and Xwayland bridge.
  - `--unsupported-gpu` flag gracefully handles virtual GPU environments (software rendering fallback).

---

## 4. Mode 2 Dynamic Hub Performance

Mode 2 turns any USB drive or disk into a Ventoy-style dynamic multi-appliance hub without reformatting when swapping cartridges.

- **Partition Architecture**:
  - Partition 1 (ESP): 256MB FAT32 (`systemd-boot`, Linux kernel, `initramfs-hub.img`).
  - Partition 2 (Payload): exFAT formatted (`CARTRIDGES`), drag-and-drop `.img` cartridges into `/cartridges/`, sparse ext4 persistence loopback at `/data/data.img`.
- **Hub Cold Boot Latency**: **1.005s** (Monotonic uptime from kernel handoff to early userspace partition discovery and loop-mount).
- **Interactive TTY Boot Menu**: **<100ms** rendering latency (early userspace ANSI text menu, zero GPU/DRM dependencies).
- **Filesystem Translation Overhead**: **0.0% CPU overhead** (direct in-kernel EROFS loopback page-cache mapping; zero userspace FUSE context switching).

