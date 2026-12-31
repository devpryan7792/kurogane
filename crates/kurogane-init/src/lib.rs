pub mod event_loop;
pub mod hardware;
pub mod input;
pub mod sandbox;
pub mod seccomp;
pub mod signals;
pub mod storage;
pub mod timer;
pub mod tracing;
pub mod wayland_engine;
pub mod wayland_proxy;
pub mod wayland_wire;

/// Strict error types for Kurogane PID 1 operations.
#[derive(Debug)]
pub enum KuroganeError {
    VfsMountError(&'static str, nix::errno::Errno),
    CgroupError(&'static str, std::io::Error),
    HardwareError(&'static str),
    WaylandProxyError(&'static str),
    TeardownError(&'static str),
    VerityVerificationError(String),
    MemfdSealError(&'static str),
    WireFramingError(&'static str),
    SandboxError(&'static str),
    StorageError(String),
    FlightRecorderError(&'static str),
}

impl PartialEq for KuroganeError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::VfsMountError(s1, e1), Self::VfsMountError(s2, e2)) => s1 == s2 && e1 == e2,
            (Self::CgroupError(s1, e1), Self::CgroupError(s2, e2)) => {
                s1 == s2 && e1.kind() == e2.kind()
            }
            (Self::HardwareError(s1), Self::HardwareError(s2)) => s1 == s2,
            (Self::WaylandProxyError(s1), Self::WaylandProxyError(s2)) => s1 == s2,
            (Self::TeardownError(s1), Self::TeardownError(s2)) => s1 == s2,
            (Self::VerityVerificationError(s1), Self::VerityVerificationError(s2)) => s1 == s2,
            (Self::MemfdSealError(s1), Self::MemfdSealError(s2)) => s1 == s2,
            (Self::WireFramingError(s1), Self::WireFramingError(s2)) => s1 == s2,
            (Self::SandboxError(s1), Self::SandboxError(s2)) => s1 == s2,
            (Self::StorageError(s1), Self::StorageError(s2)) => s1 == s2,
            (Self::FlightRecorderError(s1), Self::FlightRecorderError(s2)) => s1 == s2,
            _ => false,
        }
    }
}

/// Unique session identifier for concurrent Wayland client connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// Structured metrics report generated upon supervisor teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownReport {
    pub syncfs_clean: bool,
    pub unmount_clean: bool,
    pub reaped_zombies: usize,
}

/// Declarative sandboxing policy configuration for appliances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    pub uid: u32,
    pub gid: u32,
    pub allowed_rw_paths: Vec<String>,
    pub memory_limit_mb: u64,
}

/// Canonical directory for configuration baked into the appliance EROFS image.
pub const CONFIG_DIR: &str = "/etc/kurogane";

/// Cryptographic dm-verity block verification configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerityConfig {
    pub data_device: std::path::PathBuf,
    pub hash_device: std::path::PathBuf,
    pub root_hash: String,
    pub data_block_size: u32,
    pub hash_block_size: u32,
    pub data_blocks: u64,
    pub salt: String,
    pub hash_offset: Option<u64>,
}

impl VerityConfig {
    pub fn new<P: Into<std::path::PathBuf>>(data_device: P, root_hash: impl Into<String>) -> Self {
        let data_path = data_device.into();
        let hash_path = data_path.clone();
        Self {
            data_device: data_path,
            hash_device: hash_path,
            root_hash: root_hash.into(),
            data_block_size: 4096,
            hash_block_size: 4096,
            data_blocks: 0,
            salt: String::new(),
            hash_offset: None,
        }
    }
}

/// Policy for verifying and enforcing memory seals on shared buffers transferred via SCM_RIGHTS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSealPolicy {
    /// Reject any memfd buffer missing F_SEAL_SHRINK | F_SEAL_GROW
    RejectUnsealed,
    /// Automatically apply F_SEAL_SHRINK | F_SEAL_GROW if not already sealed
    AutoApplySeals,
    /// Pass-through without enforcement (unrestricted mode)
    Disabled,
}

/// The deterministic state machine for the Micro-Supervisor.
#[derive(Debug, PartialEq)]
pub enum SupervisorState {
    VfsAssembly,
    CgroupInit,
    HardwareArbitration,
    AudioInit,
    CartridgeMount,
    Execution,
    Recovery(KuroganeError),
}

impl SupervisorState {
    /// Deterministic transition step for state machine.
    /// On success, advances to next state in sequence.
    /// On error, transitions immediately to Recovery carrying the KuroganeError.
    pub fn step(self, result: Result<(), KuroganeError>) -> SupervisorState {
        match result {
            Err(e) => SupervisorState::Recovery(e),
            Ok(()) => match self {
                SupervisorState::VfsAssembly => SupervisorState::CgroupInit,
                SupervisorState::CgroupInit => SupervisorState::HardwareArbitration,
                SupervisorState::HardwareArbitration => SupervisorState::AudioInit,
                SupervisorState::AudioInit => SupervisorState::CartridgeMount,
                SupervisorState::CartridgeMount => SupervisorState::Execution,
                SupervisorState::Execution => SupervisorState::Execution,
                SupervisorState::Recovery(_) => self,
            },
        }
    }
}

/// Extracts the value for a `key=value` token from a kernel command line string.
pub fn parse_cmdline_value<'a>(cmdline: &'a str, key: &str) -> Option<&'a str> {
    for token in cmdline.split_whitespace() {
        if let Some(rest) = token.strip_prefix(key) {
            if let Some(val) = rest.strip_prefix('=') {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
        }
    }
    None
}

