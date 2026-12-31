//! Real forked-child verification tests for fail-closed privilege, Landlock, and Seccomp invariants.

use kurogane_init::sandbox::{
    apply_landlock_sandbox_raw, drop_privileges_fail_closed, exit_code, LandlockSandbox,
};
use kurogane_init::seccomp;
use nix::sys::signal::Signal;
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{fork, ForkResult};
use std::collections::HashSet;

#[test]
fn test_drop_privileges_refuses_root_target() {
    assert!(drop_privileges_fail_closed(0, 1000).is_err());
    assert!(drop_privileges_fail_closed(1000, 0).is_err());
    assert!(drop_privileges_fail_closed(0, 0).is_err());
}

#[test]
fn test_fail_closed_error_codes_are_unique_and_distinct() {
    let codes = [
        exit_code::PRIVILEGE_RETAINED_ROOT,
        exit_code::PRIVILEGE_SETUID_FAILED,
        exit_code::PRIVILEGE_SETGID_FAILED,
        exit_code::PRIVILEGE_SETGROUPS_FAILED,
        exit_code::PRIVILEGE_SECCOMP_FAILED,
        exit_code::PRIVILEGE_LANDLOCK_FAILED,
    ];

    let mut seen = HashSet::new();
    for code in codes {
        assert!((122..=127).contains(&code));
        assert!(
            seen.insert(code),
            "Duplicate fail-closed exit code: {}",
            code
        );
    }
}

#[test]
fn test_landlock_raw_fails_closed_on_missing_required_path() {
    let abi = LandlockSandbox::abi_version();
    assert!(
        abi > 0 || abi == -libc::ENOSYS || abi == -libc::EOPNOTSUPP,
        "Unexpected Landlock ABI probe return: {}",
        abi
    );

    match unsafe { fork() }.expect("fork child for Landlock probe") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid");
            assert_eq!(status, WaitStatus::Exited(child, 0));
        }
        ForkResult::Child => {
            let missing = c"/nonexistent_kurogane_required_dir_xyz";
            let rc = unsafe { apply_landlock_sandbox_raw(&[missing.as_ptr()]) };
            if rc < 0 {
                unsafe { libc::_exit(0) };
            }
            unsafe { libc::_exit(1) };
        }
    }
}

#[test]
fn test_seccomp_tightened_rules_in_forked_child() {
    // 1. unshare(CLONE_NEWUSER) must be killed by SIGSYS
    match unsafe { fork() }.expect("fork unshare") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid unshare");
            assert!(
                matches!(status, WaitStatus::Signaled(p, Signal::SIGSYS, _) if p == child),
                "Expected SIGSYS kill, got {:?}",
                status
            );
        }
        ForkResult::Child => {
            if seccomp::apply_appliance_confinement().is_err() {
                unsafe { libc::_exit(2) };
            }
            unsafe { libc::syscall(libc::SYS_unshare, libc::CLONE_NEWUSER) };
            unsafe { libc::_exit(3) };
        }
    }

    // 2. clone(CLONE_NEWUSER) must be killed by SIGSYS
    match unsafe { fork() }.expect("fork clone_newuser") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid clone_newuser");
            assert!(
                matches!(status, WaitStatus::Signaled(p, Signal::SIGSYS, _) if p == child),
                "Expected SIGSYS kill, got {:?}",
                status
            );
        }
        ForkResult::Child => {
            if seccomp::apply_appliance_confinement().is_err() {
                unsafe { libc::_exit(2) };
            }
            unsafe { libc::syscall(libc::SYS_clone, libc::CLONE_NEWUSER as libc::c_ulong, 0) };
            unsafe { libc::_exit(3) };
        }
    }

    // 3. clone3 must return ENOSYS
    match unsafe { fork() }.expect("fork clone3") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid clone3");
            assert_eq!(status, WaitStatus::Exited(child, 0));
        }
        ForkResult::Child => {
            if seccomp::apply_appliance_confinement().is_err() {
                unsafe { libc::_exit(2) };
            }
            let rc = unsafe { libc::syscall(libc::SYS_clone3, std::ptr::null::<u8>(), 0usize) };
            if rc == -1 && nix::errno::Errno::last_raw() == libc::ENOSYS {
                unsafe { libc::_exit(0) };
            }
            unsafe { libc::_exit(4) };
        }
    }

    // 4. ioctl(TIOCSTI) must be killed by SIGSYS
    match unsafe { fork() }.expect("fork tiocsti") {
        ForkResult::Parent { child } => {
            let status = waitpid(child, None).expect("waitpid tiocsti");
            assert!(
                matches!(status, WaitStatus::Signaled(p, Signal::SIGSYS, _) if p == child),
                "Expected SIGSYS kill, got {:?}",
                status
            );
        }
        ForkResult::Child => {
            if seccomp::apply_appliance_confinement().is_err() {
                unsafe { libc::_exit(2) };
            }
            let mut b = 0u8;
            unsafe {
                libc::syscall(
                    libc::SYS_ioctl,
                    -1,
                    seccomp::IOCTL_TIOCSTI as libc::c_ulong,
                    &mut b as *mut u8,
                )
            };
            unsafe { libc::_exit(3) };
        }
    }
}
