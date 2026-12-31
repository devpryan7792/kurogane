//! Wayland Binary Wire-Protocol Parser & Demuxer
//! Implements zero-allocation 8-byte framing, streaming chunk reassembly,
//! and registry global capability inspection according to Wayland wire specification.

use crate::{BufferSealPolicy, KuroganeError};

/// The standard 8-byte header present at the start of every Wayland wire message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaylandHeader {
    /// Object ID receiving the request or emitting the event.
    pub object_id: u32,
    /// Opcode identifying the method/event on the interface.
    pub opcode: u16,
    /// Total length of the message in bytes (header + payload). Minimum 8.
    pub size: u16,
}

impl WaylandHeader {
    pub const SIZE: usize = 8;

    /// Attempts to parse an 8-byte header from the beginning of a slice.
    #[inline]
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::SIZE {
            return None;
        }

        let object_id = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let opcode = u16::from_ne_bytes([buf[4], buf[5]]);
        let size = u16::from_ne_bytes([buf[6], buf[7]]);

        if (size as usize) < Self::SIZE {
            return None;
        }

        Some(Self {
            object_id,
            opcode,
            size,
        })
    }

    /// Serializes header into an 8-byte buffer.
    #[inline]
    pub fn serialize(&self, buf: &mut [u8; Self::SIZE]) {
        buf[0..4].copy_from_slice(&self.object_id.to_ne_bytes());
        buf[4..6].copy_from_slice(&self.opcode.to_ne_bytes());
        buf[6..8].copy_from_slice(&self.size.to_ne_bytes());
    }
}

/// A parsed Wayland wire message referencing the underlying buffer slice (zero-copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandMessage<'a> {
    pub header: WaylandHeader,
    pub payload: &'a [u8],
}

/// A fixed-capacity, zero-allocation container for SCM_RIGHTS file descriptors.
/// In the Wayland wire protocol, clients transmit shared memory fds and dmabufs
/// via Unix domain socket control messages (SCM_RIGHTS).
#[derive(Debug, PartialEq, Eq)]
pub struct AncillaryFdBuffer<const MAX_FDS: usize = 32> {
    fds: [std::os::unix::io::RawFd; MAX_FDS],
    len: usize,
}

impl<const MAX_FDS: usize> Default for AncillaryFdBuffer<MAX_FDS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const MAX_FDS: usize> AncillaryFdBuffer<MAX_FDS> {
    pub const fn new() -> Self {
        Self {
            fds: [-1; MAX_FDS],
            len: 0,
        }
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
    pub fn as_slice(&self) -> &[std::os::unix::io::RawFd] {
        &self.fds[..self.len]
    }

    #[inline]
    pub fn push(&mut self, fd: std::os::unix::io::RawFd) -> Result<(), KuroganeError> {
        if self.len >= MAX_FDS {
            return Err(KuroganeError::WaylandProxyError(
                "Ancillary FD buffer overflow: maximum 32 file descriptors",
            ));
        }
        self.fds[self.len] = fd;
        self.len += 1;
        Ok(())
    }

    #[inline]
    pub fn extend_from_slice(
        &mut self,
        slice: &[std::os::unix::io::RawFd],
    ) -> Result<(), KuroganeError> {
        if self.len + slice.len() > MAX_FDS {
            return Err(KuroganeError::WaylandProxyError(
                "Ancillary FD buffer overflow on extend",
            ));
        }
        self.fds[self.len..self.len + slice.len()].copy_from_slice(slice);
        self.len += slice.len();
        Ok(())
    }

    #[inline]
    pub fn clear(&mut self) {
        for i in 0..self.len {
            let fd = self.fds[i];
            if fd >= 0 {
                unsafe {
                    libc::close(fd);
                }
            }
            self.fds[i] = -1;
        }
        self.len = 0;
    }
}

impl<const MAX_FDS: usize> Drop for AncillaryFdBuffer<MAX_FDS> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Blacklisted capability interfaces that the Switchboard Proxy excises from the registry.
pub const BLACKLISTED_INTERFACES: &[&str] = &[
    "zwlr_screencopy_v1",
    "zwlr_screencopy_manager_v1",
    "wlr_screencopy_v1",
    "wlr_screencopy_manager_v1",
    "zwp_virtual_keyboard_v1",
    "zwp_virtual_keyboard_manager_v1",
    "ext_data_control_v1",
    "ext_data_control_manager_v1",
    "zwlr_export_dmabuf_unstable_v1",
    "zwlr_export_dmabuf_manager_v1",
    "wlr_export_dmabuf_unstable_v1",
    "wlr_export_dmabuf_manager_v1",
    "zwlr_foreign_toplevel_manager_v1",
    "zwlr_foreign_toplevel_handle_v1",
    "ext_image_copy_capture_manager_v1",
    "zwlr_virtual_pointer_manager_v1",
    "zwlr_input_inhibit_manager_v1",
    "ext_session_lock_manager_v1",
];

/// Checks if an advertised interface name is in the security blacklist.
pub fn is_blacklisted_interface(interface: &str) -> bool {
    BLACKLISTED_INTERFACES.contains(&interface)
}

/// Extracts a 32-bit aligned string argument from a Wayland payload.
/// Format: [u32 length including \0][bytes][padding to 4-byte boundary].
pub fn parse_wayland_string(payload: &[u8], offset: usize) -> Option<(&str, usize)> {
    let header_end = offset.checked_add(4)?;
    if payload.len() < header_end {
        return None;
    }

    let len = u32::from_ne_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ]) as usize;

    if len == 0 {
        return Some(("", offset + 4));
    }

    let str_start = offset.checked_add(4)?;
    let str_end = str_start.checked_add(len)?;

    if payload.len() < str_end {
        return None;
    }

    // Wayland wire spec requires a terminating NUL byte.
    if payload[str_end - 1] != 0 {
        return None;
    }

    // String includes terminating null byte, exclude it for Rust &str
    let raw_bytes = &payload[str_start..str_end - 1];
    let s = std::str::from_utf8(raw_bytes).ok()?;

    // Align consumed length to 32-bit (4-byte) boundary
    let padded_len = len.checked_add(3)? & !3;
    let next_offset = str_start.checked_add(padded_len)?;

    Some((s, next_offset))
}

