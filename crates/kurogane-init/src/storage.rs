//! Storage & Persistence Subsystem (Power-Loss Atomicity)
//! Manages persistent /data mounting with data=journal ext4 semantics,
//! pre-mount automated fsck journal replay in <100ms, and ephemeral RAM fallback.

use crate::{KuroganeError, VerityConfig};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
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

/// Incremental bitwise CRC32C (Castagnoli polynomial 0x82F63B78).
#[inline]
pub fn crc32c_update(mut crc: u32, data: &[u8]) -> u32 {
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
    crc
}

/// Bitwise CRC32C (Castagnoli polynomial 0x82F63B78) for hardware-grade data checksumming.
pub fn crc32c(data: &[u8]) -> u32 {
    !crc32c_update(0xFFFF_FFFF, data)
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
    /// Zero-allocation CRC32C over the entire 4096-byte block except the 4-byte `checksum` field
    /// (covers `magic`, `version`, `sequence`, `payload_len`, and all `4072` payload bytes).
    fn compute_checksum(
        magic: u32,
        version: u32,
        sequence: u64,
        payload_len: u32,
        payload: &[u8; LEDGER_MAX_PAYLOAD],
    ) -> u32 {
        let mut crc = 0xFFFF_FFFF;
        crc = crc32c_update(crc, &magic.to_le_bytes());
        crc = crc32c_update(crc, &version.to_le_bytes());
        crc = crc32c_update(crc, &sequence.to_le_bytes());
        crc = crc32c_update(crc, &payload_len.to_le_bytes());
        crc = crc32c_update(crc, payload);
        !crc
    }

    pub fn new(sequence: u64, payload: &[u8]) -> Result<Self, KuroganeError> {
        if sequence == 0 {
            return Err(KuroganeError::StorageError(
                "Ledger sequence number must be >= 1".into(),
            ));
        }
        if payload.len() > LEDGER_MAX_PAYLOAD {
            return Err(KuroganeError::StorageError(
                "Payload exceeds maximum ledger block size (4072 bytes)".into(),
            ));
        }

        let payload_len = payload.len() as u32;
        let mut fixed_payload = [0u8; LEDGER_MAX_PAYLOAD];
        fixed_payload[..payload.len()].copy_from_slice(payload);
        let checksum = Self::compute_checksum(
            LEDGER_MAGIC,
            LEDGER_VERSION,
            sequence,
            payload_len,
            &fixed_payload,
        );
        Ok(Self {
            magic: LEDGER_MAGIC,
            version: LEDGER_VERSION,
            sequence,
            checksum,
            payload_len,
            payload: fixed_payload,
        })
    }

    pub fn verify(&self) -> bool {
        if self.magic != LEDGER_MAGIC || self.version != LEDGER_VERSION || self.sequence == 0 {
            return false;
        }
        if (self.payload_len as usize) > LEDGER_MAX_PAYLOAD {
            return false;
        }
        Self::compute_checksum(
            self.magic,
            self.version,
            self.sequence,
            self.payload_len,
            &self.payload,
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
/// Alternates between Slot 0 (offset 0) and Slot 1 (offset 4096) with `O_DSYNC | O_NOFOLLOW` and `flock`.
pub struct StorageStateLedger;

impl StorageStateLedger {
    const DUAL_SLOT_BYTES: usize = LEDGER_BLOCK_SIZE * 2;

    fn read_bounded_slots(
        file: &mut fs::File,
    ) -> Result<([u8; Self::DUAL_SLOT_BYTES], usize), KuroganeError> {
        file.seek(SeekFrom::Start(0))
            .map_err(|e| KuroganeError::StorageError(format!("Failed to seek ledger: {}", e)))?;
        let mut buf = [0u8; Self::DUAL_SLOT_BYTES];
        let mut total = 0usize;
        while total < buf.len() {
            match file.read(&mut buf[total..]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(KuroganeError::StorageError(format!(
                        "Failed to read ledger file: {}",
                        e
                    )));
                }
            }
        }
        Ok((buf, total))
    }

    /// Reads the latest valid state block from the dual-slot ledger file.
    /// Treats a missing file as `Ok(None)`, but an existing 0-byte truncated file as `Err`.
    pub fn read_latest_state(path: &Path) -> Result<Option<LedgerBlock>, KuroganeError> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(KuroganeError::StorageError(format!(
                    "Failed to open ledger file: {}",
                    e
                )));
            }
        };

        let meta = file.metadata().map_err(|e| {
            KuroganeError::StorageError(format!("Failed to stat ledger file: {}", e))
        })?;
        if !meta.file_type().is_file() {
            return Err(KuroganeError::StorageError(
                "Ledger path is not a regular file".into(),
            ));
        }

        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } != 0 {
            return Err(KuroganeError::StorageError(
                "Failed to acquire shared lock on ledger file".into(),
            ));
        }
        let read_res = Self::read_bounded_slots(&mut file);
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        let (data, len) = read_res?;

        if len == 0 {
            return Err(KuroganeError::StorageError(
                "Ledger file is truncated (0 bytes)".into(),
            ));
        }

        let block0 = if len >= LEDGER_BLOCK_SIZE {
            LedgerBlock::from_bytes(&data[0..LEDGER_BLOCK_SIZE]).ok()
        } else {
            None
        };

        let block1 = if len >= Self::DUAL_SLOT_BYTES {
            LedgerBlock::from_bytes(&data[LEDGER_BLOCK_SIZE..Self::DUAL_SLOT_BYTES]).ok()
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
            (None, None) => Err(KuroganeError::StorageError(
                "All ledger blocks are corrupted or torn".into(),
            )),
        }
    }

    /// Atomically writes a new state payload into the alternate slot under `flock(LOCK_EX)` and `O_DSYNC`.
    /// Refuses to overwrite a truncated (0-byte pre-existing) or fully corrupted ledger.
    pub fn write_state(path: &Path, payload: &[u8]) -> Result<u64, KuroganeError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    KuroganeError::StorageError(format!("Failed to create ledger dir: {}", e))
                })?;
            }
        }

        let existed = fs::symlink_metadata(path).is_ok();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_DSYNC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| KuroganeError::StorageError(format!("Failed to open ledger: {}", e)))?;

        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(KuroganeError::StorageError(
                "Failed to acquire exclusive flock on ledger".into(),
            ));
        }

        let res = (|| -> Result<u64, KuroganeError> {
            let (data, len) = Self::read_bounded_slots(&mut file)?;
            let (current_seq, target_slot) = if len == 0 {
                if existed {
                    return Err(KuroganeError::StorageError(
                        "Refusing to overwrite truncated (0-byte) ledger file".into(),
                    ));
                }
                (0, 0)
            } else {
                let b0 = if len >= LEDGER_BLOCK_SIZE {
                    LedgerBlock::from_bytes(&data[0..LEDGER_BLOCK_SIZE]).ok()
                } else {
                    None
                };
                let b1 = if len >= Self::DUAL_SLOT_BYTES {
                    LedgerBlock::from_bytes(&data[LEDGER_BLOCK_SIZE..Self::DUAL_SLOT_BYTES]).ok()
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
            };

            let next_seq = current_seq.checked_add(1).ok_or_else(|| {
                KuroganeError::StorageError("Ledger sequence number overflow".into())
            })?;
            let new_block = LedgerBlock::new(next_seq, payload)?;

            let offset = (target_slot * LEDGER_BLOCK_SIZE) as u64;
            file.seek(SeekFrom::Start(offset)).map_err(|e| {
                KuroganeError::StorageError(format!("Failed to seek ledger: {}", e))
            })?;
            file.write_all(new_block.as_bytes()).map_err(|e| {
                KuroganeError::StorageError(format!("Failed to write ledger block: {}", e))
            })?;
            file.sync_data().map_err(|e| {
                KuroganeError::StorageError(format!("Failed to sync ledger data: {}", e))
            })?;

            // Ensure directory entry creation is durable across power loss.
            if !existed {
                let dir_path = match path.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    _ => Path::new("."),
                };
                let dir = fs::File::open(dir_path).map_err(|e| {
                    KuroganeError::StorageError(format!(
                        "Failed to open ledger parent directory: {}",
                        e
                    ))
                })?;
                dir.sync_all().map_err(|e| {
                    KuroganeError::StorageError(format!(
                        "Failed to fsync ledger parent directory: {}",
                        e
                    ))
                })?;
            }

            Ok(next_seq)
        })();

        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        res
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

    /// Extracts expected verity root hash from kernel command line (/proc/cmdline).
    /// Checks canonical `kurogane.verity_root=` first, then legacy `kurogane.verity=`.
    pub fn get_kernel_verity_hash() -> Option<String> {
        if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
            return crate::parse_cmdline_value(&cmdline, "kurogane.verity_root")
                .or_else(|| crate::parse_cmdline_value(&cmdline, "kurogane.verity"))
                .map(|s| s.to_string());
        }
        None
    }

    /// Extracts optional `kurogane.verity_hash_offset=<bytes>` from kernel command line.
    pub fn get_kernel_verity_hash_offset(cmdline: &str) -> Option<u64> {
        crate::parse_cmdline_value(cmdline, "kurogane.verity_hash_offset")
            .and_then(|s| s.parse::<u64>().ok())
    }

    /// Classifies an `fsck.ext4` exit code using POSIX/e2fsck bitmask semantics.
    pub fn classify_fsck_exit_code(code: i32) -> Result<bool, KuroganeError> {
        if code < 0 {
            return Err(KuroganeError::HardwareError("fsck terminated by signal"));
        }
        if code == 0 {
            return Ok(false);
        }
        if (code & 128) != 0 {
            return Err(KuroganeError::HardwareError(
                "fsck shared library error (bit 128)",
            ));
        }
        if (code & 32) != 0 {
            return Err(KuroganeError::HardwareError(
                "fsck canceled by user request (bit 32)",
            ));
        }
        if (code & 16) != 0 {
            return Err(KuroganeError::HardwareError(
                "fsck usage or syntax error (bit 16)",
            ));
        }
        if (code & 8) != 0 {
            return Err(KuroganeError::HardwareError(
                "fsck operational error (bit 8)",
            ));
        }
        if (code & 4) != 0 {
            return Err(KuroganeError::VfsMountError(
                "Persistent storage has uncorrected ext4 errors (bit 4)",
                nix::errno::Errno::EIO,
            ));
        }
        if (code & 2) != 0 {
            return Err(KuroganeError::TeardownError(
                "fsck requested system reboot (bit 2)",
            ));
        }
        if (code & 1) != 0 {
            return Ok(true);
        }
        Err(KuroganeError::HardwareError("Unknown fsck exit bitmask"))
    }

    /// Verifies that a cartridge block device or image matches the expected SHA-256 verity hash.
    /// Passes all configured `VerityConfig` parameters (`--data-block-size`, `--hash-block-size`,
    /// `--data-blocks`, `--salt`, `--hash-offset`). Fails closed if `root_hash` is empty or
    /// `veritysetup` is unavailable.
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

        let mut cmd = Command::new(veritysetup_bin);
        cmd.arg("verify")
            .arg(&config.data_device)
            .arg(&config.hash_device)
            .arg(&config.root_hash)
            .arg(format!("--data-block-size={}", config.data_block_size))
            .arg(format!("--hash-block-size={}", config.hash_block_size));
        if config.data_blocks > 0 {
            cmd.arg(format!("--data-blocks={}", config.data_blocks));
        }
        if !config.salt.trim().is_empty() {
            cmd.arg(format!("--salt={}", config.salt.trim()));
        }
        if let Some(offset) = config.hash_offset {
            cmd.arg(format!("--hash-offset={}", offset));
        }

        let status = cmd.status().map_err(|e| {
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

    /// Reads ext4 superblock volume label (`s_volume_name`) directly from a block device (no udevd).
    fn read_ext4_label(dev_path: &Path) -> Option<String> {
        let mut f = fs::File::open(dev_path).ok()?;
        let mut sb = [0u8; 136];
        f.seek(SeekFrom::Start(1024)).ok()?;
        f.read_exact(&mut sb).ok()?;
        // ext4 magic 0xEF53 at superblock offset 0x38 (56)
        if u16::from_le_bytes([sb[56], sb[57]]) != 0xEF53 {
            return None;
        }
        let label_bytes = &sb[120..136];
        let nul = label_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(label_bytes.len());
        let label = std::str::from_utf8(&label_bytes[..nul]).ok()?.trim();
        if label.is_empty() {
            None
        } else {
            Some(label.to_string())
        }
    }

    /// `udev`-free partition discovery scanning `/sys/block/<disk>/<part>/uevent` for `PARTNAME`
    /// and ext4 superblock volume label on `/dev/<part>`.
    fn detect_from_sysfs() -> Option<PathBuf> {
        let sys_block = Path::new("/sys/block");
        let disks = fs::read_dir(sys_block).ok()?;
        for disk_entry in disks.flatten() {
            let disk_path = disk_entry.path();
            let disk_name = disk_entry.file_name().to_string_lossy().to_string();
            let sub_entries = match fs::read_dir(&disk_path) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for sub in sub_entries.flatten() {
                let sub_name = sub.file_name().to_string_lossy().to_string();
                if !sub_name.starts_with(&disk_name) {
                    continue;
                }
                let uevent_path = sub.path().join("uevent");
                let dev_path = PathBuf::from(format!("/dev/{}", sub_name));
                if !dev_path.exists() {
                    continue;
                }
                if let Ok(uevent) = fs::read_to_string(&uevent_path) {
                    for line in uevent.lines() {
                        if let Some(partname) = line.strip_prefix("PARTNAME=") {
                            if partname == "CARTDATA" || partname == "KUROGANEDATA" {
                                return Some(dev_path);
                            }
                        }
                    }
                }
                if let Some(label) = Self::read_ext4_label(&dev_path) {
                    if label == "CARTDATA" || label == "KUROGANEDATA" {
                        return Some(dev_path);
                    }
                }
            }
        }
        None
    }

    /// Scans the system for a persistent storage partition or block device (works without `udevd`).
    pub fn detect_persistent_device() -> Option<PathBuf> {
        // 1. Check udev symlinks if present
        for candidate in [
            "/dev/disk/by-partlabel/CARTDATA",
            "/dev/disk/by-label/CARTDATA",
        ] {
            let path = Path::new(candidate);
            if path.exists() {
                return Some(path.to_path_buf());
            }
        }
        // 2. Native udev-free sysfs PARTNAME + ext4 superblock label probing
        if let Some(dev) = Self::detect_from_sysfs() {
            return Some(dev);
        }
        // 3. Secondary block device fallback
        for candidate in ["/dev/vdb", "/dev/sdb"] {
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
                    let corrected = Self::classify_fsck_exit_code(code)?;
                    if corrected {
                        println!("\x1b[1;32m[storage]\x1b[0m Journal replayed successfully.");
                    }
                    return Ok(elapsed);
                }
                Ok(None) => {
                    if start.elapsed() > timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        eprintln!("\x1b[1;31m[CRITICAL]\x1b[0m fsck timed out after 2 seconds.");
                        return Err(KuroganeError::HardwareError("fsck replay timed out"));
                    }
                    crate::timer::MonotonicTimer::sleep(Duration::from_millis(10));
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

        let mount_flags =
            MsFlags::MS_NOATIME | MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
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

        // Fail closed if persistent /data mounted read-only (e.g. errors=remount-ro or RO media).
        let probe_file = target.join(".journal_probe");
        let probe_res = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DSYNC)
            .open(&probe_file)
            .and_then(|mut f| f.write_all(b"OK"))
            .and_then(|_| fs::remove_file(&probe_file));
        if let Err(e) = probe_res {
            let _ = umount2(target, MntFlags::MNT_DETACH);
            return Err(KuroganeError::StorageError(format!(
                "Persistent volume failed read-write probe: {}",
                e
            )));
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
        let mount_flags = MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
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

    /// Ensures `/data` and initial XDG user directories are owned by UID/GID 1000:1000
    /// without ever following symlinks (`O_NOFOLLOW` + `fchown`/`fchmod` / `lchown`).
    fn init_data_permissions(target: &Path) {
        let set_dir_owner_mode = |path: &Path, mode: libc::mode_t| {
            if let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) {
                unsafe {
                    let fd = libc::open(
                        c_path.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    );
                    if fd >= 0 {
                        libc::fchown(fd, 1000, 1000);
                        libc::fchmod(fd, mode);
                        libc::close(fd);
                    }
                }
            }
        };

        set_dir_owner_mode(target, 0o750);
        for sub in &[".config", ".cache", ".local", ".local/share"] {
            let sub_path = target.join(sub);
            if fs::symlink_metadata(&sub_path).is_err() {
                let _ = fs::create_dir(&sub_path);
            }
            set_dir_owner_mode(&sub_path, 0o700);
        }
        let bashrc_target = target.join(".bashrc");
        let skel_bashrc = Path::new("/etc/skel/.bashrc");
        if fs::symlink_metadata(&bashrc_target).is_err() && skel_bashrc.exists() {
            if let Ok(content) = fs::read(skel_bashrc) {
                if let Ok(mut f) = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .mode(0o644)
                    .open(&bashrc_target)
                {
                    if f.write_all(&content).is_ok() {
                        unsafe {
                            libc::fchown(f.as_raw_fd(), 1000, 1000);
                            libc::fchmod(f.as_raw_fd(), 0o644);
                        }
                    }
                }
            }
        }
    }

    /// Self-healing fallback: quarantines corrupted persistent volume and engages clean ephemeral overlay.
    /// Fails loudly if mounting the recovery tmpfs fails (never masks failure with a fake `Ok(())`).
    pub fn quarantine_and_mount_ephemeral_with_quota(
        target: &Path,
        failed_dev: &Path,
        reason: &KuroganeError,
        quota: &str,
    ) -> Result<(), KuroganeError> {
        eprintln!(
            "\x1b[1;31m[CRITICAL]\x1b[0m Quarantining corrupted device {:?}: {:?}. Engaging volatile recovery tmpfs (quota: {}).",
            failed_dev, reason, quota
        );
        Self::mount_ephemeral(target, quota)?;

        let notice_file = target.join(".quarantined_corruption");
        let content = format!(
            "KUROGANE OS SELF-HEALING QUARANTINE REPORT\n\
             Failed Device: {}\n\
             Error Reason:  {:?}\n\
             Status:        Volatile tmpfs overlay engaged. Appliance remains operational.\n",
            failed_dev.display(),
            reason
        );
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o644)
            .open(&notice_file)
            .map_err(|e| {
                KuroganeError::StorageError(format!("Failed to create quarantine report: {}", e))
            })?;
        f.write_all(content.as_bytes()).map_err(|e| {
            KuroganeError::StorageError(format!("Failed to write quarantine report: {}", e))
        })?;
        Ok(())
    }

    /// Self-healing fallback using default 256M quota.
    pub fn quarantine_and_mount_ephemeral(
        target: &Path,
        failed_dev: &Path,
        reason: &KuroganeError,
    ) -> Result<(), KuroganeError> {
        Self::quarantine_and_mount_ephemeral_with_quota(target, failed_dev, reason, "256M")
    }

    /// Mounts `/data` honoring explicit storage mode (`ephemeral|persistent|host-access|auto`) and `quota`.
    pub fn mount_storage_with_config(
        mode: &str,
        quota: &str,
    ) -> Result<StorageMode, KuroganeError> {
        let target = Path::new("/data");
        let effective_quota = if quota.trim().is_empty() {
            "256M"
        } else {
            quota.trim()
        };

        match mode.trim() {
            "ephemeral" => {
                Self::mount_ephemeral(target, effective_quota)?;
                Ok(StorageMode::Ephemeral)
            }
            "host-access" => Err(KuroganeError::StorageError(
                "storage.mode='host-access' requires explicit 9p/virtiofs mount configuration (unsupported in PID 1 boot)"
                    .into(),
            )),
            "persistent" => {
                if let Some(dev) = Self::detect_persistent_device() {
                    match Self::mount_persistent(&dev, target) {
                        Ok(_) => Ok(StorageMode::Persistent(dev)),
                        Err(e) => {
                            eprintln!(
                                "[storage] [WARN] Persistent mount failed ({:?}). Engaging self-healing quarantine.",
                                e
                            );
                            Self::quarantine_and_mount_ephemeral_with_quota(
                                target,
                                &dev,
                                &e,
                                effective_quota,
                            )?;
                            Ok(StorageMode::Ephemeral)
                        }
                    }
                } else {
                    eprintln!(
                        "[storage] [WARN] Persistent storage requested but no CARTDATA device found; falling back to ephemeral ({}).",
                        effective_quota
                    );
                    Self::mount_ephemeral(target, effective_quota)?;
                    Ok(StorageMode::Ephemeral)
                }
            }
            _ => {
                if let Some(dev) = Self::detect_persistent_device() {
                    match Self::mount_persistent(&dev, target) {
                        Ok(_) => return Ok(StorageMode::Persistent(dev)),
                        Err(e) => {
                            eprintln!(
                                "[storage] [WARN] Persistent mount failed ({:?}). Engaging self-healing quarantine.",
                                e
                            );
                            Self::quarantine_and_mount_ephemeral_with_quota(
                                target,
                                &dev,
                                &e,
                                effective_quota,
                            )?;
                            return Ok(StorageMode::Ephemeral);
                        }
                    }
                }
                Self::mount_ephemeral(target, effective_quota)?;
                Ok(StorageMode::Ephemeral)
            }
        }
    }

    /// Primary entry point: automatically mounts persistent storage or falls back to ephemeral.
    /// Employs bounded self-healing on corrupted partitions.
    pub fn mount_storage() -> Result<StorageMode, KuroganeError> {
        Self::mount_storage_with_config("auto", "256M")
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
    /// Returns `Ok(true)` if cleanly unmounted (or not mounted), `Ok(false)` if `MNT_DETACH` fallback was needed.
    pub fn unmount_data_volume(target: &Path) -> Result<bool, KuroganeError> {
        let mut clean = true;
        if target.exists() {
            Self::sync_data_volume(target)?;
            if let Err(e) = umount2(target, MntFlags::empty()) {
                if e != nix::errno::Errno::EINVAL {
                    crate::timer::MonotonicTimer::sleep(Duration::from_millis(10));
                    if let Err(e2) = umount2(target, MntFlags::empty()) {
                        if e2 != nix::errno::Errno::EINVAL {
                            eprintln!(
                                "[storage] [WARN] Synchronous unmount of {} failed ({}); detaching via MNT_DETACH",
                                target.display(),
                                e2
                            );
                            let _ = umount2(target, MntFlags::MNT_DETACH);
                            clean = false;
                        }
                    }
                }
            }
            unsafe {
                libc::sync();
            }
        }
        Ok(clean)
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

    #[test]
    fn test_fsck_bitmask_exit_codes() {
        assert_eq!(StorageManager::classify_fsck_exit_code(0), Ok(false));
        assert_eq!(StorageManager::classify_fsck_exit_code(1), Ok(true));
        for err_code in [2, 3, 4, 5, 6, 8, 16, 32, 128, 129, -1] {
            assert!(
                StorageManager::classify_fsck_exit_code(err_code).is_err(),
                "fsck exit bitmask {} must be rejected",
                err_code
            );
        }
    }

    #[test]
    fn test_ledger_rejects_seq_zero_tail_tamper_and_zero_byte_truncation() {
        assert!(LedgerBlock::new(0, b"nope").is_err());

        let block = LedgerBlock::new(1, b"hi").unwrap();
        let mut bytes = *block.as_bytes();
        // Flip trailing padding byte outside payload_len
        bytes[LEDGER_BLOCK_SIZE - 1] ^= 0x01;
        assert!(
            LedgerBlock::from_bytes(&bytes).is_err(),
            "Checksum must cover full block 0..4092 including trailing bytes"
        );

        let tmp = format!("/tmp/test_ledger_trunc_{}.bin", std::process::id());
        let path = Path::new(&tmp);
        fs::write(path, b"").unwrap();
        assert!(
            StorageStateLedger::read_latest_state(path).is_err(),
            "Existing 0-byte truncated ledger must return Err"
        );
        assert!(
            StorageStateLedger::write_state(path, b"new").is_err(),
            "Refuse to overwrite truncated 0-byte ledger"
        );
        let _ = fs::remove_file(path);
    }
}
