//! Integration Test: Kurogane Single-Threaded Event Core & Non-Blocking Reaping
//! Verifies signalfd + epoll, timerfd watchdog, and strict Threads: 1 invariant.

use kurogane_init::event_loop::{EventLoop, TOKEN_SIGNAL, TOKEN_TIMER};
use kurogane_init::signals::SignalEvent;
use kurogane_init::timer::MonotonicTimer;
use nix::sys::epoll::{EpollFlags, EpollTimeout};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{fork, ForkResult, Pid};
use std::fs;
use std::process::{exit, Command};
use std::time::{Duration, Instant};

#[test]
fn test_signalfd_drain_and_reap() {
    match unsafe { fork() }.expect("fork isolated test process") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("wait for child");
            assert_eq!(
                status,
                WaitStatus::Exited(child, 0),
                "Isolated test process failed"
            );
        }
        ForkResult::Child => {
            let mut event_loop = EventLoop::new().expect("create EventLoop");

            let mut expected_pids = Vec::new();
            let mut children = Vec::new();
            for _ in 0..5 {
                let child = Command::new("true").spawn().expect("spawn child");
                expected_pids.push(child.id() as i32);
                children.push(child);
            }

            // Reactively wait via epoll + signalfd (zero fixed thread::sleep)
            let mut saw_signal_token = false;
            let mut saw_child_event = false;
            let mut reaped_pids = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut tokens = [0u64; 8];
            let mut sigs = [SignalEvent::Ignored(0); 16];
            let mut zombies = [(Pid::from_raw(0), WaitStatus::StillAlive); 16];

            while !expected_pids.iter().all(|p| reaped_pids.contains(p))
                && Instant::now() < deadline
            {
                let n = event_loop
                    .poll_timeout_into(EpollTimeout::from(100u16), &mut tokens)
                    .expect("poll epoll");
                if tokens[..n].contains(&TOKEN_SIGNAL) {
                    saw_signal_token = true;
                    let ns = event_loop
                        .dispatch_signals_into(&mut sigs)
                        .expect("dispatch signals");
                    if sigs[..ns]
                        .iter()
                        .any(|s| matches!(s, SignalEvent::ChildExit(_, _)))
                    {
                        saw_child_event = true;
                    }
                    let nz = EventLoop::reap_zombies_into(&mut zombies);
                    for (pid, _) in &zombies[..nz] {
                        reaped_pids.push(pid.as_raw());
                    }
                }
            }

            for mut c in children {
                let _ = c.wait();
            }

            if !saw_signal_token {
                eprintln!("[FAIL] Never received TOKEN_SIGNAL from epoll");
                exit(1);
            }
            if !saw_child_event {
                eprintln!("[FAIL] Never observed SignalEvent::ChildExit from signalfd");
                exit(2);
            }
            for expected_pid in expected_pids {
                if !reaped_pids.contains(&expected_pid) {
                    eprintln!(
                        "[FAIL] PID {} was not reaped in {:?}",
                        expected_pid, reaped_pids
                    );
                    exit(3);
                }
            }
            exit(0);
        }
    }
}

#[test]
fn test_timerfd_nonblocking_integration() {
    let mut event_loop = EventLoop::new().expect("create EventLoop");
    let mut timer = MonotonicTimer::new().expect("create MonotonicTimer");

    timer
        .arm_oneshot(Duration::from_millis(20))
        .expect("arm timer");

    event_loop
        .add_fd(timer.as_borrowed_fd(), TOKEN_TIMER, EpollFlags::EPOLLIN)
        .expect("register timerfd with epoll");

    let tokens = event_loop.poll_events(200).expect("poll epoll for timerfd");
    assert!(
        tokens.contains(&TOKEN_TIMER),
        "Expected TOKEN_TIMER event in epoll"
    );

    let expired = timer.ack().expect("ack timer");
    assert!(expired, "Expected timer to report expiration");
}

#[test]
fn test_single_threaded_invariant() {
    // Fork produces a strictly single-threaded child process even under parallel cargo test.
    match unsafe { fork() }.expect("fork child for single-thread check") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid");
            assert_eq!(status, WaitStatus::Exited(child, 0));
        }
        ForkResult::Child => {
            let _event_loop = EventLoop::new().expect("create EventLoop");
            let _timer = MonotonicTimer::new().expect("create MonotonicTimer");
            let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
            let threads = status
                .lines()
                .find(|l| l.starts_with("Threads:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            if threads == 1 {
                exit(0);
            }
            eprintln!(
                "[FAIL] Expected Threads == 1 after EventLoop+Timer init, got {}",
                threads
            );
            exit(1);
        }
    }
}
