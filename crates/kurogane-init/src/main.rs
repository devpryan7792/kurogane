use nix::mount::{mount, MsFlags};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{exit, Command};

use kurogane_init::{
    event_loop, hardware, sandbox, seccomp, signals, storage, timer, wayland_proxy,
    BufferSealPolicy, KuroganeError, SupervisorConfig, SupervisorState, VerityConfig,
};

const NONE: Option<&'static str> = None;

/// Action returned by `execution()` to distinguish `SIGTERM` reboot vs poweroff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownAction {
    PowerOff,
    Reboot,
}

/// Formats a short stack-allocated trace message (`<= 32` bytes) with zero heap allocation.
fn trace_cgroup_limit_mb(mb: u64) {
    let mut buf = [0u8; 32];
    let prefix = b"memory.max=";
    let suffix = b"MB";
    let mut digits = [0u8; 20];
    let mut n = mb;
    let mut dlen = 0usize;
    if n == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while n > 0 {
            digits[dlen] = b'0' + (n % 10) as u8;
            n /= 10;
            dlen += 1;
        }
        digits[..dlen].reverse();
    }
    let mut pos = 0usize;
    buf[pos..pos + prefix.len()].copy_from_slice(prefix);
    pos += prefix.len();
    let dcopy = dlen.min(buf.len() - pos - suffix.len());
    buf[pos..pos + dcopy].copy_from_slice(&digits[..dcopy]);
    pos += dcopy;
    buf[pos..pos + suffix.len()].copy_from_slice(suffix);
    pos += suffix.len();
    kurogane_init::tracing::record_global(
        kurogane_init::tracing::Subsystem::Supervisor,
        kurogane_init::tracing::event_code::CGROUP_CONFIG,
        &buf[..pos],
    );
}

/// State 1: Assembly of /proc, /sys, /dev, /run, /dev/pts, /dev/shm, /tmp
pub fn init_vfs() -> Result<(), KuroganeError> {
    let mounts = [
        (
            "proc",
            "/proc",
            "proc",
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        ),
        (
            "sysfs",
            "/sys",
            "sysfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        ),
        (
            "devtmpfs",
            "/dev",
            "devtmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        ),
        (
            "tmpfs",
            "/run",
            "tmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        ),
    ];

    for (src, target, fstype, flags) in mounts {
        let target_path = Path::new(target);
        if !target_path.exists() {
            fs::create_dir_all(target_path).unwrap_or_default();
        }
        if let Err(e) = mount(Some(src), target_path, Some(fstype), flags, NONE) {
            if e != nix::errno::Errno::EBUSY {
                return Err(KuroganeError::VfsMountError(target, e));
            }
        }
    }

    fs::create_dir_all("/dev/pts").unwrap_or_default();
    mount(
        Some("devpts"),
        "/dev/pts",
        Some("devpts"),
        MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        Some("gid=5,mode=620"),
    )
    .unwrap_or_default();

    fs::create_dir_all("/dev/shm").unwrap_or_default();
    mount(
        Some("tmpfs"),
        "/dev/shm",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("mode=1777"),
    )
    .unwrap_or_default();
    if let Ok(c_shm) = std::ffi::CString::new("/dev/shm") {
        unsafe {
            libc::chmod(c_shm.as_ptr(), 0o1777);
        }
    }

    fs::create_dir_all("/tmp").unwrap_or_default();
    let tmp_res = mount(
        Some("tmpfs"),
        "/tmp",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("mode=1777"),
    );
    if let Err(e) = tmp_res {
        if e != nix::errno::Errno::EBUSY {
            return Err(KuroganeError::VfsMountError("/tmp", e));
        }
    }
    if let Ok(c_tmp) = std::ffi::CString::new("/tmp") {
        unsafe {
            libc::chmod(c_tmp.as_ptr(), 0o1777);
        }
    }
    let x11_dir = Path::new("/tmp/.X11-unix");
    let _ = fs::create_dir_all(x11_dir);
    if let Ok(c_x11) = std::ffi::CString::new("/tmp/.X11-unix") {
        unsafe {
            libc::chmod(c_x11.as_ptr(), 0o1777);
        }
    }

    Ok(())
}

/// Queries host total physical memory in bytes via sysinfo(2) with /proc/meminfo fallback.
pub fn query_total_ram_bytes() -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::sysinfo>::uninit();
    if unsafe { libc::sysinfo(info.as_mut_ptr()) } == 0 {
        let info = unsafe { info.assume_init() };
        let mem_unit = if info.mem_unit > 0 {
            info.mem_unit as u64
        } else {
            1
        };
        let total = info.totalram * mem_unit;
        if total > 0 {
            return total;
        }
    }

    // Fallback: parse /proc/meminfo
    if let Ok(content) = fs::read_to_string("/proc/meminfo") {
        for line in content.lines() {
            if line.starts_with("MemTotal:") {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(kb) = parts[1].parse::<u64>() {
                        return kb * 1024;
                    }
                }
            }
        }
    }

    // Conservative default: 1 GiB
    1024 * 1024 * 1024
}

/// Dynamic RAM Governor logic adapting to host physical topology and appliance constraints:
/// - If Total RAM <= 1 GiB: Allocate 75%
/// - If 1 GiB < Total RAM <= 4 GiB: Retain 300 MB for kernel/VFS, grant remainder
/// - If Total RAM > 4 GiB: Grant up to recipe-specified maximum (or 80% if unspecified)
///
/// Clamped to minimum 128 MB.
pub fn compute_dynamic_memory_limit(total_ram_bytes: u64, recipe_max_mb: Option<u64>) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;

    let limit_bytes = if total_ram_bytes <= GIB {
        (total_ram_bytes * 75) / 100
    } else if total_ram_bytes <= 4 * GIB {
        total_ram_bytes.saturating_sub(300 * MIB)
    } else {
        if let Some(max_mb) = recipe_max_mb {
            (max_mb * MIB).min((total_ram_bytes * 85) / 100)
        } else {
            (total_ram_bytes * 80) / 100
        }
    };

    limit_bytes.max(128 * MIB)
}

/// Helper function to format cgroup memory limit in bytes
pub fn calculate_cgroup_memory_limit(megabytes: u64) -> String {
    format!("{}", megabytes * 1024 * 1024)
}

/// State 2: Setup /sys/fs/cgroup and memory.max using the Dynamic RAM Governor
pub fn init_cgroups() -> Result<(), KuroganeError> {
    init_cgroups_with_governor(None)
}

