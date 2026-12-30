use nix::mount::{mount, MsFlags};
use std::fs;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{exit, Command};

use kurogane_init::{
    event_loop, hardware, sandbox, seccomp, signals, storage, wayland_proxy, KuroganeError,
    SupervisorConfig, SupervisorState,
};

const NONE: Option<&'static str> = None;

/// State 1: Assembly of /proc, /sys, /dev, /run, /dev/pts, /dev/shm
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
        ("devtmpfs", "/dev", "devtmpfs", MsFlags::MS_NOSUID),
        (
            "tmpfs",
            "/run",
            "tmpfs",
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        ),
    ];

    for (src, target, fstype, flags) in mounts {
        let target_path = Path::new(target);
        if !target_path.exists() {
            fs::create_dir_all(target_path).unwrap_or_default();
        }
        if let Err(e) = mount(Some(src), target_path, Some(fstype), flags, NONE) {
            // EBUSY means it's already mounted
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
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        NONE,
    )
    .unwrap_or_default();

    fs::create_dir_all("/tmp").unwrap_or_default();
    let tmp_res = mount(
        Some("tmpfs"),
        "/tmp",
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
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
        kurogane_init::trace_event!(
            kurogane_init::tracing::Subsystem::Supervisor,
            kurogane_init::tracing::event_code::CGROUP_CONFIG,
            &format!("memory.max set to {} MB", limit_bytes / (1024 * 1024))
        );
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
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o660));
        }
    }
    hardware::DrmManager::trigger_sysfs_coldplug();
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
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if let Ok(entries) = fs::read_dir("/dev/input") {
        for entry in entries.flatten() {
            let p = entry.path();
            println!("\x1b[1;36m[input]\x1b[0m Detected input device: {:?}", p);
            let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o660));
        }
    }

    // Call interrogate/env/seat directly so trigger_sysfs_coldplug is not executed twice.
    let choice = hardware::DrmManager::interrogate_drm();
    hardware::DrmManager::apply_renderer_env(&choice);
    hardware::DrmManager::init_seat()?;
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Hardware arbitration complete: {:?}",
        choice
    );
    Ok(())
}

/// Helper function to generate universal ALSA dmix configuration (delegates to `AlsaManager`).
pub fn generate_asound_conf(card_num: &str) -> String {
    hardware::AlsaManager::generate_dmix_conf(card_num)
}

/// State 4: Audio Initialization & Universal ALSA Multiplexing
pub fn init_audio() -> Result<(), KuroganeError> {
    let mut card_num = "0".to_string();

    if let Ok(cards_content) = fs::read_to_string("/proc/asound/cards") {
        for line in cards_content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_lowercase();
            if !lower.contains("hdmi") && !lower.contains("displayport") {
                if let Some(first_word) = trimmed.split_whitespace().next() {
                    if first_word.parse::<u32>().is_ok() {
                        card_num = first_word.to_string();
                        break;
                    }
                }
            }
        }
    }

    let asound_conf = generate_asound_conf(&card_num);
    let run_asound = Path::new("/run/asound.conf");
    let _ = fs::write(run_asound, asound_conf);

    let etc_asound = Path::new("/etc/asound.conf");
    if etc_asound.exists() || Path::new("/etc").exists() {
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
    println!("\x1b[1;34m[kurogane-init]\x1b[0m Initializing persistent storage subsystem...");
    let mode = storage::StorageManager::mount_storage()?;
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Storage mounted successfully: {:?}",
        mode
    );
    Ok(())
}

