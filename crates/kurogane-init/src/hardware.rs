//! Hardware & DRM Modesetting Subsystem
//! Interrogates multi-GPU DRM render nodes, detects physical vendors,
//! and automatically falls back to Pixman CPU software rendering (WLR_RENDERER=pixman)
//! if hardware modesetting or firmware blobs are unavailable.

use crate::KuroganeError;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Graphics rendering strategy selected by the hardware arbitrator.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum RendererChoice {
    HardwareGpu(PathBuf),
    PixmanCpuFallback,
}

/// Known hardware GPU vendors detected via PCI / sysfs vendor IDs.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    VirtIo,
    Unknown(String),
}

/// Structure describing an interrogated DRM display connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmConnectorInfo {
    pub card: String,
    pub connector: String,
    pub connected: bool,
    pub enabled: bool,
    pub modes: Vec<String>,
}

pub struct DrmManager;

impl DrmManager {
    /// Enumerates all DRM connectors and their connection/mode status from sysfs.
    pub fn enumerate_connectors() -> Vec<DrmConnectorInfo> {
        let mut connectors = Vec::new();
        let drm_sysfs = Path::new("/sys/class/drm");
        if !drm_sysfs.exists() {
            return connectors;
        }

        if let Ok(entries) = fs::read_dir(drm_sysfs) {
            for entry in entries.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.contains('-') && name.starts_with("card") {
                        let parts: Vec<&str> = name.splitn(2, '-').collect();
                        let card = parts[0].to_string();
                        let conn_name = parts[1].to_string();

                        let connected = fs::read_to_string(path.join("status"))
                            .map(|s| s.trim() == "connected")
                            .unwrap_or(false);

                        let enabled = fs::read_to_string(path.join("enabled"))
                            .map(|s| s.trim() == "enabled")
                            .unwrap_or(false);

                        let modes = fs::read_to_string(path.join("modes"))
                            .map(|s| s.lines().map(|l| l.trim().to_string()).collect())
                            .unwrap_or_default();

                        connectors.push(DrmConnectorInfo {
                            card,
                            connector: conn_name,
                            connected,
                            enabled,
                            modes,
                        });
                    }
                }
            }
        }

        connectors
    }

    /// Pure helper checking whether a kernel cmdline string forces Pixman CPU rendering.
    pub fn cmdline_requests_software_render(cmdline: &str) -> bool {
        for token in cmdline.split_whitespace() {
            if token == "kurogane.software_render=1"
                || token == "kurogane.render=pixman"
                || token == "cartilage_software_render=1"
                || token == "kurogane_render=pixman"
                || token == "force_software_render"
                || token == "WLR_RENDERER=pixman"
            {
                return true;
            }
        }
        false
    }

    /// Checks `/proc/cmdline` for explicit software rendering overrides.
    pub fn check_cmdline_force_software() -> bool {
        fs::read_to_string("/proc/cmdline")
            .map(|c| Self::cmdline_requests_software_render(&c))
            .unwrap_or(false)
    }

    /// Identifies GPU vendor from `/sys/class/drm/cardX/device/vendor`.
    pub fn identify_vendor(card_name: &str) -> GpuVendor {
        let vendor_path = format!("/sys/class/drm/{}/device/vendor", card_name);
        if let Ok(vendor_hex) = fs::read_to_string(&vendor_path) {
            let trimmed = vendor_hex.trim().to_lowercase();
            if trimmed.contains("0x8086") {
                return GpuVendor::Intel;
            } else if trimmed.contains("0x1002") {
                return GpuVendor::Amd;
            } else if trimmed.contains("0x10de") {
                return GpuVendor::Nvidia;
            } else if trimmed.contains("0x1af4") {
                return GpuVendor::VirtIo;
            } else {
                return GpuVendor::Unknown(trimmed);
            }
        }
        GpuVendor::Unknown("undetected".to_string())
    }

    /// Checks whether a DRM device node exposes initialized KMS modesetting resources.
    #[cfg(target_os = "linux")]
    fn check_drm_modeset(file: &fs::File) -> Result<u32, i32> {
        use std::os::unix::io::AsRawFd;

        #[repr(C)]
        #[derive(Default)]
        struct DrmModeCardRes {
            fb_id_ptr: u64,
            crtc_id_ptr: u64,
            connector_id_ptr: u64,
            encoder_id_ptr: u64,
            count_fbs: u32,
            count_crtcs: u32,
            count_connectors: u32,
            count_encoders: u32,
            min_width: u32,
            max_width: u32,
            min_height: u32,
            max_height: u32,
        }

        #[cfg(target_env = "musl")]
        const DRM_IOCTL_MODE_GETRESOURCES: libc::c_int = 0xC040_64A0u32 as libc::c_int;
        #[cfg(not(target_env = "musl"))]
        const DRM_IOCTL_MODE_GETRESOURCES: libc::c_ulong = 0xC040_64A0;

        let mut res = DrmModeCardRes::default();
        let rc = unsafe {
            libc::ioctl(
                file.as_raw_fd(),
                DRM_IOCTL_MODE_GETRESOURCES,
                &mut res as *mut DrmModeCardRes,
            )
        };
        if rc < 0 {
            Err(nix::errno::Errno::last_raw())
        } else {
            Ok(res.count_connectors)
        }
    }

    /// Discovers all `/dev/dri/card*` paths sorted numerically (`card0`, `card1`, ...).
    pub fn discover_drm_cards() -> Vec<PathBuf> {
        let mut cards = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev/dri") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if let Some(suffix) = s.strip_prefix("card") {
                    if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
                        if let Ok(idx) = suffix.parse::<u32>() {
                            cards.push((idx, entry.path()));
                        }
                    }
                }
            }
        }
        cards.sort_by_key(|(idx, _)| *idx);
        cards.into_iter().map(|(_, p)| p).collect()
    }

    /// Scans available DRM cards and interrogates modesetting availability.
    /// Distinguishes `EACCES`/`EPERM` (non-root probe) from missing GPUs or modeset/firmware failures.
    pub fn interrogate_drm() -> RendererChoice {
        // 1. Check for explicit software rendering request
        if Self::check_cmdline_force_software() {
            println!("\x1b[1;33m[hardware]\x1b[0m Explicit software render override detected on kernel cmdline.");
            return RendererChoice::PixmanCpuFallback;
        }

        // 2. Discover all /dev/dri/card* nodes dynamically
        let cards = Self::discover_drm_cards();
        let mut saw_eacces = false;

        for card_path in &cards {
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(card_path)
            {
                Ok(file) => {
                    let card_name = card_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("card?");
                    let vendor = Self::identify_vendor(card_name);

                    #[cfg(target_os = "linux")]
                    match Self::check_drm_modeset(&file) {
                        Ok(connectors) if connectors > 0 => {
                            println!(
                                "\x1b[1;32m[hardware]\x1b[0m Hardware DRM modeset verified: {:?} ({:?}, {} connector(s))",
                                card_path, vendor, connectors
                            );
                            return RendererChoice::HardwareGpu(card_path.clone());
                        }
                        Ok(_) => {
                            println!(
                                "\x1b[1;33m[hardware] [WARN]\x1b[0m DRM node {:?} ({:?}) reports 0 KMS connectors; skipping.",
                                card_path, vendor
                            );
                            continue;
                        }
                        Err(errno) => {
                            println!(
                                "\x1b[1;33m[hardware] [WARN]\x1b[0m DRM_IOCTL_MODE_GETRESOURCES failed on {:?} ({:?}, errno={}); possible firmware/KMS failure.",
                                card_path, vendor, errno
                            );
                            continue;
                        }
                    }

                    #[cfg(not(target_os = "linux"))]
                    {
                        println!(
                            "\x1b[1;32m[hardware]\x1b[0m Hardware DRM detected: {:?} ({:?})",
                            card_path, vendor
                        );
                        return RendererChoice::HardwareGpu(card_path.clone());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    saw_eacces = true;
                    println!(
                        "\x1b[1;33m[hardware] [WARN]\x1b[0m Permission denied opening {:?} (EACCES); modeset ioctl unverified.",
                        card_path
                    );
                }
                Err(e) => {
                    println!(
                        "\x1b[1;33m[hardware] [WARN]\x1b[0m Failed opening {:?}: {}",
                        card_path, e
                    );
                }
            }
        }

        // 3. Fallback to CPU Software Rendering (Pixman)
        if saw_eacces {
            println!(
                "\x1b[1;33m[hardware] [WARN]\x1b[0m GPU node(s) present but inaccessible without DRM privileges (EACCES). Returning Pixman CPU fallback."
            );
        } else {
            println!(
                "\x1b[1;33m[hardware] [WARN]\x1b[0m No usable hardware DRM nodes with KMS modeset found. Engaging automatic Pixman CPU software fallback."
            );
        }
        RendererChoice::PixmanCpuFallback
    }

    /// Applies compositor environment variables matching the selected renderer.
    pub fn apply_renderer_env(choice: &RendererChoice) {
        match choice {
            RendererChoice::HardwareGpu(dev) => {
                std::env::set_var("WLR_BACKENDS", "drm,libinput");
                std::env::set_var("WLR_LIBINPUT_NO_DEVICES", "1");
                std::env::set_var("WLR_RENDERER", "auto");
                std::env::set_var("WLR_DRM_DEVICES", dev.to_str().unwrap_or("/dev/dri/card0"));
                std::env::remove_var("LIBGL_ALWAYS_SOFTWARE");
                println!(
                    "\x1b[1;32m[hardware]\x1b[0m Compositor configured with hardware DRM acceleration: {:?}",
                    dev
                );
            }
            RendererChoice::PixmanCpuFallback => {
                std::env::set_var("WLR_BACKENDS", "drm,libinput");
                std::env::set_var("WLR_LIBINPUT_NO_DEVICES", "1");
                std::env::set_var("WLR_RENDERER", "pixman");
                std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
                std::env::set_var("GALLIUM_DRIVER", "llvmpipe");
                std::env::set_var("WLR_RENDER_NO_DIRECT_SCANOUT", "1");
                println!(
                    "\x1b[1;33m[hardware]\x1b[0m Compositor configured with Pixman CPU software rasterization (WLR_RENDERER=pixman)."
                );
            }
        }
    }

    /// Initializes `seatd` daemon (user/group `kurogane`) and returns its tracked PID if spawned.
    /// Must be called after `SignalManager::new()` in PID 1 so child signals are unblocked and tracked.
    pub fn init_seat_tracked() -> Result<Option<nix::unistd::Pid>, KuroganeError> {
        use std::os::unix::process::CommandExt;

        let seat_sock = Path::new("/run/seatd.sock");
        let mut spawned_pid = None;
        if !seat_sock.exists() && unsafe { libc::geteuid() == 0 } {
            let mut cmd = Command::new("seatd");
            cmd.arg("-u").arg("kurogane").arg("-g").arg("kurogane");
            unsafe {
                cmd.pre_exec(|| {
                    if crate::signals::unblock_signals_async_safe() != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = cmd
                .spawn()
                .map_err(|_| KuroganeError::HardwareError("Failed to spawn seatd daemon"))?;
            let pid = nix::unistd::Pid::from_raw(child.id() as i32);

            let start = std::time::Instant::now();
            while !seat_sock.exists() && start.elapsed() < std::time::Duration::from_millis(500) {
                if let Ok(Some(_)) = child.try_wait() {
                    return Err(KuroganeError::HardwareError(
                        "seatd exited prematurely before creating /run/seatd.sock",
                    ));
                }
                crate::timer::MonotonicTimer::sleep(std::time::Duration::from_millis(10));
            }
            if !seat_sock.exists() {
                let _ = child.kill();
                let _ = child.wait();
                return Err(KuroganeError::HardwareError(
                    "Timed out waiting for /run/seatd.sock from seatd",
                ));
            }
            spawned_pid = Some(pid);
        }
        std::env::set_var("SEATD_VTBOUND", "0");
        std::env::set_var("LIBSEAT_BACKEND", "seatd");
        Ok(spawned_pid)
    }

    /// Initializes `seatd` daemon and input arbitration.
    pub fn init_seat() -> Result<(), KuroganeError> {
        Self::init_seat_tracked().map(|_| ())
    }

    /// Native sysfs uevent coldplug trigger: walks /sys/bus and /sys/class triggering
    /// synthetic kernel "add" uevents without spawning unmanaged external daemons (zero systemd-udevd).
    pub fn trigger_sysfs_coldplug() {
        if unsafe { libc::geteuid() != 0 } {
            return;
        }

        fn trigger_dir(base: &Path) {
            if let Ok(entries) = fs::read_dir(base) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        let uevent_file = p.join("uevent");
                        if uevent_file.exists() {
                            let _ = fs::write(&uevent_file, b"add\n");
                        }
                    }
                }
            }
        }

        let sys_bus = Path::new("/sys/bus");
        if sys_bus.is_dir() {
            if let Ok(busses) = fs::read_dir(sys_bus) {
                for bus in busses.flatten() {
                    let dev_dir = bus.path().join("devices");
                    if dev_dir.is_dir() {
                        trigger_dir(&dev_dir);
                    }
                }
            }
        }

        let sys_class = Path::new("/sys/class");
        if sys_class.is_dir() {
            if let Ok(subsystems) = fs::read_dir(sys_class) {
                for subsys in subsystems.flatten() {
                    let sub_path = subsys.path();
                    if sub_path.is_dir() {
                        // Trigger device entries inside /sys/class/<subsys>/<dev>/uevent
                        trigger_dir(&sub_path);
                    }
                }
            }
        }
    }

    /// Primary entry point for State 3: Hardware Arbitration.
    pub fn arbitrate_hardware() -> Result<RendererChoice, KuroganeError> {
        Self::trigger_sysfs_coldplug();
        let choice = Self::interrogate_drm();
        Self::apply_renderer_env(&choice);
        Self::init_seat()?;
        Ok(choice)
    }
}

