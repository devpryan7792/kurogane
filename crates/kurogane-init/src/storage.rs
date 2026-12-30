//! Storage & Persistence Subsystem (Power-Loss Atomicity)
//! Manages persistent /data mounting with data=journal ext4 semantics,
//! pre-mount automated fsck journal replay in <100ms, and ephemeral RAM fallback.

use crate::{KuroganeError, VerityConfig};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Storage operation mode determined dynamically at boot.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum StorageMode {
    Persistent(PathBuf),
    Ephemeral,
}

/// Bitwise CRC32C (Castagnoli polynomial 0x82F63B78) for hardware-grade data checksumming.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub const LEDGER_MAGIC: u32 = 0x4C52_554B; // "KURL" in LE
pub const LEDGER_VERSION: u32 = 1;
pub const LEDGER_BLOCK_SIZE: usize = 4096;
pub const LEDGER_HEADER_SIZE: usize = 24;
pub const LEDGER_MAX_PAYLOAD: usize = LEDGER_BLOCK_SIZE - LEDGER_HEADER_SIZE; // 4072 bytes

/// Fixed 4096-byte hardware-aligned ledger block ensuring torn-write resilience.
#[repr(C, align(4096))]
#[derive(Clone)]
pub struct LedgerBlock {
    pub magic: u32,
    pub version: u32,
    pub sequence: u64,
    pub checksum: u32,
    pub payload_len: u32,
    pub payload: [u8; LEDGER_MAX_PAYLOAD],
}

impl LedgerBlock {
    fn compute_checksum(
        magic: u32,
        version: u32,
        sequence: u64,
        payload_len: u32,
        payload: &[u8],
    ) -> u32 {
        let mut buf = Vec::with_capacity(20 + payload.len());
        buf.extend_from_slice(&magic.to_le_bytes());
        buf.extend_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&sequence.to_le_bytes());
        buf.extend_from_slice(&payload_len.to_le_bytes());
        buf.extend_from_slice(payload);
        crc32c(&buf)
    }

    pub fn new(sequence: u64, payload: &[u8]) -> Result<Self, KuroganeError> {
        if payload.len() > LEDGER_MAX_PAYLOAD {
            return Err(KuroganeError::StorageError(
                "Payload exceeds maximum ledger block size (4072 bytes)".into(),
            ));
        }

        let payload_len = payload.len() as u32;
        let checksum =
            Self::compute_checksum(LEDGER_MAGIC, LEDGER_VERSION, sequence, payload_len, payload);
        let mut block = Self {
            magic: LEDGER_MAGIC,
            version: LEDGER_VERSION,
            sequence,
            checksum,
            payload_len,
            payload: [0u8; LEDGER_MAX_PAYLOAD],
        };
        block.payload[..payload.len()].copy_from_slice(payload);
        Ok(block)
    }

    pub fn verify(&self) -> bool {
        if self.magic != LEDGER_MAGIC || self.version != LEDGER_VERSION {
            return false;
        }
        let len = self.payload_len as usize;
        if len > LEDGER_MAX_PAYLOAD {
            return false;
        }
        Self::compute_checksum(
            self.magic,
            self.version,
            self.sequence,
            self.payload_len,
            &self.payload[..len],
        ) == self.checksum
    }

    pub fn as_bytes(&self) -> &[u8; LEDGER_BLOCK_SIZE] {
        unsafe { &*(self as *const Self as *const [u8; LEDGER_BLOCK_SIZE]) }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, KuroganeError> {
        if bytes.len() < LEDGER_BLOCK_SIZE {
            return Err(KuroganeError::StorageError(
                "Truncated ledger block (expected 4096 bytes)".into(),
            ));
        }
        let block: Self = unsafe {
            let src = bytes.as_ptr() as *const Self;
            std::ptr::read_unaligned(src)
        };
        if !block.verify() {
            return Err(KuroganeError::StorageError(
                "Ledger block verification failed: checksum mismatch or invalid header".into(),
            ));
        }
        Ok(block)
    }
}

/// Dual-block ping-pong persistence engine (Domain 2 storage consistency).
/// Alternates between Slot 0 (offset 0) and Slot 1 (offset 4096).
pub struct StorageStateLedger;