pub fn init_cgroups_with_governor(recipe_max_mb: Option<u64>) -> Result<(), KuroganeError> {
    let cgroup_path = Path::new("/sys/fs/cgroup");
    if !cgroup_path.exists() {
        fs::create_dir_all(cgroup_path).unwrap_or_default();
    }

    if let Err(e) = mount(
        Some("cgroup2"),
        cgroup_path,
        Some("cgroup2"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        NONE,
    ) {
        if e != nix::errno::Errno::EBUSY {
            return Err(KuroganeError::VfsMountError("/sys/fs/cgroup", e));
        }
    }

    let sandbox_cg = cgroup_path.join("kurogane");
    if !sandbox_cg.exists() {
        if let Err(e) = fs::create_dir(&sandbox_cg) {
            return Err(KuroganeError::CgroupError(
                "Failed to create kurogane cgroup",
                e,
            ));
        }
    }

    let mem_max = sandbox_cg.join("memory.max");
    if mem_max.exists() {
        let total_ram = query_total_ram_bytes();
        let limit_bytes = compute_dynamic_memory_limit(total_ram, recipe_max_mb);
        let limit_str = format!("{}", limit_bytes);
        if let Err(e) = fs::write(&mem_max, &limit_str) {
            return Err(KuroganeError::CgroupError(
                "Failed to write kurogane cgroup memory.max",
                e,
            ));
        }
        trace_cgroup_limit_mb(limit_bytes / (1024 * 1024));
    }

    // Configure Pressure Stall Information (PSI) monitoring if available
    let psi_path = Path::new("/proc/pressure/memory");
    if psi_path.exists() {
        kurogane_init::trace_event!(
            kurogane_init::tracing::Subsystem::Supervisor,
            kurogane_init::tracing::event_code::CGROUP_CONFIG,
            "PSI pressure monitor verified"
        );
    }

    Ok(())
}

/// State 3: Hardware Arbitration (DRM modesetting interrogation & Pixman CPU fallback)
pub fn hardware_arbitration() -> Result<(), KuroganeError> {
    use std::os::unix::fs::PermissionsExt;
    if !Path::new("/dev/dri/card0").exists() {
        let _ = Command::new("modprobe").arg("virtio-gpu").status();
    }
    hardware::DrmManager::trigger_sysfs_coldplug();
    // Wait briefly for virtio-gpu udev/devtmpfs nodes (card0, renderD128) to appear
    let start_dri = std::time::Instant::now();
    while start_dri.elapsed() < std::time::Duration::from_millis(500) {
        if Path::new("/dev/dri/card0").exists() && Path::new("/dev/dri/renderD128").exists() {
            break;
        }
        timer::MonotonicTimer::sleep(std::time::Duration::from_millis(10));
    }
    let cfg = SupervisorConfig::load_from_dir(kurogane_init::CONFIG_DIR);
    let comp_uid = if cfg.compositor == "proxy" {
        1001
    } else {
        1000
    };
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let p = entry.path();
            if let Ok(c_p) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) {
                unsafe {
                    libc::chown(c_p.as_ptr(), comp_uid, comp_uid);
                }
            }
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o660));
        }
    }
    let _ = fs::create_dir_all("/dev/input");
    if let Ok(c_inp) = std::ffi::CString::new("/dev/input") {
        unsafe {
            libc::chmod(c_inp.as_ptr(), 0o750);
        }
    }
    // Settle loop: allow kernel USB/input enumeration to populate /dev/input
    let start_input = std::time::Instant::now();
    while start_input.elapsed() < std::time::Duration::from_millis(200) {
        if let Ok(entries) = fs::read_dir("/dev/input") {
            if entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("event"))
            {
                break;
            }
        }
        timer::MonotonicTimer::sleep(std::time::Duration::from_millis(10));
    }
    if let Ok(entries) = fs::read_dir("/dev/input") {
        for entry in entries.flatten() {
            let p = entry.path();
            println!("\x1b[1;36m[input]\x1b[0m Detected input device: {:?}", p);
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o660));
        }
    }
    populate_udev_input_db();

    // `seatd` is started in `execution()` AFTER `SignalManager::new()` so its PID is tracked.
    let choice = hardware::DrmManager::interrogate_drm();
    hardware::DrmManager::apply_renderer_env(&choice);
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Hardware arbitration complete: {:?}",
        choice
    );
    Ok(())
}