/// Returns `true` when the kernel cmdline enables automated `verify_app` verification mode.
/// Checks canonical `kurogane.test=verify_app` and legacy `kurogane_test=` / `cartilage_test=` forms.
pub fn is_verify_app_mode(cmdline: &str) -> bool {
    parse_cmdline_value(cmdline, "kurogane.test") == Some("verify_app")
        || parse_cmdline_value(cmdline, "kurogane_test") == Some("verify_app")
        || parse_cmdline_value(cmdline, "cartilage_test") == Some("verify_app")
}

/// Parses `kurogane.seals=enforce|auto` from kernel command line.
/// Fails closed on unrecognized values.
pub fn parse_seal_policy(cmdline: &str) -> Result<BufferSealPolicy, KuroganeError> {
    match parse_cmdline_value(cmdline, "kurogane.seals") {
        None | Some("auto") => Ok(BufferSealPolicy::AutoApplySeals),
        Some("enforce") => Ok(BufferSealPolicy::RejectUnsealed),
        Some(_) => Err(KuroganeError::MemfdSealError(
            "Invalid kurogane.seals cmdline value (expected 'enforce' or 'auto')",
        )),
    }
}

/// Configuration baked into the appliance EROFS image at /etc/kurogane/.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    pub entrypoint: String,
    pub compositor: String,
    pub proxy_backend: String,
    pub args: Vec<String>,
    pub mode: String,
    pub storage_mode: String,
    pub quota: String,
    pub acceleration: String,
    pub env: Vec<(String, String)>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            entrypoint: "/usr/bin/foot".to_string(),
            compositor: "/usr/bin/cage".to_string(),
            proxy_backend: "cage".to_string(),
            args: Vec::new(),
            mode: "kiosk".to_string(),
            storage_mode: "auto".to_string(),
            quota: "256M".to_string(),
            acceleration: "auto".to_string(),
            env: Vec::new(),
        }
    }
}

impl SupervisorConfig {
    /// Loads configuration from an `/etc/kurogane/` root directory.
    pub fn load_from_dir<P: AsRef<std::path::Path>>(dir: P) -> Self {
        let dir = dir.as_ref();
        let read_or = |file: &str, default: &str| -> String {
            std::fs::read_to_string(dir.join(file))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.to_string())
        };

        let entrypoint = read_or("entrypoint", "/usr/bin/foot");
        let compositor = read_or("compositor", "/usr/bin/cage");
        let proxy_backend = read_or("proxy_backend", "cage");
        let mode = read_or("mode", "kiosk");
        let default_storage_mode =
            if matches!(mode.as_str(), "ephemeral" | "persistent" | "host-access") {
                mode.as_str()
            } else {
                "auto"
            };
        let storage_mode = read_or("storage_mode", default_storage_mode);
        let quota = read_or("quota", "256M");
        let acceleration = read_or("acceleration", "auto");

        let args = if let Ok(content) = std::fs::read_to_string(dir.join("args")) {
            content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        } else {
            Vec::new()
        };

