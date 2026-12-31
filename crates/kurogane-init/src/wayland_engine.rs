//! Production-Grade Hardened Wayland Protocol Multiplexer
//! - Zero background threads (Designed for direct PID 1 epoll integration)
//! - Message-bound SCM_RIGHTS descriptor queues with RAII cleanup (Zero FD leaks/desync)
//! - Exact stream reassembly (Strictly buffers until complete frame arrives)
//! - Stateful Registry Object Tracking (Zero false-positive payload censorship)

use nix::errno::Errno;
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};
use std::collections::VecDeque;
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

pub const MAX_FDS_PER_MSG: usize = 8;
pub const MAX_READ_CHUNK: usize = 65536;

/// RAII wrapper for raw file descriptors ensuring automatic cleanup on drop.
#[derive(Debug)]
pub struct OwnedFd(pub RawFd);

impl OwnedFd {
    pub fn new(fd: RawFd) -> Self {
        Self(fd)
    }

    pub fn into_raw(mut self) -> RawFd {
        let fd = self.0;
        self.0 = -1;
        fd
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
            self.0 = -1;
        }
    }
}

pub const MAX_WAYLAND_FRAME_BYTES: usize = u16::MAX as usize; // 65_535 (Wayland u16 size max)
pub const MAX_FDS_PER_FRAME: usize = 8;
pub const MAX_QUEUED_FRAMES: usize = 256;

/// Strict protocol errors encountered during wire framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    /// Frame payload exceeds maximum allowed size.
    FrameTooLarge { size: usize, max: usize },
    /// Frame header is malformed or smaller than 8 bytes.
    InvalidHeader { size: usize },
    /// Number of file descriptors exceeds maximum allowed.
    FdOverflow { count: usize, max: usize },
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FrameTooLarge { size, max } => {
                write!(
                    f,
                    "Wayland frame size {} exceeds maximum capacity {}",
                    size, max
                )
            }
            Self::InvalidHeader { size } => {
                write!(f, "Invalid Wayland header size: {} (minimum 8)", size)
            }
            Self::FdOverflow { count, max } => {
                write!(
                    f,
                    "FD count {} exceeds maximum frame capacity {}",
                    count, max
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// A file descriptor tagged with a monotonic causal sequence generation ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaggedFd {
    pub fd: RawFd,
    pub generation: u64,
}

/// Abstract queue interface for SCM_RIGHTS file descriptor staging.
pub trait FdQueue {
    fn push_fd(&mut self, fd: RawFd) -> Result<u64, ProtocolError>;
    fn pop_fd(&mut self) -> Option<RawFd>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn clear(&mut self);
}

impl FdQueue for VecDeque<OwnedFd> {
    fn push_fd(&mut self, fd: RawFd) -> Result<u64, ProtocolError> {
        let count = self.len() as u64 + 1;
        self.push_back(OwnedFd::new(fd));
        Ok(count)
    }

    fn pop_fd(&mut self) -> Option<RawFd> {
        self.pop_front().map(|f| f.into_raw())
    }

    fn len(&self) -> usize {
        self.len()
    }

    fn clear(&mut self) {
        self.clear();
    }
}

/// Fixed-capacity, zero-allocation RAII descriptor queue enforcing bijective ordering.
/// Prevents kernel descriptor leaks on socket resets, connection drops, or malformed payloads.
/// Automatically closes excess descriptors if an adversary attempts to flood SCM_RIGHTS messages.
#[derive(Debug)]
pub struct BijectiveFdQueue<const MAX: usize = 32> {
    raw: [RawFd; MAX],
    generations: [u64; MAX],
    head: usize,
    tail: usize,
    count: usize,
    next_generation: u64,
}

impl<const MAX: usize> Default for BijectiveFdQueue<MAX> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const MAX: usize> BijectiveFdQueue<MAX> {
    pub const fn new() -> Self {
        Self {
            raw: [-1; MAX],
            generations: [0; MAX],
            head: 0,
            tail: 0,
            count: 0,
            next_generation: 1,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        MAX
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.count >= MAX
    }

    /// Pushes an incoming file descriptor into the queue, tagging it with a monotonic generation ID.
    /// If queue is full, closes the incoming descriptor immediately to prevent kernel descriptor leaks.
    pub fn push(&mut self, fd: RawFd) -> Result<u64, ProtocolError> {
        if self.count >= MAX {
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
            return Err(ProtocolError::FdOverflow {
                count: self.count + 1,
                max: MAX,
            });
        }

        let gen = self.next_generation;
        self.next_generation += 1;

        self.raw[self.tail] = fd;
        self.generations[self.tail] = gen;
        self.tail = (self.tail + 1) % MAX;
        self.count += 1;
        Ok(gen)
    }

    /// Pops the oldest file descriptor from the queue (FIFO ordering).
    pub fn pop(&mut self) -> Option<RawFd> {
        if self.count == 0 {
            return None;
        }

        let fd = self.raw[self.head];
        self.raw[self.head] = -1;
        self.generations[self.head] = 0;
        self.head = (self.head + 1) % MAX;
        self.count -= 1;
        Some(fd)
    }

    /// Inspects the oldest descriptor without removing it.
    pub fn peek(&self) -> Option<TaggedFd> {
        if self.count == 0 {
            None
        } else {
            Some(TaggedFd {
                fd: self.raw[self.head],
                generation: self.generations[self.head],
            })
        }
    }

    /// Safely closes all pending descriptors and resets the queue.
    pub fn clear(&mut self) {
        while self.count > 0 {
            let fd = self.raw[self.head];
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
                self.raw[self.head] = -1;
            }
            self.generations[self.head] = 0;
            self.head = (self.head + 1) % MAX;
            self.count -= 1;
        }
        self.head = 0;
        self.tail = 0;
        self.count = 0;
    }
}

impl<const MAX: usize> FdQueue for BijectiveFdQueue<MAX> {
    fn push_fd(&mut self, fd: RawFd) -> Result<u64, ProtocolError> {
        self.push(fd)
    }

    fn pop_fd(&mut self) -> Option<RawFd> {
        self.pop()
    }

    fn len(&self) -> usize {
        self.len()
    }

    fn clear(&mut self) {
        self.clear();
    }
}

impl<const MAX: usize> Drop for BijectiveFdQueue<MAX> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Fixed-capacity, zero-allocation container for SCM_RIGHTS file descriptors.
/// Ensures automatic RAII closure of all active file descriptors upon drop.
#[derive(Debug, PartialEq, Eq)]
pub struct StaticFdQueue<const MAX_FDS: usize = MAX_FDS_PER_FRAME> {
    pub(crate) raw: [RawFd; MAX_FDS],
    pub(crate) count: u8,
}

impl<const MAX_FDS: usize> Default for StaticFdQueue<MAX_FDS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const MAX_FDS: usize> StaticFdQueue<MAX_FDS> {
    pub const fn new() -> Self {
        Self {
            raw: [-1; MAX_FDS],
            count: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn push(&mut self, fd: RawFd) -> Result<(), ProtocolError> {
        if (self.count as usize) >= MAX_FDS {
            return Err(ProtocolError::FdOverflow {
                count: (self.count as usize) + 1,
                max: MAX_FDS,
            });
        }
        self.raw[self.count as usize] = fd;
        self.count += 1;
        Ok(())
    }

    #[inline]
    pub fn pop(&mut self) -> Option<RawFd> {
        if self.count == 0 {
            return None;
        }
        let fd = self.raw[0];
        let count = self.count as usize;
        for i in 1..count {
            self.raw[i - 1] = self.raw[i];
        }
        self.raw[count - 1] = -1;
        self.count -= 1;
        Some(fd)
    }

    #[inline]
    pub fn as_slice(&self) -> &[RawFd] {
        &self.raw[..self.count as usize]
    }

    #[inline]
    pub fn clear(&mut self) {
        for i in 0..self.count as usize {
            let fd = self.raw[i];
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
                self.raw[i] = -1;
            }
        }
        self.count = 0;
    }
}

impl<const MAX_FDS: usize> std::ops::Deref for StaticFdQueue<MAX_FDS> {
    type Target = [RawFd];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.raw[..self.count as usize]
    }
}

impl<const MAX_FDS: usize> std::ops::DerefMut for StaticFdQueue<MAX_FDS> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        let count = self.count as usize;
        &mut self.raw[..count]
    }
}

impl<const MAX_FDS: usize> Drop for StaticFdQueue<MAX_FDS> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Bounded Wayland payload buffer capped at `MAX_WAYLAND_FRAME_BYTES`.
/// Allocates exact frame size instead of zero-initializing 64 KiB per small message.
#[derive(Debug, PartialEq, Eq)]
pub struct StaticPayload {
    pub(crate) buf: Vec<u8>,
    pub(crate) offset: usize,
    pub(crate) len: usize,
}

impl Default for StaticPayload {
    fn default() -> Self {
        Self::new()
    }
}