/// Writes minimal `/run/udev/data/c<MAJOR>:<MINOR>` records for `/sys/class/input/event*`
/// so `libinput` discovers keyboards, mice, and tablets without running `systemd-udevd`.
fn populate_udev_input_db() {
    let udev_data = Path::new("/run/udev/data");
    if fs::create_dir_all(udev_data).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("event") {
            continue;
        }
        let dev_path = entry.path().join("dev");
        let Ok(majmin) = fs::read_to_string(&dev_path) else {
            continue;
        };
        let majmin = majmin.trim();
        if majmin.is_empty() || !majmin.contains(':') {
            continue;
        }
        let cap_ev_hex = fs::read_to_string(entry.path().join("device/capabilities/ev"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let cap_key_hex = fs::read_to_string(entry.path().join("device/capabilities/key"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let ev_bits = u64::from_str_radix(&cap_ev_hex, 16).unwrap_or(0);
        // Linux input-event-codes.h: EV_KEY=0x01, EV_REL=0x02, EV_ABS=0x03
        let has_key = (ev_bits & (1 << 1)) != 0;
        let has_rel = (ev_bits & (1 << 2)) != 0;
        let has_abs = (ev_bits & (1 << 3)) != 0;
        // Distinguish full keyboard (non-empty high key mask) from buttons/mice
        let key_words: Vec<&str> = cap_key_hex.split_whitespace().collect();
        let is_kbd = has_key && key_words.len() >= 2;
        let is_mouse = has_rel;
        let is_tablet = has_abs && !has_rel;

        let mut db = String::from("I:1000\nE:ID_INPUT=1\nE:ID_SEAT=seat0\n");
        if is_kbd {
            db.push_str("E:ID_INPUT_KEYBOARD=1\n");
        }
        if is_mouse {
            db.push_str("E:ID_INPUT_MOUSE=1\n");
        }
        if is_tablet {
            db.push_str("E:ID_INPUT_TABLET=1\n");
        }
        if has_key && !is_kbd {
            db.push_str("E:ID_INPUT_KEY=1\n");
        }
        let out_file = udev_data.join(format!("c{}", majmin));
        let _ = fs::write(&out_file, db);
    }
}

/// Helper function to generate universal ALSA dmix configuration (delegates to `AlsaManager`).
pub fn generate_asound_conf(card_num: &str) -> String {
    hardware::AlsaManager::generate_dmix_conf(card_num)
}

/// State 4: Audio Initialization & Universal ALSA Multiplexing
pub fn init_audio() -> Result<(), KuroganeError> {
    let card_num = hardware::AlsaManager::select_default_card();

    let asound_conf = generate_asound_conf(&card_num);
    let run_asound = Path::new("/run/asound.conf");
    let _ = fs::write(run_asound, asound_conf);

    let etc_asound = Path::new("/etc/asound.conf");
    let already_symlink = fs::symlink_metadata(etc_asound)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if !already_symlink && (etc_asound.exists() || Path::new("/etc").exists()) {
        let _ = mount(Some(run_asound), etc_asound, NONE, MsFlags::MS_BIND, NONE);
    }

    // Unmute channels in parallel/quick execution
    let _ = Command::new("amixer")
        .args(["-c", &card_num, "sset", "Master", "100%", "unmute"])
        .status();
    let _ = Command::new("amixer")
        .args(["-c", &card_num, "sset", "PCM", "100%", "unmute"])
        .status();

    Ok(())
}

pub fn cartridge_mount() -> Result<(), KuroganeError> {
    println!("\x1b[1;34m[kurogane-init]\x1b[0m Initializing storage subsystem...");
    let mut config = SupervisorConfig::load_from_dir(kurogane_init::CONFIG_DIR);
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    config.apply_cmdline_overrides(&cmdline);

    // Wire A/B slot arbitration on boot when cmdline specifies slot/tries.
    let slot_status = storage::SlotManager::parse_cmdline_slot(&cmdline);
    let active_slot = storage::SlotManager::resolve_slot(&slot_status);
    println!(
        "\x1b[1;34m[kurogane-init]\x1b[0m Boot slot resolved: {:?} (active={:?}, tries={}, ok={})",
        active_slot,
        slot_status.active_slot,
        slot_status.tries_remaining,
        slot_status.is_successful
    );

    // Wire dm-verity verification when kurogane.verity_root= (or legacy kurogane.verity=) is present.
    if let Some(root_hash) = storage::StorageManager::get_kernel_verity_hash() {
        let root_dev = kurogane_init::parse_cmdline_value(&cmdline, "root").ok_or_else(|| {
            KuroganeError::VerityVerificationError(
                "kurogane.verity_root set without root= block device (fail-closed)".into(),
            )
        })?;
        let mut verity_cfg = VerityConfig::new(root_dev, root_hash);
        verity_cfg.hash_offset = storage::StorageManager::get_kernel_verity_hash_offset(&cmdline);
        storage::StorageManager::verify_cartridge_verity(&verity_cfg)?;
    }

    // Honor kurogane.storage= / kurogane.quota= BEFORE mounting (falling back to /etc/kurogane/*).
    let storage_mode = kurogane_init::parse_cmdline_value(&cmdline, "kurogane.storage")
        .unwrap_or(config.storage_mode.as_str());
    let quota = kurogane_init::parse_cmdline_value(&cmdline, "kurogane.quota")
        .unwrap_or(config.quota.as_str());

    let mode = storage::StorageManager::mount_storage_with_config(storage_mode, quota)?;
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Storage mounted successfully: {:?} (mode={}, quota={})",
        mode, storage_mode, quota
    );

    // Verify existing dual-slot ledger on persistent volumes if present.
    if matches!(mode, storage::StorageMode::Persistent(_)) {
        let ledger_path = Path::new("/data/.kurogane_state.ledger");
        match storage::StorageStateLedger::read_latest_state(ledger_path) {
            Ok(Some(block)) => {
                println!(
                    "\x1b[1;32m[kurogane-init]\x1b[0m Verified persistent state ledger (seq={})",
                    block.sequence
                );
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!(
                    "[kurogane-init] [WARN] Persistent state ledger verification failed: {:?}",
                    e
                );
            }
        }
    }

    Ok(())
}

fn wait_for_path(path: &Path, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !path.exists() && std::time::Instant::now() < deadline {
        timer::MonotonicTimer::sleep(std::time::Duration::from_millis(10));
    }
    path.exists()
}

fn shell_escape_single(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn ensure_runtime_dir_owner(path: &Path, uid: u32, gid: u32, mode: u32) {
    if !path.exists() {
        let _ = fs::create_dir_all(path);
    }
    if let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
        unsafe {
            libc::chown(c_path.as_ptr(), uid, gid);
            libc::chmod(c_path.as_ptr(), mode);
        }
    }
}

fn ensure_runtime_dir(path: &Path) {
    ensure_runtime_dir_owner(path, 1000, 1000, 0o700);
}

fn resolve_bin(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "none" {
        return None;
    }
    if Path::new(trimmed).is_absolute() && Path::new(trimmed).exists() {
        Some(trimmed.to_string())
    } else {
        let candidates = [
            format!("/usr/bin/{}", trimmed),
            format!("/bin/{}", trimmed),
            format!("/usr/local/bin/{}", trimmed),
        ];
        for cand in candidates {
            if Path::new(&cand).exists() {
                return Some(cand);
            }
        }
        if Path::new(trimmed).exists() {
            Some(trimmed.to_string())
        } else {
            None
        }
    }
}

fn build_compositor_invocation(
    comp_bin: &str,
    entrypoint: &str,
    args: &[String],
    proxy_holder: Option<&str>,
) -> (String, Vec<String>) {
    if let Some(holder) = proxy_holder {
        if comp_bin.ends_with("cage") {
            return (
                comp_bin.to_string(),
                vec![
                    "-s".to_string(),
                    "--".to_string(),
                    holder.to_string(),
                    "--hold".to_string(),
                ],
            );
        }
    }

    if comp_bin.ends_with("cage") {
        let mut cargs = vec!["-s".to_string(), "--".to_string(), entrypoint.to_string()];
        cargs.extend(args.iter().cloned());
        (comp_bin.to_string(), cargs)
    } else if comp_bin.ends_with("sway") {
        let cfg_path = "/etc/kurogane/sway.conf";
        if Path::new(cfg_path).exists() {
            (
                comp_bin.to_string(),
                vec!["-c".to_string(), cfg_path.to_string()],
            )
        } else if !entrypoint.trim().is_empty()
            && !entrypoint.ends_with("sway")
            && proxy_holder.is_none()
        {
            let mut cmd_parts = vec![shell_escape_single(entrypoint)];
            for a in args {
                cmd_parts.push(shell_escape_single(a));
            }
            let generated = "/run/kurogane-sway.conf";
            let _ = fs::write(generated, format!("exec {}\n", cmd_parts.join(" ")));
            (
                comp_bin.to_string(),
                vec!["-c".to_string(), generated.to_string()],
            )
        } else {
            (comp_bin.to_string(), vec![])
        }
    } else if comp_bin.ends_with("dwl") || comp_bin.ends_with("labwc") {
        if !entrypoint.trim().is_empty() && proxy_holder.is_none() {
            let mut cmd_parts = vec![shell_escape_single(entrypoint)];
            for a in args {
                cmd_parts.push(shell_escape_single(a));
            }
            (
                comp_bin.to_string(),
                vec!["-s".to_string(), cmd_parts.join(" ")],
            )
        } else {
            (comp_bin.to_string(), vec![])
        }
    } else {
        (comp_bin.to_string(), args.to_vec())
    }
}

fn spawn_sandboxed_proxy(
    self_exe: &Path,
    proxy_sock: &str,
    comp_sock: &str,
    seal_policy: BufferSealPolicy,
) -> Result<nix::unistd::Pid, KuroganeError> {
    let seal_arg = match seal_policy {
        BufferSealPolicy::RejectUnsealed => "enforce",
        BufferSealPolicy::AutoApplySeals => "auto",
        BufferSealPolicy::Disabled => "auto",
    };
    let mut proxy_cmd = Command::new(self_exe);
    proxy_cmd.args(["--proxy", proxy_sock, comp_sock, "--seals", seal_arg]);

    let run_user_c = std::ffi::CString::new("/run/user/1000").unwrap();
    let comp_dir_c = std::ffi::CString::new("/run/kurogane-comp").unwrap();
    let run_user_ptr = run_user_c.as_ptr() as usize;
    let comp_dir_ptr = comp_dir_c.as_ptr() as usize;
    let bpf_filter = seccomp::compile_appliance_bpf_filter();

    unsafe {
        proxy_cmd.pre_exec(move || {
            if signals::unblock_signals_async_safe() != 0 {
                libc::_exit(121);
            }
            let _ = libc::setpgid(0, 0);

            let rules = [
                sandbox::LandlockPathRuleRaw {
                    path: run_user_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_RUNTIME_DIR_FS,
                    required: true,
                },
                sandbox::LandlockPathRuleRaw {
                    path: comp_dir_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_SOCK_CONNECT_FS,
                    required: true,
                },
            ];
            if sandbox::apply_landlock_rules_raw(&rules) < 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_LANDLOCK_FAILED);
            }
            if seccomp::apply_seccomp_filter_raw(&bpf_filter) != 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_SECCOMP_FAILED);
            }
            // Run proxy under UID 1001 / GID 1000 so it can connect to `/run/kurogane-comp`
            // (1001:1001 0700) and bind `/run/user/1000/wayland-0` (1001:1000 0660) while
            // untrusted client UID 1000 cannot unlink sockets, access `/run/kurogane-comp`,
            // or signal the compositor/proxy processes.
            if sandbox::drop_privileges_fail_closed(1001, 1000).is_err() {
                libc::_exit(sandbox::exit_code::PRIVILEGE_RETAINED_ROOT);
            }
            Ok(())
        });
    }

    let child = proxy_cmd
        .spawn()
        .map_err(|_| KuroganeError::WaylandProxyError("Failed to spawn sandboxed Wayland proxy"))?;
    let p = child.id() as i32;
    let cgroup_procs = "/sys/fs/cgroup/kurogane/cgroup.procs";
    if Path::new(cgroup_procs).exists() {
        let _ = fs::write(cgroup_procs, format!("{}\n", p));
    }
    Ok(nix::unistd::Pid::from_raw(p))
}