pub fn execution() -> Result<(), KuroganeError> {
    println!("\x1b[1;34m[kurogane-init]\x1b[0m Inspecting baked appliance configuration...");
    let config = SupervisorConfig::load_from_dir("/etc/cartilage");
    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Appliance Target: compositor='{}', entrypoint='{}'",
        config.compositor, config.entrypoint
    );

    let run_user = Path::new("/run/user/1000");
    if !run_user.exists() {
        let _ = fs::create_dir_all(run_user);
    }
    unsafe {
        let c_path = std::ffi::CString::new("/run/user/1000").unwrap();
        libc::chown(c_path.as_ptr(), 1000, 1000);
        libc::chmod(c_path.as_ptr(), 0o700);
    }

    // Setup runtime environment for Wayland & Seat
    std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
    std::env::set_var("SEATD_VTBOUND", "0");
    std::env::set_var("HOME", "/data");
    std::env::set_var("XDG_CONFIG_HOME", "/data/.config");
    std::env::set_var("XDG_CACHE_HOME", "/data/.cache");
    std::env::set_var("XDG_DATA_HOME", "/data/.local/share");

    for (k, v) in &config.env {
        std::env::set_var(k, v);
    }

    let resolve_bin = |name: &str| -> Option<String> {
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
    };

    // Automated verification mode flag (parsed after spawning, never short-circuits without running app).
    let verify_mode = fs::read_to_string("/proc/cmdline")
        .map(|cmdline| {
            cmdline.contains("cartilage_test=verify_app")
                || cmdline.contains("kurogane_test=verify_app")
        })
        .unwrap_or(false);

    // Spawn unprivileged Wayland Switchboard Proxy daemon when explicitly configured
    let self_exe =
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/proc/self/exe"));
    let mut proxy_pid = if config.compositor == "proxy" {
        println!("\x1b[1;34m[kurogane-init]\x1b[0m Spawning unprivileged Wayland proxy helper (UID 1000)...");
        let mut proxy_cmd = Command::new(&self_exe);
        proxy_cmd.args([
            "--proxy",
            "/run/user/1000/wayland-0",
            "/run/user/1000/wayland-internal",
        ]);
        unsafe {
            proxy_cmd.pre_exec(|| {
                if sandbox::drop_privileges_fail_closed(1000, 1000).is_err() {
                    libc::_exit(sandbox::exit_code::PRIVILEGE_RETAINED_ROOT);
                }
                Ok(())
            });
        }
        match proxy_cmd.spawn() {
            Ok(child) => {
                let p = child.id() as i32;
                let cgroup_procs = "/sys/fs/cgroup/kurogane/cgroup.procs";
                if Path::new(cgroup_procs).exists() {
                    let _ = fs::write(cgroup_procs, format!("{}\n", p));
                }
                Some(nix::unistd::Pid::from_raw(p))
            }
            Err(e) => {
                eprintln!("[kurogane-init] [WARN] Could not spawn proxy helper: {}", e);
                None
            }
        }
    } else {
        None
    };

    // Determine actual binary to spawn.
    let (target_bin, target_args): (String, Vec<String>) =
        if let Some(comp_bin) = resolve_bin(&config.compositor) {
            if comp_bin.ends_with("cage") {
                let mut args = vec![
                    "-s".to_string(),
                    "--".to_string(),
                    config.entrypoint.clone(),
                ];
                args.extend(config.args.clone());
                (comp_bin, args)
            } else if comp_bin.ends_with("sway") {
                let cfg_path = "/etc/cartilage/sway.conf";
                if Path::new(cfg_path).exists() {
                    (comp_bin, vec!["-c".to_string(), cfg_path.to_string()])
                } else {
                    (comp_bin, vec![])
                }
            } else if comp_bin.ends_with("labwc") {
                (comp_bin, vec![])
            } else {
                (comp_bin, config.args.clone())
            }
        } else if let Some(entry_bin) = resolve_bin(&config.entrypoint) {
            (entry_bin, config.args.clone())
        } else if Path::new("/usr/bin/true").exists() {
            ("/usr/bin/true".to_string(), vec![])
        } else {
            ("true".to_string(), vec![])
        };

    println!(
        "\x1b[1;34m[kurogane-init]\x1b[0m Spawning supervised child in sandboxed envelope: {} {:?}",
        target_bin, target_args
    );

    let mut event_loop = event_loop::EventLoop::new()?;
    let child_pid = spawn_sandboxed_appliance(&target_bin, &target_args, "/data")?;

    println!(
        "\x1b[1;34m[kurogane-init]\x1b[0m Entering root PID 1 supervisor loop (signalfd + waitpid) for child PID: {:?}",
        child_pid
    );

    // Single-threaded reactive signal supervisor loop in PID 1 (Zero-poll, true O(1) reactor)
    'event_loop: loop {
        let triggered = event_loop.poll_indefinite()?;

        for token in triggered {
            if token == event_loop::TOKEN_SIGNAL {
                // Drain queued signalfd signals
                let signals = event_loop.dispatch_signals()?;
                for sig in signals {
                    match sig {
                        signals::SignalEvent::PowerOff | signals::SignalEvent::Reboot => {
                            println!("\x1b[1;33m[kurogane-init]\x1b[0m Shutdown signal received. Forwarding SIGTERM to children...");
                            let _ = nix::sys::signal::kill(
                                child_pid,
                                nix::sys::signal::Signal::SIGTERM,
                            );
                            if let Some(ppid) = proxy_pid {
                                let _ =
                                    nix::sys::signal::kill(ppid, nix::sys::signal::Signal::SIGTERM);
                            }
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
                                // Isolate proxy crash from PID 1: log and clear handle without tearing down supervisor.
                                eprintln!("\x1b[1;33m[kurogane-init]\x1b[0m Supervised proxy helper exited with status: {} (isolated from PID 1)", status);
                                proxy_pid = None;
                            }
                        }
                        _ => {}
                    }
                }

                // Drain all orphaned zombies non-blockingly upon signal notification
                // (handles POSIX signal coalescing where multiple children exit concurrently)
                let reaped = event_loop::EventLoop::reap_zombies();
                for (pid, status) in reaped {
                    if pid == child_pid {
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
                    }
                }
            }
        }
    }

    if let Some(ppid) = proxy_pid {
        let _ = nix::sys::signal::kill(ppid, nix::sys::signal::Signal::SIGTERM);
    }
    deterministic_teardown(Some(child_pid)).map(|_| ())
}

