//! Lock-Free Shared-Memory Binary Flight Recorder for Kurogane PID 1 Micro-Supervisor.
//!
//! Provides deterministic, zero-blocking, zero-allocation structured binary event logging.
//! Maps into `/dev/shm/kurogane_flight_recorder.bin` for post-mortem crash analysis and
//! eliminates serial console blocking caused by standard `println!` macros.

use crate::KuroganeError;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

pub const FLIGHT_RECORDER_MAGIC: u32 = 0x4B55524F; // 'KURO'
pub const FLIGHT_RECORDER_VERSION: u32 = 1;
pub const DEFAULT_RECORDER_CAPACITY: usize = 4096;
pub const DEFAULT_SHM_PATH: &str = "/dev/shm/kurogane_flight_recorder.bin";
pub const FALLBACK_SHM_PATH: &str = "/tmp/kurogane_flight_recorder.bin";

/// High-level subsystem identifiers for flight recorder event tagging.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subsystem {
    Supervisor = 1,
    Storage = 2,
    Hardware = 3,
    Sandbox = 4,
    Seccomp = 5,
    WaylandProxy = 6,
    EventLoop = 7,
    Signals = 8,
    Timer = 9,
}

impl From<u8> for Subsystem {
    fn from(val: u8) -> Self {
        match val {
            1 => Subsystem::Supervisor,
            2 => Subsystem::Storage,
            3 => Subsystem::Hardware,
            4 => Subsystem::Sandbox,
            5 => Subsystem::Seccomp,
            6 => Subsystem::WaylandProxy,
            7 => Subsystem::EventLoop,
            8 => Subsystem::Signals,
            9 => Subsystem::Timer,
            _ => Subsystem::Supervisor,
        }
    }
}

/// Standardized event codes for structured diagnostics.
pub mod event_code {
    pub const BOOT_START: u16 = 0x0001;
    pub const VFS_MOUNT: u16 = 0x0002;
    pub const STORAGE_INIT: u16 = 0x0003;
    pub const VERITY_VERIFIED: u16 = 0x0004;
    pub const CGROUP_CONFIG: u16 = 0x0005;
    pub const HARDWARE_PROBE: u16 = 0x0006;
    pub const PRIVILEGE_DROP: u16 = 0x0007;
    pub const SANDBOX_APPLIED: u16 = 0x0008;
    pub const PROXY_SPAWNED: u16 = 0x0009;
    pub const APPLIANCE_SPAWNED: u16 = 0x000A;
    pub const WAYLAND_RELAY: u16 = 0x0010;
    pub const WAYLAND_CENSORED: u16 = 0x0011;
    pub const SIGNAL_RECEIVED: u16 = 0x0020;
    pub const CHILD_EXIT: u16 = 0x0021;
    pub const TEARDOWN_START: u16 = 0x0030;
    pub const TEARDOWN_CLEAN: u16 = 0x0031;
    pub const ERROR_FAULT: u16 = 0x00EE;
    pub const PANIC: u16 = 0x00FF;
}

/// A compact, 48-byte fixed-capacity binary trace entry.
/// Designed for zero-copy cache alignment and atomic append semantics.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TraceEntry {
    pub timestamp_ns: u64,
    pub subsystem: u8,
    pub _pad0: u8,
    pub event_code: u16,
    pub _pad1: u32,
    pub payload: [u8; 32],
}

impl TraceEntry {
    pub fn payload_as_str(&self) -> &str {
        let nul_pos = self.payload.iter().position(|&b| b == 0).unwrap_or(32);
        std::str::from_utf8(&self.payload[..nul_pos]).unwrap_or("<invalid utf8>")
    }
}

/// 64-byte aligned header placed at byte offset 0 of the flight recorder memory map.
#[repr(C, align(64))]
pub struct FlightRecorderHeader {
    pub magic: u32,
    pub version: u32,
    pub capacity: u32,
    pub _pad: u32,
    pub write_index: AtomicU64,
    pub committed_index: AtomicU64,
}