pub fn execution() -> Result<ShutdownAction, KuroganeError> {
    println!("\x1b[1;34m[kurogane-init]\x1b[0m Inspecting baked appliance configuration...");
    let mut config = SupervisorConfig::load_from_dir(kurogane_init::CONFIG_DIR);
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    config.apply_cmdline_overrides(&cmdline);
    let seal_policy = kurogane_init::parse_seal_policy(&cmdline)?;
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Appliance Target: compositor='{}', entrypoint='{}', seals={:?}",
        config.compositor, config.entrypoint, seal_policy
    );

    let run_user = Path::new("/run/user/1000");
    ensure_runtime_dir(run_user);

    // Setup runtime environment for Wayland & Seat
    std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
    std::env::set_var("SEATD_VTBOUND", "0");
    std::env::set_var("HOME", "/data");
    std::env::set_var("XDG_CONFIG_HOME", "/data/.config");
    std::env::set_var("XDG_CACHE_HOME", "/data/.cache");
    std::env::set_var("XDG_DATA_HOME", "/data/.local/share");

    for (k, v) in &config.env {
        if matches!(
            k.as_str(),
            "LD_PRELOAD" | "LD_LIBRARY_PATH" | "LD_AUDIT" | "PATH" | "XDG_RUNTIME_DIR" | "HOME"
        ) {
            eprintln!(
                "[kurogane-init] Ignoring disallowed recipe env override: {}",
                k
            );
            continue;
        }
        std::env::set_var(k, v);
    }

    let verify_mode = kurogane_init::is_verify_app_mode(&cmdline);

    // Initialize signalfd + epoll BEFORE spawning seatd, compositor, proxy, or client.
    let mut event_loop = event_loop::EventLoop::new()?;
    let mut seatd_pid = hardware::DrmManager::init_seat_tracked()?;

    let self_exe =
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/proc/self/exe"));
    let mut backend_comp_pid: Option<nix::unistd::Pid> = None;
    let mut proxy_pid: Option<nix::unistd::Pid> = None;

    let (target_bin, target_args, is_proxy_client): (String, Vec<String>, bool) =
        if config.compositor == "proxy" {
            let comp_runtime_dir = Path::new("/run/kurogane-comp");
            // Isolate compositor & proxy on UID 1001 from untrusted client UID 1000.
            // Sticky bit 0o1770 on /run/user/1000 lets UID 1000 create its own files and
            // connect to wayland-0 (owned 1001:1000 0660) without unlinking proxy sockets.
            ensure_runtime_dir_owner(comp_runtime_dir, 1001, 1001, 0o700);
            ensure_runtime_dir_owner(run_user, 1001, 1000, 0o1770);
            let comp_sock = "/run/kurogane-comp/wayland-0";
            let proxy_sock = "/run/user/1000/wayland-0";
            let _ = fs::remove_file(comp_sock);
            let _ = fs::remove_file(proxy_sock);

            // 1. Spawn backend compositor bound to /run/kurogane-comp/wayland-0 under UID 1001
            let backend_bin = resolve_bin(&config.proxy_backend).ok_or(
                KuroganeError::WaylandProxyError("proxy_backend compositor binary not found"),
            )?;
            let holder_str = self_exe.to_string_lossy().to_string();
            let (comp_exe, comp_args) =
                build_compositor_invocation(&backend_bin, "", &[], Some(&holder_str));
            let comp_pid = spawn_sandboxed_appliance_with_identity(
                &comp_exe,
                &comp_args,
                "/data",
                "/run/kurogane-comp",
                true,
                1001,
                1001,
            )?;
            backend_comp_pid = Some(comp_pid);

            if !wait_for_path(Path::new(comp_sock), std::time::Duration::from_secs(5)) {
                let mut extras = vec![comp_pid];
                if let Some(sp) = seatd_pid {
                    extras.push(sp);
                }
                let _ = deterministic_teardown_pids(None, &extras);
                return Err(KuroganeError::WaylandProxyError(
                    "Backend compositor failed to bind /run/kurogane-comp/wayland-0",
                ));
            }

            // 2. Spawn sandboxed proxy helper listening on /run/user/1000/wayland-0 -> /run/kurogane-comp/wayland-0
            let ppid = spawn_sandboxed_proxy(&self_exe, proxy_sock, comp_sock, seal_policy)?;
            proxy_pid = Some(ppid);

            if !wait_for_path(Path::new(proxy_sock), std::time::Duration::from_secs(3)) {
                let mut extras = vec![ppid, comp_pid];
                if let Some(sp) = seatd_pid {
                    extras.push(sp);
                }
                let _ = deterministic_teardown_pids(None, &extras);
                return Err(KuroganeError::WaylandProxyError(
                    "Sandboxed proxy failed to bind /run/user/1000/wayland-0",
                ));
            }

            // 3. Client connects strictly to /run/user/1000/wayland-0
            let entry_bin = resolve_bin(&config.entrypoint).ok_or(
                KuroganeError::WaylandProxyError("Appliance entrypoint binary not found"),
            )?;
            (entry_bin, config.args.clone(), true)
        } else if let Some(comp_bin) = resolve_bin(&config.compositor) {
            let (b, a) =
                build_compositor_invocation(&comp_bin, &config.entrypoint, &config.args, None);
            (b, a, false)
        } else if let Some(entry_bin) = resolve_bin(&config.entrypoint) {
            (entry_bin, config.args.clone(), false)
        } else if Path::new("/usr/bin/true").exists() {
            ("/usr/bin/true".to_string(), vec![], false)
        } else {
            ("true".to_string(), vec![], false)
        };

    println!(
        "\x1b[1;34m[kurogane-init]\x1b[0m Spawning supervised child in sandboxed envelope: {} {:?}",
        target_bin, target_args
    );

    let child_pid = spawn_sandboxed_appliance_with_runtime(
        &target_bin,
        &target_args,
        "/data",
        "/run/user/1000",
        !is_proxy_client && is_compositor_bin(&target_bin),
    )?;

    println!(
        "\x1b[1;34m[kurogane-init]\x1b[0m Entering root PID 1 supervisor loop (signalfd + waitpid) for child PID: {:?}",
        child_pid
    );

    let mut child_reaped = false;
    let mut shutdown_action = ShutdownAction::PowerOff;
    let mut token_buf = [0u64; 16];
    let mut sig_buf = [signals::SignalEvent::Ignored(0); 16];
    let mut reap_buf = [(
        nix::unistd::Pid::from_raw(0),
        nix::sys::wait::WaitStatus::StillAlive,
    ); 16];

    // Single-threaded reactive signal supervisor loop (zero heap allocation in steady state).
    'event_loop: loop {
        let n_tokens =
            event_loop.poll_timeout_into(nix::sys::epoll::EpollTimeout::NONE, &mut token_buf)?;

        for &token in &token_buf[..n_tokens] {
            if token == event_loop::TOKEN_SIGNAL {
                let n_sigs = event_loop.dispatch_signals_into(&mut sig_buf)?;
                for &sig in &sig_buf[..n_sigs] {
                    match sig {
                        signals::SignalEvent::PowerOff => {
                            println!("\x1b[1;33m[kurogane-init]\x1b[0m Power-off signal received. Forwarding SIGTERM to children...");
                            shutdown_action = ShutdownAction::PowerOff;
                            break 'event_loop;
                        }
                        signals::SignalEvent::Reboot => {
                            println!("\x1b[1;33m[kurogane-init]\x1b[0m Reboot signal (SIGTERM) received. Forwarding SIGTERM to children...");
                            shutdown_action = ShutdownAction::Reboot;
                            break 'event_loop;
                        }
                        signals::SignalEvent::ChildExit(pid, status) => {
                            if pid == child_pid {
                                println!("\x1b[1;34m[kurogane-init]\x1b[0m Supervised child exited with status: {}", status);
                                if verify_mode {
                                    if status == 0 {
                                        println!("\x1b[1;32m[TEST-PASS]\x1b[0m Appliance {} exited cleanly (status 0).", config.entrypoint);
                                    } else {
                                        eprintln!("\x1b[1;31m[TEST-FAIL]\x1b[0m Appliance {} exited with status {}.", config.entrypoint, status);
                                    }
                                }
                                break 'event_loop;
                            } else if Some(pid) == proxy_pid {
                                eprintln!("\x1b[1;33m[kurogane-init]\x1b[0m Supervised proxy helper exited with status: {} (isolated from PID 1)", status);
                                proxy_pid = None;
                            } else if Some(pid) == backend_comp_pid {
                                eprintln!("\x1b[1;33m[kurogane-init]\x1b[0m Backend compositor exited with status: {}", status);
                                backend_comp_pid = None;
                                break 'event_loop;
                            } else if Some(pid) == seatd_pid {
                                eprintln!(
                                    "\x1b[1;33m[kurogane-init]\x1b[0m seatd exited with status: {}",
                                    status
                                );
                                seatd_pid = None;
                            }
                        }
                        signals::SignalEvent::ChildKilled(pid, signo) => {
                            if pid == child_pid {
                                eprintln!("\x1b[1;31m[kurogane-init]\x1b[0m Supervised child killed by signal: {}", signo);
                                if verify_mode {
                                    eprintln!("\x1b[1;31m[TEST-FAIL]\x1b[0m Appliance {} killed by signal {}.", config.entrypoint, signo);
                                }
                                break 'event_loop;
                            } else if Some(pid) == proxy_pid {
                                eprintln!("\x1b[1;33m[kurogane-init]\x1b[0m Supervised proxy helper killed by signal: {} (isolated from PID 1)", signo);
                                proxy_pid = None;
                            } else if Some(pid) == backend_comp_pid {
                                eprintln!("\x1b[1;31m[kurogane-init]\x1b[0m Backend compositor killed by signal: {}", signo);
                                backend_comp_pid = None;
                                break 'event_loop;
                            } else if Some(pid) == seatd_pid {
                                eprintln!(
                                    "\x1b[1;31m[kurogane-init]\x1b[0m seatd killed by signal: {}",
                                    signo
                                );
                                seatd_pid = None;
                            }
                        }
                        signals::SignalEvent::Ignored(_) => {}
                    }
                }

                let n_reaped = event_loop::EventLoop::reap_zombies_into(&mut reap_buf);
                for &(pid, status) in &reap_buf[..n_reaped] {
                    if pid == child_pid {
                        child_reaped = true;
                        if verify_mode {
                            if matches!(status, nix::sys::wait::WaitStatus::Exited(_, 0)) {
                                println!("\x1b[1;32m[TEST-PASS]\x1b[0m Appliance {} exited cleanly (status 0).", config.entrypoint);
                            } else {
                                eprintln!("\x1b[1;31m[TEST-FAIL]\x1b[0m Appliance {} exited abnormally: {:?}.", config.entrypoint, status);
                            }
                        }
                        break 'event_loop;
                    } else if Some(pid) == proxy_pid {
                        eprintln!("\x1b[1;33m[kurogane-init]\x1b[0m Reaped proxy helper {:?} (isolated from PID 1)", status);
                        proxy_pid = None;
                    } else if Some(pid) == backend_comp_pid {
                        backend_comp_pid = None;
                        break 'event_loop;
                    } else if Some(pid) == seatd_pid {
                        seatd_pid = None;
                    }
                }
            }
        }
    }

    let mut extra_pids = Vec::with_capacity(3);
    if let Some(ppid) = proxy_pid {
        extra_pids.push(ppid);
    }
    if let Some(bpid) = backend_comp_pid {
        extra_pids.push(bpid);
    }
    if let Some(spid) = seatd_pid {
        extra_pids.push(spid);
    }

    let target_child = if child_reaped { None } else { Some(child_pid) };
    deterministic_teardown_pids(target_child, &extra_pids).map(|_| shutdown_action)
}

