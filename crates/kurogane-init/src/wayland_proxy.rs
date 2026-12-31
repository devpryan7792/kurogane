use crate::wayland_wire::AncillaryFdBuffer;
use crate::{BufferSealPolicy, KuroganeError};
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags};
use std::io::{IoSlice, IoSliceMut};
use std::os::unix::io::{AsRawFd, BorrowedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;

/// Result of attempting to relay a packet across non-blocking sockets.
#[derive(Debug, PartialEq, Eq)]
pub enum RelayStatus {
    Forwarded(usize),
    WouldBlock,
    Eof,
}

/// Forwards data between non-blocking sockets with SCM_RIGHTS file descriptor preservation (defaults to AutoApplySeals).
pub fn relay_packet(
    src: RawFd,
    dst: RawFd,
    buf: &mut [u8],
    ancillary: &mut AncillaryFdBuffer,
) -> Result<RelayStatus, KuroganeError> {
    relay_packet_with_policy(src, dst, buf, ancillary, BufferSealPolicy::AutoApplySeals)
}

/// Forwards data between non-blocking sockets while inspecting and enforcing buffer seal policy
/// on SCM_RIGHTS file descriptors. Validates `MSG_CTRUNC`, closes all FDs on error/EOF/completion,
/// and finishes partial writes synchronously (returning `Err` on unrecoverable send error).
pub fn relay_packet_with_policy(
    src: RawFd,
    dst: RawFd,
    buf: &mut [u8],
    ancillary: &mut AncillaryFdBuffer,
    seal_policy: BufferSealPolicy,
) -> Result<RelayStatus, KuroganeError> {
    ancillary.clear();
    let num_bytes;

    {
        let mut iov = [IoSliceMut::new(buf)];
        let mut cmsg_space = nix::cmsg_space!([RawFd; 8]);

        let msg = match recvmsg::<()>(src, &mut iov, Some(&mut cmsg_space), MsgFlags::empty()) {
            Ok(m) => m,
            Err(e) if e == nix::errno::Errno::EAGAIN || e == nix::errno::Errno::EWOULDBLOCK => {
                return Ok(RelayStatus::WouldBlock);
            }
            Err(_) => return Err(KuroganeError::WaylandProxyError("Socket recvmsg error")),
        };

        let ctrunc = msg.flags.contains(MsgFlags::MSG_CTRUNC);
        num_bytes = msg.bytes;

        // Collect all received descriptors first so an error closes the entire batch cleanly.
        let mut batch_err: Option<KuroganeError> = None;
        if let Ok(cmsgs) = msg.cmsgs() {
            for cmsg in cmsgs {
                if let ControlMessageOwned::ScmRights(fds) = cmsg {
                    for fd in fds {
                        if ancillary.push(fd).is_err() {
                            unsafe { libc::close(fd) };
                            batch_err = Some(KuroganeError::WaylandProxyError(
                                "Ancillary FD buffer overflow",
                            ));
                        }
                    }
                }
            }
        }

        if ctrunc {
            ancillary.clear();
            return Err(KuroganeError::WaylandProxyError(
                "Truncated SCM_RIGHTS ancillary message (MSG_CTRUNC)",
            ));
        }
        if let Some(err) = batch_err {
            ancillary.clear();
            return Err(err);
        }

        if num_bytes == 0 {
            ancillary.clear();
            return Ok(RelayStatus::Eof);
        }

        for &fd in ancillary.as_slice() {
            if let Err(e) = crate::wayland_wire::inspect_and_enforce_fd(fd, seal_policy) {
                ancillary.clear();
                return Err(e);
            }
        }
    }

    // Forward payload and FDs to destination, completing partial writes without dropping bytes.
    let mut offset = 0usize;
    let mut fds_sent = ancillary.is_empty();
    while offset < num_bytes {
        let out_iov = [IoSlice::new(&buf[offset..num_bytes])];
        let send_res = if !fds_sent {
            let cmsg = [ControlMessage::ScmRights(ancillary.as_slice())];
            sendmsg::<()>(dst, &out_iov, &cmsg, MsgFlags::empty(), None)
        } else {
            sendmsg::<()>(dst, &out_iov, &[], MsgFlags::empty(), None)
        };
        match send_res {
            Ok(0) => {
                ancillary.clear();
                return Err(KuroganeError::WaylandProxyError(
                    "Socket sendmsg wrote 0 bytes",
                ));
            }
            Ok(sent) => {
                if !fds_sent {
                    // Kernel duplicated FDs into socket buffer on first byte; close sender copies.
                    ancillary.clear();
                    fds_sent = true;
                }
                offset += sent;
            }
            Err(e) if e == nix::errno::Errno::EAGAIN || e == nix::errno::Errno::EWOULDBLOCK => {
                if offset == 0 {
                    ancillary.clear();
                    return Ok(RelayStatus::WouldBlock);
                }
                ancillary.clear();
                return Err(KuroganeError::WaylandProxyError(
                    "Partial sendmsg interrupted by EAGAIN",
                ));
            }
            Err(_) => {
                ancillary.clear();
                return Err(KuroganeError::WaylandProxyError("Socket sendmsg error"));
            }
        }
    }

    ancillary.clear();
    Ok(RelayStatus::Forwarded(num_bytes))
}

/// Runs the Wayland Switchboard Proxy in a single-threaded non-blocking epoll reactor on the current thread,
/// supporting arbitrarily many concurrent Wayland clients with egress buffering and dynamic global censorship.
pub fn run_standalone_reactor(
    proxy_socket: &str,
    compositor_socket: &str,
    seal_policy: BufferSealPolicy,
) -> Result<(), KuroganeError> {
    let proxy_path = Path::new(proxy_socket);

    if let Some(parent) = proxy_path.parent() {
        std::fs::create_dir_all(parent).unwrap_or_default();
    }

    if let Ok(meta) = std::fs::symlink_metadata(proxy_path) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            return Err(KuroganeError::WaylandProxyError(
                "Refusing to remove non-socket path at proxy socket location",
            ));
        }
        std::fs::remove_file(proxy_path)
            .map_err(|_| KuroganeError::WaylandProxyError("Failed to remove stale proxy socket"))?;
    }

    let listener = UnixListener::bind(proxy_path)
        .map_err(|_| KuroganeError::WaylandProxyError("Failed to bind proxy socket"))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(proxy_path, std::fs::Permissions::from_mode(0o660));
    }
    listener
        .set_nonblocking(true)
        .map_err(|_| KuroganeError::WaylandProxyError("Failed to set nonblocking on listener"))?;

    let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
        .map_err(|_| KuroganeError::WaylandProxyError("Failed to create proxy epoll instance"))?;

    let borrowed_listener = unsafe { BorrowedFd::borrow_raw(listener.as_raw_fd()) };
    epoll
        .add(borrowed_listener, EpollEvent::new(EpollFlags::EPOLLIN, 1))
        .map_err(|_| KuroganeError::WaylandProxyError("Failed to register listener with epoll"))?;

    let comp_sock_path = compositor_socket.to_string();

    let mut sessions: std::collections::HashMap<u32, crate::wayland_engine::ClientSession> =
        std::collections::HashMap::new();
    let mut next_session_id = 1u32;
    let mut events = [EpollEvent::empty(); 16];

    const TOKEN_LISTENER: u64 = 1;
    const FLAG_CLIENT: u64 = 1 << 32;
    const FLAG_SERVER: u64 = 2 << 32;

    let base_flags =
        EpollFlags::EPOLLIN | EpollFlags::EPOLLRDHUP | EpollFlags::EPOLLHUP | EpollFlags::EPOLLERR;

    let update_interest = |epoll: &Epoll, fd: RawFd, token: u64, want_write: bool| {
        let flags = if want_write {
            base_flags | EpollFlags::EPOLLOUT
        } else {
            base_flags
        };
        let b_fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let mut ev = EpollEvent::new(flags, token);
        let _ = epoll.modify(b_fd, &mut ev);
    };

    loop {
        let n = match epoll.wait(&mut events, EpollTimeout::NONE) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => {
                return Err(KuroganeError::WaylandProxyError(
                    "Proxy epoll_wait failed unexpectedly",
                ));
            }
        };
        let mut dead_sessions = [0u32; 32];
        let mut dead_count = 0usize;
        let mut mark_dead = |sid: u32| {
            if dead_count < dead_sessions.len() && !dead_sessions[..dead_count].contains(&sid) {
                dead_sessions[dead_count] = sid;
                dead_count += 1;
            }
        };

        for ev in events.iter().take(n) {
            let token = ev.data();

            if token == TOKEN_LISTENER {
                while let Ok((client_stream, _)) = listener.accept() {
                    let server_stream = match UnixStream::connect(&comp_sock_path) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };

                    let mut sess = match crate::wayland_engine::ClientSession::new_with_seal_policy(
                        client_stream,
                        server_stream,
                        seal_policy,
                    ) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };

                    let mut session_id = next_session_id;
                    while session_id == 0 || sessions.contains_key(&session_id) {
                        session_id = session_id.wrapping_add(1);
                    }
                    next_session_id = session_id.wrapping_add(1);

                    let c_fd = sess.client.as_raw_fd();
                    let s_fd = sess.server.as_raw_fd();
                    let b_client = unsafe { BorrowedFd::borrow_raw(c_fd) };
                    let b_server = unsafe { BorrowedFd::borrow_raw(s_fd) };

                    let c_ev = EpollEvent::new(base_flags, FLAG_CLIENT | (session_id as u64));
                    let s_ev = EpollEvent::new(base_flags, FLAG_SERVER | (session_id as u64));

                    // Register in epoll only AFTER ClientSession::new succeeds.
                    if epoll.add(b_client, c_ev).is_err() {
                        continue;
                    }
                    if epoll.add(b_server, s_ev).is_err() {
                        let _ = epoll.delete(b_client);
                        continue;
                    }

                    if sess.step_client_out().is_err() || sess.step_server_out().is_err() {
                        let _ = epoll.delete(b_client);
                        let _ = epoll.delete(b_server);
                        continue;
                    }
                    sessions.insert(session_id, sess);
                }
            } else if (token & FLAG_CLIENT) != 0 {
                let session_id = (token & 0xffff_ffff) as u32;
                let mut fatal = false;
                if let Some(session) = sessions.get_mut(&session_id) {
                    if ev.events().contains(EpollFlags::EPOLLOUT)
                        && session.step_client_out().is_err()
                    {
                        fatal = true;
                    }
                    if !fatal && ev.events().contains(EpollFlags::EPOLLIN) {
                        match session.step_client_in() {
                            Ok(true) => {
                                if session.step_server_out().is_err() {
                                    fatal = true;
                                }
                            }
                            Ok(false) | Err(_) => {
                                fatal = true;
                            }
                        }
                    }
                    if !fatal
                        && (((ev.events().contains(EpollFlags::EPOLLERR)
                            || ev.events().contains(EpollFlags::EPOLLHUP))
                            && (session.client_in_buf.is_empty()
                                || session.server_out_queue.is_empty()))
                            || (ev.events().contains(EpollFlags::EPOLLRDHUP)
                                && session.client_in_buf.is_empty()
                                && session.server_out_queue.is_empty()))
                    {
                        fatal = true;
                    }

                    if fatal {
                        mark_dead(session_id);
                    } else {
                        update_interest(
                            &epoll,
                            session.client.as_raw_fd(),
                            FLAG_CLIENT | (session_id as u64),
                            !session.client_out_queue.is_empty(),
                        );
                        update_interest(
                            &epoll,
                            session.server.as_raw_fd(),
                            FLAG_SERVER | (session_id as u64),
                            !session.server_out_queue.is_empty(),
                        );
                    }
                }
            } else if (token & FLAG_SERVER) != 0 {
                let session_id = (token & 0xffff_ffff) as u32;
                let mut fatal = false;
                if let Some(session) = sessions.get_mut(&session_id) {
                    if ev.events().contains(EpollFlags::EPOLLOUT)
                        && session.step_server_out().is_err()
                    {
                        fatal = true;
                    }
                    if !fatal && ev.events().contains(EpollFlags::EPOLLIN) {
                        match session.step_server_in() {
                            Ok(true) => {
                                if session.step_client_out().is_err() {
                                    fatal = true;
                                }
                            }
                            Ok(false) | Err(_) => {
                                fatal = true;
                            }
                        }
                    }
                    if !fatal
                        && (((ev.events().contains(EpollFlags::EPOLLERR)
                            || ev.events().contains(EpollFlags::EPOLLHUP))
                            && (session.server_in_buf.is_empty()
                                || session.client_out_queue.is_empty()))
                            || (ev.events().contains(EpollFlags::EPOLLRDHUP)
                                && session.server_in_buf.is_empty()
                                && session.client_out_queue.is_empty()))
                    {
                        fatal = true;
                    }

                    if fatal {
                        mark_dead(session_id);
                    } else {
                        update_interest(
                            &epoll,
                            session.client.as_raw_fd(),
                            FLAG_CLIENT | (session_id as u64),
                            !session.client_out_queue.is_empty(),
                        );
                        update_interest(
                            &epoll,
                            session.server.as_raw_fd(),
                            FLAG_SERVER | (session_id as u64),
                            !session.server_out_queue.is_empty(),
                        );
                    }
                }
            }
        }

        // Clean up disconnected sessions
        for &sid in &dead_sessions[..dead_count] {
            if let Some(s) = sessions.remove(&sid) {
                let _ = epoll.delete(unsafe { BorrowedFd::borrow_raw(s.client.as_raw_fd()) });
                let _ = epoll.delete(unsafe { BorrowedFd::borrow_raw(s.server.as_raw_fd()) });
            }
        }
    }
}

