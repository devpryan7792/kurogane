use kurogane_init::wayland_engine::{BijectiveFdQueue, ClientSession, WaylandInterface};
use kurogane_init::BufferSealPolicy;
use nix::errno::Errno;
use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags};
use std::collections::HashMap;
use std::io::IoSlice;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;

fn send_with_fds(sock: &UnixStream, payload: &[u8], fds: &[i32]) {
    let iov = [IoSlice::new(payload)];
    if fds.is_empty() {
        sendmsg::<()>(sock.as_raw_fd(), &iov, &[], MsgFlags::empty(), None).unwrap();
    } else {
        let cmsg = [ControlMessage::ScmRights(fds)];
        sendmsg::<()>(sock.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None).unwrap();
    }
}

fn frame_bytes(obj_id: u32, opcode: u16, extra: &[u8]) -> Vec<u8> {
    let size = (8 + extra.len()) as u16;
    let mut out = Vec::with_capacity(size as usize);
    out.extend_from_slice(&obj_id.to_ne_bytes());
    out.extend_from_slice(&opcode.to_ne_bytes());
    out.extend_from_slice(&size.to_ne_bytes());
    out.extend_from_slice(extra);
    out
}

#[test]
fn prove_wayland_fd_desync_fixed_over_real_scm_rights() {
    let (writer, reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    reader.set_nonblocking(true).unwrap();

    let mut interfaces = HashMap::new();
    interfaces.insert(3, WaylandInterface::Surface);
    interfaces.insert(4, WaylandInterface::Keyboard);
    interfaces.insert(5, WaylandInterface::DataSource);
    interfaces.insert(6, WaylandInterface::LinuxDmabufFeedback);

    // Coalesced server->client batch:
    //   1) wl_surface.enter (obj 3, op 0) -> 0 FDs
    //   2) wl_keyboard.keymap (obj 4, op 0) -> 1 FD (p1)
    //   3) wl_data_source.target (obj 5, op 0) -> 0 FDs
    //   4) wl_data_source.send (obj 5, op 1) -> 1 FD (p2)
    //   5) dmabuf_feedback.done (obj 6, op 0) -> 0 FDs
    //   6) dmabuf_feedback.format_table (obj 6, op 1) -> 1 FD (p3)
    let mut wire = Vec::new();
    wire.extend_from_slice(&frame_bytes(3, 0, &[]));
    wire.extend_from_slice(&frame_bytes(4, 0, &1u32.to_ne_bytes()));
    wire.extend_from_slice(&frame_bytes(5, 0, &[]));
    wire.extend_from_slice(&frame_bytes(5, 1, &[]));
    wire.extend_from_slice(&frame_bytes(6, 0, &[]));
    wire.extend_from_slice(&frame_bytes(6, 1, &[]));

    let mut p1 = [-1; 2];
    let mut p2 = [-1; 2];
    let mut p3 = [-1; 2];
    unsafe {
        assert_eq!(libc::pipe(p1.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(p2.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(p3.as_mut_ptr()), 0);
    }
    // Tag each pipe with a unique byte so we prove exact FIFO bijective ordering!
    assert_eq!(unsafe { libc::write(p1[1], b"K".as_ptr().cast(), 1) }, 1);
    assert_eq!(unsafe { libc::write(p2[1], b"D".as_ptr().cast(), 1) }, 1);
    assert_eq!(unsafe { libc::write(p3[1], b"F".as_ptr().cast(), 1) }, 1);

    send_with_fds(&writer, &wire, &[p1[0], p2[0], p3[0]]);
    unsafe {
        for p in [p1, p2, p3] {
            libc::close(p[0]);
            libc::close(p[1]);
        }
    }

    let mut in_buf = Vec::new();
    let mut in_fds = BijectiveFdQueue::<32>::new();
    assert_eq!(
        ClientSession::pump_read_with_policy(
            reader.as_raw_fd(),
            &mut in_buf,
            &mut in_fds,
            BufferSealPolicy::Disabled,
        ),
        Ok(true)
    );
    assert_eq!(in_fds.len(), 3);

    let frames = ClientSession::try_extract_frames(&mut in_buf, &mut in_fds, |id, op| {
        ClientSession::resolve_expected_fds(&interfaces, id, op, true)
    })
    .unwrap();
    assert_eq!(frames.len(), 6);
    assert_eq!(frames[0].fds.len(), 0);
    assert_eq!(frames[1].fds.len(), 1);
    assert_eq!(frames[2].fds.len(), 0);
    assert_eq!(frames[3].fds.len(), 1);
    assert_eq!(frames[4].fds.len(), 0);
    assert_eq!(frames[5].fds.len(), 1);
    assert_eq!(in_fds.len(), 0);

    let read_tag = |fd: i32| -> u8 {
        let mut b = 0u8;
        assert_eq!(unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) }, 1);
        b
    };
    assert_eq!(read_tag(frames[1].fds[0]), b'K');
    assert_eq!(read_tag(frames[3].fds[0]), b'D');
    assert_eq!(read_tag(frames[5].fds[0]), b'F');
}

#[test]
fn prove_client_to_server_opcodes_and_unmodeled_extension_no_desync() {
    let (writer, reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    reader.set_nonblocking(true).unwrap();

    let mut interfaces = HashMap::new();
    interfaces.insert(10, WaylandInterface::DataOffer);
    interfaces.insert(11, WaylandInterface::LinuxBufferParams);
    interfaces.insert(12, WaylandInterface::LinuxDrmSyncobj);

    // 1) unmodeled ext (99, 0) -> 0 FDs
    // 2) wl_data_offer.accept (10, 0) -> 0 FDs
    // 3) wl_data_offer.receive (10, 1) -> 1 FD ('O')
    // 4) linux_buffer_params.destroy (11, 0) -> 0 FDs
    // 5) linux_buffer_params.add (11, 1) -> 1 FD ('B')
    // 6) linux_drm_syncobj.destroy (12, 0) -> 0 FDs
    // 7) linux_drm_syncobj.get_surface (12, 1) -> 0 FDs
    // 8) linux_drm_syncobj.import_timeline (12, 2) -> 1 FD ('S')
    let mut wire = Vec::new();
    wire.extend_from_slice(&frame_bytes(99, 0, &[]));
    wire.extend_from_slice(&frame_bytes(10, 0, &[]));
    wire.extend_from_slice(&frame_bytes(10, 1, &[]));
    wire.extend_from_slice(&frame_bytes(11, 0, &[]));
    wire.extend_from_slice(&frame_bytes(11, 1, &[]));
    wire.extend_from_slice(&frame_bytes(12, 0, &[]));
    wire.extend_from_slice(&frame_bytes(12, 1, &[]));
    wire.extend_from_slice(&frame_bytes(12, 2, &[]));

    let mut p1 = [-1; 2];
    let mut p2 = [-1; 2];
    let mut p3 = [-1; 2];
    unsafe {
        assert_eq!(libc::pipe(p1.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(p2.as_mut_ptr()), 0);
        assert_eq!(libc::pipe(p3.as_mut_ptr()), 0);
    }
    assert_eq!(unsafe { libc::write(p1[1], b"O".as_ptr().cast(), 1) }, 1);
    assert_eq!(unsafe { libc::write(p2[1], b"B".as_ptr().cast(), 1) }, 1);
    assert_eq!(unsafe { libc::write(p3[1], b"S".as_ptr().cast(), 1) }, 1);

    send_with_fds(&writer, &wire, &[p1[0], p2[0], p3[0]]);
    unsafe {
        for p in [p1, p2, p3] {
            libc::close(p[0]);
            libc::close(p[1]);
        }
    }

    let mut in_buf = Vec::new();
    let mut in_fds = BijectiveFdQueue::<32>::new();
    assert_eq!(
        ClientSession::pump_read_with_policy(
            reader.as_raw_fd(),
            &mut in_buf,
            &mut in_fds,
            BufferSealPolicy::Disabled,
        ),
        Ok(true)
    );

    let frames = ClientSession::try_extract_frames(&mut in_buf, &mut in_fds, |id, op| {
        ClientSession::resolve_expected_fds(&interfaces, id, op, false)
    })
    .unwrap();
    assert_eq!(frames.len(), 8);
    assert_eq!(frames[0].fds.len(), 0);
    assert_eq!(frames[1].fds.len(), 0);
    assert_eq!(frames[2].fds.len(), 1);
    assert_eq!(frames[3].fds.len(), 0);
    assert_eq!(frames[4].fds.len(), 1);
    assert_eq!(frames[5].fds.len(), 0);
    assert_eq!(frames[6].fds.len(), 0);
    assert_eq!(frames[7].fds.len(), 1);
    assert_eq!(in_fds.len(), 0);

    let read_tag = |fd: i32| -> u8 {
        let mut b = 0u8;
        assert_eq!(unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) }, 1);
        b
    };
    assert_eq!(read_tag(frames[2].fds[0]), b'O');
    assert_eq!(read_tag(frames[4].fds[0]), b'B');
    assert_eq!(read_tag(frames[7].fds[0]), b'S');
}

#[test]
fn prove_seal_failure_on_second_fd_rolls_back_first_fd() {
    let (writer, reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    reader.set_nonblocking(true).unwrap();

    let fd1 = unsafe { libc::memfd_create(c"ok_sealed".as_ptr(), libc::MFD_ALLOW_SEALING) };
    let fd2 = unsafe { libc::memfd_create(c"bad_unsealed".as_ptr(), libc::MFD_ALLOW_SEALING) };
    assert!(fd1 >= 0 && fd2 >= 0);
    assert_eq!(
        unsafe {
            libc::fcntl(
                fd1,
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,
            )
        },
        0
    );

    send_with_fds(&writer, &frame_bytes(1, 0, &[]), &[fd1, fd2]);
    unsafe {
        libc::close(fd1);
        libc::close(fd2);
    }

    let mut in_buf = Vec::new();
    let mut in_fds = BijectiveFdQueue::<32>::new();
    assert_eq!(
        ClientSession::pump_read_with_policy(
            reader.as_raw_fd(),
            &mut in_buf,
            &mut in_fds,
            BufferSealPolicy::RejectUnsealed,
        ),
        Err(Errno::EPROTO)
    );
    assert!(
        in_fds.is_empty(),
        "FD #1 must NOT remain queued after FD #2 fails seal check"
    );
    assert!(
        in_buf.is_empty(),
        "Bytes must NOT be appended when ancillary batch fails"
    );
}