fn is_compositor_bin(target_bin: &str) -> bool {
    target_bin.ends_with("cage")
        || target_bin.ends_with("labwc")
        || target_bin.ends_with("sway")
        || target_bin.ends_with("dwl")
}

/// Spawns the supervised appliance child process within an async-signal-safe sandbox envelope:
/// 1. Unblocks `{SIGCHLD, SIGTERM, SIGINT, SIGPWR}` before `execve`
/// 2. Places child in its own process group (`setpgid(0, 0)`) for clean `-pgid` teardown
/// 3. Least-privilege Landlock LSM filesystem path confinement (no EXECUTE/MAKE_CHAR/MAKE_BLOCK/IOCTL_DEV on data/run/tmp)
/// 4. Pre-compiled tightened Seccomp-BPF filter (`compile_appliance_bpf_filter()`)
/// 5. Atomic fail-closed drop to unprivileged UID/GID 1000 (+ bounding set drop + `PR_SET_DUMPABLE=0`)
/// 6. Parent-side Cgroups v2 governor attachment
pub fn spawn_sandboxed_appliance_with_runtime(
    target_bin: &str,
    target_args: &[String],
    data_dir: &str,
    xdg_runtime_dir: &str,
    is_compositor: bool,
) -> Result<nix::unistd::Pid, KuroganeError> {
    spawn_sandboxed_appliance_with_identity(
        target_bin,
        target_args,
        data_dir,
        xdg_runtime_dir,
        is_compositor,
        1000,
        1000,
    )
}

pub fn spawn_sandboxed_appliance_with_identity(
    target_bin: &str,
    target_args: &[String],
    data_dir: &str,
    xdg_runtime_dir: &str,
    is_compositor: bool,
    uid: u32,
    gid: u32,
) -> Result<nix::unistd::Pid, KuroganeError> {
    let mut cmd = Command::new(target_bin);
    cmd.args(target_args);
    cmd.env("XDG_RUNTIME_DIR", xdg_runtime_dir);
    if is_compositor {
        cmd.env_remove("WAYLAND_DISPLAY");
        cmd.env_remove("WAYLAND_SOCKET");
    } else {
        cmd.env("WAYLAND_DISPLAY", "wayland-0");
    }
    cmd.env("SEATD_VTBOUND", "0");
    cmd.env("HOME", "/data");
    cmd.env("XDG_CONFIG_HOME", "/data/.config");
    cmd.env("XDG_CACHE_HOME", "/data/.cache");
    cmd.env("XDG_DATA_HOME", "/data/.local/share");
    cmd.env("XCURSOR_THEME", "Adwaita");
    cmd.env("XCURSOR_SIZE", "24");

    // Pre-allocate null-terminated CStrings before fork(2) to guarantee async-signal-safety.
    // Compositors need `/run` (for `/run/seatd.sock`); untrusted clients are scoped strictly
    // to their own `xdg_runtime_dir` so they cannot reach `/run/kurogane-comp` or `/run/seatd.sock`.
    let data_c = std::ffi::CString::new(data_dir)
        .unwrap_or_else(|_| std::ffi::CString::new("/data").unwrap());
    let run_scope = if is_compositor {
        "/run"
    } else {
        xdg_runtime_dir
    };
    let run_c = std::ffi::CString::new(run_scope)
        .unwrap_or_else(|_| std::ffi::CString::new("/run/user/1000").unwrap());
    let dev_c = std::ffi::CString::new("/dev").unwrap();
    let shm_c = std::ffi::CString::new("/dev/shm").unwrap();
    let tmp_c = std::ffi::CString::new("/tmp").unwrap();
    let data_ptr = data_c.as_ptr() as usize;
    let run_ptr = run_c.as_ptr() as usize;
    let dev_ptr = dev_c.as_ptr() as usize;
    let shm_ptr = shm_c.as_ptr() as usize;
    let tmp_ptr = tmp_c.as_ptr() as usize;

    let bpf_filter = seccomp::compile_appliance_bpf_filter();

    unsafe {
        cmd.pre_exec(move || {
            // 0. Unblock signalfd-masked signals and isolate child process group for `-pgid` teardown
            if signals::unblock_signals_async_safe() != 0 {
                libc::_exit(121);
            }
            let _ = libc::setpgid(0, 0);

            // 1. Least-privilege Landlock application (zero heap allocations, fail-closed on required path error)
            let rules = [
                sandbox::LandlockPathRuleRaw {
                    path: data_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_DATA_RW_FS,
                    required: true,
                },
                sandbox::LandlockPathRuleRaw {
                    path: run_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_RUNTIME_DIR_FS,
                    required: false,
                },
                sandbox::LandlockPathRuleRaw {
                    path: tmp_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_RUNTIME_DIR_FS,
                    required: false,
                },
                sandbox::LandlockPathRuleRaw {
                    path: dev_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_DEV_RW_FS,
                    required: false,
                },
                sandbox::LandlockPathRuleRaw {
                    path: shm_ptr as *const libc::c_char,
                    allowed_access: sandbox::LANDLOCK_RUNTIME_DIR_FS,
                    required: false,
                },
            ];
            let landlock_res = sandbox::apply_landlock_rules_raw(&rules);
            if landlock_res < 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_LANDLOCK_FAILED);
            }

            // 2. Tightened Seccomp-BPF installation (zero heap allocations, fail-closed)
            let seccomp_res = seccomp::apply_seccomp_filter_raw(&bpf_filter);
            if seccomp_res != 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_SECCOMP_FAILED);
            }

            // 3. Atomic fail-closed privilege drop + bounding set drop + capability zeroing + dumpable=0
            if sandbox::drop_privileges_fail_closed(uid, gid).is_err() {
                libc::_exit(sandbox::exit_code::PRIVILEGE_RETAINED_ROOT);
            }

            Ok(())
        });
    }

    let child = cmd
        .spawn()
        .map_err(|_| KuroganeError::HardwareError("Failed to spawn supervised child process"))?;
    let child_pid = child.id() as i32;

    // Attach child PID to Cgroups v2 governor from parent supervisor (async-safe)
    let cgroup_procs = "/sys/fs/cgroup/kurogane/cgroup.procs";
    if Path::new(cgroup_procs).exists() {
        let _ = fs::write(cgroup_procs, format!("{}\n", child_pid));
    }

    Ok(nix::unistd::Pid::from_raw(child_pid))
}

