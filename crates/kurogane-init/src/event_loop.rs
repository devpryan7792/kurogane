use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::os::unix::io::{AsFd, BorrowedFd, RawFd};

use crate::signals::{SignalEvent, SignalManager};
use crate::KuroganeError;

pub const TOKEN_SIGNAL: u64 = 1;
pub const TOKEN_TIMER: u64 = 2;
pub const TOKEN_WAYLAND_LISTENER: u64 = 3;

/// Distinct epoll event tokens multiplexed in the single-threaded reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpollToken {
    SignalFd,
    TimerFd,
    WaylandListener,
    WaylandClient(RawFd),
    WaylandCompositor(RawFd),
    Custom(u64),
}

impl EpollToken {
    pub const TAG_CLIENT: u64 = 4;
    pub const TAG_COMPOSITOR: u64 = 5;
    /// High bit reserves a disjoint namespace for `EpollToken::Custom(val)` (lower 63 bits).
    pub const CUSTOM_TAG_BIT: u64 = 1u64 << 63;

    pub fn to_u64(self) -> u64 {
        match self {
            EpollToken::SignalFd => TOKEN_SIGNAL,
            EpollToken::TimerFd => TOKEN_TIMER,
            EpollToken::WaylandListener => TOKEN_WAYLAND_LISTENER,
            EpollToken::WaylandClient(fd) => (Self::TAG_CLIENT << 32) | (fd as u32 as u64),
            EpollToken::WaylandCompositor(fd) => (Self::TAG_COMPOSITOR << 32) | (fd as u32 as u64),
            EpollToken::Custom(val) => Self::CUSTOM_TAG_BIT | (val & !Self::CUSTOM_TAG_BIT),
        }
    }

    pub fn from_u64(val: u64) -> Self {
        if (val & Self::CUSTOM_TAG_BIT) != 0 {
            return EpollToken::Custom(val & !Self::CUSTOM_TAG_BIT);
        }
        match val {
            TOKEN_SIGNAL => EpollToken::SignalFd,
            TOKEN_TIMER => EpollToken::TimerFd,
            TOKEN_WAYLAND_LISTENER => EpollToken::WaylandListener,
            v if (v >> 32) == Self::TAG_CLIENT => EpollToken::WaylandClient((v as u32) as RawFd),
            v if (v >> 32) == Self::TAG_COMPOSITOR => {
                EpollToken::WaylandCompositor((v as u32) as RawFd)
            }
            other => EpollToken::Custom(other),
        }
    }
}

/// Single-threaded, non-blocking event loop orchestrator for Kurogane PID 1.
pub struct EventLoop {
    epoll: Epoll,
    pub signals: SignalManager,
}

impl EventLoop {
    /// Initializes epoll instance and registers signalfd descriptor.
    pub fn new() -> Result<Self, KuroganeError> {
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
            .map_err(|_| KuroganeError::HardwareError("Failed to create epoll instance"))?;

        let signals = SignalManager::new()?;

        let raw_sfd = signals.as_raw_fd();
        let borrowed_sfd = unsafe { BorrowedFd::borrow_raw(raw_sfd) };
        let signal_event = EpollEvent::new(EpollFlags::EPOLLIN, TOKEN_SIGNAL);

        epoll
            .add(borrowed_sfd, signal_event)
            .map_err(|_| KuroganeError::HardwareError("Failed to register signalfd with epoll"))?;

        Ok(Self { epoll, signals })
    }

    /// Register an arbitrary file descriptor into epoll (e.g. timerfd or IPC sockets).
    pub fn add_fd<Fd: AsFd>(
        &self,
        fd: Fd,
        token: u64,
        flags: EpollFlags,
    ) -> Result<(), KuroganeError> {
        let event = EpollEvent::new(flags, token);
        self.epoll
            .add(fd, event)
            .map_err(|_| KuroganeError::HardwareError("Failed to add fd to epoll"))
    }

    /// Register an arbitrary file descriptor into epoll with typed EpollToken.
    pub fn add_token_fd<Fd: AsFd>(
        &self,
        fd: Fd,
        token: EpollToken,
        flags: EpollFlags,
    ) -> Result<(), KuroganeError> {
        self.add_fd(fd, token.to_u64(), flags)
    }