/// High-resolution nanosecond clock using direct VDSO without syscall context switch overhead.
#[inline]
pub fn monotonic_nanos() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut ts) };
    if rc != 0 {
        return 0;
    }
    (ts.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec.max(0) as u64)
}

/// Per-slot atomic sequence lock wrapper for sound concurrent reads/writes without data-race UB.
/// Every word of the 48-byte `TraceEntry` is stored inside `[AtomicU64; 6]`.
#[repr(C)]
struct RecorderSlot {
    /// Even = quiescent (readable), odd = write in progress.
    /// Quiescent value `(seq + 1) * 2` identifies the committed entry for logical sequence `seq`.
    seq: AtomicU64,
    words: [AtomicU64; 6],
}

impl Default for RecorderSlot {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(0),
            words: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
        }
    }
}

#[inline]
fn encode_entry(entry: &TraceEntry) -> [u64; 6] {
    let mut raw = [0u8; 48];
    raw[0..8].copy_from_slice(&entry.timestamp_ns.to_ne_bytes());
    raw[8] = entry.subsystem;
    raw[9] = entry._pad0;
    raw[10..12].copy_from_slice(&entry.event_code.to_ne_bytes());
    raw[12..16].copy_from_slice(&entry._pad1.to_ne_bytes());
    raw[16..48].copy_from_slice(&entry.payload);
    [
        u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
        u64::from_ne_bytes(raw[8..16].try_into().unwrap()),
        u64::from_ne_bytes(raw[16..24].try_into().unwrap()),
        u64::from_ne_bytes(raw[24..32].try_into().unwrap()),
        u64::from_ne_bytes(raw[32..40].try_into().unwrap()),
        u64::from_ne_bytes(raw[40..48].try_into().unwrap()),
    ]
}

#[inline]
fn decode_entry(words: [u64; 6]) -> TraceEntry {
    let mut raw = [0u8; 48];
    for (i, w) in words.iter().enumerate() {
        raw[i * 8..(i + 1) * 8].copy_from_slice(&w.to_ne_bytes());
    }
    let mut payload = [0u8; 32];
    payload.copy_from_slice(&raw[16..48]);
    TraceEntry {
        timestamp_ns: u64::from_ne_bytes(raw[0..8].try_into().unwrap()),
        subsystem: raw[8],
        _pad0: raw[9],
        event_code: u16::from_ne_bytes(raw[10..12].try_into().unwrap()),
        _pad1: u32::from_ne_bytes(raw[12..16].try_into().unwrap()),
        payload,
    }
}

/// Memory backing store for the flight recorder: either POSIX shared memory (mmap) or an in-memory buffer.
enum BackingStore {
    Mmap {
        ptr: *mut u8,
        len: usize,
        capacity: usize,
    },
    InMemory {
        header: Box<FlightRecorderHeader>,
        slots: Box<[RecorderSlot]>,
    },
}

unsafe impl Send for BackingStore {}
unsafe impl Sync for BackingStore {}

impl Drop for BackingStore {
    fn drop(&mut self) {
        if let BackingStore::Mmap { ptr, len, .. } = self {
            unsafe {
                libc::munmap(*ptr as *mut libc::c_void, *len);
            }
        }
    }
}

/// Lock-free circular ring-buffer flight recorder backed by per-slot sequence locks.
pub struct FlightRecorder {
    store: BackingStore,
}

impl FlightRecorder {
    /// Constructs a purely in-memory flight recorder (used for unit tests and unmounted-VFS phases).
    pub fn new_in_memory(capacity: usize) -> Self {
        let cap = capacity.max(1);
        let header = Box::new(FlightRecorderHeader {
            magic: FLIGHT_RECORDER_MAGIC,
            version: FLIGHT_RECORDER_VERSION,
            capacity: cap as u32,
            _pad: 0,
            write_index: AtomicU64::new(0),
            committed_index: AtomicU64::new(0),
        });

        let slots: Vec<RecorderSlot> = (0..cap).map(|_| RecorderSlot::default()).collect();

        Self {
            store: BackingStore::InMemory {
                header,
                slots: slots.into_boxed_slice(),
            },
        }
    }