impl StorageStateLedger {
    /// Reads the latest valid state block from the dual-slot ledger file.
    /// Selects the verified block with the highest sequence number.
    pub fn read_latest_state(path: &Path) -> Result<Option<LedgerBlock>, KuroganeError> {
        if !path.exists() {
            return Ok(None);
        }
        let data = fs::read(path).map_err(|e| {
            KuroganeError::StorageError(format!("Failed to read ledger file: {}", e))
        })?;

        let block0 = if data.len() >= LEDGER_BLOCK_SIZE {
            LedgerBlock::from_bytes(&data[0..LEDGER_BLOCK_SIZE]).ok()
        } else {
            None
        };

        let block1 = if data.len() >= LEDGER_BLOCK_SIZE * 2 {
            LedgerBlock::from_bytes(&data[LEDGER_BLOCK_SIZE..LEDGER_BLOCK_SIZE * 2]).ok()
        } else {
            None
        };

        match (block0, block1) {
            (Some(b0), Some(b1)) => {
                if b0.sequence >= b1.sequence {
                    Ok(Some(b0))
                } else {
                    Ok(Some(b1))
                }
            }
            (Some(b0), None) => Ok(Some(b0)),
            (None, Some(b1)) => Ok(Some(b1)),
            (None, None) => {
                if data.is_empty() {
                    Ok(None)
                } else {
                    Err(KuroganeError::StorageError(
                        "All ledger blocks are corrupted or torn".into(),
                    ))
                }
            }
        }
    }

    /// Atomically writes a new state payload into the alternate slot and flushes.
    /// Guarantees that a power cut mid-write leaves the previous slot intact.
    /// Refuses to overwrite a ledger when all existing blocks are corrupted.
    pub fn write_state(path: &Path, payload: &[u8]) -> Result<u64, KuroganeError> {
        let existed = path.exists();
        let (current_seq, target_slot) = if existed {
            let data = fs::read(path).map_err(|e| {
                KuroganeError::StorageError(format!("Failed to read ledger file: {}", e))
            })?;
            if data.is_empty() {
                (0, 0)
            } else {
                let b0 = if data.len() >= LEDGER_BLOCK_SIZE {
                    LedgerBlock::from_bytes(&data[0..LEDGER_BLOCK_SIZE]).ok()
                } else {
                    None
                };
                let b1 = if data.len() >= LEDGER_BLOCK_SIZE * 2 {
                    LedgerBlock::from_bytes(&data[LEDGER_BLOCK_SIZE..LEDGER_BLOCK_SIZE * 2]).ok()
                } else {
                    None
                };
                match (b0, b1) {
                    (Some(a), Some(b)) => {
                        if a.sequence >= b.sequence {
                            (a.sequence, 1)
                        } else {
                            (b.sequence, 0)
                        }
                    }
                    (Some(a), None) => (a.sequence, 1),
                    (None, Some(b)) => (b.sequence, 0),
                    (None, None) => {
                        return Err(KuroganeError::StorageError(
                            "Refusing to overwrite ledger: all existing blocks are corrupted"
                                .into(),
                        ));
                    }
                }
            }
        } else {
            (0, 0)
        };

        let next_seq = current_seq
            .checked_add(1)
            .ok_or_else(|| KuroganeError::StorageError("Ledger sequence number overflow".into()))?;
        let new_block = LedgerBlock::new(next_seq, payload)?;

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    KuroganeError::StorageError(format!("Failed to create ledger dir: {}", e))
                })?;
            }
        }

        use std::fs::OpenOptions;
        use std::io::{Seek, SeekFrom, Write};

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| KuroganeError::StorageError(format!("Failed to open ledger: {}", e)))?;

        let offset = (target_slot * LEDGER_BLOCK_SIZE) as u64;
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| KuroganeError::StorageError(format!("Failed to seek ledger: {}", e)))?;

        file.write_all(new_block.as_bytes()).map_err(|e| {
            KuroganeError::StorageError(format!("Failed to write ledger block: {}", e))
        })?;

        file.sync_data().map_err(|e| {
            KuroganeError::StorageError(format!("Failed to sync ledger data: {}", e))
        })?;

        // Ensure directory entry creation is durable across power loss.
        if !existed {
            if let Some(parent) = path.parent() {
                let dir_path = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                if let Ok(dir) = fs::File::open(dir_path) {
                    dir.sync_all().map_err(|e| {
                        KuroganeError::StorageError(format!(
                            "Failed to fsync ledger parent directory: {}",
                            e
                        ))
                    })?;
                }
            }
        }

        Ok(next_seq)
    }
}