/// Soundcard metadata detected from ALSA subsystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundcardInfo {
    pub card_num: u32,
    pub id: String,
    pub name: String,
}

pub struct AlsaManager;

impl AlsaManager {
    /// Scans `/proc/asound/cards` and identifies all physical audio cards.
    pub fn scan_soundcards() -> Vec<SoundcardInfo> {
        let mut cards = Vec::new();
        if let Ok(content) = fs::read_to_string("/proc/asound/cards") {
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                // Format: " 0 [PCH            ]: HDA-Intel - HDA Intel PCH"
                if let Some(bracket_start) = trimmed.find('[') {
                    if let Some(bracket_end) = trimmed.find(']') {
                        let prefix = trimmed[..bracket_start].trim();
                        if let Ok(num) = prefix.parse::<u32>() {
                            let id = trimmed[bracket_start + 1..bracket_end].trim().to_string();
                            let rest = trimmed[bracket_end + 1..].trim();
                            let name = rest.strip_prefix(':').unwrap_or(rest).trim().to_string();
                            cards.push(SoundcardInfo {
                                card_num: num,
                                id,
                                name,
                            });
                        }
                    }
                }
            }
        }
        cards
    }

    /// Selects the preferred ALSA playback card number from `/proc/asound/cards`,
    /// preferring non-HDMI/DisplayPort analog devices when present.
    pub fn select_default_card() -> String {
        let cards = Self::scan_soundcards();
        if let Some(analog) = cards.iter().find(|c| {
            let id_l = c.id.to_lowercase();
            let name_l = c.name.to_lowercase();
            !id_l.contains("hdmi")
                && !id_l.contains("displayport")
                && !name_l.contains("hdmi")
                && !name_l.contains("displayport")
        }) {
            return analog.card_num.to_string();
        }
        cards
            .first()
            .map(|c| c.card_num.to_string())
            .unwrap_or_else(|| "0".to_string())
    }

    /// Synthesizes a universal lock-free ALSA dmix configuration.
    pub fn generate_dmix_conf(card_num: &str) -> String {
        format!(
            r#"pcm.!default {{
    type asym
    playback.pcm "playback_plug"
    capture.pcm "capture_plug"
}}
pcm.playback_plug {{
    type plug
    slave.pcm "dmixer"
}}
pcm.capture_plug {{
    type plug
    slave.pcm "dsnooper"
}}
pcm.dmixer {{
    type dmix
    ipc_key 1024
    ipc_perm 0666
    slave {{
        pcm "hw:{card_num},0"
        period_time 0
        period_size 1024
        buffer_size 4096
        rate 48000
    }}
    bindings {{
        0 0
        1 1
    }}
}}
pcm.dsnooper {{
    type dsnoop
    ipc_key 2048
    ipc_perm 0666
    slave {{
        pcm "hw:{card_num},0"
        rate 48000
    }}
    bindings {{
        0 0
        1 1
    }}
}}
ctl.!default {{
    type hw
    card {card_num}
}}
"#
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_renderer_choice_env_application() {
        // Test Pixman fallback environment setup
        DrmManager::apply_renderer_env(&RendererChoice::PixmanCpuFallback);
        assert_eq!(std::env::var("WLR_RENDERER").unwrap(), "pixman");
        assert_eq!(std::env::var("LIBGL_ALWAYS_SOFTWARE").unwrap(), "1");

        // Test Hardware GPU environment setup
        let fake_card = PathBuf::from("/dev/dri/card0");
        DrmManager::apply_renderer_env(&RendererChoice::HardwareGpu(fake_card));
        assert_eq!(std::env::var("WLR_RENDERER").unwrap(), "auto");
        assert!(std::env::var("LIBGL_ALWAYS_SOFTWARE").is_err());
    }

    #[test]
    fn test_drm_interrogation_safety() {
        let choice = DrmManager::interrogate_drm();
        println!("Interrogated renderer choice: {:?}", choice);
    }

    #[test]
    fn test_trigger_sysfs_coldplug_safety() {
        DrmManager::trigger_sysfs_coldplug();
    }

    #[test]
    fn test_drm_connector_enumeration_safety() {
        let connectors = DrmManager::enumerate_connectors();
        println!("Enumerated {} DRM connectors", connectors.len());
        for conn in connectors {
            println!(
                "  Connector: {}-{} (connected: {})",
                conn.card, conn.connector, conn.connected
            );
        }
    }

    #[test]
    fn test_alsa_soundcard_detection_and_dmix_generation() {
        let cards = AlsaManager::scan_soundcards();
        println!("Detected {} ALSA soundcards", cards.len());

        let conf = AlsaManager::generate_dmix_conf("0");
        assert!(conf.contains("pcm.!default"));
        assert!(conf.contains("type dmix"));
        assert!(conf.contains("hw:0,0"));
        assert!(conf.contains("rate 48000"));
        assert!(conf.contains("period_size 1024"));
    }

    #[test]
    fn test_cmdline_software_render_flags() {
        assert!(DrmManager::cmdline_requests_software_render(
            "quiet kurogane.software_render=1"
        ));
        assert!(DrmManager::cmdline_requests_software_render(
            "quiet kurogane.render=pixman"
        ));
        assert!(DrmManager::cmdline_requests_software_render(
            "cartilage_software_render=1"
        ));
        assert!(DrmManager::cmdline_requests_software_render(
            "kurogane_render=pixman"
        ));
        assert!(!DrmManager::cmdline_requests_software_render(
            "quiet kurogane.storage=ephemeral"
        ));
    }
}