pub fn spawn_sandboxed_appliance(
    target_bin: &str,
    target_args: &[String],
    data_dir: &str,
) -> Result<nix::unistd::Pid, KuroganeError> {
    spawn_sandboxed_appliance_with_runtime(
        target_bin,
        target_args,
        data_dir,
        "/run/user/1000",
        is_compositor_bin(target_bin),
    )
}

fn terminate_process_group(pid: nix::unistd::Pid) {
    // Check immediately if already reaped or nonexistent (avoid ECHILD 100ms spin / PID reuse).
    match nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)) {
        Ok(nix::sys::wait::WaitStatus::Exited(_, _))
        | Ok(nix::sys::wait::WaitStatus::Signaled(_, _, _))
        | Err(nix::errno::Errno::ECHILD) => return,
        _ => {}
    }

    let pgid = nix::unistd::Pid::from_raw(-pid.as_raw());
    if nix::sys::signal::kill(pgid, nix::sys::signal::Signal::SIGTERM).is_err() {
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
    }

    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_millis(100) {
        match nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)) {
            Ok(nix::sys::wait::WaitStatus::Exited(_, _))
            | Ok(nix::sys::wait::WaitStatus::Signaled(_, _, _))
            | Err(nix::errno::Errno::ECHILD) => return,
            _ => timer::MonotonicTimer::sleep(std::time::Duration::from_millis(2)),
        }
    }
    if nix::sys::signal::kill(pgid, nix::sys::signal::Signal::SIGKILL).is_err() {
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    }
}

pub fn deterministic_teardown_pids(
    child_pid: Option<nix::unistd::Pid>,
    extra_pids: &[nix::unistd::Pid],
) -> Result<kurogane_init::TeardownReport, KuroganeError> {
    println!("\x1b[1;33m[kurogane-init]\x1b[0m App Exited. Commencing Deterministic Teardown...");

    // 1. Signal primary child process group, then auxiliary tracked helpers (proxy, backend compositor, seatd).
    if let Some(pid) = child_pid {
        terminate_process_group(pid);
    }
    for &pid in extra_pids {
        terminate_process_group(pid);
    }

    // 2. If running inside the kurogane cgroup v2 subtree, terminate any remaining descendants atomically.
    let cgroup_kill = Path::new("/sys/fs/cgroup/kurogane/cgroup.kill");
    if cgroup_kill.exists() {
        let _ = fs::write(cgroup_kill, "1\n");
    }

    // 3. Non-blocking drain of all orphaned zombie child processes
    let reaped = event_loop::EventLoop::reap_zombies();

    // 4. Flush & unmount persistent storage volume, reporting real clean-unmount outcome
    let (syncfs_clean, unmount_clean) =
        match storage::StorageManager::unmount_data_volume(Path::new("/data")) {
            Ok(clean) => (true, clean),
            Err(e) => {
                eprintln!("[teardown] [WARN] Failed to unmount /data cleanly: {:?}", e);
                (false, false)
            }
        };

    // 5. Global kernel barrier
    unsafe {
        libc::sync();
    }

    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Teardown complete (syncfs_clean={}, unmount_clean={}).",
        syncfs_clean, unmount_clean
    );
    Ok(kurogane_init::TeardownReport {
        syncfs_clean,
        unmount_clean,
        reaped_zombies: reaped.len(),
    })
}

pub fn deterministic_teardown(
    child_pid: Option<nix::unistd::Pid>,
) -> Result<kurogane_init::TeardownReport, KuroganeError> {
    deterministic_teardown_pids(child_pid, &[])
}