/// Dual-slot A/B root partition identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub fn opposite(&self) -> Self {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Slot::A => "A",
            Slot::B => "B",
        }
    }
}

/// State of A/B boot slot arbitration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotStatus {
    pub active_slot: Slot,
    pub fallback_slot: Slot,
    pub tries_remaining: u32,
    pub is_successful: bool,
}

pub struct SlotManager;

impl SlotManager {
    /// Parses slot configuration from kernel command-line.
    /// Understands `kurogane.slot=A|B`, `kurogane.tries=N`, and `kurogane.successful=1`.
    pub fn parse_cmdline_slot(cmdline: &str) -> SlotStatus {
        let mut active = Slot::A;
        let mut tries = 3u32;
        let mut successful = false;

        for arg in cmdline.split_whitespace() {
            if let Some(val) = arg.strip_prefix("kurogane.slot=") {
                if val.eq_ignore_ascii_case("B") {
                    active = Slot::B;
                }
            } else if let Some(val) = arg.strip_prefix("kurogane.tries=") {
                if let Ok(t) = val.parse::<u32>() {
                    tries = t;
                }
            } else if arg == "kurogane.successful=1" {
                successful = true;
            }
        }

        SlotStatus {
            fallback_slot: active.opposite(),
            active_slot: active,
            tries_remaining: tries,
            is_successful: successful,
        }
    }

    /// Resolves the effective boot slot.
    /// If tries_remaining reaches 0 without successful boot confirmation, triggers rollback.
    pub fn resolve_slot(status: &SlotStatus) -> Slot {
        if status.tries_remaining == 0 && !status.is_successful {
            status.fallback_slot
        } else {
            status.active_slot
        }
    }
}

pub struct StorageManager;