    /// Deregisters a file descriptor from epoll.
    pub fn delete_fd<Fd: AsFd>(&self, fd: Fd) -> Result<(), KuroganeError> {
        self.epoll
            .delete(fd)
            .map_err(|_| KuroganeError::HardwareError("Failed to remove fd from epoll"))
    }

    /// Zero-allocation non-blocking zombie reap into caller-provided stack buffer.
    pub fn reap_zombies_into(out: &mut [(Pid, WaitStatus)]) -> usize {
        let mut count = 0;
        while count < out.len() {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(status) => match status {
                    WaitStatus::Exited(pid, _) | WaitStatus::Signaled(pid, _, _) => {
                        out[count] = (pid, status);
                        count += 1;
                    }
                    WaitStatus::StillAlive => break,
                    _ => continue,
                },
                Err(nix::errno::Errno::ECHILD) => break,
                Err(_) => break,
            }
        }
        count
    }

    /// Drains all exited zombie child processes non-blockingly via waitpid(WNOHANG).
    pub fn reap_zombies() -> Vec<(Pid, WaitStatus)> {
        let mut reaped = Vec::new();
        let mut scratch = [(Pid::from_raw(0), WaitStatus::StillAlive); 16];
        loop {
            let n = Self::reap_zombies_into(&mut scratch);
            if n == 0 {
                break;
            }
            reaped.extend_from_slice(&scratch[..n]);
            if n < scratch.len() {
                break;
            }
        }
        reaped
    }

    /// Zero-allocation epoll wait filling caller-provided `out` slice.
    pub fn poll_timeout_into(
        &mut self,
        timeout: EpollTimeout,
        out: &mut [u64],
    ) -> Result<usize, KuroganeError> {
        let mut events = [EpollEvent::empty(); 16];
        let max_events = events.len().min(out.len());
        let n = match self.epoll.wait(&mut events[..max_events], timeout) {
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR) => return Ok(0),
            Err(_) => return Err(KuroganeError::HardwareError("epoll_wait failed")),
        };
        for (dst, event) in out.iter_mut().zip(events.iter()).take(n) {
            *dst = event.data();
        }
        Ok(n)
    }

    /// Waits for the next event indefinitely without polling overhead (true event-driven O(1) wait).
    pub fn poll_indefinite(&mut self) -> Result<Vec<u64>, KuroganeError> {
        self.poll_timeout(EpollTimeout::NONE)
    }

    /// Waits for the next event with a bounded timeout in milliseconds.
    pub fn poll_events(&mut self, timeout_ms: u16) -> Result<Vec<u64>, KuroganeError> {
        self.poll_timeout(EpollTimeout::from(timeout_ms))
    }

    /// Waits for the next event using the specified EpollTimeout.
    pub fn poll_timeout(&mut self, timeout: EpollTimeout) -> Result<Vec<u64>, KuroganeError> {
        let mut tokens = [0u64; 16];
        let n = self.poll_timeout_into(timeout, &mut tokens)?;
        Ok(tokens[..n].to_vec())
    }

    /// Waits for events and maps triggered tokens into typed EpollTokens.
    pub fn poll_tokens(&mut self, timeout_ms: u16) -> Result<Vec<EpollToken>, KuroganeError> {
        let mut tokens = [0u64; 16];
        let n = self.poll_timeout_into(EpollTimeout::from(timeout_ms), &mut tokens)?;
        Ok(tokens[..n]
            .iter()
            .copied()
            .map(EpollToken::from_u64)
            .collect())
    }

    /// Zero-allocation signal drain into caller-provided slice.
    pub fn dispatch_signals_into(
        &mut self,
        out: &mut [SignalEvent],
    ) -> Result<usize, KuroganeError> {
        let mut count = 0;
        while count < out.len() {
            match self.signals.read_signal()? {
                Some(sig) => {
                    out[count] = sig;
                    count += 1;
                }
                None => break,
            }
        }
        Ok(count)
    }

    /// Dispatches signal events if the signalfd token was triggered.
    pub fn dispatch_signals(&mut self) -> Result<Vec<SignalEvent>, KuroganeError> {
        let mut received = Vec::new();
        let mut scratch = [SignalEvent::Ignored(0); 16];
        loop {
            let n = self.dispatch_signals_into(&mut scratch)?;
            if n == 0 {
                break;
            }
            received.extend_from_slice(&scratch[..n]);
            if n < scratch.len() {
                break;
            }
        }
        Ok(received)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn test_epoll_token_bijective_mapping() {
        let tokens = [
            EpollToken::SignalFd,
            EpollToken::TimerFd,
            EpollToken::WaylandListener,
            EpollToken::WaylandClient(5),
            EpollToken::WaylandClient(42),
            EpollToken::WaylandClient(1050),
            EpollToken::WaylandClient(65535),
            EpollToken::WaylandCompositor(7),
            EpollToken::WaylandCompositor(99),
            EpollToken::WaylandCompositor(1050),
            EpollToken::Custom(0),
            EpollToken::Custom(TOKEN_SIGNAL),
            EpollToken::Custom(TOKEN_TIMER),
            EpollToken::Custom(TOKEN_WAYLAND_LISTENER),
            EpollToken::Custom(EpollToken::TAG_CLIENT << 32),
            EpollToken::Custom(EpollToken::TAG_COMPOSITOR << 32),
            EpollToken::Custom(9999),
        ];

        for t in tokens {
            let encoded = t.to_u64();
            let decoded = EpollToken::from_u64(encoded);
            assert_eq!(t, decoded);
        }
        assert_ne!(
            EpollToken::Custom(TOKEN_SIGNAL).to_u64(),
            EpollToken::SignalFd.to_u64()
        );
        assert_ne!(
            EpollToken::Custom(EpollToken::TAG_CLIENT << 32).to_u64(),
            EpollToken::WaylandClient(0).to_u64()
        );
    }

    #[test]
    fn test_event_loop_creation_and_polling() {
        let mut event_loop = EventLoop::new().expect("create EventLoop");
        let _ = event_loop.dispatch_signals();
        let _ = EventLoop::reap_zombies();
        // Non-blocking poll with 10ms timeout when idle
        let tokens = event_loop.poll_events(10).expect("poll events");
        assert!(tokens.is_empty() || tokens == vec![TOKEN_SIGNAL]);
    }

    #[test]
    fn test_nonblocking_zombie_reaper_drain() {
        let mut event_loop = EventLoop::new().expect("create EventLoop");
        let _ = event_loop.dispatch_signals();
        let _ = EventLoop::reap_zombies();

        // Spawn 3 short-lived child processes
        let mut child1 = Command::new("true").spawn().expect("spawn true 1");
        let mut child2 = Command::new("true").spawn().expect("spawn true 2");
        let mut child3 = Command::new("true").spawn().expect("spawn true 3");
        let expected = [child1.id() as i32, child2.id() as i32, child3.id() as i32];

        // Wait reactively via epoll + signalfd until all 3 zombies are reaped (bounded 1s)
        let mut reaped_pids = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !expected.iter().all(|p| reaped_pids.contains(p))
            && std::time::Instant::now() < deadline
        {
            let mut toks = [0u64; 8];
            let _ = event_loop
                .poll_timeout_into(EpollTimeout::from(50u16), &mut toks)
                .expect("poll");
            let mut sigs = [SignalEvent::Ignored(0); 8];
            let _ = event_loop.dispatch_signals_into(&mut sigs);
            let mut zbuf = [(Pid::from_raw(0), WaitStatus::StillAlive); 8];
            let n = EventLoop::reap_zombies_into(&mut zbuf);
            for (pid, _) in &zbuf[..n] {
                reaped_pids.push(pid.as_raw());
            }
        }

        for pid in expected {
            assert!(
                reaped_pids.contains(&pid),
                "Expected child PID {} in {:?}",
                pid,
                reaped_pids
            );
        }

        let _ = child1.wait();
        let _ = child2.wait();
        let _ = child3.wait();
    }
}