/// Starts the Wayland Switchboard Proxy (spawns single background worker for test/in-process callers).
pub fn start_proxy(proxy_socket: &str, compositor_socket: &str) -> Result<(), KuroganeError> {
    start_proxy_with_policy(
        proxy_socket,
        compositor_socket,
        BufferSealPolicy::AutoApplySeals,
    )
}

pub fn start_proxy_with_policy(
    proxy_socket: &str,
    compositor_socket: &str,
    seal_policy: BufferSealPolicy,
) -> Result<(), KuroganeError> {
    let proxy_str = proxy_socket.to_string();
    let comp_str = compositor_socket.to_string();

    thread::spawn(move || {
        let _ = run_standalone_reactor(&proxy_str, &comp_str, seal_policy);
    });

    Ok(())
}

/// Handles an active client session using a unified single-threaded epoll reactor.
pub fn handle_client_epoll(client: UnixStream, server: UnixStream) {
    handle_client_epoll_with_policy(client, server, BufferSealPolicy::AutoApplySeals);
}

/// Handles an active client session using the hardened stateful `ClientSession` epoll reactor.
pub fn handle_client_epoll_with_policy(
    client: UnixStream,
    server: UnixStream,
    seal_policy: BufferSealPolicy,
) {
    let mut session = match crate::wayland_engine::ClientSession::new_with_seal_policy(
        client,
        server,
        seal_policy,
    ) {
        Ok(s) => s,
        Err(_) => return,
    };

    let epoll = match Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC) {
        Ok(e) => e,
        Err(_) => return,
    };

    let base_flags =
        EpollFlags::EPOLLIN | EpollFlags::EPOLLRDHUP | EpollFlags::EPOLLHUP | EpollFlags::EPOLLERR;
    let c_fd = session.client.as_raw_fd();
    let s_fd = session.server.as_raw_fd();
    if epoll
        .add(
            unsafe { BorrowedFd::borrow_raw(c_fd) },
            EpollEvent::new(base_flags, 1),
        )
        .is_err()
    {
        return;
    }
    if epoll
        .add(
            unsafe { BorrowedFd::borrow_raw(s_fd) },
            EpollEvent::new(base_flags, 2),
        )
        .is_err()
    {
        return;
    }

    let mut events = [EpollEvent::empty(); 8];
    loop {
        let n = match epoll.wait(&mut events, EpollTimeout::NONE) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => break,
        };
        for ev in events.iter().take(n) {
            let token = ev.data();
            if token == 1 {
                if ev.events().contains(EpollFlags::EPOLLOUT) && session.step_client_out().is_err()
                {
                    return;
                }
                if ev.events().contains(EpollFlags::EPOLLIN) {
                    match session.step_client_in() {
                        Ok(true) => {
                            if session.step_server_out().is_err() {
                                return;
                            }
                        }
                        Ok(false) | Err(_) => return,
                    }
                }
                if (ev.events().contains(EpollFlags::EPOLLHUP)
                    || ev.events().contains(EpollFlags::EPOLLERR)
                    || ev.events().contains(EpollFlags::EPOLLRDHUP))
                    && session.client_in_buf.is_empty()
                    && session.server_out_queue.is_empty()
                {
                    return;
                }
            } else if token == 2 {
                if ev.events().contains(EpollFlags::EPOLLOUT) && session.step_server_out().is_err()
                {
                    return;
                }
                if ev.events().contains(EpollFlags::EPOLLIN) {
                    match session.step_server_in() {
                        Ok(true) => {
                            if session.step_client_out().is_err() {
                                return;
                            }
                        }
                        Ok(false) | Err(_) => return,
                    }
                }
                if (ev.events().contains(EpollFlags::EPOLLHUP)
                    || ev.events().contains(EpollFlags::EPOLLERR)
                    || ev.events().contains(EpollFlags::EPOLLRDHUP))
                    && session.server_in_buf.is_empty()
                    && session.client_out_queue.is_empty()
                {
                    return;
                }
            }
        }

        let c_flags = if !session.client_out_queue.is_empty() {
            base_flags | EpollFlags::EPOLLOUT
        } else {
            base_flags
        };
        let s_flags = if !session.server_out_queue.is_empty() {
            base_flags | EpollFlags::EPOLLOUT
        } else {
            base_flags
        };
        let _ = epoll.modify(
            unsafe { BorrowedFd::borrow_raw(c_fd) },
            &mut EpollEvent::new(c_flags, 1),
        );
        let _ = epoll.modify(
            unsafe { BorrowedFd::borrow_raw(s_fd) },
            &mut EpollEvent::new(s_flags, 2),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland_wire::{RegistryGlobal, WaylandHeader};
    use std::io::{Read, Write};
    use std::time::Duration;

    fn wait_for_socket(path: &Path) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !path.exists() && std::time::Instant::now() < deadline {
            crate::timer::MonotonicTimer::sleep(Duration::from_millis(5));
        }
        assert!(path.exists(), "Proxy socket did not appear: {:?}", path);
    }

    #[test]
    fn test_proxy_data_relay() {
        let temp_dir = std::env::temp_dir();
        let pid = std::process::id();
        let proxy_sock = temp_dir.join(format!("test_kurogane_wayland_proxy_{}.sock", pid));
        let comp_sock = temp_dir.join(format!("test_kurogane_wayland_comp_{}.sock", pid));

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);

        let comp_listener = UnixListener::bind(&comp_sock).expect("bind fake compositor");

        start_proxy(proxy_sock.to_str().unwrap(), comp_sock.to_str().unwrap())
            .expect("start proxy");

        let comp_handle = thread::spawn(move || {
            let (mut stream, _) = comp_listener.accept().expect("comp accept");
            let mut buf = [0u8; 16];
            stream.read_exact(&mut buf).expect("comp read");
            assert_eq!(&buf[8..16], b"HELLO_WA");

            let mut msg = [0u8; 16];
            let header = WaylandHeader {
                object_id: 1,
                opcode: 0,
                size: 16,
            };
            let mut hdr_bytes = [0u8; 8];
            header.serialize(&mut hdr_bytes);
            msg[..8].copy_from_slice(&hdr_bytes);
            msg[8..16].copy_from_slice(b"PONG_WAY");
            stream.write_all(&msg).expect("comp write");
        });

        wait_for_socket(&proxy_sock);

        let mut client = UnixStream::connect(&proxy_sock).expect("client connect to proxy");
        let mut client_msg = [0u8; 16];
        let header = WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 16,
        };
        let mut hdr_bytes = [0u8; 8];
        header.serialize(&mut hdr_bytes);
        client_msg[..8].copy_from_slice(&hdr_bytes);
        client_msg[8..16].copy_from_slice(b"HELLO_WA");
        client.write_all(&client_msg).expect("client write");

        let mut reply = [0u8; 16];
        client.read_exact(&mut reply).expect("client read");
        assert_eq!(&reply[8..16], b"PONG_WAY");

        comp_handle.join().expect("join comp thread");

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);
    }

    #[test]
    fn test_active_registry_global_filtering() {
        let temp_dir = std::env::temp_dir();
        let pid = std::process::id();
        let proxy_sock = temp_dir.join(format!("test_kurogane_filter_proxy_{}.sock", pid));
        let comp_sock = temp_dir.join(format!("test_kurogane_filter_comp_{}.sock", pid));

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);

        let comp_listener = UnixListener::bind(&comp_sock).expect("bind fake compositor");

        start_proxy(proxy_sock.to_str().unwrap(), comp_sock.to_str().unwrap())
            .expect("start filter proxy");

        let comp_handle = thread::spawn(move || {
            let (mut stream, _) = comp_listener.accept().expect("comp accept");
            let mut req = [0u8; 12];
            stream.read_exact(&mut req).expect("read get_registry");

            let mut msg1 = [0u8; 48];
            let len1 =
                RegistryGlobal::serialize_message(2, 1, "wl_compositor", 4, &mut msg1).unwrap();
            stream.write_all(&msg1[..len1]).expect("write msg1");

            let mut msg2 = [0u8; 48];
            let len2 =
                RegistryGlobal::serialize_message(2, 2, "wlr_screencopy_v1", 1, &mut msg2).unwrap();
            stream.write_all(&msg2[..len2]).expect("write msg2");
        });

        wait_for_socket(&proxy_sock);

        let mut client = UnixStream::connect(&proxy_sock).expect("client connect to filter proxy");
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut get_reg = [0u8; 12];
        get_reg[0..4].copy_from_slice(&1u32.to_ne_bytes());
        get_reg[4..6].copy_from_slice(&1u16.to_ne_bytes());
        get_reg[6..8].copy_from_slice(&12u16.to_ne_bytes());
        get_reg[8..12].copy_from_slice(&2u32.to_ne_bytes());
        client.write_all(&get_reg).expect("send get_registry");

        let mut received = [0u8; 128];
        let bytes_read = client
            .read(&mut received)
            .expect("read sanitized client stream");

        let header1 = WaylandHeader::parse(&received[..bytes_read]).expect("parse header 1");
        let global1 =
            RegistryGlobal::parse(&received[8..header1.size as usize]).expect("parse global 1");
        assert_eq!(global1.interface, "wl_compositor");
        assert_eq!(bytes_read, header1.size as usize);

        comp_handle.join().expect("join comp thread");

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);
    }

    #[test]
    fn test_proxy_multi_client_concurrency() {
        let temp_dir = std::env::temp_dir();
        let pid = std::process::id();
        let proxy_sock = temp_dir.join(format!("test_kurogane_multi_proxy_{}.sock", pid));
        let comp_sock = temp_dir.join(format!("test_kurogane_multi_comp_{}.sock", pid));

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);

        let comp_listener =
            UnixListener::bind(&comp_sock).expect("bind fake comp for multi client");

        start_proxy(proxy_sock.to_str().unwrap(), comp_sock.to_str().unwrap())
            .expect("start multi proxy");

        let comp_handle = thread::spawn(move || {
            let (mut s1, _) = comp_listener.accept().expect("comp accept conn 1");
            let (mut s2, _) = comp_listener.accept().expect("comp accept conn 2");

            let mut b1 = [0u8; 16];
            s1.read_exact(&mut b1).expect("s1 read");
            assert_eq!(&b1[8..16], b"CLIENT_1");

            let mut b2 = [0u8; 16];
            s2.read_exact(&mut b2).expect("s2 read");
            assert_eq!(&b2[8..16], b"CLIENT_2");

            let mut r1 = [0u8; 16];
            let mut h1 = [0u8; 8];
            WaylandHeader {
                object_id: 1,
                opcode: 0,
                size: 16,
            }
            .serialize(&mut h1);
            r1[..8].copy_from_slice(&h1);
            r1[8..16].copy_from_slice(b"REPLY_1_");
            s1.write_all(&r1).expect("s1 write");

            let mut r2 = [0u8; 16];
            let mut h2 = [0u8; 8];
            WaylandHeader {
                object_id: 1,
                opcode: 0,
                size: 16,
            }
            .serialize(&mut h2);
            r2[..8].copy_from_slice(&h2);
            r2[8..16].copy_from_slice(b"REPLY_2_");
            s2.write_all(&r2).expect("s2 write");
        });

        wait_for_socket(&proxy_sock);

        let mut c1 = UnixStream::connect(&proxy_sock).expect("c1 connect");
        let mut c2 = UnixStream::connect(&proxy_sock).expect("c2 connect");

        let mut m1 = [0u8; 16];
        let mut hm1 = [0u8; 8];
        WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 16,
        }
        .serialize(&mut hm1);
        m1[..8].copy_from_slice(&hm1);
        m1[8..16].copy_from_slice(b"CLIENT_1");

        let mut m2 = [0u8; 16];
        let mut hm2 = [0u8; 8];
        WaylandHeader {
            object_id: 1,
            opcode: 0,
            size: 16,
        }
        .serialize(&mut hm2);
        m2[..8].copy_from_slice(&hm2);
        m2[8..16].copy_from_slice(b"CLIENT_2");

        c1.write_all(&m1).expect("c1 write");
        c2.write_all(&m2).expect("c2 write");

        let mut rep1 = [0u8; 16];
        let mut rep2 = [0u8; 16];
        c1.read_exact(&mut rep1).expect("c1 read");
        c2.read_exact(&mut rep2).expect("c2 read");

        assert_eq!(&rep1[8..16], b"REPLY_1_");
        assert_eq!(&rep2[8..16], b"REPLY_2_");

        comp_handle.join().expect("comp thread join");

        let _ = std::fs::remove_file(&proxy_sock);
        let _ = std::fs::remove_file(&comp_sock);
    }

    #[test]
    fn test_reactor_tears_down_session_on_epipe_without_spin() {
        let (c_client, p_client) = UnixStream::pair().unwrap();
        let (p_server, c_server) = UnixStream::pair().unwrap();
        let mut session = crate::wayland_engine::ClientSession::new(p_client, p_server).unwrap();

        // Queue a frame to the client, close the peer immediately, verify EPIPE propagates.
        let frame = crate::wayland_engine::StaticWaylandFrame::from_parts(1, 0, &[0u8; 16], &[])
            .expect("valid frame");
        session.client_out_queue.push_back(frame);
        drop(c_client);
        drop(c_server);

        let err = session.step_client_out();
        assert!(
            err.is_err(),
            "step_client_out must surface EPIPE so reactor tears down session immediately"
        );
    }

    #[test]
    fn test_relay_packet_seal_failure_rolls_back_all_batch_fds() {
        let (s1, s2) = UnixStream::pair().unwrap();
        s1.set_nonblocking(true).unwrap();
        s2.set_nonblocking(true).unwrap();

        let sealed_name = std::ffi::CString::new("sealed_fd").unwrap();
        let unsealed_name = std::ffi::CString::new("unsealed_fd").unwrap();
        let fd_sealed =
            unsafe { libc::memfd_create(sealed_name.as_ptr(), libc::MFD_ALLOW_SEALING) };
        let fd_unsealed =
            unsafe { libc::memfd_create(unsealed_name.as_ptr(), libc::MFD_ALLOW_SEALING) };
        assert!(fd_sealed >= 0 && fd_unsealed >= 0);
        assert_eq!(
            unsafe {
                libc::fcntl(
                    fd_sealed,
                    libc::F_ADD_SEALS,
                    libc::F_SEAL_SHRINK | libc::F_SEAL_GROW,
                )
            },
            0
        );

        let payload = [1u8; 8];
        let iov = [IoSlice::new(&payload)];
        let fds = [fd_sealed, fd_unsealed];
        let cmsg = [ControlMessage::ScmRights(&fds)];
        sendmsg::<()>(s1.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None).unwrap();
        unsafe {
            libc::close(fd_sealed);
            libc::close(fd_unsealed);
        }

        let mut buf = [0u8; 64];
        let mut anc = AncillaryFdBuffer::<32>::new();
        let res = relay_packet_with_policy(
            s2.as_raw_fd(),
            s1.as_raw_fd(),
            &mut buf,
            &mut anc,
            BufferSealPolicy::RejectUnsealed,
        );
        assert!(res.is_err());
        assert!(
            anc.is_empty(),
            "All batch FDs must be closed and cleared on seal error"
        );
    }
}