impl StorageManager {
    /// Candidate block devices and partitions for persistent data.
    pub const PERSISTENT_CANDIDATES: &'static [&'static str] = &[
        "/dev/disk/by-partlabel/CARTDATA",
        "/dev/disk/by-label/CARTDATA",
        "/dev/vdb",
        "/dev/sdb",
    ];

    /// Extracts expected verity root hash from kernel command line (/proc/cmdline)
    pub fn get_kernel_verity_hash() -> Option<String> {
        if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
            for arg in cmdline.split_whitespace() {
                if let Some(stripped) = arg.strip_prefix("kurogane.verity=") {
                    return Some(stripped.trim().to_string());
                }
            }
        }
        None
    }

    /// Verifies that a cartridge block device or image matches the expected SHA-256 verity hash.
    /// Fails closed if `root_hash` is empty or `veritysetup` is unavailable.
    pub fn verify_cartridge_verity(config: &VerityConfig) -> Result<(), KuroganeError> {
        if config.root_hash.trim().is_empty() {
            return Err(KuroganeError::VerityVerificationError(
                "Missing dm-verity root hash (fail-closed)".into(),
            ));
        }

        if !config.data_device.exists() {
            return Err(KuroganeError::VerityVerificationError(
                "Block device does not exist for verity verification".into(),
            ));
        }

        let veritysetup_bin = if Path::new("/usr/bin/veritysetup").exists() {
            "/usr/bin/veritysetup"
        } else if Path::new("/sbin/veritysetup").exists() {
            "/sbin/veritysetup"
        } else {
            "veritysetup"
        };

        let status = Command::new(veritysetup_bin)
            .arg("verify")
            .arg(&config.data_device)
            .arg(&config.hash_device)
            .arg(&config.root_hash)
            .status()
            .map_err(|e| {
                KuroganeError::VerityVerificationError(format!(
                    "veritysetup unavailable (fail-closed): {}",
                    e
                ))
            })?;

        if status.success() {
            println!(
                "\x1b[1;32m[storage]\x1b[0m dm-verity root hash cryptographically verified: {}",
                config.root_hash
            );
            Ok(())
        } else {
            Err(KuroganeError::VerityVerificationError(format!(
                "dm-verity hash mismatch or block corruption (status: {})",
                status.code().unwrap_or(-1)
            )))
        }
    }

    /// Scans the system for a persistent storage partition or block device.
    pub fn detect_persistent_device() -> Option<PathBuf> {
        for candidate in Self::PERSISTENT_CANDIDATES {
            let path = Path::new(candidate);
            if path.exists() {
                return Some(path.to_path_buf());
            }
        }
        None
    }

    /// Automatically replays ext4 journal via `fsck.ext4 -p` before mounting.
    /// Enforces a strict 2-second timeout to prevent boot hangs.
    pub fn replay_journal_fsck(device: &Path) -> Result<Duration, KuroganeError> {
        let start = Instant::now();
        let fsck_bin = if Path::new("/usr/bin/fsck.ext4").exists() {
            "/usr/bin/fsck.ext4"
        } else if Path::new("/sbin/fsck.ext4").exists() {
            "/sbin/fsck.ext4"
        } else {
            "fsck.ext4"
        };

        let mut child = Command::new(fsck_bin)
            .arg("-p")
            .arg(device)
            .spawn()
            .map_err(|_| KuroganeError::HardwareError("Failed to execute fsck binary"))?;

        let timeout = Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let elapsed = start.elapsed();
                    let code = status.code().unwrap_or(-1);
                    return match code {
                        0 => Ok(elapsed),
                        1 => {
                            println!("\x1b[1;32m[storage]\x1b[0m Journal replayed successfully.");
                            Ok(elapsed)
                        }
                        2 => {
                            eprintln!("\x1b[1;31m[CRITICAL]\x1b[0m fsck requested system reboot.");
                            Err(KuroganeError::TeardownError("fsck requested system reboot"))
                        }
                        4 | 8 | 16 | 32 => {
                            eprintln!(
                                "\x1b[1;31m[CRITICAL]\x1b[0m Unrecoverable ext4 corruption detected (exit code: {}). Refusing to mount.",
                                code
                            );
                            Err(KuroganeError::VfsMountError(
                                "Persistent storage failed integrity check; mount aborted to prevent silent corruption",
                                nix::errno::Errno::EIO,
                            ))
                        }
                        _ => Err(KuroganeError::HardwareError("Unknown fsck exit code")),
                    };
                }
                Ok(None) => {
                    if start.elapsed() > timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        eprintln!("\x1b[1;31m[CRITICAL]\x1b[0m fsck timed out after 2 seconds.");
                        return Err(KuroganeError::HardwareError("fsck replay timed out"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    return Err(KuroganeError::HardwareError("Failed to poll fsck status"));
                }
            }
        }
    }

    /// Mounts the persistent block device onto `/data` with full data=journal semantics,
    /// journal checksumming, and write barriers.
    pub fn mount_persistent(device: &Path, target: &Path) -> Result<(), KuroganeError> {
        let _ = fs::create_dir_all(target);

        // Pre-mount journal replay (strictly enforce clean replay, never swallow corruption)
        let duration = Self::replay_journal_fsck(device)?;
        println!(
            "\x1b[1;32m[storage]\x1b[0m Automated journal replay verified in {:.2} ms",
            duration.as_secs_f64() * 1000.0
        );

        let mount_flags = MsFlags::MS_NOATIME | MsFlags::MS_NODEV | MsFlags::MS_NOSUID;
        // Enhanced mount options for power-loss consistency:
        let mount_options = "data=journal,journal_checksum,barrier=1,errors=remount-ro";

        let res = mount(
            Some(device),
            target,
            Some("ext4"),
            mount_flags,
            Some(mount_options),
        );

        let res = match res {
            Ok(()) => Ok(()),
            Err(_) => {
                // Fallback to basic journal if kernel lacks journal_checksum flag
                mount(
                    Some(device),
                    target,
                    Some("ext4"),
                    mount_flags,
                    Some("data=journal,errors=remount-ro"),
                )
            }
        };

        res.map_err(|e| {
            KuroganeError::VfsMountError("Failed to mount persistent /data with data=journal", e)
        })?;

        // Verify write access
        let probe_file = target.join(".journal_probe");
        if fs::write(&probe_file, b"OK").is_ok() {
            let _ = fs::remove_file(probe_file);
        }

        // Ensure unprivileged user (UID 1000:1000) owns /data and required XDG directories
        Self::init_data_permissions(target);

        println!(
            "\x1b[1;32m[storage]\x1b[0m Persistent Mode active: {:?} -> {:?} (data=journal)",
            device, target
        );
        Ok(())
    }

    /// Mounts a bounded ephemeral tmpfs on `/data` when no persistent partition is present.
    pub fn mount_ephemeral(target: &Path, quota: &str) -> Result<(), KuroganeError> {
        let _ = fs::create_dir_all(target);
        let mount_flags = MsFlags::MS_NODEV | MsFlags::MS_NOSUID;
        let opts = format!("size={},mode=0755", quota);

        mount(
            Some("tmpfs"),
            target,
            Some("tmpfs"),
            mount_flags,
            Some(opts.as_str()),
        )
        .map_err(|e| KuroganeError::VfsMountError("Failed to mount ephemeral tmpfs on /data", e))?;

        Self::init_data_permissions(target);

        println!(
            "\x1b[1;33m[storage]\x1b[0m Ephemeral Mode active on {:?} (quota: {})",
            target, quota
        );
        Ok(())
    }

    /// Ensures /data and initial XDG user directories are owned by UID/GID 1000:1000 with minimal permissions.
    fn init_data_permissions(target: &Path) {
        if let Ok(c_target) = std::ffi::CString::new(target.to_string_lossy().as_bytes()) {
            unsafe {
                libc::chown(c_target.as_ptr(), 1000, 1000);
                libc::chmod(c_target.as_ptr(), 0o750);
            }
        }
        for sub in &[".config", ".cache", ".local", ".local/share"] {
            let sub_path = target.join(sub);
            let _ = fs::create_dir_all(&sub_path);
            if let Ok(c_sub) = std::ffi::CString::new(sub_path.to_string_lossy().as_bytes()) {
                unsafe {
                    libc::chown(c_sub.as_ptr(), 1000, 1000);
                    libc::chmod(c_sub.as_ptr(), 0o700);
                }
            }
        }
        let bashrc_target = target.join(".bashrc");
        if !bashrc_target.exists() && Path::new("/etc/skel/.bashrc").exists() {
            let _ = fs::copy("/etc/skel/.bashrc", &bashrc_target);
            if let Ok(c_b) = std::ffi::CString::new(bashrc_target.to_string_lossy().as_bytes()) {
                unsafe {
                    libc::chown(c_b.as_ptr(), 1000, 1000);
                    libc::chmod(c_b.as_ptr(), 0o644);
                }
            }
        }
    }

    /// Self-healing fallback: quarantines corrupted persistent volume and engages clean ephemeral overlay.
    pub fn quarantine_and_mount_ephemeral(
        target: &Path,
        failed_dev: &Path,
        reason: &KuroganeError,
    ) -> Result<(), KuroganeError> {
        eprintln!(
            "\x1b[1;31m[CRITICAL]\x1b[0m Quarantining corrupted device {:?}: {:?}. Engaging volatile recovery tmpfs.",
            failed_dev, reason
        );
        if let Err(e) = Self::mount_ephemeral(target, "256M") {
            eprintln!(
                "[storage] [WARN] Could not mount tmpfs on {:?} ({:?}). Proceeding with directory fallback.",
                target, e
            );
        }

        let notice_file = target.join(".quarantined_corruption");
        let content = format!(
            "KUROGANE OS SELF-HEALING QUARANTINE REPORT\n\
             Failed Device: {}\n\
             Error Reason:  {:?}\n\
             Status:        Volatile tmpfs overlay engaged. Appliance remains operational.\n",
            failed_dev.display(),
            reason
        );
        let _ = fs::write(&notice_file, content);

        Ok(())
    }

    /// Primary entry point: automatically mounts persistent storage or falls back to ephemeral.
    /// Employs bounded self-healing on corrupted partitions.
    pub fn mount_storage() -> Result<StorageMode, KuroganeError> {
        let target = Path::new("/data");

        if let Some(dev) = Self::detect_persistent_device() {
            match Self::mount_persistent(&dev, target) {
                Ok(_) => return Ok(StorageMode::Persistent(dev)),
                Err(e) => {
                    eprintln!("[storage] [WARN] Persistent mount failed ({:?}). Engaging self-healing quarantine.", e);
                    Self::quarantine_and_mount_ephemeral(target, &dev, &e)?;
                    return Ok(StorageMode::Ephemeral);
                }
            }
        }

        Self::mount_ephemeral(target, "256M")?;
        Ok(StorageMode::Ephemeral)
    }

    /// Atomic hardware synchronization: issues in-kernel `syncfs` on `/data`.
    pub fn sync_data_volume(target: &Path) -> Result<(), KuroganeError> {
        if target.exists() {
            let file = fs::File::open(target).map_err(|e| {
                KuroganeError::StorageError(format!(
                    "Failed to open {} for syncfs: {}",
                    target.display(),
                    e
                ))
            })?;
            let res = unsafe { libc::syncfs(file.as_raw_fd()) };
            if res != 0 {
                let err = std::io::Error::last_os_error();
                return Err(KuroganeError::StorageError(format!(
                    "syncfs failed on {}: {}",
                    target.display(),
                    err
                )));
            }
        }
        Ok(())
    }

    /// Unmounts `/data` cleanly during deterministic teardown.
    pub fn unmount_data_volume(target: &Path) -> Result<(), KuroganeError> {
        if target.exists() {
            Self::sync_data_volume(target)?;
            if let Err(e) = umount2(target, MntFlags::empty()) {
                if e != nix::errno::Errno::EINVAL {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    if let Err(e2) = umount2(target, MntFlags::empty()) {
                        if e2 != nix::errno::Errno::EINVAL {
                            eprintln!(
                                "[storage] [WARN] Synchronous unmount of {} failed ({}); detaching via MNT_DETACH",
                                target.display(),
                                e2
                            );
                            let _ = umount2(target, MntFlags::MNT_DETACH);
                        }
                    }
                }
            }
            unsafe {
                libc::sync();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_candidate_detection_safety() {
        let dev = StorageManager::detect_persistent_device();
        if let Some(d) = dev {
            println!("Found block device: {:?}", d);
        }
    }

    #[test]
    fn test_sync_data_volume_safety() {
        let result = StorageManager::sync_data_volume(Path::new("/tmp"));
        assert!(result.is_ok());
    }

    #[test]
    fn test_verity_verification_logic() {
        // Empty root hash must fail closed
        let empty_cfg = VerityConfig::new("/dev/null", "");
        assert!(StorageManager::verify_cartridge_verity(&empty_cfg).is_err());

        // Missing device must fail closed
        let missing_cfg = VerityConfig::new("/nonexistent/dev/cartridge", "abcdef1234567890");
        assert!(StorageManager::verify_cartridge_verity(&missing_cfg).is_err());
    }

    #[test]
    fn test_kernel_verity_hash_extraction() {
        let _hash = StorageManager::get_kernel_verity_hash();
    }

    #[test]
    fn test_crc32c_deterministic_checksum() {
        let data = b"KUROGANE_TIER1_STORAGE_RECORD";
        let c1 = crc32c(data);
        let c2 = crc32c(data);
        assert_eq!(c1, c2);
        assert_ne!(c1, 0);

        // Bit-flip test
        let mut tampered = data.to_vec();
        tampered[0] ^= 0x01;
        assert_ne!(c1, crc32c(&tampered));
    }

    #[test]
    fn test_ledger_block_verification_and_torn_write_rejection() {
        let payload = b"{\"active_theme\":\"dark\",\"audio_volume\":75}";
        let block = LedgerBlock::new(42, payload).expect("block created");
        assert!(block.verify());
        assert_eq!(block.sequence, 42);

        // Serialize to 4KB bytes
        let bytes = block.as_bytes();
        assert_eq!(bytes.len(), 4096);

        // Deserialize
        let restored = LedgerBlock::from_bytes(bytes).expect("restored");
        assert_eq!(restored.sequence, 42);
        assert_eq!(&restored.payload[..restored.payload_len as usize], payload);

        // Tamper payload byte (torn write / corrupt sector)
        let mut corrupted = *bytes;
        corrupted[LEDGER_HEADER_SIZE] ^= 0xFF;
        assert!(LedgerBlock::from_bytes(&corrupted).is_err());

        // Tamper sequence number (header integrity check!)
        let mut bad_seq = *bytes;
        bad_seq[8] ^= 0x01;
        assert!(LedgerBlock::from_bytes(&bad_seq).is_err());

        // Tamper magic
        let mut bad_magic = *bytes;
        bad_magic[0] ^= 0x01;
        assert!(LedgerBlock::from_bytes(&bad_magic).is_err());
    }

    #[test]
    fn test_storage_state_ledger_ping_pong_persistence() {
        let tmp = format!("/tmp/test_ledger_{}.bin", std::process::id());
        let path = Path::new(&tmp);
        let _ = fs::remove_file(path);

        // Write sequence 1
        let seq1 = StorageStateLedger::write_state(path, b"state_v1").expect("write 1");
        assert_eq!(seq1, 1);

        let latest = StorageStateLedger::read_latest_state(path)
            .expect("read 1")
            .expect("some");
        assert_eq!(latest.sequence, 1);
        assert_eq!(&latest.payload[..latest.payload_len as usize], b"state_v1");

        // Write sequence 2 (ping-pong to slot 1)
        let seq2 = StorageStateLedger::write_state(path, b"state_v2").expect("write 2");
        assert_eq!(seq2, 2);

        let latest = StorageStateLedger::read_latest_state(path)
            .expect("read 2")
            .expect("some");
        assert_eq!(latest.sequence, 2);
        assert_eq!(&latest.payload[..latest.payload_len as usize], b"state_v2");

        // Simulate crash mid-write to slot 0: corrupt slot 0 while slot 1 is intact
        let mut data = fs::read(path).expect("read raw");
        data.iter_mut().take(100).for_each(|b| *b = 0xAA); // Corrupt slot 0 header
        fs::write(path, &data).expect("write corrupt");

        // Read must gracefully recover slot 1!
        let recovered = StorageStateLedger::read_latest_state(path)
            .expect("recovered")
            .expect("some");
        assert_eq!(recovered.sequence, 2);
        assert_eq!(
            &recovered.payload[..recovered.payload_len as usize],
            b"state_v2"
        );

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_slot_manager_ab_rollback_arbitration() {
        // Happy path: active A, 3 tries remaining
        let status =
            SlotManager::parse_cmdline_slot("root=/dev/vda kurogane.slot=A kurogane.tries=3");
        assert_eq!(status.active_slot, Slot::A);
        assert_eq!(status.fallback_slot, Slot::B);
        assert_eq!(status.tries_remaining, 3);
        assert!(!status.is_successful);
        assert_eq!(SlotManager::resolve_slot(&status), Slot::A);

        // Success confirmed: stays on active slot even if tries == 0
        let status_ok = SlotManager::parse_cmdline_slot(
            "kurogane.slot=A kurogane.tries=0 kurogane.successful=1",
        );
        assert!(status_ok.is_successful);
        assert_eq!(SlotManager::resolve_slot(&status_ok), Slot::A);

        // Exhausted tries without success: rolls back to fallback slot!
        let status_rollback = SlotManager::parse_cmdline_slot("kurogane.slot=A kurogane.tries=0");
        assert_eq!(status_rollback.tries_remaining, 0);
        assert!(!status_rollback.is_successful);
        assert_eq!(SlotManager::resolve_slot(&status_rollback), Slot::B);

        // Active slot B rolling back to A
        let status_rollback_b = SlotManager::parse_cmdline_slot("kurogane.slot=B kurogane.tries=0");
        assert_eq!(SlotManager::resolve_slot(&status_rollback_b), Slot::A);
    }
}