/// A parsed wl_registry::global event payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryGlobal<'a> {
    pub name: u32,
    pub interface: &'a str,
    pub version: u32,
}

impl<'a> RegistryGlobal<'a> {
    /// Attempts to parse a wl_registry::global event payload.
    /// Event argument signature: u (name), s (interface), u (version)
    pub fn parse(payload: &'a [u8]) -> Option<Self> {
        if payload.len() < 4 {
            return None;
        }

        let name = u32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let (interface, next_offset) = parse_wayland_string(payload, 4)?;

        if payload.len() < next_offset + 4 {
            return None;
        }

        let version = u32::from_ne_bytes([
            payload[next_offset],
            payload[next_offset + 1],
            payload[next_offset + 2],
            payload[next_offset + 3],
        ]);

        Some(Self {
            name,
            interface,
            version,
        })
    }

    /// Serializes a wl_registry::global message into a buffer, returning total bytes written.
    pub fn serialize_message(
        object_id: u32,
        name: u32,
        interface: &str,
        version: u32,
        out: &mut [u8],
    ) -> Result<usize, KuroganeError> {
        let str_bytes = interface.as_bytes();
        let str_len = str_bytes.len() + 1; // including \0
        let padded_len = (str_len + 3) & !3;
        let payload_size = 4 + 4 + padded_len + 4; // name (4) + strlen (4) + str + version (4)
        let total_size = WaylandHeader::SIZE + payload_size;

        if out.len() < total_size {
            return Err(KuroganeError::WaylandProxyError(
                "Buffer too small for global message",
            ));
        }

        if total_size > u16::MAX as usize {
            return Err(KuroganeError::WaylandProxyError(
                "Global message exceeds Wayland u16 frame length limit",
            ));
        }

        // Header: opcode 0 for wl_registry::global
        let header = WaylandHeader {
            object_id,
            opcode: 0,
            size: total_size as u16,
        };
        let mut hdr_buf = [0u8; 8];
        header.serialize(&mut hdr_buf);
        out[0..8].copy_from_slice(&hdr_buf);

        // Name
        out[8..12].copy_from_slice(&name.to_ne_bytes());

        // String length
        out[12..16].copy_from_slice(&(str_len as u32).to_ne_bytes());

        // String bytes
        out[16..16 + str_bytes.len()].copy_from_slice(str_bytes);
        out[16 + str_bytes.len()] = 0; // null terminator

        // Zero out padding
        out[16 + str_len..16 + padded_len].fill(0);

        // Version
        let ver_offset = 16 + padded_len;
        out[ver_offset..ver_offset + 4].copy_from_slice(&version.to_ne_bytes());

        Ok(total_size)
    }
}

pub const MAX_LINEAR_SCRATCH: usize = 4096;