pub fn teardown() -> Result<(), KuroganeError> {
    deterministic_teardown(None).map(|_| ())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.len() >= 2 && args[1] == "--hold" {
        loop {
            unsafe {
                libc::pause();
            }
        }
    }

    if args.len() >= 4 && args[1] == "--proxy" {
        let proxy_sock = &args[2];
        let comp_sock = &args[3];
        let mut seal_policy = BufferSealPolicy::AutoApplySeals;
        if args.len() > 4 {
            if args.len() == 6 && args[4] == "--seals" {
                seal_policy = match args[5].as_str() {
                    "enforce" => BufferSealPolicy::RejectUnsealed,
                    "auto" => BufferSealPolicy::AutoApplySeals,
                    other => {
                        eprintln!("[kurogane-init] Invalid --seals value: {}", other);
                        std::process::exit(2);
                    }
                };
            } else {
                eprintln!(
                    "[kurogane-init] Invalid arguments to --proxy: {:?}",
                    &args[4..]
                );
                std::process::exit(2);
            }
        }
        println!(
            "\x1b[1;32m[kurogane-init]\x1b[0m Running Wayland proxy mode (single-threaded reactor, seals={:?}): {} -> {}",
            seal_policy, proxy_sock, comp_sock
        );
        if let Err(e) = wayland_proxy::run_standalone_reactor(proxy_sock, comp_sock, seal_policy) {
            eprintln!("[kurogane-init] Proxy reactor failed: {:?}", e);
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    if args.len() >= 3 && args[1] == "--test-seccomp" {
        let syscall_target = &args[2];
        println!(
            "\x1b[1;33m[kurogane-init]\x1b[0m Applying appliance seccomp filter for test: {}",
            syscall_target
        );
        if let Err(e) = seccomp::apply_appliance_confinement() {
            eprintln!("SECCOMP_APPLY_FAILED: {:?}", e);
            std::process::exit(1);
        }
        match syscall_target.as_str() {
            "ptrace" => unsafe {
                libc::ptrace(0, 0, 0, 0);
            },
            "reboot" => unsafe {
                libc::reboot(libc::RB_AUTOBOOT);
            },
            "keyctl" => unsafe {
                libc::syscall(libc::SYS_keyctl, 0, 0, 0, 0);
            },
            "bpf" => unsafe {
                libc::syscall(libc::SYS_bpf, 0, 0, 0);
            },
            "io_uring" => unsafe {
                libc::syscall(libc::SYS_io_uring_setup, 0, 0);
            },
            "unshare" => unsafe {
                libc::syscall(libc::SYS_unshare, libc::CLONE_NEWUSER);
            },
            "setns" => unsafe {
                libc::syscall(libc::SYS_setns, -1, 0);
            },
            "userfaultfd" => unsafe {
                libc::syscall(libc::SYS_userfaultfd, 0);
            },
            "mount" => unsafe {
                libc::syscall(
                    libc::SYS_mount,
                    std::ptr::null::<libc::c_char>(),
                    std::ptr::null::<libc::c_char>(),
                    std::ptr::null::<libc::c_char>(),
                    0u64,
                    std::ptr::null::<libc::c_void>(),
                );
            },
            "process_vm_readv" => unsafe {
                libc::syscall(libc::SYS_process_vm_readv, 0, 0, 0, 0, 0, 0);
            },
            "clone_newuser" => unsafe {
                libc::syscall(libc::SYS_clone, libc::CLONE_NEWUSER as libc::c_ulong, 0);
            },
            "clone_newnet" => unsafe {
                libc::syscall(libc::SYS_clone, libc::CLONE_NEWNET as libc::c_ulong, 0);
            },
            "clone3" => {
                let rc = unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0usize) };
                if rc == -1 && nix::errno::Errno::last_raw() == libc::ENOSYS {
                    println!("CLONE3_ENOSYS_BLOCKED");
                    std::process::exit(0);
                }
                eprintln!(
                    "CLONE3_UNEXPECTED: rc={} errno={}",
                    rc,
                    nix::errno::Errno::last_raw()
                );
                std::process::exit(1);
            }
            "tiocsti" => unsafe {
                let mut byte = 0u8;
                libc::syscall(
                    libc::SYS_ioctl,
                    -1,
                    seccomp::IOCTL_TIOCSTI as libc::c_ulong,
                    &mut byte as *mut u8,
                );
            },
            "tioclinux" => unsafe {
                let mut byte = 0u8;
                libc::syscall(
                    libc::SYS_ioctl,
                    -1,
                    seccomp::IOCTL_TIOCLINUX as libc::c_ulong,
                    &mut byte as *mut u8,
                );
            },
            "pidfd_getfd" => unsafe {
                libc::syscall(seccomp::SYS_PIDFD_GETFD as libc::c_long, -1, 0, 0);
            },
            "fsopen" => unsafe {
                libc::syscall(
                    seccomp::SYS_FSOPEN as libc::c_long,
                    std::ptr::null::<libc::c_char>(),
                    0,
                );
            },
            "chroot" => unsafe {
                libc::syscall(
                    seccomp::SYS_CHROOT as libc::c_long,
                    std::ptr::null::<libc::c_char>(),
                );
            },
            "allowed" => {
                let pid = unsafe { libc::getpid() };
                println!("ALLOWED_SUCCESS: pid={}", pid);
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown syscall target: {}", other);
                std::process::exit(2);
            }
        }
        println!("SYSCALL_NOT_KILLED");
        std::process::exit(0);
    }

    if args.len() >= 4 && args[1] == "--test-landlock" {
        let allowed_dir = &args[2];
        let write_target = &args[3];
        println!("\x1b[1;33m[kurogane-init]\x1b[0m Applying Landlock sandbox (allowed={}) write_target={}", allowed_dir, write_target);
        if let Err(e) = sandbox::LandlockSandbox::restrict_paths(&[allowed_dir]) {
            eprintln!("LANDLOCK_RESTRICT_FAILED: {:?}", e);
            std::process::exit(1);
        }
        match fs::write(write_target, "kurogane_defense_verification\n") {
            Ok(_) => {
                println!("WRITE_ALLOWED: {}", write_target);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("WRITE_DENIED: {} ({})", write_target, e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 4 && args[1] == "--test-userns" {
        let uid: u32 = args[2].parse().unwrap_or(1000);
        let gid: u32 = args[3].parse().unwrap_or(1000);
        println!(
            "\x1b[1;33m[kurogane-init]\x1b[0m Testing UserNS unshare: uid={}, gid={}",
            uid, gid
        );
        if let Err(e) = sandbox::setup_user_namespace(uid, gid) {
            eprintln!("USERNS_SETUP_FAILED: {:?}", e);
            std::process::exit(1);
        }
        let cur_uid = unsafe { libc::geteuid() };
        let cur_gid = unsafe { libc::getegid() };
        println!("USERNS_SUCCESS: uid={} gid={}", cur_uid, cur_gid);
        std::process::exit(0);
    }

    if args.len() >= 4 && args[1] == "--sandbox-exec" {
        let data_dir = &args[2];
        let cmd = &args[3];
        let cmd_args = &args[4..];
        println!(
            "\x1b[1;33m[kurogane-init]\x1b[0m Entering sandbox (data_dir={}) and exec: {}",
            data_dir, cmd
        );
        if let Err(e) = sandbox::enter_sandbox(1000, 1000, data_dir) {
            eprintln!("SANDBOX_ENTER_FAILED: {:?}", e);
            std::process::exit(1);
        }
        let err = Command::new(cmd).args(cmd_args).exec();
        eprintln!("Failed to exec: {}", err);
        std::process::exit(1);
    }

    if args.len() >= 3 && args[1] == "--test-storage-fsck" {
        let dev = Path::new(&args[2]);
        println!("\x1b[1;33m[kurogane-init]\x1b[0m Testing automated pre-mount journal replay fsck on {:?}", dev);
        match storage::StorageManager::replay_journal_fsck(dev) {
            Ok(dur) => {
                println!("FSCK_REPLAY_SUCCESS: {:.2}ms", dur.as_secs_f64() * 1000.0);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("FSCK_REPLAY_FAILED: {:?}", e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 4 && args[1] == "--test-storage-mount" {
        let dev = Path::new(&args[2]);
        let target = Path::new(&args[3]);
        println!("\x1b[1;33m[kurogane-init]\x1b[0m Testing persistent mount with data=journal: {:?} -> {:?}", dev, target);
        match storage::StorageManager::mount_persistent(dev, target) {
            Ok(_) => {
                println!("MOUNT_PERSISTENT_SUCCESS");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("MOUNT_PERSISTENT_FAILED: {:?}", e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 3 && args[1] == "--test-storage-sync" {
        let target = Path::new(&args[2]);
        println!(
            "\x1b[1;33m[kurogane-init]\x1b[0m Testing atomic syncfs on {:?}",
            target
        );
        if let Err(e) = storage::StorageManager::sync_data_volume(target) {
            eprintln!("SYNC_FAILED: {:?}", e);
            std::process::exit(1);
        }
        println!("SYNC_SUCCESS");
        std::process::exit(0);
    }

    if args.len() >= 4 && args[1] == "--test-ledger-write" {
        let path = Path::new(&args[2]);
        let payload = args[3].as_bytes();
        match storage::StorageStateLedger::write_state(path, payload) {
            Ok(seq) => {
                println!("LEDGER_WRITE_SUCCESS: seq={}", seq);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("LEDGER_WRITE_FAILED: {:?}", e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 3 && args[1] == "--test-ledger-read" {
        let path = Path::new(&args[2]);
        match storage::StorageStateLedger::read_latest_state(path) {
            Ok(Some(block)) => {
                let payload = String::from_utf8_lossy(&block.payload[..block.payload_len as usize]);
                println!(
                    "LEDGER_READ_SUCCESS: seq={} payload={}",
                    block.sequence, payload
                );
                std::process::exit(0);
            }
            Ok(None) => {
                println!("LEDGER_READ_EMPTY");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("LEDGER_READ_FAILED: {:?}", e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 4 && args[1] == "--test-storage-quarantine" {
        let target = Path::new(&args[2]);
        let dev = Path::new(&args[3]);
        let err = KuroganeError::HardwareError("Simulated unrecoverable block failure");
        match storage::StorageManager::quarantine_and_mount_ephemeral(target, dev, &err) {
            Ok(_) => {
                println!("QUARANTINE_SUCCESS");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("QUARANTINE_FAILED: {:?}", e);
                std::process::exit(1);
            }
        }
    }

    if args.len() >= 2 && args[1] == "--test-drm-probe" {
        println!("\x1b[1;33m[kurogane-init]\x1b[0m Probing DRM hardware and rendering mode...");
        let choice = hardware::DrmManager::interrogate_drm();
        println!("DRM_PROBE_RESULT: {:?}", choice);
        std::process::exit(0);
    }

    if args.len() >= 2 && args[1] == "--test-gpu-fallback" {
        println!("\x1b[1;33m[kurogane-init]\x1b[0m Testing GPU Pixman CPU fallback mode...");
        hardware::DrmManager::apply_renderer_env(&hardware::RendererChoice::PixmanCpuFallback);
        let wlr = std::env::var("WLR_RENDERER").unwrap_or_default();
        let libgl = std::env::var("LIBGL_ALWAYS_SOFTWARE").unwrap_or_default();
        if wlr == "pixman" && libgl == "1" {
            println!("GPU_FALLBACK_SUCCESS: WLR_RENDERER=pixman LIBGL_ALWAYS_SOFTWARE=1");
            std::process::exit(0);
        } else {
            eprintln!(
                "GPU_FALLBACK_FAILED: WLR_RENDERER={} LIBGL_ALWAYS_SOFTWARE={}",
                wlr, libgl
            );
            std::process::exit(1);
        }
    }

    if args.len() >= 2 && args[1].starts_with("--") {
        eprintln!("\x1b[1;31m[kurogane-init]\x1b[0m Unknown flag: {}", args[1]);
        exit(2);
    }

    println!("\x1b[1;32m[kurogane-init]\x1b[0m Booting Kurogane Micro-Supervisor (PID 1)...");

    let mut current_state = SupervisorState::VfsAssembly;

    loop {
        println!(
            "\x1b[1;34m[kurogane-init]\x1b[0m Entering State: {:?}",
            current_state
        );
        match current_state {
            SupervisorState::VfsAssembly => {
                current_state = current_state.step(init_vfs());
            }
            SupervisorState::CgroupInit => {
                let recipe_mb =
                    fs::read_to_string(Path::new(kurogane_init::CONFIG_DIR).join("memory"))
                        .ok()
                        .and_then(|s| {
                            let t = s.trim();
                            if let Some(g) = t.strip_suffix('G').or_else(|| t.strip_suffix('g')) {
                                g.parse::<u64>().ok().map(|v| v.saturating_mul(1024))
                            } else if let Some(m) =
                                t.strip_suffix('M').or_else(|| t.strip_suffix('m'))
                            {
                                m.parse::<u64>().ok()
                            } else {
                                t.parse::<u64>().ok()
                            }
                        })
                        .filter(|&mb| mb > 0);
                current_state = current_state.step(init_cgroups_with_governor(recipe_mb));
            }
            SupervisorState::HardwareArbitration => {
                current_state = current_state.step(hardware_arbitration());
            }
            SupervisorState::AudioInit => {
                current_state = current_state.step(init_audio());
            }
            SupervisorState::CartridgeMount => {
                current_state = current_state.step(cartridge_mount());
            }
            SupervisorState::Execution => match execution() {
                Ok(action) => {
                    unsafe {
                        libc::sync();
                    }
                    if std::process::id() == 1 {
                        let cmd = match action {
                            ShutdownAction::Reboot => {
                                println!("\x1b[1;32m[kurogane-init]\x1b[0m Cartridge cycle completed. Rebooting.");
                                libc::RB_AUTOBOOT
                            }
                            ShutdownAction::PowerOff => {
                                println!("\x1b[1;32m[kurogane-init]\x1b[0m Cartridge cycle completed. Powering off.");
                                libc::RB_POWER_OFF
                            }
                        };
                        let rc = unsafe { libc::reboot(cmd) };
                        if rc != 0 {
                            eprintln!(
                                "[kurogane-init] reboot({:#x}) failed (errno={}); halting PID 1 instead of looping.",
                                cmd,
                                nix::errno::Errno::last_raw()
                            );
                        }
                        loop {
                            unsafe {
                                libc::pause();
                            }
                        }
                    }
                    exit(0);
                }
                Err(e) => current_state = SupervisorState::Recovery(e),
            },
            SupervisorState::Recovery(err) => {
                eprintln!(
                    "\x1b[1;31m[kurogane-init]\x1b[0m CRITICAL FAILURE: {:?}",
                    err
                );
                if std::process::id() == 1 {
                    eprintln!("[kurogane-init] PID 1 fatal error — syncing and powering off (no rescue shell).");
                    unsafe {
                        libc::sync();
                        libc::reboot(libc::RB_POWER_OFF);
                    }
                    // Fallback halt loop if reboot syscall is unavailable in an isolated test namespace
                    loop {
                        unsafe {
                            libc::pause();
                        }
                    }
                }
                exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cgroup_memory_limit_calculation() {
        assert_eq!(calculate_cgroup_memory_limit(800), "838860800");
        assert_eq!(calculate_cgroup_memory_limit(1024), "1073741824");
    }

    #[test]
    fn test_dynamic_ram_governor_topology_calculations() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * 1024 * 1024;

        // 1. Total RAM <= 1 GiB: 512 MiB -> 75% = 384 MiB
        let lim_512m = compute_dynamic_memory_limit(512 * MIB, None);
        assert_eq!(lim_512m, 384 * MIB);

        // 2. Total RAM = 1 GiB: 1024 MiB -> 75% = 768 MiB
        let lim_1g = compute_dynamic_memory_limit(GIB, None);
        assert_eq!(lim_1g, 768 * MIB);

        // 3. 1 GiB < Total RAM <= 4 GiB: 2 GiB (2048 MiB) -> 2048 - 300 = 1748 MiB
        let lim_2g = compute_dynamic_memory_limit(2 * GIB, None);
        assert_eq!(lim_2g, (2048 - 300) * MIB);

        // 4. Total RAM > 4 GiB: 8 GiB with recipe max 4096 MiB -> 4096 MiB
        let lim_8g_custom = compute_dynamic_memory_limit(8 * GIB, Some(4096));
        assert_eq!(lim_8g_custom, 4096 * MIB);

        // 5. Total RAM > 4 GiB without recipe max -> 80% = 6.4 GiB
        let lim_8g_default = compute_dynamic_memory_limit(8 * GIB, None);
        assert_eq!(lim_8g_default, (8 * GIB * 80) / 100);

        // 6. Minimum clamp check: 64 MiB total RAM clamped to 128 MiB minimum
        let lim_tiny = compute_dynamic_memory_limit(64 * MIB, None);
        assert_eq!(lim_tiny, 128 * MIB);
    }

    #[test]
    fn test_asound_conf_dmixer_generation() {
        let conf = generate_asound_conf("1");
        assert!(conf.contains("pcm.dmixer"));
        assert!(conf.contains("type dmix"));
        assert!(conf.contains("hw:1,0"));
        assert!(conf.contains("rate 48000"));
        assert!(conf.contains("ipc_key 1024"));
    }

    #[test]
    fn test_supervisor_state_machine_happy_path() {
        let mut state = SupervisorState::VfsAssembly;
        state = state.step(Ok(()));
        assert_eq!(state, SupervisorState::CgroupInit);
        state = state.step(Ok(()));
        assert_eq!(state, SupervisorState::HardwareArbitration);
        state = state.step(Ok(()));
        assert_eq!(state, SupervisorState::AudioInit);
        state = state.step(Ok(()));
        assert_eq!(state, SupervisorState::CartridgeMount);
        state = state.step(Ok(()));
        assert_eq!(state, SupervisorState::Execution);
    }

    #[test]
    fn test_supervisor_state_machine_error_injection() {
        let states = [
            SupervisorState::VfsAssembly,
            SupervisorState::CgroupInit,
            SupervisorState::HardwareArbitration,
            SupervisorState::AudioInit,
            SupervisorState::CartridgeMount,
            SupervisorState::Execution,
        ];

        for (idx, initial_state) in states.into_iter().enumerate() {
            let err = match idx % 4 {
                0 => KuroganeError::HardwareError("DRM kernel panic simulated"),
                1 => KuroganeError::WaylandProxyError("Socket hung up"),
                2 => KuroganeError::TeardownError("Unmount failed"),
                _ => KuroganeError::VfsMountError("sysfs", nix::errno::Errno::EPERM),
            };
            let next_state = initial_state.step(Err(err));
            match next_state {
                SupervisorState::Recovery(actual_err) => {
                    assert_eq!(
                        actual_err,
                        match idx % 4 {
                            0 => KuroganeError::HardwareError("DRM kernel panic simulated"),
                            1 => KuroganeError::WaylandProxyError("Socket hung up"),
                            2 => KuroganeError::TeardownError("Unmount failed"),
                            _ => KuroganeError::VfsMountError("sysfs", nix::errno::Errno::EPERM),
                        }
                    );
                }
                other => panic!("Expected Recovery state, got {:?}", other),
            }
        }
    }

    #[test]
    fn test_supervisor_recovery_state_terminal() {
        let err = KuroganeError::HardwareError("Terminal fault");
        let recovery = SupervisorState::Recovery(err);
        let subsequent = recovery.step(Ok(()));
        assert_eq!(
            subsequent,
            SupervisorState::Recovery(KuroganeError::HardwareError("Terminal fault"))
        );
    }

    #[test]
    fn test_teardown_graceful_handling() {
        // Even when /data and /dev/loop0 are absent in local test run, teardown should complete cleanly without panicking
        let result = teardown();
        assert!(result.is_ok());
    }

    #[test]
    fn test_hardware_arbitration_safety() {
        // Must complete without error or panic even in non-root or headless test environment
        let result = hardware_arbitration();
        assert!(result.is_ok());
    }
}