impl StaticPayload {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            offset: 0,
            len: 0,
        }
    }

    pub fn from_slice(slice: &[u8]) -> Result<Self, ProtocolError> {
        if slice.len() > MAX_WAYLAND_FRAME_BYTES {
            return Err(ProtocolError::FrameTooLarge {
                size: slice.len(),
                max: MAX_WAYLAND_FRAME_BYTES,
            });
        }
        let mut payload = Self::new();
        payload.set_from_slice(slice);
        Ok(payload)
    }

    #[inline]
    pub fn set_from_slice(&mut self, slice: &[u8]) {
        let len = slice.len().min(MAX_WAYLAND_FRAME_BYTES);
        self.buf.clear();
        self.buf.extend_from_slice(&slice[..len]);
        self.offset = 0;
        self.len = len;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn drain(&mut self, range: std::ops::RangeTo<usize>) {
        let count = range.end.min(self.len);
        self.offset += count;
        self.len -= count;
    }
}

impl std::ops::Deref for StaticPayload {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        let start = self.offset;
        let end = self.offset + self.len;
        &self.buf[start..end]
    }
}

impl std::ops::DerefMut for StaticPayload {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        let start = self.offset;
        let end = self.offset + self.len;
        &mut self.buf[start..end]
    }
}

/// A complete, fully assembled Wayland wire protocol frame with fixed static capacity.
#[derive(Debug)]
pub struct StaticWaylandFrame {
    pub object_id: u32,
    pub opcode: u16,
    pub data: StaticPayload,
    pub fds: StaticFdQueue<MAX_FDS_PER_FRAME>,
}

impl Default for StaticWaylandFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl StaticWaylandFrame {
    pub fn new() -> Self {
        Self {
            object_id: 0,
            opcode: 0,
            data: StaticPayload::new(),
            fds: StaticFdQueue::new(),
        }
    }

    pub fn from_parts(
        object_id: u32,
        opcode: u16,
        data: &[u8],
        raw_fds: &[RawFd],
    ) -> Result<Self, ProtocolError> {
        let payload = StaticPayload::from_slice(data)?;
        let mut fds = StaticFdQueue::new();
        for &fd in raw_fds {
            fds.push(fd)?;
        }
        Ok(Self {
            object_id,
            opcode,
            data: payload,
            fds,
        })
    }

    #[inline]
    pub fn payload(&self) -> &[u8] {
        &self.data
    }
}

pub type WaylandFrame = StaticWaylandFrame;

/// Zero-allocation, fixed-capacity set backed by an inline array.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticArraySet<T: Copy + PartialEq, const N: usize> {
    elements: [Option<T>; N],
    count: usize,
}