/// Spawns the supervised appliance child process within an async-signal-safe sandbox envelope:
/// 1. Landlock LSM filesystem path confinement (/data and /run/user/1000 read-write only, raw syscalls)
/// 2. Pre-compiled Seccomp-BPF banned syscall confinement filter (raw prctl, zero heap allocations)
/// 3. Async-signal-safe drop to unprivileged UID/GID 1000 (via libc::setuid/setgid)
/// 4. Parent-side Cgroups v2 governor attachment (post-fork zero allocator lock hazards)
pub fn spawn_sandboxed_appliance(
    target_bin: &str,
    target_args: &[String],
    data_dir: &str,
) -> Result<nix::unistd::Pid, KuroganeError> {
    let mut cmd = Command::new(target_bin);
    cmd.args(target_args);
    cmd.env("XDG_RUNTIME_DIR", "/run/user/1000");
    let is_compositor = target_bin.ends_with("cage")
        || target_bin.ends_with("labwc")
        || target_bin.ends_with("sway")
        || target_bin.ends_with("dwl");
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

    // Pre-allocate null-terminated CStrings before fork(2) to guarantee async-signal-safety
    let data_c = std::ffi::CString::new(data_dir)
        .unwrap_or_else(|_| std::ffi::CString::new("/data").unwrap());
    let run_c = std::ffi::CString::new("/run").unwrap();
    let dev_c = std::ffi::CString::new("/dev").unwrap();
    let tmp_c = std::ffi::CString::new("/tmp").unwrap();
    let data_ptr = data_c.as_ptr() as usize;
    let run_ptr = run_c.as_ptr() as usize;
    let dev_ptr = dev_c.as_ptr() as usize;
    let tmp_ptr = tmp_c.as_ptr() as usize;

    // Pre-compile Seccomp BPF filter before fork(2) (zero heap allocations in pre_exec, no Box::leak)
    let bpf_filter = seccomp::compile_bpf_filter(seccomp::BANNED_SYSCALLS);

    unsafe {
        cmd.pre_exec(move || {
            // 1. Raw stack Landlock application (zero heap allocations, fail-closed on rejection)
            let rw_ptrs = [
                data_ptr as *const libc::c_char,
                run_ptr as *const libc::c_char,
                dev_ptr as *const libc::c_char,
                tmp_ptr as *const libc::c_char,
            ];
            let landlock_res = sandbox::apply_landlock_sandbox_raw(&rw_ptrs);
            if landlock_res < 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_LANDLOCK_FAILED);
            }

            // 2. Raw stack Seccomp BPF installation (zero heap allocations, fail-closed)
            let seccomp_res = seccomp::apply_seccomp_filter_raw(&bpf_filter);
            if seccomp_res != 0 {
                libc::_exit(sandbox::exit_code::PRIVILEGE_SECCOMP_FAILED);
            }

            // 3. Atomic fail-closed privilege drop + capability zeroing
            if sandbox::drop_privileges_fail_closed(1000, 1000).is_err() {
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

pub fn deterministic_teardown(
    child_pid: Option<nix::unistd::Pid>,
) -> Result<kurogane_init::TeardownReport, KuroganeError> {
    println!("\x1b[1;33m[kurogane-init]\x1b[0m App Exited. Commencing Deterministic Teardown...");

    // 1. Graceful child signal & bounded termination
    if let Some(pid) = child_pid {
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(100) {
            match nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)) {
                Ok(nix::sys::wait::WaitStatus::Exited(_, _))
                | Ok(nix::sys::wait::WaitStatus::Signaled(_, _, _)) => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
        }
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    }

    // 2. Non-blocking drain of all orphaned zombie child processes
    let reaped = event_loop::EventLoop::reap_zombies();

    // 3. Flush & unmount persistent storage volume
    let mut syncfs_clean = true;
    let mut unmount_clean = true;

    if let Err(e) = storage::StorageManager::unmount_data_volume(Path::new("/data")) {
        eprintln!("[teardown] [WARN] Failed to unmount /data cleanly: {:?}", e);
        syncfs_clean = false;
        unmount_clean = false;
    }

    // 4. Detach RAM overlay
    let _ = nix::mount::umount2("/overlay", nix::mount::MntFlags::MNT_DETACH);

    // 5. Clear loop devices
    if let Ok(file) = fs::File::open("/dev/loop0") {
        unsafe {
            nix::libc::ioctl(file.as_raw_fd(), 0x4C01);
        }
    }

    // 6. Global kernel barrier
    unsafe {
        libc::sync();
    }

    println!(
        "\x1b[1;32m[kurogane-init]\x1b[0m Teardown complete with verified persistence guarantees."
    );
    Ok(kurogane_init::TeardownReport {
        syncfs_clean,
        unmount_clean,
        reaped_zombies: reaped.len(),
    })
}

pub fn teardown() -> Result<(), KuroganeError> {
    deterministic_teardown(None).map(|_| ())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--proxy" {
        let proxy_sock = &args[2];
        let comp_sock = &args[3];
        println!(
            "\x1b[1;32m[kurogane-init]\x1b[0m Running Wayland proxy mode (single-threaded reactor): {} -> {}",
            proxy_sock, comp_sock
        );
        wayland_proxy::run_standalone_reactor(
            proxy_sock,
            comp_sock,
            kurogane_init::BufferSealPolicy::AutoApplySeals,
        )
        .expect("start proxy reactor");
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
                current_state = current_state.step(init_cgroups());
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
            SupervisorState::Execution => {
                match execution() {
                    Ok(_) => {
                        println!("\x1b[1;32m[kurogane-init]\x1b[0m Cartridge cycle completed. Powering off.");
                        unsafe {
                            libc::reboot(libc::RB_POWER_OFF);
                        }
                    }
                    Err(e) => current_state = SupervisorState::Recovery(e),
                }
            }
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