/// Error returned by `WireStreamBuffer::try_next_message` on fatal framing violations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDecodeError {
    InvalidHeader,
    FrameTooLarge { size: usize, capacity: usize },
}

/// Production-grade circular ring buffer for zero-copy streaming reassembly.
/// Handles arbitrary Unix stream chunk fragmentation without O(N^2) memory copying.
/// Contiguous frames and wrapped frames <= 4096 B payload execute zero-allocation;
/// larger wrapped frames up to `CAPACITY` (including `MAX_WAYLAND_FRAME_BYTES = 65_535`)
/// materialize via `overflow_scratch` instead of deadlocking.
pub struct WireStreamBuffer<const CAPACITY: usize = 8192> {
    buf: [u8; CAPACITY],
    read_idx: usize,
    write_idx: usize,
    linear_scratch: [u8; MAX_LINEAR_SCRATCH],
    overflow_scratch: Vec<u8>,
}

pub type CircularStreamBuffer<const CAPACITY: usize = 8192> = WireStreamBuffer<CAPACITY>;

impl<const CAPACITY: usize> Default for WireStreamBuffer<CAPACITY> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAPACITY: usize> WireStreamBuffer<CAPACITY> {
    pub fn new() -> Self {
        Self {
            buf: [0u8; CAPACITY],
            read_idx: 0,
            write_idx: 0,
            linear_scratch: [0u8; MAX_LINEAR_SCRATCH],
            overflow_scratch: Vec::new(),
        }
    }

    /// Amount of buffered, unconsumed bytes currently stored.
    #[inline]
    pub fn available(&self) -> usize {
        self.write_idx - self.read_idx
    }

    /// Available unallocated capacity in the ring buffer.
    #[inline]
    pub fn free_space(&self) -> usize {
        CAPACITY.saturating_sub(self.available())
    }

    /// Available contiguous space in buffer to append newly received bytes from socket.
    pub fn writable_slice_mut(&mut self) -> &mut [u8] {
        let avail = self.available();
        if avail == 0 {
            self.read_idx = 0;
            self.write_idx = 0;
            return &mut self.buf[..CAPACITY];
        }
        if avail >= CAPACITY {
            return &mut [];
        }

        let w_pos = self.write_idx % CAPACITY;
        let r_pos = self.read_idx % CAPACITY;

        if w_pos >= r_pos {
            &mut self.buf[w_pos..CAPACITY]
        } else {
            &mut self.buf[w_pos..r_pos]
        }
    }

    /// Returns up to two contiguous writable slices for vectorized socket reads (e.g. readv / recvmsg).
    pub fn writable_slices_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        let avail = self.available();
        if avail == 0 {
            self.read_idx = 0;
            self.write_idx = 0;
            return (&mut self.buf[..CAPACITY], &mut []);
        }
        if avail >= CAPACITY {
            return (&mut [], &mut []);
        }

        let free = CAPACITY - avail;
        let w_pos = self.write_idx % CAPACITY;
        let r_pos = self.read_idx % CAPACITY;