impl<T: Copy + PartialEq, const N: usize> Default for StaticArraySet<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + PartialEq, const N: usize> StaticArraySet<T, N> {
    pub const fn new() -> Self {
        Self {
            elements: [None; N],
            count: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        N
    }

    #[inline]
    pub fn contains(&self, item: &T) -> bool {
        self.elements
            .iter()
            .take(self.count)
            .any(|el| el.as_ref() == Some(item))
    }

    #[inline]
    pub fn push(&mut self, item: T) -> bool {
        if self.contains(&item) {
            return false;
        }
        if self.count < N {
            self.elements[self.count] = Some(item);
            self.count += 1;
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn remove(&mut self, item: &T) -> bool {
        for i in 0..self.count {
            if let Some(ref val) = self.elements[i] {
                if val == item {
                    self.elements[i] = self.elements[self.count - 1];
                    self.elements[self.count - 1] = None;
                    self.count -= 1;
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    pub fn clear(&mut self) {
        for i in 0..self.count {
            self.elements[i] = None;
        }
        self.count = 0;
    }
}

/// Slot structure for the static object registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryEntry {
    pub key: u32,
    pub val: WaylandInterface,
    pub occupied: bool,
}

impl RegistryEntry {
    pub const fn empty() -> Self {
        Self {
            key: 0,
            val: WaylandInterface::Unknown,
            occupied: false,
        }
    }
}

/// Zero-allocation, fixed-capacity open-addressing hash table with linear probing.
/// Employs Knuth's multiplicative hashing: h(k) = (k * 2654435761) % CAPACITY.
#[derive(Clone, Debug)]
pub struct StaticObjectRegistry<const CAPACITY: usize = 512> {
    entries: [RegistryEntry; CAPACITY],
    count: usize,
}

impl<const CAPACITY: usize> Default for StaticObjectRegistry<CAPACITY> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAPACITY: usize> StaticObjectRegistry<CAPACITY> {
    pub const fn new() -> Self {
        Self {
            entries: [RegistryEntry::empty(); CAPACITY],
            count: 0,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        CAPACITY
    }

    #[inline]
    fn hash(key: u32) -> usize {
        (key.wrapping_mul(0x9E3779B9) as usize) % CAPACITY
    }

    pub fn insert(&mut self, key: u32, value: WaylandInterface) -> bool {
        let start_idx = Self::hash(key);
        for i in 0..CAPACITY {
            let idx = (start_idx + i) % CAPACITY;
            if !self.entries[idx].occupied {
                self.entries[idx] = RegistryEntry {
                    key,
                    val: value,
                    occupied: true,
                };
                self.count += 1;
                return true;
            } else if self.entries[idx].key == key {
                self.entries[idx].val = value;
                return true;
            }
        }
        false
    }

    pub fn get(&self, key: u32) -> Option<WaylandInterface> {
        if self.count == 0 {
            return None;
        }
        let start_idx = Self::hash(key);
        for i in 0..CAPACITY {
            let idx = (start_idx + i) % CAPACITY;
            if !self.entries[idx].occupied {
                return None;
            }
            if self.entries[idx].key == key {
                return Some(self.entries[idx].val);
            }
        }
        None
    }

    pub fn contains_key(&self, key: u32) -> bool {
        self.get(key).is_some()
    }

    pub fn remove(&mut self, key: u32) -> Option<WaylandInterface> {
        if self.count == 0 {
            return None;
        }
        let start_idx = Self::hash(key);
        let mut found_idx = None;
        for i in 0..CAPACITY {
            let idx = (start_idx + i) % CAPACITY;
            if !self.entries[idx].occupied {
                return None;
            }
            if self.entries[idx].key == key {
                found_idx = Some(idx);
                break;
            }
        }
        let found_idx = found_idx?;
        let old_val = self.entries[found_idx].val;
        self.entries[found_idx].occupied = false;
        self.count -= 1;

        // Backward shift cluster to maintain probe sequence integrity
        let mut i = (found_idx + 1) % CAPACITY;
        while self.entries[i].occupied {
            let k = self.entries[i].key;
            let v = self.entries[i].val;
            self.entries[i].occupied = false;
            self.count -= 1;
            self.insert(k, v);
            i = (i + 1) % CAPACITY;
        }

        Some(old_val)
    }

    pub fn clear(&mut self) {
        for entry in self.entries.iter_mut() {
            entry.occupied = false;
        }
        self.count = 0;
    }

    pub fn iter(&self) -> impl Iterator<Item = (u32, WaylandInterface)> + '_ {
        self.entries
            .iter()
            .filter(|e| e.occupied)
            .map(|e| (e.key, e.val))
    }
}

/// Abstract interface lookup trait enabling polymorphic interface inspection.
pub trait ObjectLookup {
    fn get_interface(&self, object_id: u32) -> Option<WaylandInterface>;
}

impl<const N: usize> ObjectLookup for StaticObjectRegistry<N> {
    fn get_interface(&self, object_id: u32) -> Option<WaylandInterface> {
        self.get(object_id)
    }
}

impl ObjectLookup for std::collections::HashMap<u32, WaylandInterface> {
    fn get_interface(&self, object_id: u32) -> Option<WaylandInterface> {
        self.get(&object_id).copied()
    }
}

/// Bounded dynamic Wayland object table backed by `HashMap`, allowing real
/// multi-window apps/browsers well past 512 live objects while still capping
/// total tracked objects against memory-exhaustion DoS.
#[derive(Clone, Debug)]
pub struct BoundedObjectRegistry<const MAX_CAPACITY: usize = 65_536> {
    map: std::collections::HashMap<u32, WaylandInterface>,
}

impl<const MAX_CAPACITY: usize> Default for BoundedObjectRegistry<MAX_CAPACITY> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const MAX_CAPACITY: usize> BoundedObjectRegistry<MAX_CAPACITY> {
    pub fn new() -> Self {
        Self {
            map: std::collections::HashMap::with_capacity(256),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn capacity(&self) -> usize {
        MAX_CAPACITY
    }

    pub fn insert(&mut self, key: u32, value: WaylandInterface) -> bool {
        if !self.map.contains_key(&key) && self.map.len() >= MAX_CAPACITY {
            return false;
        }
        self.map.insert(key, value);
        true
    }

    pub fn get(&self, key: u32) -> Option<WaylandInterface> {
        self.map.get(&key).copied()
    }

    pub fn contains_key(&self, key: u32) -> bool {
        self.map.contains_key(&key)
    }

    pub fn remove(&mut self, key: u32) -> Option<WaylandInterface> {
        self.map.remove(&key)
    }
}

impl<const MAX_CAPACITY: usize> ObjectLookup for BoundedObjectRegistry<MAX_CAPACITY> {
    fn get_interface(&self, object_id: u32) -> Option<WaylandInterface> {
        self.get(object_id)
    }
}

/// Parses interface name from a wl_registry.global wire frame if valid without heap allocation.
pub fn extract_registry_global_interface(data: &[u8]) -> Option<&str> {
    if data.len() < 16 {
        return None;
    }
    // Header is 8 bytes:
    // payload[0..4] = name (u32)
    // payload[4..8] = len (u32, bytes including null)
    let str_len = u32::from_ne_bytes([data[12], data[13], data[14], data[15]]) as usize;
    let end = 16usize.checked_add(str_len)?;
    if str_len == 0 || data.len() < end || data[end - 1] != 0 {
        return None;
    }
    let str_bytes = &data[16..end - 1]; // omit validated trailing NUL
    std::str::from_utf8(str_bytes).ok()
}

/// Checks whether an interface is restricted/blacklisted by the security policy.
pub fn is_blacklisted_interface(interface: &str) -> bool {
    crate::wayland_wire::is_blacklisted_interface(interface)
        || interface.contains("screencopy")
        || interface.contains("foreign_toplevel")
        || interface.contains("export_dmabuf")
        || interface.contains("virtual_keyboard")
        || interface.contains("data_control")
}

/// Standard Wayland interface categories tracked dynamically for schema dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandInterface {
    Display,
    Registry,
    Compositor,
    Subcompositor,
    Surface,
    Seat,
    Keyboard,
    Pointer,
    Touch,
    Shm,
    ShmPool,
    DataDeviceManager,
    DataDevice,
    DataOffer,
    DataSource,
    LinuxDmabuf,
    LinuxBufferParams,
    LinuxDmabufFeedback,
    LinuxDrmSyncobj,
    WlrExportDmabuf,
    WlrScreencopy,
    XdgWmBase,
    Censored,
    Unknown,
}

/// SCM_RIGHTS FD expectation policy for frame extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdExpectation {
    Exact(usize),
    Unknown,
}

impl From<usize> for FdExpectation {
    fn from(n: usize) -> Self {
        FdExpectation::Exact(n)
    }
}

/// Parses the payload of wl_registry.bind request without heap allocation:
/// payload[8..12] = name (u32)
/// payload[12..16] = str_len (u32)
/// payload[16..16+str_len] = interface name (NUL-terminated)
/// payload[pad..] = version (u32), new_id (u32)
pub fn parse_registry_bind_payload(data: &[u8]) -> Option<(u32, &str, u32, u32)> {
    if data.len() < 24 {
        return None;
    }
    let name = u32::from_ne_bytes([data[8], data[9], data[10], data[11]]);
    let str_len = u32::from_ne_bytes([data[12], data[13], data[14], data[15]]) as usize;
    let str_end = 16usize.checked_add(str_len)?;
    if str_len == 0 || data.len() < str_end || data[str_end - 1] != 0 {
        return None;
    }
    let str_bytes = &data[16..str_end - 1]; // omit validated trailing NUL
    let iface = std::str::from_utf8(str_bytes).ok()?;
    let pad = (4 - (str_len % 4)) % 4;
    let version_offset = str_end.checked_add(pad)?;
    let end_offset = version_offset.checked_add(8)?;
    if data.len() < end_offset {
        return None;
    }
    let version = u32::from_ne_bytes([
        data[version_offset],
        data[version_offset + 1],
        data[version_offset + 2],
        data[version_offset + 3],
    ]);
    let new_id = u32::from_ne_bytes([
        data[version_offset + 4],
        data[version_offset + 5],
        data[version_offset + 6],
        data[version_offset + 7],
    ]);
    Some((name, iface, version, new_id))
}

/// A stateful client-to-compositor proxy session.
pub struct ClientSession {
    pub client: UnixStream,
    pub server: UnixStream,
    pub client_in_buf: Vec<u8>,
    pub server_in_buf: Vec<u8>,
    pub client_in_fds: BijectiveFdQueue<32>,
    pub server_in_fds: BijectiveFdQueue<32>,
    pub client_out_queue: VecDeque<WaylandFrame>,
    pub server_out_queue: VecDeque<WaylandFrame>,
    pub registry_ids: StaticArraySet<u32, 16>, // Dynamically tracked wl_registry object IDs
    pub object_interfaces: BoundedObjectRegistry<65_536>,
    pub suppressed_global_names: StaticArraySet<u32, 32>,
    /// Per-registry censored globals `(registry_id, global_name)` so a `global_remove`
    /// on one registry cannot clear censorship on another registry.
    pub suppressed_registry_globals: StaticArraySet<(u32, u32), 64>,
    pub seal_policy: crate::BufferSealPolicy,
}

impl ClientSession {
    pub fn new(client: UnixStream, server: UnixStream) -> std::io::Result<Self> {
        Self::new_with_seal_policy(client, server, crate::BufferSealPolicy::AutoApplySeals)
    }

    pub fn new_with_seal_policy(
        client: UnixStream,
        server: UnixStream,
        seal_policy: crate::BufferSealPolicy,
    ) -> std::io::Result<Self> {
        client.set_nonblocking(true)?;
        server.set_nonblocking(true)?;
        let mut object_interfaces = BoundedObjectRegistry::new();
        object_interfaces.insert(1, WaylandInterface::Display);
        // Do NOT hardcode object ID 2 as wl_registry: clients may call wl_display.sync first.
        // Registry IDs are tracked dynamically from wl_display.get_registry (object 1, opcode 1).
        let registry_ids = StaticArraySet::new();
        Ok(Self {
            client,
            server,
            client_in_buf: Vec::with_capacity(MAX_READ_CHUNK),
            server_in_buf: Vec::with_capacity(MAX_READ_CHUNK),
            client_in_fds: BijectiveFdQueue::new(),
            server_in_fds: BijectiveFdQueue::new(),
            client_out_queue: VecDeque::new(),
            server_out_queue: VecDeque::new(),
            registry_ids,
            object_interfaces,
            suppressed_global_names: StaticArraySet::new(),
            suppressed_registry_globals: StaticArraySet::new(),
            seal_policy,
        })
    }

    pub fn register_interface(&mut self, object_id: u32, iface: WaylandInterface) {
        self.object_interfaces.insert(object_id, iface);
    }

    /// Evaluates exact number of SCM_RIGHTS file descriptors expected for a given message
    /// based on interface schema rules.
    pub fn resolve_expected_fds<L: ObjectLookup + ?Sized>(
        interfaces: &L,
        obj_id: u32,
        opcode: u16,
        is_server_to_client: bool,
    ) -> FdExpectation {
        let iface = interfaces
            .get_interface(obj_id)
            .unwrap_or(WaylandInterface::Unknown);
        match (iface, opcode, is_server_to_client) {
            // Censored interface: strictly 0 FDs
            (WaylandInterface::Censored, _, _) => FdExpectation::Exact(0),

            // Server to Client (verified against system wayland*.xml protocols):
            // wl_keyboard.keymap: event 0 -> 1 FD
            (WaylandInterface::Keyboard, 0, true) => FdExpectation::Exact(1),
            // wl_data_source.send: event 1 -> 1 FD (event 0 is `target`, 0 FDs)
            (WaylandInterface::DataSource, 1, true) => FdExpectation::Exact(1),
            // zwp_linux_dmabuf_feedback_v1.format_table: event 1 -> 1 FD (event 0 is `done`, 0 FDs)
            (WaylandInterface::LinuxDmabufFeedback, 1, true) => FdExpectation::Exact(1),
            // zwlr_export_dmabuf_frame_v1.frame: event 0 -> 1 FD
            (WaylandInterface::WlrExportDmabuf, 0, true) => FdExpectation::Exact(1),

            // Client to Server (verified against system wayland*.xml protocols):
            // wl_shm.create_pool: request 0 -> 1 FD
            (WaylandInterface::Shm, 0, false) => FdExpectation::Exact(1),
            // wl_data_offer.receive: request 1 -> 1 FD (request 0 is `accept`, 0 FDs)
            (WaylandInterface::DataOffer, 1, false) => FdExpectation::Exact(1),
            // zwp_linux_buffer_params_v1.add: request 1 -> 1 FD (request 0 is `destroy`, 0 FDs)
            (WaylandInterface::LinuxBufferParams, 1, false) => FdExpectation::Exact(1),
            // wp_linux_drm_syncobj_manager_v1.import_timeline: request 2 -> 1 FD
            // (request 0 `destroy` and request 1 `get_surface` carry 0 FDs)
            (WaylandInterface::LinuxDrmSyncobj, 2, false) => FdExpectation::Exact(1),

            // Known zero-FD core interfaces:
            (WaylandInterface::Display, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Registry, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Compositor, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Subcompositor, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Surface, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Pointer, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Touch, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Seat, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::XdgWmBase, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::DataDeviceManager, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::DataDevice, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::ShmPool, _, _) => FdExpectation::Exact(0),

            // Known interfaces with zero FDs for all other opcodes:
            (WaylandInterface::LinuxDmabuf, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::LinuxDmabufFeedback, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::LinuxBufferParams, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::LinuxDrmSyncobj, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::DataSource, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::DataOffer, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Keyboard, _, _) => FdExpectation::Exact(0),
            (WaylandInterface::Shm, _, _) => FdExpectation::Exact(0),

            // Unmodeled / unknown extension:
            _ => FdExpectation::Unknown,
        }
    }

    pub fn expected_fds_for_frame(
        &self,
        obj_id: u32,
        opcode: u16,
        is_server_to_client: bool,
    ) -> usize {
        match Self::resolve_expected_fds(
            &self.object_interfaces,
            obj_id,
            opcode,
            is_server_to_client,
        ) {
            FdExpectation::Exact(n) => n,
            FdExpectation::Unknown => 0,
        }
    }

    /// Read incoming bytes and SCM_RIGHTS file descriptors safely from a socket.
    pub fn pump_read<Q: FdQueue>(
        sock: RawFd,
        buf: &mut Vec<u8>,
        fd_queue: &mut Q,
    ) -> Result<bool, Errno> {
        Self::pump_read_with_policy(sock, buf, fd_queue, crate::BufferSealPolicy::Disabled)
    }

    /// Read incoming bytes and SCM_RIGHTS file descriptors while enforcing `seal_policy`.
    /// Validates `MSG_CTRUNC` and stages all FDs in the batch atomically so a seal failure
    /// on FD #2 closes FD #1 as well (zero leaks / zero queue desync).
    pub fn pump_read_with_policy<Q: FdQueue>(
        sock: RawFd,
        buf: &mut Vec<u8>,
        fd_queue: &mut Q,
        seal_policy: crate::BufferSealPolicy,
    ) -> Result<bool, Errno> {
        let mut temp_buf = [0u8; MAX_READ_CHUNK];
        let bytes_read;
        let mut staged_fds = StaticFdQueue::<MAX_FDS_PER_MSG>::new();

        {
            let mut iov = [IoSliceMut::new(&mut temp_buf)];
            let mut cmsg_buf = nix::cmsg_space!([RawFd; MAX_FDS_PER_MSG]);

            let msg = match recvmsg::<()>(sock, &mut iov, Some(&mut cmsg_buf), MsgFlags::empty()) {
                Ok(m) => m,
                Err(Errno::EAGAIN) => return Ok(true),
                Err(e) => return Err(e),
            };

            let ctrunc = msg.flags.contains(MsgFlags::MSG_CTRUNC);
            bytes_read = msg.bytes;

            if let Ok(cmsgs) = msg.cmsgs() {
                for cmsg in cmsgs {
                    if let ControlMessageOwned::ScmRights(fds) = cmsg {
                        for fd in fds {
                            if staged_fds.push(fd).is_err() {
                                unsafe { libc::close(fd) };
                                // staged_fds Drop closes all earlier FDs in this batch.
                                return Err(Errno::EPROTO);
                            }
                        }
                    }
                }
            }

            if ctrunc {
                // Kernel truncated ancillary FDs -> permanent stream desync; drop batch and disconnect.
                return Err(Errno::EPROTO);
            }

            if bytes_read == 0 {
                // EOF; staged_fds Drop closes any attached FDs.
                return Ok(false);
            }

            if seal_policy != crate::BufferSealPolicy::Disabled {
                for &fd in staged_fds.as_slice() {
                    if crate::wayland_wire::inspect_and_enforce_fd(fd, seal_policy).is_err() {
                        // staged_fds Drop closes ALL FDs in this batch including previously checked ones.
                        return Err(Errno::EPROTO);
                    }
                }
            }
        }

        // Only enqueue after the entire batch passed ctrunc + seal validation.
        while let Some(fd) = staged_fds.pop() {
            if fd_queue.push_fd(fd).is_err() {
                // BijectiveFdQueue::push already closed `fd`; staged_fds Drop closes the rest.
                return Err(Errno::ENOBUFS);
            }
        }

        buf.extend_from_slice(&temp_buf[..bytes_read]);
        Ok(true)
    }

    /// Strict framing extraction: returns `Err(ProtocolError)` and clears `buf` + `fd_queue`
    /// on fatal framing violations (`size < 8` or `size > MAX_WAYLAND_FRAME_BYTES`).
    pub fn try_extract_frames<F, E, Q>(
        buf: &mut Vec<u8>,
        fd_queue: &mut Q,
        expected_fds_fn: F,
    ) -> Result<Vec<WaylandFrame>, ProtocolError>
    where
        F: Fn(u32, u16) -> E,
        E: Into<FdExpectation>,
        Q: FdQueue,
    {
        let mut frames = Vec::new();

        while buf.len() >= 8 {
            let obj_id = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
            let opcode = u16::from_ne_bytes([buf[4], buf[5]]);
            let size = u16::from_ne_bytes([buf[6], buf[7]]) as usize;

            if size < 8 {
                buf.clear();
                fd_queue.clear();
                return Err(ProtocolError::InvalidHeader { size });
            }
            if size > MAX_WAYLAND_FRAME_BYTES {
                buf.clear();
                fd_queue.clear();
                return Err(ProtocolError::FrameTooLarge {
                    size,
                    max: MAX_WAYLAND_FRAME_BYTES,
                });
            }

            if buf.len() < size {
                // Fragmented message: wait for next read, DO NOT DUMP RAW SLICES
                break;
            }

            let expectation: FdExpectation = expected_fds_fn(obj_id, opcode).into();
            // Do NOT speculatively steal FDs for unknown/unmodeled extensions — most take 0 FDs.
            let expected_fds = match expectation {
                FdExpectation::Exact(n) => n,
                FdExpectation::Unknown => 0,
            };

            let mut frame = StaticWaylandFrame::new();
            frame.object_id = obj_id;
            frame.opcode = opcode;
            frame.data.set_from_slice(&buf[..size]);
            buf.drain(..size);

            for _ in 0..expected_fds {
                if let Some(fd) = fd_queue.pop_fd() {
                    let _ = frame.fds.push(fd);
                }
            }

            frames.push(frame);
        }

        Ok(frames)
    }

    /// Extracts complete frames from buffer without stripping or leaking fragmented streams.
    /// Prefer `try_extract_frames` so callers disconnect on framing violations.
    pub fn extract_frames<F, E, Q>(
        buf: &mut Vec<u8>,
        fd_queue: &mut Q,
        expected_fds_fn: F,
    ) -> Vec<WaylandFrame>
    where
        F: Fn(u32, u16) -> E,
        E: Into<FdExpectation>,
        Q: FdQueue,
    {
        Self::try_extract_frames(buf, fd_queue, expected_fds_fn).unwrap_or_default()
    }

    /// Flushes outgoing queued frames, preserving SCM_RIGHTS boundaries.
    pub fn pump_write(sock: RawFd, queue: &mut VecDeque<WaylandFrame>) -> Result<(), Errno> {
        while let Some(frame) = queue.front_mut() {
            let iov = [IoSlice::new(&frame.data)];
            let raw_fds = frame.fds.as_slice();

            let res = if raw_fds.is_empty() {
                sendmsg::<()>(sock, &iov, &[], MsgFlags::empty(), None)
            } else {
                let cmsg = [ControlMessage::ScmRights(raw_fds)];
                sendmsg::<()>(sock, &iov, &cmsg, MsgFlags::empty(), None)
            };

            match res {
                Ok(sent) => {
                    if sent == frame.data.len() {
                        queue.pop_front();
                    } else if sent > 0 {
                        frame.data.drain(..sent);
                        frame.fds.clear(); // FDs transmitted with the first byte
                        break;
                    } else {
                        break;
                    }
                }
                Err(Errno::EAGAIN) => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Helper: inserts a newly allocated Wayland object ID, rejecting IDs 0 and 1 (`wl_display`)
    /// and failing closed (`EPROTO`) when the fixed-capacity object registry is full.
    fn insert_new_object(&mut self, new_id: u32, iface: WaylandInterface) -> Result<(), Errno> {
        if new_id == 0 || new_id == 1 {
            return Err(Errno::EPROTO);
        }
        if !self.object_interfaces.insert(new_id, iface) {
            return Err(Errno::EPROTO);
        }
        Ok(())
    }

    /// Returns `true` if a client request opcode destroys/releases its target object.
    fn is_client_destructor(iface: WaylandInterface, opcode: u16) -> bool {
        matches!(
            (iface, opcode),
            (WaylandInterface::Surface, 0)
                | (WaylandInterface::Subcompositor, 0)
                | (WaylandInterface::Keyboard, 0)
                | (WaylandInterface::Pointer, 1)
                | (WaylandInterface::Touch, 0)
                | (WaylandInterface::Seat, 3)
                | (WaylandInterface::Shm, 1)
                | (WaylandInterface::ShmPool, 1)
                | (WaylandInterface::DataOffer, 2)
                | (WaylandInterface::DataSource, 1)
                | (WaylandInterface::DataDevice, 2)
                | (WaylandInterface::LinuxDmabuf, 0)
                | (WaylandInterface::LinuxBufferParams, 0)
                | (WaylandInterface::LinuxDmabufFeedback, 0)
                | (WaylandInterface::LinuxDrmSyncobj, 0)
                | (WaylandInterface::XdgWmBase, 0)
        )
    }

    /// Read and queue frames from client to server.
    pub fn step_client_in(&mut self) -> Result<bool, Errno> {
        let ok = Self::pump_read_with_policy(
            self.client.as_raw_fd(),
            &mut self.client_in_buf,
            &mut self.client_in_fds,
            self.seal_policy,
        )?;
        if !ok {
            return Ok(false);
        }

        let interfaces = &self.object_interfaces;
        let frames = Self::try_extract_frames(
            &mut self.client_in_buf,
            &mut self.client_in_fds,
            |id, op| Self::resolve_expected_fds(interfaces, id, op, false),
        )
        .map_err(|_| Errno::EPROTO)?;

        for frame in frames {
            // Immediate censorship drop: Swallow client frames targeting censored objects
            if let Some(WaylandInterface::Censored) = self.object_interfaces.get(frame.object_id) {
                println!(
                    "\x1b[1;33m[kurogane-proxy]\x1b[0m SWALLOWED client request to censored object ID: {}",
                    frame.object_id
                );
                continue;
            }

            // 1. Client requests creating wl_registry (wl_display@1 opcode 1)
            if frame.object_id == 1 && frame.opcode == 1 && frame.data.len() >= 12 {
                let new_id = u32::from_ne_bytes([
                    frame.data[8],
                    frame.data[9],
                    frame.data[10],
                    frame.data[11],
                ]);
                if new_id == 0 || new_id == 1 {
                    return Err(Errno::EPROTO);
                }
                if !self.registry_ids.contains(&new_id) && !self.registry_ids.push(new_id) {
                    // Fail closed: never allow untracked wl_registry IDs to bypass censorship.
                    return Err(Errno::EPROTO);
                }
                self.insert_new_object(new_id, WaylandInterface::Registry)?;
            }
            // 2. Client binds global on wl_registry: wl_registry.bind (opcode 0)
            else if self.registry_ids.contains(&frame.object_id) && frame.opcode == 0 {
                let Some((name, iface_str, _version, new_id)) =
                    parse_registry_bind_payload(&frame.data)
                else {
                    // Fail closed: malformed or non-UTF-8 bind payload must never reach compositor.
                    return Err(Errno::EPROTO);
                };
                if new_id == 0 || new_id == 1 {
                    return Err(Errno::EPROTO);
                }
                // If (registry_id, name) is suppressed or interface is blacklisted: censor and drop!
                if self
                    .suppressed_registry_globals
                    .contains(&(frame.object_id, name))
                    || is_blacklisted_interface(iface_str)
                {
                    println!(
                        "\x1b[1;33m[kurogane-proxy]\x1b[0m BLOCKED adversarial wl_registry.bind: '{}' (name: {}, new_id: {})",
                        iface_str, name, new_id
                    );
                    self.insert_new_object(new_id, WaylandInterface::Censored)?;
                    continue; // Drop the bind frame! Never reaches the compositor!
                }

                let iface = match iface_str {
                    "wl_compositor" => WaylandInterface::Compositor,
                    "wl_subcompositor" => WaylandInterface::Subcompositor,
                    "wl_shm" => WaylandInterface::Shm,
                    "wl_seat" => WaylandInterface::Seat,
                    "wl_data_device_manager" => WaylandInterface::DataDeviceManager,
                    "zwp_linux_dmabuf_v1" => WaylandInterface::LinuxDmabuf,
                    "wp_linux_drm_syncobj_manager_v1" => WaylandInterface::LinuxDrmSyncobj,
                    "zwlr_export_dmabuf_manager_v1" => WaylandInterface::WlrExportDmabuf,
                    "zwlr_screencopy_manager_v1" => WaylandInterface::WlrScreencopy,
                    "xdg_wm_base" => WaylandInterface::XdgWmBase,
                    _ => WaylandInterface::Unknown,
                };
                self.insert_new_object(new_id, iface)?;
            }
            // 3. Sub-constructors and destructors from known interfaces
            else if let Some(parent_iface) = self.object_interfaces.get(frame.object_id) {
                if Self::is_client_destructor(parent_iface, frame.opcode) {
                    self.object_interfaces.remove(frame.object_id);
                    self.registry_ids.remove(&frame.object_id);
                } else {
                    match parent_iface {
                        WaylandInterface::Compositor
                            if frame.opcode == 0 && frame.data.len() >= 12 =>
                        {
                            let new_id = u32::from_ne_bytes([
                                frame.data[8],
                                frame.data[9],
                                frame.data[10],
                                frame.data[11],
                            ]);
                            self.insert_new_object(new_id, WaylandInterface::Surface)?;
                        }
                        WaylandInterface::Shm if frame.opcode == 0 && frame.data.len() >= 12 => {
                            let new_id = u32::from_ne_bytes([
                                frame.data[8],
                                frame.data[9],
                                frame.data[10],
                                frame.data[11],
                            ]);
                            self.insert_new_object(new_id, WaylandInterface::ShmPool)?;
                        }
                        WaylandInterface::Seat if frame.data.len() >= 12 => {
                            let new_id = u32::from_ne_bytes([
                                frame.data[8],
                                frame.data[9],
                                frame.data[10],
                                frame.data[11],
                            ]);
                            match frame.opcode {
                                0 => self.insert_new_object(new_id, WaylandInterface::Pointer)?,
                                1 => self.insert_new_object(new_id, WaylandInterface::Keyboard)?,
                                2 => self.insert_new_object(new_id, WaylandInterface::Touch)?,
                                _ => {}
                            }
                        }
                        WaylandInterface::DataDeviceManager if frame.data.len() >= 12 => {
                            let new_id = u32::from_ne_bytes([
                                frame.data[8],
                                frame.data[9],
                                frame.data[10],
                                frame.data[11],
                            ]);
                            match frame.opcode {
                                0 => {
                                    self.insert_new_object(new_id, WaylandInterface::DataSource)?
                                }
                                1 => {
                                    self.insert_new_object(new_id, WaylandInterface::DataDevice)?
                                }
                                _ => {}
                            }
                        }
                        WaylandInterface::LinuxDmabuf if frame.data.len() >= 12 => {
                            let new_id = u32::from_ne_bytes([
                                frame.data[8],
                                frame.data[9],
                                frame.data[10],
                                frame.data[11],
                            ]);
                            match frame.opcode {
                                1 => self.insert_new_object(
                                    new_id,
                                    WaylandInterface::LinuxBufferParams,
                                )?,
                                2 | 3 => self.insert_new_object(
                                    new_id,
                                    WaylandInterface::LinuxDmabufFeedback,
                                )?,
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }

            if self.server_out_queue.len() >= MAX_QUEUED_FRAMES {
                return Err(Errno::ENOBUFS);
            }
            self.server_out_queue.push_back(frame);
        }

        Ok(true)
    }

    /// Read and queue frames from server to client with security censorship.
    pub fn step_server_in(&mut self) -> Result<bool, Errno> {
        let ok = Self::pump_read_with_policy(
            self.server.as_raw_fd(),
            &mut self.server_in_buf,
            &mut self.server_in_fds,
            self.seal_policy,
        )?;
        if !ok {
            return Ok(false);
        }

        let interfaces = &self.object_interfaces;
        let frames = Self::try_extract_frames(
            &mut self.server_in_buf,
            &mut self.server_in_fds,
            |id, op| Self::resolve_expected_fds(interfaces, id, op, true),
        )
        .map_err(|_| Errno::EPROTO)?;

        for frame in frames {
            // Reclaim deleted object IDs (wl_display.delete_id, object 1, opcode 1)
            if frame.object_id == 1 && frame.opcode == 1 && frame.data.len() >= 12 {
                let deleted_id = u32::from_ne_bytes([
                    frame.data[8],
                    frame.data[9],
                    frame.data[10],
                    frame.data[11],
                ]);
                self.object_interfaces.remove(deleted_id);
                self.registry_ids.remove(&deleted_id);
            }
            // Filter global events strictly from tracked wl_registry objects (never assume unknown object_id == 2).
            else if self.registry_ids.contains(&frame.object_id) {
                if frame.opcode == 0 {
                    // wl_registry.global
                    if let Some(interface) = extract_registry_global_interface(&frame.data) {
                        if is_blacklisted_interface(interface) {
                            let name = if frame.data.len() >= 12 {
                                u32::from_ne_bytes([
                                    frame.data[8],
                                    frame.data[9],
                                    frame.data[10],
                                    frame.data[11],
                                ])
                            } else {
                                0
                            };
                            if name > 0 {
                                let pair = (frame.object_id, name);
                                if !self.suppressed_registry_globals.contains(&pair)
                                    && !self.suppressed_registry_globals.push(pair)
                                {
                                    // Fail closed if per-registry suppressed global set overflows.
                                    return Err(Errno::EPROTO);
                                }
                                if !self.suppressed_global_names.contains(&name) {
                                    let _ = self.suppressed_global_names.push(name);
                                }
                            }
                            println!(
                                "\x1b[1;33m[kurogane-proxy]\x1b[0m CENSORED restricted Wayland interface: '{}' (name: {})",
                                interface, name
                            );
                            continue; // Drop censored frame
                        }
                    }
                } else if frame.opcode == 1 {
                    // wl_registry.global_remove (opcode 1): payload is [8..12] name (u32)
                    if frame.data.len() >= 12 {
                        let name = u32::from_ne_bytes([
                            frame.data[8],
                            frame.data[9],
                            frame.data[10],
                            frame.data[11],
                        ]);
                        if self
                            .suppressed_registry_globals
                            .remove(&(frame.object_id, name))
                        {
                            let still_suppressed_elsewhere = self
                                .suppressed_registry_globals
                                .elements
                                .iter()
                                .flatten()
                                .any(|&(_, n)| n == name);
                            if !still_suppressed_elsewhere {
                                self.suppressed_global_names.remove(&name);
                            }
                            println!(
                                "\x1b[1;33m[kurogane-proxy]\x1b[0m CENSORED global_remove for previously censored global name: {} (registry {})",
                                name, frame.object_id
                            );
                            continue; // Drop global_remove for suppressed name
                        }
                    }
                }
            } else if let Some(parent_iface) = self.object_interfaces.get(frame.object_id) {
                // Compositor event data_offer
                if parent_iface == WaylandInterface::DataDevice
                    && frame.opcode == 0
                    && frame.data.len() >= 12
                {
                    let new_id = u32::from_ne_bytes([
                        frame.data[8],
                        frame.data[9],
                        frame.data[10],
                        frame.data[11],
                    ]);
                    self.insert_new_object(new_id, WaylandInterface::DataOffer)?;
                }
            }

            if self.client_out_queue.len() >= MAX_QUEUED_FRAMES {
                return Err(Errno::ENOBUFS);
            }
            self.client_out_queue.push_back(frame);
        }

        Ok(true)
    }

    /// Flush outgoing frames from queue to server.
    pub fn step_server_out(&mut self) -> Result<(), Errno> {
        Self::pump_write(self.server.as_raw_fd(), &mut self.server_out_queue)
    }

    /// Flush outgoing frames from queue to client.
    pub fn step_client_out(&mut self) -> Result<(), Errno> {
        Self::pump_write(self.client.as_raw_fd(), &mut self.client_out_queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_owned_fd_raii_closes_fd() {
        let mut raw_fds = [0i32; 2];
        let ret = unsafe { libc::pipe(raw_fds.as_mut_ptr()) };
        assert_eq!(ret, 0);

        let owned = OwnedFd::new(raw_fds[0]);
        let raw = owned.as_raw_fd();
        drop(owned);

        // Closing again must return -1 with EBADF because Drop already closed it
        let res = unsafe { libc::close(raw) };
        assert_eq!(res, -1);
        assert_eq!(nix::errno::Errno::last(), Errno::EBADF);

        // Clean up the write end
        unsafe { libc::close(raw_fds[1]) };
    }

    #[test]
    fn test_fragmentation_reassembly_preserves_framing() {
        let mut buf = Vec::new();
        let mut fd_queue = VecDeque::new();

        // Frame: object 2, opcode 0, size 24 bytes
        let mut full_frame = Vec::new();
        full_frame.extend_from_slice(&2u32.to_ne_bytes());
        full_frame.extend_from_slice(&0u16.to_ne_bytes());
        full_frame.extend_from_slice(&24u16.to_ne_bytes());
        full_frame.extend_from_slice(b"0123456789abcdef"); // 16 bytes payload

        // Partial chunk: only 16 bytes out of 24
        buf.extend_from_slice(&full_frame[..16]);
        let frames = ClientSession::extract_frames(&mut buf, &mut fd_queue, |_, _| 0);
        assert_eq!(frames.len(), 0);
        assert_eq!(buf.len(), 16); // Remaining bytes kept in buffer

        // Next chunk: remaining 8 bytes
        buf.extend_from_slice(&full_frame[16..]);
        let frames = ClientSession::extract_frames(&mut buf, &mut fd_queue, |_, _| 0);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].object_id, 2);
        assert_eq!(frames[0].opcode, 0);
        assert_eq!(frames[0].data.len(), 24);
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn test_stateful_registry_detection_and_censorship() {
        // Construct wl_display.get_registry request from client:
        // object_id = 1, opcode = 1, size = 12, new_id = 42
        let mut req = Vec::new();
        req.extend_from_slice(&1u32.to_ne_bytes());
        req.extend_from_slice(&1u16.to_ne_bytes());
        req.extend_from_slice(&12u16.to_ne_bytes());
        req.extend_from_slice(&42u32.to_ne_bytes());

        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();

        session.client_in_buf.extend_from_slice(&req);
        let _ = session.step_client_in();
        assert!(session.registry_ids.contains(&42));

        // Now test server emitting restricted global on object 42:
        // object_id = 42, opcode = 0
        let iface = "wlr_screencopy_unstable_v1\0";
        let str_len = iface.len() as u32;
        let pad_len = (4 - (str_len % 4)) % 4;
        let total_size = (8 + 4 + 4 + str_len + pad_len + 4) as u16;

        let mut event = Vec::new();
        event.extend_from_slice(&42u32.to_ne_bytes());
        event.extend_from_slice(&0u16.to_ne_bytes());
        event.extend_from_slice(&total_size.to_ne_bytes());
        event.extend_from_slice(&14u32.to_ne_bytes()); // name: 14
        event.extend_from_slice(&str_len.to_ne_bytes());
        event.extend_from_slice(iface.as_bytes());
        event.resize(event.len() + pad_len as usize, 0);
        event.extend_from_slice(&1u32.to_ne_bytes()); // version

        session.server_in_buf.extend_from_slice(&event);
        let _ = session.step_server_in();

        // Restricted event must be censored (not queued to client)
        assert_eq!(session.client_out_queue.len(), 0);
        assert!(session.suppressed_global_names.contains(&14));

        // Test symmetric global_remove suppression (opcode 1, name: 14)
        let mut remove_event = Vec::new();
        remove_event.extend_from_slice(&42u32.to_ne_bytes());
        remove_event.extend_from_slice(&1u16.to_ne_bytes()); // opcode 1: global_remove
        remove_event.extend_from_slice(&12u16.to_ne_bytes()); // size 12
        remove_event.extend_from_slice(&14u32.to_ne_bytes()); // name 14

        session.server_in_buf.extend_from_slice(&remove_event);
        let _ = session.step_server_in();

        // global_remove for previously censored global must also be suppressed!
        assert_eq!(session.client_out_queue.len(), 0);
        assert!(!session.suppressed_global_names.contains(&14));

        // Multi-registry isolation: a global_remove on registry 43 must NOT clear
        // censorship of global name 14 on registry 42.
        assert!(session.registry_ids.push(43));
        assert!(session.suppressed_registry_globals.push((42, 14)));
        assert!(session.suppressed_registry_globals.push((43, 14)));
        let mut rem_43 = Vec::new();
        rem_43.extend_from_slice(&43u32.to_ne_bytes());
        rem_43.extend_from_slice(&1u16.to_ne_bytes());
        rem_43.extend_from_slice(&12u16.to_ne_bytes());
        rem_43.extend_from_slice(&14u32.to_ne_bytes());
        session.server_in_buf.extend_from_slice(&rem_43);
        let _ = session.step_server_in();
        assert!(session.suppressed_registry_globals.contains(&(42, 14)));
        assert!(!session.suppressed_registry_globals.contains(&(43, 14)));
    }

    #[test]
    fn test_bijective_fd_mapping_prevents_desync() {
        // Frame 1: wl_surface.enter (Object ID 3, Opcode 0, Size 8) -> Takes 0 FDs
        let frame1_bytes = [
            3, 0, 0, 0, // object_id = 3
            0, 0, // opcode = 0
            8, 0, // size = 8 bytes
        ];

        // Frame 2: wl_keyboard.keymap (Object ID 4, Opcode 0, Size 12) -> Takes 1 FD
        let frame2_bytes = [
            4, 0, 0, 0, // object_id = 4
            0, 0, // opcode = 0
            12, 0, // size = 12 bytes
            1, 0, 0, 0, // format = 1
        ];

        let mut in_buf = Vec::new();
        in_buf.extend_from_slice(&frame1_bytes);
        in_buf.extend_from_slice(&frame2_bytes);

        // Pipe descriptor representing keymap
        let mut pipe_fds = [-1; 2];
        unsafe {
            libc::pipe(pipe_fds.as_mut_ptr());
        }
        let mut in_fds = VecDeque::new();
        in_fds.push_back(OwnedFd::new(pipe_fds[0]));
        unsafe {
            libc::close(pipe_fds[1]);
        }

        // Schema resolver: object 3 is Surface (0 FDs), object 4 is Keyboard (1 FD)
        let extracted = ClientSession::extract_frames(&mut in_buf, &mut in_fds, |id, op| {
            if id == 4 && op == 0 {
                1
            } else {
                0
            }
        });

        assert_eq!(extracted.len(), 2);
        assert_eq!(
            extracted[0].fds.len(),
            0,
            "wl_surface.enter must NOT steal the FD!"
        );
        assert_eq!(
            extracted[1].fds.len(),
            1,
            "wl_keyboard.keymap must receive exactly 1 FD!"
        );
    }

    #[test]
    fn test_static_payload_drain_zero_copy_offset() {
        let sample = b"0123456789abcdef";
        let mut payload = StaticPayload::from_slice(sample).unwrap();
        assert_eq!(payload.len(), 16);
        assert_eq!(&payload[..], sample);

        // Zero-copy drain of 4 bytes
        payload.drain(..4);
        assert_eq!(payload.len(), 12);
        assert_eq!(&payload[..], b"456789abcdef");

        // Drain remaining
        payload.drain(..12);
        assert_eq!(payload.len(), 0);
        assert!(payload.is_empty());
    }

    #[test]
    fn test_static_fd_queue_raii_closes_fds() {
        let mut pipe = [-1; 2];
        unsafe {
            libc::pipe(pipe.as_mut_ptr());
        }

        {
            let mut q = StaticFdQueue::<8>::new();
            assert_eq!(q.len(), 0);
            assert!(q.is_empty());
            q.push(pipe[0]).unwrap();
            assert_eq!(q.len(), 1);
            assert_eq!(q[0], pipe[0]);
            // Dropping q must close pipe[0]
        }

        // pipe[0] should now be closed
        let res = unsafe { libc::close(pipe[0]) };
        assert_eq!(res, -1);
        assert_eq!(nix::errno::Errno::last(), Errno::EBADF);

        unsafe {
            libc::close(pipe[1]);
        }
    }

    #[test]
    fn test_frame_too_large_rejection_without_drop() {
        let mut buf = Vec::new();
        let mut fds = VecDeque::new();

        // 1. Valid Wayland max frame size (65535 bytes) waits cleanly for remaining payload.
        let mut max_hdr = [0u8; 8];
        max_hdr[0..4].copy_from_slice(&10u32.to_ne_bytes());
        max_hdr[4..6].copy_from_slice(&1u16.to_ne_bytes());
        max_hdr[6..8].copy_from_slice(&65535u16.to_ne_bytes());
        buf.extend_from_slice(&max_hdr);
        let frames = ClientSession::try_extract_frames(&mut buf, &mut fds, |_, _| 0)
            .expect("65535 is a valid Wayland u16 frame size");
        assert!(frames.is_empty());
        assert_eq!(buf.len(), 8);

        // 2. Invalid header (size < 8) returns Err and clears buffer + FD queue.
        buf.clear();
        let mut bad_hdr = [0u8; 8];
        bad_hdr[0..4].copy_from_slice(&10u32.to_ne_bytes());
        bad_hdr[4..6].copy_from_slice(&1u16.to_ne_bytes());
        bad_hdr[6..8].copy_from_slice(&4u16.to_ne_bytes());
        buf.extend_from_slice(&bad_hdr);
        let err = ClientSession::try_extract_frames(&mut buf, &mut fds, |_, _| 0);
        assert_eq!(err.unwrap_err(), ProtocolError::InvalidHeader { size: 4 });
        assert!(buf.is_empty());
    }

    #[test]
    fn test_registry_overflow_and_display_overwrite_fail_closed() {
        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();

        // Attempt to overwrite wl_display (new_id = 1) via get_registry -> EPROTO
        let mut bad = Vec::new();
        bad.extend_from_slice(&1u32.to_ne_bytes());
        bad.extend_from_slice(&1u16.to_ne_bytes());
        bad.extend_from_slice(&12u16.to_ne_bytes());
        bad.extend_from_slice(&1u32.to_ne_bytes());
        session.client_in_buf.extend_from_slice(&bad);
        assert_eq!(session.step_client_in(), Err(Errno::EPROTO));
        assert_eq!(
            session.object_interfaces.get(1),
            Some(WaylandInterface::Display)
        );

        // 16 distinct registries succeed; 17th fails closed with EPROTO
        for i in 0..16u32 {
            let mut req = Vec::new();
            req.extend_from_slice(&1u32.to_ne_bytes());
            req.extend_from_slice(&1u16.to_ne_bytes());
            req.extend_from_slice(&12u16.to_ne_bytes());
            req.extend_from_slice(&(100 + i).to_ne_bytes());
            session.client_in_buf.extend_from_slice(&req);
            assert!(session.step_client_in().is_ok());
        }
        let mut req17 = Vec::new();
        req17.extend_from_slice(&1u32.to_ne_bytes());
        req17.extend_from_slice(&1u16.to_ne_bytes());
        req17.extend_from_slice(&12u16.to_ne_bytes());
        req17.extend_from_slice(&116u32.to_ne_bytes());
        session.client_in_buf.extend_from_slice(&req17);
        assert_eq!(session.step_client_in(), Err(Errno::EPROTO));
    }

    #[test]
    fn test_resolve_expected_fds_exact_protocol_opcodes() {
        let mut reg = StaticObjectRegistry::<64>::new();
        reg.insert(10, WaylandInterface::DataSource);
        reg.insert(11, WaylandInterface::DataOffer);
        reg.insert(12, WaylandInterface::LinuxBufferParams);
        reg.insert(13, WaylandInterface::LinuxDmabufFeedback);
        reg.insert(14, WaylandInterface::LinuxDrmSyncobj);

        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 10, 0, true),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 10, 1, true),
            FdExpectation::Exact(1)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 11, 0, false),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 11, 1, false),
            FdExpectation::Exact(1)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 12, 0, false),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 12, 1, false),
            FdExpectation::Exact(1)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 13, 0, true),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 13, 1, true),
            FdExpectation::Exact(1)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 14, 0, false),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 14, 1, false),
            FdExpectation::Exact(0)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 14, 2, false),
            FdExpectation::Exact(1)
        );
        assert_eq!(
            ClientSession::resolve_expected_fds(&reg, 14, 0, true),
            FdExpectation::Exact(0)
        );
    }

    #[test]
    fn test_dmabuf_surface_feedback_and_nul_validation() {
        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();
        session.register_interface(50, WaylandInterface::LinuxDmabuf);

        // zwp_linux_dmabuf_v1::get_surface_feedback (opcode 3, new_id = 51, surface = 10)
        let mut req = Vec::new();
        req.extend_from_slice(&50u32.to_ne_bytes());
        req.extend_from_slice(&3u16.to_ne_bytes());
        req.extend_from_slice(&16u16.to_ne_bytes());
        req.extend_from_slice(&51u32.to_ne_bytes());
        req.extend_from_slice(&10u32.to_ne_bytes());
        session.client_in_buf.extend_from_slice(&req);
        assert!(session.step_client_in().is_ok());
        assert_eq!(
            session.object_interfaces.get(51),
            Some(WaylandInterface::LinuxDmabufFeedback)
        );

        // Missing trailing NUL in wl_registry.global and wl_registry.bind must be rejected
        let mut bad_global = vec![0u8; 20];
        bad_global[12..16].copy_from_slice(&4u32.to_ne_bytes());
        bad_global[16..20].copy_from_slice(b"abcd"); // no NUL
        assert_eq!(extract_registry_global_interface(&bad_global), None);

        let mut bad_bind = vec![0u8; 28];
        bad_bind[12..16].copy_from_slice(&4u32.to_ne_bytes());
        bad_bind[16..20].copy_from_slice(b"abcd"); // no NUL
        assert_eq!(parse_registry_bind_payload(&bad_bind), None);
    }

    #[test]
    fn test_unknown_object_id_2_not_treated_as_registry() {
        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();
        session.suppressed_global_names.push(42);

        // Object 2 is NOT registered as wl_registry; event opcode 1 carrying u32(42) must pass through.
        let mut evt = Vec::new();
        evt.extend_from_slice(&2u32.to_ne_bytes());
        evt.extend_from_slice(&1u16.to_ne_bytes());
        evt.extend_from_slice(&12u16.to_ne_bytes());
        evt.extend_from_slice(&42u32.to_ne_bytes());
        session.server_in_buf.extend_from_slice(&evt);
        assert!(session.step_server_in().is_ok());
        assert_eq!(session.client_out_queue.len(), 1);
    }

    #[test]
    fn test_bijective_fd_queue_fifo_and_generation() {
        let mut q = BijectiveFdQueue::<4>::new();
        assert_eq!(q.len(), 0);
        assert!(q.is_empty());

        let gen1 = q.push(101).unwrap();
        let gen2 = q.push(102).unwrap();
        assert_eq!(gen1, 1);
        assert_eq!(gen2, 2);
        assert_eq!(q.len(), 2);

        let peeked = q.peek().unwrap();
        assert_eq!(peeked.fd, 101);
        assert_eq!(peeked.generation, 1);

        assert_eq!(q.pop(), Some(101));
        assert_eq!(q.pop(), Some(102));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn test_bijective_fd_queue_overflow_defense_closes_excess_fds() {
        let mut q = BijectiveFdQueue::<2>::new();
        let mut pipe1 = [-1; 2];
        let mut pipe2 = [-1; 2];
        let mut pipe3 = [-1; 2];

        unsafe {
            libc::pipe(pipe1.as_mut_ptr());
            libc::pipe(pipe2.as_mut_ptr());
            libc::pipe(pipe3.as_mut_ptr());
        }

        // Slot 1 and 2 succeed
        assert!(q.push(pipe1[0]).is_ok());
        assert!(q.push(pipe2[0]).is_ok());
        assert_eq!(q.len(), 2);
        assert!(q.is_full());

        // Slot 3 overflows: MUST close pipe3[0] immediately to avoid descriptor leak!
        let err = q.push(pipe3[0]);
        assert!(matches!(
            err,
            Err(ProtocolError::FdOverflow { count: 3, max: 2 })
        ));

        // Verifying pipe3[0] was immediately closed by the overflow defense
        let res = unsafe { libc::close(pipe3[0]) };
        assert_eq!(res, -1, "Excess descriptor must be closed on overflow");
        assert_eq!(nix::errno::Errno::last(), Errno::EBADF);

        // Clean up remaining test write ends
        unsafe {
            libc::close(pipe1[1]);
            libc::close(pipe2[1]);
            libc::close(pipe3[1]);
        }
    }

    #[test]
    fn test_bijective_fd_queue_drop_cleans_up_all_pending_fds() {
        let mut pipe = [-1; 2];
        unsafe {
            libc::pipe(pipe.as_mut_ptr());
        }

        {
            let mut q = BijectiveFdQueue::<8>::new();
            q.push(pipe[0]).unwrap();
            assert_eq!(q.len(), 1);
            // Dropping q must close pipe[0]
        }

        // pipe[0] should now be closed
        let res = unsafe { libc::close(pipe[0]) };
        assert_eq!(res, -1);
        assert_eq!(nix::errno::Errno::last(), Errno::EBADF);

        unsafe {
            libc::close(pipe[1]);
        }
    }

    #[test]
    fn test_static_object_registry_knuth_hashing_and_rehash() {
        let mut reg = StaticObjectRegistry::<64>::new();
        assert_eq!(reg.len(), 0);
        assert!(reg.is_empty());

        // Insert elements
        assert!(reg.insert(1, WaylandInterface::Display));
        assert!(reg.insert(2, WaylandInterface::Registry));
        assert!(reg.insert(10, WaylandInterface::Compositor));
        assert!(reg.insert(74, WaylandInterface::Surface)); // 74 % 64 = 10, collision test with 10

        assert_eq!(reg.len(), 4);
        assert_eq!(reg.get(1), Some(WaylandInterface::Display));
        assert_eq!(reg.get(2), Some(WaylandInterface::Registry));
        assert_eq!(reg.get(10), Some(WaylandInterface::Compositor));
        assert_eq!(reg.get(74), Some(WaylandInterface::Surface));
        assert_eq!(reg.get(999), None);

        // Update existing key
        assert!(reg.insert(10, WaylandInterface::Seat));
        assert_eq!(reg.len(), 4);
        assert_eq!(reg.get(10), Some(WaylandInterface::Seat));

        // Remove element and verify linear probe cluster integrity
        assert_eq!(reg.remove(10), Some(WaylandInterface::Seat));
        assert_eq!(reg.len(), 3);
        assert_eq!(reg.get(10), None);
        assert_eq!(reg.get(74), Some(WaylandInterface::Surface)); // Still reachable after backward shift!

        // Clear
        reg.clear();
        assert_eq!(reg.len(), 0);
        assert!(reg.is_empty());
    }

    #[test]
    fn test_static_array_set_basic() {
        let mut set = StaticArraySet::<u32, 4>::new();
        assert_eq!(set.len(), 0);
        assert!(set.is_empty());

        assert!(set.push(10));
        assert!(set.push(20));
        assert!(!set.push(10)); // Duplicate rejected
        assert_eq!(set.len(), 2);
        assert!(set.contains(&10));
        assert!(set.contains(&20));
        assert!(!set.contains(&30));

        assert!(set.remove(&10));
        assert_eq!(set.len(), 1);
        assert!(!set.contains(&10));
        assert!(set.contains(&20));
    }

    #[test]
    fn test_adversarial_bind_censorship_and_swallow() {
        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();
        // Register wl_registry @ 2 explicitly (mirrors wl_display.get_registry).
        session.registry_ids.push(2);
        session
            .object_interfaces
            .insert(2, WaylandInterface::Registry);

        // Adversary sends wl_registry.bind targeting zwlr_screencopy_manager_v1 with new_id = 100
        let iface = "zwlr_screencopy_manager_v1\0";
        let str_len = iface.len() as u32;
        let pad = (4 - (str_len % 4)) % 4;
        let total_size = (8 + 4 + 4 + str_len + pad + 8) as u16;

        let mut bind_req = Vec::new();
        bind_req.extend_from_slice(&2u32.to_ne_bytes()); // object_id = 2 (wl_registry)
        bind_req.extend_from_slice(&0u16.to_ne_bytes()); // opcode = 0 (bind)
        bind_req.extend_from_slice(&total_size.to_ne_bytes()); // size
        bind_req.extend_from_slice(&99u32.to_ne_bytes()); // global name = 99
        bind_req.extend_from_slice(&str_len.to_ne_bytes()); // interface string length
        bind_req.extend_from_slice(iface.as_bytes()); // interface name
        bind_req.resize(bind_req.len() + pad as usize, 0); // padding
        bind_req.extend_from_slice(&1u32.to_ne_bytes()); // version = 1
        bind_req.extend_from_slice(&100u32.to_ne_bytes()); // new_id = 100

        session.client_in_buf.extend_from_slice(&bind_req);
        let res = session.step_client_in();
        assert!(res.is_ok());

        // 1. Bind frame MUST BE DROPPED: Never forwarded to compositor
        assert_eq!(
            session.server_out_queue.len(),
            0,
            "Blacklisted bind must not be forwarded"
        );

        // 2. new_id 100 MUST be registered as Censored
        assert_eq!(
            session.object_interfaces.get(100),
            Some(WaylandInterface::Censored)
        );

        // 3. Subsequent adversary requests targeting object 100 MUST BE SWALLOWED
        let mut sub_req = Vec::new();
        sub_req.extend_from_slice(&100u32.to_ne_bytes()); // object_id = 100
        sub_req.extend_from_slice(&0u16.to_ne_bytes()); // opcode = 0 (e.g. capture_output)
        sub_req.extend_from_slice(&8u16.to_ne_bytes()); // size = 8
        session.client_in_buf.extend_from_slice(&sub_req);

        let res2 = session.step_client_in();
        assert!(res2.is_ok());
        assert_eq!(
            session.server_out_queue.len(),
            0,
            "Requests to censored objects must be swallowed"
        );
    }

    #[test]
    fn test_adversarial_bind_to_suppressed_global_name_is_blocked() {
        let (c1, _c2) = UnixStream::pair().unwrap();
        let (s1, _s2) = UnixStream::pair().unwrap();
        let mut session = ClientSession::new(c1, s1).unwrap();
        // Register wl_registry @ 2 explicitly (mirrors wl_display.get_registry).
        session.registry_ids.push(2);
        session
            .object_interfaces
            .insert(2, WaylandInterface::Registry);

        // 1. Server announces restricted global name 55 (wlr_screencopy_unstable_v1)
        let iface = "wlr_screencopy_unstable_v1\0";
        let str_len = iface.len() as u32;
        let pad = (4 - (str_len % 4)) % 4;
        let total_size = (8 + 4 + 4 + str_len + pad + 4) as u16;

        let mut event = Vec::new();
        event.extend_from_slice(&2u32.to_ne_bytes()); // wl_registry @ 2
        event.extend_from_slice(&0u16.to_ne_bytes()); // opcode 0: global
        event.extend_from_slice(&total_size.to_ne_bytes());
        event.extend_from_slice(&55u32.to_ne_bytes()); // name: 55
        event.extend_from_slice(&str_len.to_ne_bytes());
        event.extend_from_slice(iface.as_bytes());
        event.resize(event.len() + pad as usize, 0);
        event.extend_from_slice(&1u32.to_ne_bytes()); // version

        session.server_in_buf.extend_from_slice(&event);
        let _ = session.step_server_in();

        assert!(session.suppressed_global_names.contains(&55));
        assert_eq!(session.client_out_queue.len(), 0);

        // 2. Client attempts to bind global 55 using a spoofed interface name
        let spoofed_iface = "custom_benign_protocol\0";
        let s_len = spoofed_iface.len() as u32;
        let s_pad = (4 - (s_len % 4)) % 4;
        let s_total = (8 + 4 + 4 + s_len + s_pad + 8) as u16;

        let mut bind_req = Vec::new();
        bind_req.extend_from_slice(&2u32.to_ne_bytes()); // wl_registry @ 2
        bind_req.extend_from_slice(&0u16.to_ne_bytes()); // opcode 0: bind
        bind_req.extend_from_slice(&s_total.to_ne_bytes());
        bind_req.extend_from_slice(&55u32.to_ne_bytes()); // suppressed name 55!
        bind_req.extend_from_slice(&s_len.to_ne_bytes());
        bind_req.extend_from_slice(spoofed_iface.as_bytes());
        bind_req.resize(bind_req.len() + s_pad as usize, 0);
        bind_req.extend_from_slice(&1u32.to_ne_bytes());
        bind_req.extend_from_slice(&200u32.to_ne_bytes()); // new_id = 200

        session.client_in_buf.extend_from_slice(&bind_req);
        let _ = session.step_client_in();

        // Must be dropped and registered as Censored because name 55 is suppressed!
        assert_eq!(session.server_out_queue.len(), 0);
        assert_eq!(
            session.object_interfaces.get(200),
            Some(WaylandInterface::Censored)
        );
    }
}