        let env = if let Ok(content) = std::fs::read_to_string(dir.join("env")) {
            content
                .lines()
                .filter_map(|l| {
                    let trimmed = l.trim();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        None
                    } else if let Some((k, v)) = trimmed.split_once('=') {
                        Some((k.trim().to_string(), v.trim().to_string()))
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        Self {
            entrypoint,
            compositor,
            proxy_backend,
            args,
            mode,
            storage_mode,
            quota,
            acceleration,
            env,
        }
    }

    /// Applies runtime kernel command-line overrides (`kurogane.{compositor,proxy_backend,accel,mode,storage,quota}=`).
    pub fn apply_cmdline_overrides(&mut self, cmdline: &str) {
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.compositor") {
            self.compositor = v.to_string();
        }
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.proxy_backend") {
            self.proxy_backend = v.to_string();
        }
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.accel") {
            self.acceleration = v.to_string();
        }
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.mode") {
            self.mode = v.to_string();
        }
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.storage") {
            self.storage_mode = v.to_string();
        }
        if let Some(v) = parse_cmdline_value(cmdline, "kurogane.quota") {
            self.quota = v.to_string();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_supervisor_config_defaults_and_parsing() {
        let default_cfg = SupervisorConfig::default();
        assert_eq!(default_cfg.entrypoint, "/usr/bin/foot");
        assert_eq!(default_cfg.compositor, "/usr/bin/cage");
        assert_eq!(default_cfg.proxy_backend, "cage");
        assert_eq!(default_cfg.storage_mode, "auto");
        assert!(default_cfg.env.is_empty());

        let temp_dir =
            std::env::temp_dir().join(format!("kurogane_test_cfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).expect("create temp dir");

        fs::write(temp_dir.join("entrypoint"), "/usr/bin/chromium\n").unwrap();
        fs::write(temp_dir.join("compositor"), "proxy\n").unwrap();
        fs::write(temp_dir.join("proxy_backend"), "sway\n").unwrap();
        fs::write(temp_dir.join("storage_mode"), "ephemeral\n").unwrap();
        fs::write(temp_dir.join("quota"), "512M\n").unwrap();
        fs::write(temp_dir.join("args"), "--no-sandbox\n--kiosk\n").unwrap();
        fs::write(temp_dir.join("env"), "QT_QPA_PLATFORM=wayland\nFOO=bar\n").unwrap();

        let parsed = SupervisorConfig::load_from_dir(&temp_dir);
        assert_eq!(parsed.entrypoint, "/usr/bin/chromium");
        assert_eq!(parsed.compositor, "proxy");
        assert_eq!(parsed.proxy_backend, "sway");
        assert_eq!(parsed.storage_mode, "ephemeral");
        assert_eq!(parsed.quota, "512M");
        assert_eq!(parsed.args, vec!["--no-sandbox", "--kiosk"]);
        assert_eq!(
            parsed.env,
            vec![
                ("QT_QPA_PLATFORM".to_string(), "wayland".to_string()),
                ("FOO".to_string(), "bar".to_string()),
            ]
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_cmdline_parsing_and_seal_policy() {
        let cmd = "quiet kurogane.storage=ephemeral kurogane.quota=128M kurogane.seals=enforce";
        assert_eq!(
            parse_cmdline_value(cmd, "kurogane.storage"),
            Some("ephemeral")
        );
        assert_eq!(parse_cmdline_value(cmd, "kurogane.quota"), Some("128M"));
        assert_eq!(parse_cmdline_value(cmd, "kurogane.missing"), None);
        assert_eq!(parse_seal_policy(cmd), Ok(BufferSealPolicy::RejectUnsealed));
        assert_eq!(
            parse_seal_policy("kurogane.seals=auto"),
            Ok(BufferSealPolicy::AutoApplySeals)
        );
        assert_eq!(
            parse_seal_policy("quiet"),
            Ok(BufferSealPolicy::AutoApplySeals)
        );
        assert!(parse_seal_policy("kurogane.seals=bogus").is_err());

        assert!(is_verify_app_mode("quiet kurogane.test=verify_app"));
        assert!(is_verify_app_mode("kurogane_test=verify_app"));
        assert!(is_verify_app_mode("cartilage_test=verify_app"));
        assert!(!is_verify_app_mode("kurogane.test=stress"));
        assert!(!is_verify_app_mode("quiet kurogane.test=verify_app_extra"));

        let mut cfg = SupervisorConfig::default();
        cfg.apply_cmdline_overrides(
            "kurogane.compositor=proxy kurogane.proxy_backend=labwc kurogane.accel=software kurogane.mode=desktop kurogane.storage=ephemeral kurogane.quota=512M",
        );
        assert_eq!(cfg.compositor, "proxy");
        assert_eq!(cfg.proxy_backend, "labwc");
        assert_eq!(cfg.acceleration, "software");
        assert_eq!(cfg.mode, "desktop");
        assert_eq!(cfg.storage_mode, "ephemeral");
        assert_eq!(cfg.quota, "512M");
    }
}