        if w_pos >= r_pos {
            let first_len = (CAPACITY - w_pos).min(free);
            let second_len = free - first_len;
            let (tail, head) = self.buf.split_at_mut(w_pos);
            let first = &mut head[..first_len];
            let second = &mut tail[..second_len.min(r_pos)];
            (first, second)
        } else {
            let len = (r_pos - w_pos).min(free);
            (&mut self.buf[w_pos..w_pos + len], &mut [])
        }
    }

    /// Advance write pointer by bytes written from socket `recv`, bounded by free space.
    #[inline]
    pub fn commit_write(&mut self, bytes_written: usize) {
        let clamped = bytes_written.min(self.free_space());
        self.write_idx = self.write_idx.saturating_add(clamped);
    }

    /// Inspects unconsumed buffer; returns next complete message, `None` if incomplete,
    /// or `Err` on fatal framing violation (`size < 8` or `size > CAPACITY`).
    pub fn try_next_message(&mut self) -> Result<Option<WaylandMessage<'_>>, StreamDecodeError> {
        let avail = self.available();
        if avail < WaylandHeader::SIZE {
            return Ok(None);
        }

        let r_pos = self.read_idx % CAPACITY;

        // Parse 8-byte header from ring buffer
        let mut hdr_bytes = [0u8; 8];
        for (i, b) in hdr_bytes.iter_mut().enumerate() {
            *b = self.buf[(self.read_idx + i) % CAPACITY];
        }
        let header = WaylandHeader::parse(&hdr_bytes).ok_or(StreamDecodeError::InvalidHeader)?;
        let msg_size = header.size as usize;

        if msg_size > CAPACITY {
            return Err(StreamDecodeError::FrameTooLarge {
                size: msg_size,
                capacity: CAPACITY,
            });
        }

        if avail < msg_size {
            return Ok(None); // Message is fragmented; awaiting more bytes from socket
        }

        if r_pos + msg_size <= CAPACITY {
            // Contiguous fast-path: zero copies
            self.read_idx += msg_size;
            let payload_start = r_pos + WaylandHeader::SIZE;
            let payload_end = r_pos + msg_size;
            Ok(Some(WaylandMessage {
                header,
                payload: &self.buf[payload_start..payload_end],
            }))
        } else {
            let payload_len = msg_size - WaylandHeader::SIZE;
            self.read_idx += msg_size;
            if payload_len <= MAX_LINEAR_SCRATCH {
                for (i, dst) in self.linear_scratch[..payload_len].iter_mut().enumerate() {
                    *dst = self.buf[(r_pos + WaylandHeader::SIZE + i) % CAPACITY];
                }
                Ok(Some(WaylandMessage {
                    header,
                    payload: &self.linear_scratch[..payload_len],
                }))
            } else {
                self.overflow_scratch.resize(payload_len, 0);
                for (i, dst) in self.overflow_scratch[..payload_len].iter_mut().enumerate() {
                    *dst = self.buf[(r_pos + WaylandHeader::SIZE + i) % CAPACITY];
                }
                Ok(Some(WaylandMessage {
                    header,
                    payload: &self.overflow_scratch[..payload_len],
                }))
            }
        }
    }

    /// Inspects unconsumed buffer; returns next complete message if fully received.
    /// Prefer `try_next_message()` on untrusted streams so oversized/invalid headers are reported.
    pub fn next_message(&mut self) -> Option<WaylandMessage<'_>> {
        self.try_next_message().ok().flatten()
    }

    /// Drains available buffered bytes as a contiguous raw slice.
    pub fn next_raw_slice(&mut self) -> &[u8] {
        let avail = self.available();
        if avail == 0 {
            self.read_idx = 0;
            self.write_idx = 0;
            return &[];
        }
        let r_pos = self.read_idx % CAPACITY;
        let contiguous = (CAPACITY - r_pos).min(avail);
        self.read_idx += contiguous;
        if self.read_idx == self.write_idx {
            self.read_idx = 0;
            self.write_idx = 0;
        }
        &self.buf[r_pos..r_pos + contiguous]
    }
}

/// Represents the classification of an incoming SCM_RIGHTS file descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdType {
    /// Linux memfd or shm backing buffer
    SharedMemory,
    /// Direct Rendering Manager DMA buffer (prime)
    DmaBuf,
    /// Unix pipe or standard socket
    PipeOrSocket,
    /// Unknown or regular file descriptor
    Other,
}

/// Inspection outcome for an individual file descriptor passing through SCM_RIGHTS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdSecurityReport {
    pub fd: std::os::unix::io::RawFd,
    pub fd_type: FdType,
    pub seals: i32,
    pub is_sealed: bool,
}