    /// Opens or creates a shared-memory mapped flight recorder at the given filesystem path.
    pub fn open_or_create(path: &str, capacity: usize) -> Result<Self, KuroganeError> {
        let cap = capacity.max(1);
        let slot_size = std::mem::size_of::<RecorderSlot>();
        let header_size = std::mem::size_of::<FlightRecorderHeader>();
        let total_size =
            header_size
                .checked_add(cap.checked_mul(slot_size).ok_or(
                    KuroganeError::FlightRecorderError("Flight recorder size overflow"),
                )?)
                .ok_or(KuroganeError::FlightRecorderError(
                    "Flight recorder size overflow",
                ))?;

        // Open or create the binary file without following symlinks (`O_NOFOLLOW`).
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o660)
            .open(path)
            .map_err(|_| {
                KuroganeError::FlightRecorderError("Failed to open flight recorder file")
            })?;

        let fd = file.as_raw_fd();
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(KuroganeError::FlightRecorderError(
                "Failed to lock flight recorder file for initialization",
            ));
        }

        let init_res = (|| -> Result<Self, KuroganeError> {
            let metadata = file
                .metadata()
                .map_err(|_| KuroganeError::FlightRecorderError("Failed to read file metadata"))?;

            let is_new = metadata.len() < total_size as u64;

            if is_new {
                let res = unsafe { libc::ftruncate(fd, total_size as libc::off_t) };
                if res != 0 {
                    return Err(KuroganeError::FlightRecorderError(
                        "Failed to truncate flight recorder file",
                    ));
                }
            }

            // mmap MAP_SHARED
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total_size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };

            if ptr == libc::MAP_FAILED {
                return Err(KuroganeError::FlightRecorderError(
                    "Failed to mmap flight recorder file",
                ));
            }

            let ptr = ptr as *mut u8;

            let effective_capacity = unsafe {
                let header_ptr = ptr as *mut FlightRecorderHeader;
                let max_slots_in_mapping = (total_size - header_size) / slot_size;
                let stored_cap = (*header_ptr).capacity as usize;
                let needs_init = is_new
                    || (*header_ptr).magic != FLIGHT_RECORDER_MAGIC
                    || (*header_ptr).version != FLIGHT_RECORDER_VERSION
                    || stored_cap == 0
                    || stored_cap > max_slots_in_mapping
                    || stored_cap != cap;

                if needs_init {
                    (*header_ptr).magic = FLIGHT_RECORDER_MAGIC;
                    (*header_ptr).version = FLIGHT_RECORDER_VERSION;
                    (*header_ptr).capacity = cap as u32;
                    (*header_ptr)._pad = 0;
                    std::ptr::write(&mut (*header_ptr).write_index, AtomicU64::new(0));
                    std::ptr::write(&mut (*header_ptr).committed_index, AtomicU64::new(0));

                    let slots_ptr = ptr.add(header_size) as *mut RecorderSlot;
                    for i in 0..cap {
                        std::ptr::write(slots_ptr.add(i), RecorderSlot::default());
                    }
                    cap
                } else {
                    stored_cap
                }
            };

            Ok(Self {
                store: BackingStore::Mmap {
                    ptr,
                    len: total_size,
                    capacity: effective_capacity,
                },
            })
        })();

        let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
        init_res
    }

    /// Automatically opens standard flight recorder path (`/dev/shm/kurogane_flight_recorder.bin`),
    /// falling back to `/tmp` or in-memory if shared memory is not mounted.
    pub fn auto_init() -> Self {
        if let Ok(fr) = Self::open_or_create(DEFAULT_SHM_PATH, DEFAULT_RECORDER_CAPACITY) {
            return fr;
        }
        if let Ok(fr) = Self::open_or_create(FALLBACK_SHM_PATH, DEFAULT_RECORDER_CAPACITY) {
            return fr;
        }
        Self::new_in_memory(DEFAULT_RECORDER_CAPACITY)
    }

    #[inline]
    fn header(&self) -> &FlightRecorderHeader {
        match &self.store {
            BackingStore::Mmap { ptr, .. } => unsafe { &*(*ptr as *const FlightRecorderHeader) },
            BackingStore::InMemory { header, .. } => header.as_ref(),
        }
    }

    #[inline]
    fn slots(&self) -> &[RecorderSlot] {
        match &self.store {
            BackingStore::Mmap { ptr, capacity, .. } => {
                let header_size = std::mem::size_of::<FlightRecorderHeader>();
                unsafe {
                    let slots_ptr = ptr.add(header_size) as *const RecorderSlot;
                    std::slice::from_raw_parts(slots_ptr, *capacity)
                }
            }
            BackingStore::InMemory { slots, .. } => slots.as_ref(),
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.slots().len()
    }

    #[inline]
    pub fn len(&self) -> u64 {
        self.header().committed_index.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records an event into the circular ring buffer using a sound atomic per-slot sequence lock.
    /// Prevents stalled writers from clobbering newer wrapped entries and advances `committed_index`
    /// only across contiguous completed slots (zero gaps, zero non-atomic data races).
    pub fn record(&self, subsystem: Subsystem, event_code: u16, payload: &[u8]) {
        let timestamp_ns = monotonic_nanos();
        let header = self.header();
        let slots = self.slots();
        let cap = slots.len() as u64;
        let seq = header.write_index.fetch_add(1, Ordering::AcqRel);
        let slot_idx = (seq % cap) as usize;
        let target_tag = seq.wrapping_add(1).wrapping_mul(2);

        let mut fixed_payload = [0u8; 32];
        let copy_len = payload.len().min(32);
        fixed_payload[..copy_len].copy_from_slice(&payload[..copy_len]);

        let entry = TraceEntry {
            timestamp_ns,
            subsystem: subsystem as u8,
            _pad0: 0,
            event_code,
            _pad1: 0,
            payload: fixed_payload,
        };
        let words = encode_entry(&entry);

        let slot = &slots[slot_idx];
        loop {
            let cur = slot.seq.load(Ordering::Acquire);
            if cur % 2 == 0 {
                // If a newer wrapped writer already committed this slot, do not overwrite it.
                if cur != 0 && (cur / 2) > seq.wrapping_add(1) {
                    break;
                }
                if slot
                    .seq
                    .compare_exchange_weak(
                        cur,
                        cur.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    for (dst, &val) in slot.words.iter().zip(words.iter()) {
                        dst.store(val, Ordering::Relaxed);
                    }
                    std::sync::atomic::fence(Ordering::Release);
                    slot.seq.store(target_tag, Ordering::Release);
                    break;
                }
            }
            std::hint::spin_loop();
        }

        // Advance committed_index contiguously so readers never observe unwritten earlier slots.
        loop {
            let committed = header.committed_index.load(Ordering::Acquire);
            let next_idx = (committed % cap) as usize;
            let next_tag = slots[next_idx].seq.load(Ordering::Acquire);
            if next_tag != 0 && next_tag % 2 == 0 && (next_tag / 2) >= committed.wrapping_add(1) {
                if header
                    .committed_index
                    .compare_exchange_weak(
                        committed,
                        committed.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    continue;
                }
            } else {
                break;
            }
        }
    }

    /// Records a string message event into the flight recorder without heap allocation.
    #[inline]
    pub fn record_str(&self, subsystem: Subsystem, event_code: u16, message: &str) {
        self.record(subsystem, event_code, message.as_bytes());
    }

    /// Reads a single slot consistently using purely atomic word loads (zero data-race UB).
    fn read_slot_consistent(slot: &RecorderSlot) -> Option<TraceEntry> {
        for _ in 0..64 {
            let before = slot.seq.load(Ordering::Acquire);
            if before == 0 {
                return None;
            }
            if before % 2 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let mut words = [0u64; 6];
            for (dst, src) in words.iter_mut().zip(slot.words.iter()) {
                *dst = src.load(Ordering::Relaxed);
            }
            std::sync::atomic::fence(Ordering::Acquire);
            let after = slot.seq.load(Ordering::Acquire);
            if before == after {
                return Some(decode_entry(words));
            }
        }
        None
    }

    /// Dumps all currently committed entries ordered oldest-to-newest.
    pub fn dump_entries(&self) -> Vec<TraceEntry> {
        let total_written = self.len();
        let slots = self.slots();
        let capacity = slots.len() as u64;

        let count = total_written.min(capacity);
        let start = if total_written <= capacity {
            0
        } else {
            total_written % capacity
        };

        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let idx = ((start + i) % capacity) as usize;
            if let Some(entry) = Self::read_slot_consistent(&slots[idx]) {
                out.push(entry);
            }
        }
        out
    }
}

