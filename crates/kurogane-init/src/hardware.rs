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

    /// Checks `/proc/cmdline` for explicit software rendering overrides.
    pub fn check_cmdline_force_software() -> bool {
        if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
            for token in cmdline.split_whitespace() {
                if token == "cartilage_software_render=1"
                    || token == "kurogane_render=pixman"
                    || token == "force_software_render"
                    || token == "WLR_RENDERER=pixman"
                {
                    return true;
                }
            }
        }
        false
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

    /// Scans available DRM cards and interrogates modesetting availability.
    pub fn interrogate_drm() -> RendererChoice {
        // 1. Check for explicit software rendering request
        if Self::check_cmdline_force_software() {
            println!("\x1b[1;33m[hardware]\x1b[0m Explicit software render override detected on kernel cmdline.");
            return RendererChoice::PixmanCpuFallback;
        }

        // 2. Scan primary and secondary DRM cards
        let candidates = ["/dev/dri/card0", "/dev/dri/card1", "/dev/dri/card2"];

        for path_str in candidates {
            let card_path = Path::new(path_str);
            if card_path.exists() {
                // Verify card can be opened for read/write modesetting
                if let Ok(_file) = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(card_path)
                {
                    if let Some(card_name) = card_path.file_name().and_then(|n| n.to_str()) {
                        let vendor = Self::identify_vendor(card_name);
                        println!(
                            "\x1b[1;32m[hardware]\x1b[0m Hardware DRM detected: {:?} ({:?})",
                            card_path, vendor
                        );
                    }
                    return RendererChoice::HardwareGpu(card_path.to_path_buf());
                }
            }
        }

        // 3. Fallback to CPU Software Rendering (Pixman)
        println!(
            "\x1b[1;33m[hardware] [WARN]\x1b[0m No usable hardware DRM nodes found. Engaging automatic Pixman CPU software fallback."
        );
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

    /// Initializes `seatd` daemon and input arbitration.
    pub fn init_seat() -> Result<(), KuroganeError> {
        let seat_sock = Path::new("/run/seatd.sock");
        if !seat_sock.exists() && unsafe { libc::geteuid() == 0 } {
            let _ = Command::new("seatd")
                .arg("-u")
                .arg("kurogane")
                .arg("-g")
                .arg("kurogane")
                .spawn();

            let start = std::time::Instant::now();
            while !seat_sock.exists() && start.elapsed() < std::time::Duration::from_millis(200) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        std::env::set_var("SEATD_VTBOUND", "0");
        std::env::set_var("LIBSEAT_BACKEND", "seatd");
        Ok(())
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
}