/// Inspects an incoming file descriptor and enforces required buffer seals according to policy.
pub fn inspect_and_enforce_fd(
    fd: std::os::unix::io::RawFd,
    policy: BufferSealPolicy,
) -> Result<FdSecurityReport, KuroganeError> {
    // Query seals via fcntl(fd, F_GET_SEALS)
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    if seals >= 0 {
        let required = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
        let has_required_seals = (seals & required) == required;

        if !has_required_seals {
            match policy {
                BufferSealPolicy::RejectUnsealed => {
                    return Err(KuroganeError::MemfdSealError(
                        "Rejected unsealed memfd: missing F_SEAL_SHRINK | F_SEAL_GROW",
                    ));
                }
                BufferSealPolicy::AutoApplySeals => {
                    let ret = unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, required) };
                    if ret < 0 {
                        return Err(KuroganeError::MemfdSealError(
                            "Failed to apply required memory seals to memfd",
                        ));
                    }
                    return Ok(FdSecurityReport {
                        fd,
                        fd_type: FdType::SharedMemory,
                        seals: seals | required,
                        is_sealed: true,
                    });
                }
                BufferSealPolicy::Disabled => {}
            }
        }

        Ok(FdSecurityReport {
            fd,
            fd_type: FdType::SharedMemory,
            seals,
            is_sealed: has_required_seals,
        })
    } else {
        // Not a sealable memfd: inspect file type via fstat so persistent regular
        // files (ext4/btrfs -> compositor SIGBUS) and FIFOs cannot bypass seal checks.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            if policy != BufferSealPolicy::Disabled {
                return Err(KuroganeError::MemfdSealError(
                    "Failed to fstat non-memfd file descriptor",
                ));
            }
        } else {
            let mode = st.st_mode & libc::S_IFMT;
            let disallowed = matches!(
                mode,
                libc::S_IFREG | libc::S_IFIFO | libc::S_IFBLK | libc::S_IFDIR
            );
            if disallowed && policy != BufferSealPolicy::Disabled {
                return Err(KuroganeError::MemfdSealError(
                    "Rejected non-memfd regular file, FIFO, directory, or block device under seal policy",
                ));
            }
        }
        Ok(FdSecurityReport {
            fd,
            fd_type: FdType::Other,
            seals: 0,
            is_sealed: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header_serialization_and_parsing() {
        let original = WaylandHeader {
            object_id: 42,
            opcode: 3,
            size: 24,
        };

        let mut buf = [0u8; 8];
        original.serialize(&mut buf);

        let parsed = WaylandHeader::parse(&buf).expect("parse header");
        assert_eq!(original, parsed);
    }

    #[test]
    fn test_invalid_header_rejection() {
        // Buffer < 8 bytes
        assert_eq!(WaylandHeader::parse(&[1, 2, 3]), None);

        // Size < 8 bytes (violates Wayland wire invariants)
        let invalid_size = WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 4,
        };
        let mut buf = [0u8; 8];
        invalid_size.serialize(&mut buf);
        assert_eq!(WaylandHeader::parse(&buf), None);
    }

    #[test]
    fn test_registry_global_serialization_and_parsing() {
        let mut out = [0u8; 64];
        let bytes_written = RegistryGlobal::serialize_message(
            2,               // registry object ID
            1,               // global name
            "wl_compositor", // interface
            4,               // version
            &mut out,
        )
        .expect("serialize global");

        let header = WaylandHeader::parse(&out[..bytes_written]).expect("parse header");
        assert_eq!(header.object_id, 2);
        assert_eq!(header.opcode, 0); // wl_registry::global is opcode 0
        assert_eq!(header.size as usize, bytes_written);

        let global = RegistryGlobal::parse(&out[8..bytes_written]).expect("parse global payload");
        assert_eq!(global.name, 1);
        assert_eq!(global.interface, "wl_compositor");
        assert_eq!(global.version, 4);
    }

    #[test]
    fn test_blacklisted_interface_detection() {
        assert!(is_blacklisted_interface("wlr_screencopy_v1"));
        assert!(is_blacklisted_interface("zwp_virtual_keyboard_v1"));
        assert!(is_blacklisted_interface("ext_data_control_v1"));
        assert!(!is_blacklisted_interface("wl_compositor"));
        assert!(!is_blacklisted_interface("wl_shm"));
        assert!(!is_blacklisted_interface("wl_seat"));
    }

    #[test]
    fn test_wire_stream_buffer_fragmentation_handling() {
        let mut stream_buf = WireStreamBuffer::<1024>::new();

        // Prepare a message
        let mut full_msg = [0u8; 40];
        let len = RegistryGlobal::serialize_message(2, 5, "wl_shm", 1, &mut full_msg).unwrap();

        // Feed chunk 1: only first 10 bytes (header + partial payload)
        let space = stream_buf.writable_slice_mut();
        space[..10].copy_from_slice(&full_msg[..10]);
        stream_buf.commit_write(10);

        // Next message should return None because message is incomplete
        assert!(stream_buf.next_message().is_none());

        // Feed chunk 2: remaining bytes
        let space = stream_buf.writable_slice_mut();
        space[..len - 10].copy_from_slice(&full_msg[10..len]);
        stream_buf.commit_write(len - 10);

        // Now next_message should successfully yield the complete message!
        let msg = stream_buf
            .next_message()
            .expect("reassembled complete message");
        assert_eq!(msg.header.object_id, 2);
        assert_eq!(msg.header.size as usize, len);

        let global = RegistryGlobal::parse(msg.payload).expect("parse payload");
        assert_eq!(global.interface, "wl_shm");
        assert_eq!(global.name, 5);

        // Stream buffer should now be empty
        assert_eq!(stream_buf.available(), 0);
    }

    #[test]
    fn test_ancillary_fd_buffer_push_and_overflow() {
        let mut pipes = [[0i32; 2]; 4];
        for p in &mut pipes {
            assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        }
        let mut buf = AncillaryFdBuffer::<4>::new();
        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);

        buf.push(pipes[0][0]).unwrap();
        buf.push(pipes[1][0]).unwrap();
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.as_slice(), &[pipes[0][0], pipes[1][0]]);

        buf.extend_from_slice(&[pipes[2][0], pipes[3][0]]).unwrap();
        assert_eq!(buf.len(), 4);

        // Push past capacity must fail gracefully
        assert!(buf.push(-1).is_err());

        // clear() must actually close all queued FDs
        buf.clear();
        assert!(buf.is_empty());
        assert_eq!(buf.len(), 0);
        for p in &pipes {
            assert_eq!(unsafe { libc::close(p[0]) }, -1);
            assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EBADF);
            unsafe { libc::close(p[1]) };
        }
    }

    #[test]
    fn test_wire_stream_buffer_wrapped_large_frame_and_oversized_err() {
        let mut stream = WireStreamBuffer::<8192>::new();
        // Push read/write offset near the end of the 8192-byte ring so the 5000-byte frame wraps.
        let s = stream.writable_slice_mut();
        s[..7000].fill(0);
        stream.commit_write(7000);
        assert_eq!(stream.next_raw_slice().len(), 7000);

        let frame_size = 5000u16;
        let mut frame = vec![0x5Au8; frame_size as usize];
        let hdr = WaylandHeader {
            object_id: 7,
            opcode: 2,
            size: frame_size,
        };
        let mut hb = [0u8; 8];
        hdr.serialize(&mut hb);
        frame[..8].copy_from_slice(&hb);

        let (p1, p2) = stream.writable_slices_mut();
        let n1 = p1.len().min(frame.len());
        p1[..n1].copy_from_slice(&frame[..n1]);
        let n2 = frame.len() - n1;
        p2[..n2].copy_from_slice(&frame[n1..]);
        stream.commit_write(frame.len());

        let msg = stream
            .try_next_message()
            .expect("wrapped >4096B frame must not error")
            .expect("wrapped >4096B frame must decode");
        assert_eq!(msg.header, hdr);
        assert_eq!(msg.payload.len(), (frame_size as usize) - 8);
        assert!(msg.payload.iter().all(|&b| b == 0x5A));

        // Message exceeding ring capacity must return Err instead of deadlocking forever
        let mut small = WireStreamBuffer::<64>::new();
        let mut big_hdr = [0u8; 8];
        WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 128,
        }
        .serialize(&mut big_hdr);
        small.writable_slice_mut()[..8].copy_from_slice(&big_hdr);
        small.commit_write(8);
        assert_eq!(
            small.try_next_message(),
            Err(StreamDecodeError::FrameTooLarge {
                size: 128,
                capacity: 64
            })
        );
    }

    #[test]
    fn test_inspect_and_enforce_fd_with_memfd() {
        use std::ffi::CString;

        let name = CString::new("test_shm").unwrap();
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_ALLOW_SEALING) };
        if fd >= 0 {
            // Initially, memfd has no seals
            let report_unsealed = inspect_and_enforce_fd(fd, BufferSealPolicy::Disabled).unwrap();
            assert_eq!(report_unsealed.fd_type, FdType::SharedMemory);
            assert!(!report_unsealed.is_sealed);

            // Reject policy must reject
            let reject_err = inspect_and_enforce_fd(fd, BufferSealPolicy::RejectUnsealed);
            assert!(reject_err.is_err());

            // Auto-apply policy must apply seals and succeed
            let report_sealed =
                inspect_and_enforce_fd(fd, BufferSealPolicy::AutoApplySeals).unwrap();
            assert_eq!(report_sealed.fd_type, FdType::SharedMemory);
            assert!(report_sealed.is_sealed);
            let required = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
            assert_eq!(report_sealed.seals & required, required);

            // Now reject policy must succeed because seals are active!
            let report_now_ok =
                inspect_and_enforce_fd(fd, BufferSealPolicy::RejectUnsealed).unwrap();
            assert!(report_now_ok.is_sealed);

            unsafe { libc::close(fd) };
        }

        // Verify AutoApplySeals fails closed when F_SEAL_SEAL prevents adding required seals
        let sealed_name = CString::new("test_shm_locked").unwrap();
        let locked_fd =
            unsafe { libc::memfd_create(sealed_name.as_ptr(), libc::MFD_ALLOW_SEALING) };
        if locked_fd >= 0 {
            assert_eq!(
                unsafe { libc::fcntl(locked_fd, libc::F_ADD_SEALS, libc::F_SEAL_SEAL) },
                0
            );
            assert!(inspect_and_enforce_fd(locked_fd, BufferSealPolicy::AutoApplySeals).is_err());
            unsafe { libc::close(locked_fd) };
        }
    }

    #[test]
    fn test_wire_stream_buffer_single_byte_fragmentation_loop() {
        // Test single-byte chunk feeding through a small 64-byte circular buffer
        let mut stream_buf = WireStreamBuffer::<64>::new();

        let mut sample_msg = [0u8; 32];
        let len = RegistryGlobal::serialize_message(3, 7, "wl_seat", 2, &mut sample_msg).unwrap();

        // Feed message 50 times in 1-byte increments to force continuous circular wrap-around
        for iter in 0..50 {
            for b in &sample_msg[..len] {
                let space = stream_buf.writable_slice_mut();
                assert!(!space.is_empty(), "Circular buffer must provide free space");
                space[0] = *b;
                stream_buf.commit_write(1);

                if stream_buf.available() < len {
                    assert!(stream_buf.next_message().is_none());
                }
            }

            let msg = stream_buf
                .next_message()
                .expect("Message must be reassembled");
            assert_eq!(msg.header.object_id, 3);
            assert_eq!(msg.header.size as usize, len);
            let global = RegistryGlobal::parse(msg.payload).expect("Global parsed");
            assert_eq!(global.interface, "wl_seat");
            assert_eq!(global.name, 7);
            assert_eq!(global.version, 2);
            assert_eq!(
                stream_buf.available(),
                0,
                "Buffer empty after iteration {}",
                iter
            );
        }
    }

    #[test]
    fn test_circular_stream_buffer_vectorized_writable_slices() {
        let mut stream_buf = WireStreamBuffer::<64>::new();
        let (s1, s2) = stream_buf.writable_slices_mut();
        assert_eq!(s1.len(), 64);
        assert_eq!(s2.len(), 0);

        // Write 40 bytes
        stream_buf.commit_write(40);
        assert_eq!(stream_buf.available(), 40);

        // Read 40 bytes via next_raw_slice
        let drained = stream_buf.next_raw_slice();
        assert_eq!(drained.len(), 40);
        assert_eq!(stream_buf.available(), 0);

        // Write 50 bytes into the empty buffer (fits entirely since buffer was reset)
        stream_buf.commit_write(50);
        assert_eq!(stream_buf.available(), 50);
        let raw = stream_buf.next_raw_slice();
        assert_eq!(raw.len(), 50);
        assert_eq!(stream_buf.available(), 0);

        // Now write 40 bytes without reading, then check writable_slices_mut
        stream_buf.commit_write(40);
        assert_eq!(stream_buf.available(), 40);
        assert_eq!(stream_buf.free_space(), 24);
        let (s1, s2) = stream_buf.writable_slices_mut();
        assert_eq!(s1.len(), 24);
        assert_eq!(s2.len(), 0);

        // Drain 30 bytes (r_pos=30, w_pos=40) to test split wrap-around writable_slices_mut
        let first = stream_buf.next_raw_slice();
        assert_eq!(first.len(), 40);
        let mut exact = WireStreamBuffer::<64>::new();
        exact.commit_write(40);
        assert_eq!(exact.available(), 40);
        // Feed an 8-byte header + 24-byte payload = 32B frame, consume it -> r_pos = 32, w_pos = 40
        let mut hdr = [0u8; 8];
        WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 32,
        }
        .serialize(&mut hdr);
        let mut wrapped = WireStreamBuffer::<64>::new();
        wrapped.writable_slice_mut()[..8].copy_from_slice(&hdr);
        wrapped.commit_write(40);
        assert_eq!(wrapped.try_next_message().unwrap().unwrap().header.size, 32);
        let (w1, w2) = wrapped.writable_slices_mut();
        assert_eq!(w1.len(), 24);
        assert_eq!(w2.len(), 32);
        wrapped.commit_write(30); // wraps write past 64 -> w_pos = 6, r_pos = 32
        let (w1, w2) = wrapped.writable_slices_mut();
        assert_eq!(w1.len(), 26);
        assert_eq!(w2.len(), 0);

        // Exact-capacity frame at offset 0 (r_pos + msg_size == CAPACITY)
        let mut full = WireStreamBuffer::<64>::new();
        let mut fhdr = [0u8; 8];
        WaylandHeader {
            object_id: 2,
            opcode: 1,
            size: 64,
        }
        .serialize(&mut fhdr);
        full.writable_slice_mut()[..8].copy_from_slice(&fhdr);
        full.commit_write(64);
        let msg = full.try_next_message().unwrap().unwrap();
        assert_eq!(msg.header.size, 64);
        assert_eq!(msg.payload.len(), 56);
    }

    #[test]
    fn test_ancillary_fd_buffer_drop_and_extend_overflow() {
        let mut p = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let mut b = AncillaryFdBuffer::<2>::new();
        b.push(p[0]).unwrap();
        assert!(!b.is_empty());
        // extend past capacity must fail without altering len
        assert!(b.extend_from_slice(&[p[1], p[1]]).is_err());
        assert_eq!(b.len(), 1);
        drop(b);
        assert_eq!(unsafe { libc::close(p[0]) }, -1);
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EBADF);
        unsafe { libc::close(p[1]) };
    }

    #[test]
    fn test_exact_wire_and_registry_boundaries() {
        let mut hdr_buf = [0u8; 8];
        WaylandHeader {
            object_id: 2,
            opcode: 0,
            size: 8,
        }
        .serialize(&mut hdr_buf);
        assert!(WaylandHeader::parse(&hdr_buf).is_some());
        assert!(WaylandHeader::parse(&hdr_buf[..7]).is_none());

        // Exact-fit string: len=4 ("abc\0") -> 4-byte length + 4-byte string = 8 bytes
        let mut sbuf = [0u8; 8];
        sbuf[..4].copy_from_slice(&4u32.to_le_bytes());
        sbuf[4..8].copy_from_slice(b"abc\0");
        assert_eq!(parse_wayland_string(&sbuf, 0), Some(("abc", 8)));
        assert_eq!(parse_wayland_string(&sbuf[..7], 0), None);
        assert_eq!(parse_wayland_string(&sbuf[..3], 0), None);

        // Exact-fit RegistryGlobal serialize & parse
        let mut out = [0u8; 24];
        let n = RegistryGlobal::serialize_message(2, 9, "abc", 3, &mut out).unwrap();
        assert_eq!(n, 24);
        assert!(RegistryGlobal::serialize_message(2, 9, "abc", 3, &mut out[..23]).is_err());
        let parsed = RegistryGlobal::parse(&out[8..n]).unwrap();
        assert_eq!(parsed.name, 9);
        assert_eq!(parsed.interface, "abc");
        assert_eq!(parsed.version, 3);
        assert!(RegistryGlobal::parse(&out[8..n - 1]).is_none());
    }

    #[test]
    fn test_step2_wire_and_fd_security_regressions() {
        // Overflow-safe offset handling
        assert_eq!(parse_wayland_string(b"1234", usize::MAX), None);
        assert_eq!(parse_wayland_string(b"1234", usize::MAX - 2), None);

        // Newly blacklisted capture / virtual-input / lock interfaces
        assert!(is_blacklisted_interface(
            "ext_image_copy_capture_manager_v1"
        ));
        assert!(is_blacklisted_interface("zwlr_virtual_pointer_manager_v1"));
        assert!(is_blacklisted_interface("zwlr_input_inhibit_manager_v1"));
        assert!(is_blacklisted_interface("ext_session_lock_manager_v1"));

        // RegistryGlobal::serialize_message rejects > u16::MAX instead of truncating
        let big_iface = "a".repeat(u16::MAX as usize);
        let mut big_buf = vec![0u8; u16::MAX as usize + 64];
        assert!(RegistryGlobal::serialize_message(2, 1, &big_iface, 1, &mut big_buf).is_err());

        // inspect_and_enforce_fd rejects persistent regular files under RejectUnsealed
        let tmp_path = std::env::temp_dir().join(format!("kurogane_fd_reg_{}", std::process::id()));
        std::fs::write(&tmp_path, b"data").unwrap();
        let file = std::fs::File::open(&tmp_path).unwrap();
        use std::os::unix::io::AsRawFd;
        assert!(
            inspect_and_enforce_fd(file.as_raw_fd(), BufferSealPolicy::RejectUnsealed).is_err()
        );
        assert!(
            inspect_and_enforce_fd(file.as_raw_fd(), BufferSealPolicy::AutoApplySeals).is_err()
        );
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);

        // run_standalone_reactor refuses to unlink an existing regular file
        let victim = std::env::temp_dir().join(format!("kurogane_victim_{}", std::process::id()));
        std::fs::write(&victim, b"preserve").unwrap();
        let res = crate::wayland_proxy::run_standalone_reactor(
            victim.to_str().unwrap(),
            "/tmp/nonexistent_comp.sock",
            BufferSealPolicy::RejectUnsealed,
        );
        assert!(res.is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"preserve");
        let _ = std::fs::remove_file(&victim);
    }
}