static GLOBAL_RECORDER: OnceLock<FlightRecorder> = OnceLock::new();

/// Returns the global flight recorder singleton.
pub fn global() -> &'static FlightRecorder {
    GLOBAL_RECORDER.get_or_init(FlightRecorder::auto_init)
}

/// Convenience function to record an event to the global flight recorder.
#[inline]
pub fn record_global(subsystem: Subsystem, event_code: u16, payload: &[u8]) {
    global().record(subsystem, event_code, payload);
}

/// Convenience function to record a string event to the global flight recorder.
#[inline]
pub fn record_global_str(subsystem: Subsystem, event_code: u16, message: &str) {
    global().record_str(subsystem, event_code, message);
}

/// Macro for recording a zero-allocation flight recorder trace event.
#[macro_export]
macro_rules! trace_event {
    ($subsystem:expr, $code:expr, $msg:expr) => {
        $crate::tracing::record_global_str($subsystem, $code, $msg);
    };
}

/// Macro for recording a critical fault to the flight recorder.
#[macro_export]
macro_rules! trace_fault {
    ($subsystem:expr, $msg:expr) => {
        $crate::tracing::record_global_str(
            $subsystem,
            $crate::tracing::event_code::ERROR_FAULT,
            $msg,
        );
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_trace_entry_memory_layout_alignment() {
        assert_eq!(std::mem::size_of::<TraceEntry>(), 48);
        assert_eq!(std::mem::align_of::<TraceEntry>(), 8);
        assert_eq!(std::mem::size_of::<FlightRecorderHeader>(), 64);
    }

    #[test]
    fn test_in_memory_flight_recorder_basic() {
        let fr = FlightRecorder::new_in_memory(16);
        assert_eq!(fr.len(), 0);
        assert!(fr.is_empty());

        fr.record_str(
            Subsystem::Supervisor,
            event_code::BOOT_START,
            "Booting supervisor",
        );
        fr.record_str(Subsystem::Storage, event_code::STORAGE_INIT, "Mounting VFS");

        assert_eq!(fr.len(), 2);
        let entries = fr.dump_entries();
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].subsystem, Subsystem::Supervisor as u8);
        assert_eq!(entries[0].event_code, event_code::BOOT_START);
        assert_eq!(entries[0].payload_as_str(), "Booting supervisor");
        assert!(entries[0].timestamp_ns > 0);

        assert_eq!(entries[1].subsystem, Subsystem::Storage as u8);
        assert_eq!(entries[1].event_code, event_code::STORAGE_INIT);
        assert_eq!(entries[1].payload_as_str(), "Mounting VFS");
    }

    #[test]
    fn test_circular_wrap_preserves_latest_entries() {
        let fr = FlightRecorder::new_in_memory(4);
        for i in 0..10 {
            let msg = format!("msg_{}", i);
            fr.record_str(Subsystem::EventLoop, i as u16, &msg);
        }

        assert_eq!(fr.len(), 10);
        let dumped = fr.dump_entries();
        assert_eq!(dumped.len(), 4);

        // Should contain the last 4 messages: msg_6, msg_7, msg_8, msg_9
        assert_eq!(dumped[0].payload_as_str(), "msg_6");
        assert_eq!(dumped[1].payload_as_str(), "msg_7");
        assert_eq!(dumped[2].payload_as_str(), "msg_8");
        assert_eq!(dumped[3].payload_as_str(), "msg_9");
    }

    #[test]
    fn test_mmap_flight_recorder_persistence() {
        let path_str = format!(
            "/tmp/test_kurogane_flight_recorder_{}.bin",
            std::process::id()
        );
        let _ = std::fs::remove_file(&path_str);

        // Scope 1: Write entries and drop recorder
        {
            let fr = FlightRecorder::open_or_create(&path_str, 32).unwrap();
            fr.record_str(
                Subsystem::Sandbox,
                event_code::SANDBOX_APPLIED,
                "Landlock ABI v3",
            );
            fr.record_str(
                Subsystem::WaylandProxy,
                event_code::WAYLAND_RELAY,
                "Client connected",
            );
            assert_eq!(fr.len(), 2);
        }

        // Scope 2: Reopen file and verify persistence
        {
            let fr_reopened = FlightRecorder::open_or_create(&path_str, 32).unwrap();
            assert_eq!(fr_reopened.len(), 2);
            let entries = fr_reopened.dump_entries();
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].payload_as_str(), "Landlock ABI v3");
            assert_eq!(entries[1].payload_as_str(), "Client connected");
        }

        let _ = std::fs::remove_file(&path_str);
    }

    #[test]
    fn test_lock_free_concurrency_stress() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let fr = Arc::new(FlightRecorder::new_in_memory(64));
        let done = Arc::new(AtomicBool::new(false));
        let num_writers = 8;
        let iters_per_thread = 500;

        let mut writers = Vec::new();
        for t in 0..num_writers {
            let fr_clone = Arc::clone(&fr);
            writers.push(thread::spawn(move || {
                for i in 0..iters_per_thread {
                    let msg = format!("t{}_i{}", t, i);
                    fr_clone.record_str(Subsystem::WaylandProxy, (t * 1000 + i) as u16, &msg);
                }
            }));
        }

        let mut readers = Vec::new();
        for _ in 0..2 {
            let fr_clone = Arc::clone(&fr);
            let done_clone = Arc::clone(&done);
            readers.push(thread::spawn(move || {
                while !done_clone.load(Ordering::Acquire) {
                    let entries = fr_clone.dump_entries();
                    for e in entries {
                        assert_eq!(e.subsystem, Subsystem::WaylandProxy as u8);
                        assert!(e.timestamp_ns > 0);
                        let s = e.payload_as_str();
                        assert!(
                            s.starts_with('t') && s.contains("_i"),
                            "torn payload: {:?}",
                            s
                        );
                    }
                }
            }));
        }

        for h in writers {
            h.join().unwrap();
        }
        done.store(true, Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }

        assert_eq!(fr.len(), (num_writers * iters_per_thread) as u64);
    }

    #[test]
    fn test_open_or_create_rejects_symlink() {
        let pid = std::process::id();
        let real = format!("/tmp/test_kurogane_fr_real_{}.bin", pid);
        let link = format!("/tmp/test_kurogane_fr_link_{}.bin", pid);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
        std::fs::write(&real, b"").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(FlightRecorder::open_or_create(&link, 16).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&real);
    }

    #[test]
    fn test_global_macros_integration() {
        trace_event!(
            Subsystem::Supervisor,
            event_code::BOOT_START,
            "Global macro test"
        );
        trace_fault!(Subsystem::Storage, "Fake storage fault");

        let entries = global().dump_entries();
        assert!(!entries.is_empty());
    }
}
