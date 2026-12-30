//! Appliance Sandboxing: User Namespaces & Landlock LSM Confinement
//! Drops all host privileges and binds the application strictly to its data envelope.

use crate::KuroganeError;
use nix::sched::{unshare, CloneFlags};
use std::ffi::CString;
use std::fs;

pub mod exit_code {
    pub const PRIVILEGE_RETAINED_ROOT: i32 = 122;
    pub const PRIVILEGE_SETUID_FAILED: i32 = 123;
    pub const PRIVILEGE_SETGID_FAILED: i32 = 124;
    pub const PRIVILEGE_SETGROUPS_FAILED: i32 = 125;
    pub const PRIVILEGE_SECCOMP_FAILED: i32 = 126;
    pub const PRIVILEGE_LANDLOCK_FAILED: i32 = 127;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const LINUX_CAPABILITY_VERSION_3: u32 = 0x20080522;

/// Formally drops all privileges to target_uid and target_gid with atomic fail-closed exit.
///
/// Invariants:
/// 1. When running as root, `setgroups(0, NULL)` must succeed.
/// 2. `setresgid(target_gid, target_gid, target_gid)` and `setresuid(target_uid, target_uid, target_uid)` must succeed.
/// 3. `getresuid`/`getresgid` must confirm real, effective, and saved IDs all equal target (and are non-zero).
/// 4. Capability Zeroing: `capset` must succeed and `capget` must confirm effective/permitted/inheritable sets are all 0.
///    If ANY invariant is violated, `libc::_exit()` is invoked immediately with a designated fail-closed exit code.
pub fn drop_privileges_fail_closed(target_uid: u32, target_gid: u32) -> Result<(), KuroganeError> {
    if target_uid == 0 || target_gid == 0 {
        return Err(KuroganeError::SandboxError(
            "Refusing to drop privileges to UID/GID 0",
        ));
    }

    unsafe {
        let initial_uid = libc::getuid();
        let initial_euid = libc::geteuid();
        let is_privileged = initial_uid == 0 || initial_euid == 0;

        // 1. Clear supplementary groups
        if is_privileged && libc::setgroups(0, std::ptr::null()) != 0 {
            libc::_exit(exit_code::PRIVILEGE_SETGROUPS_FAILED);
        }

        // 2. Set real, effective, and saved GID
        if is_privileged && libc::setresgid(target_gid, target_gid, target_gid) != 0 {
            libc::_exit(exit_code::PRIVILEGE_SETGID_FAILED);
        }

        // 3. Set real, effective, and saved UID
        if is_privileged && libc::setresuid(target_uid, target_uid, target_uid) != 0 {
            libc::_exit(exit_code::PRIVILEGE_SETUID_FAILED);
        }

        // 4. Full real/effective/saved verification
        let (mut ruid, mut euid, mut suid) = (0u32, 0u32, 0u32);
        let (mut rgid, mut egid, mut sgid) = (0u32, 0u32, 0u32);
        if libc::getresuid(&mut ruid, &mut euid, &mut suid) != 0
            || libc::getresgid(&mut rgid, &mut egid, &mut sgid) != 0
        {
            libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
        }

        if ruid == 0
            || euid == 0
            || suid == 0
            || rgid == 0
            || egid == 0
            || sgid == 0
            || ruid != target_uid
            || euid != target_uid
            || suid != target_uid
            || rgid != target_gid
            || egid != target_gid
            || sgid != target_gid
        {
            libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
        }

        // 5. Capability Zeroing: Clear all capabilities via capset, then verify via capget
        let mut hdr = CapUserHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let zero_data = [CapUserData::default(); 2];
        let set_ret = libc::syscall(
            libc::SYS_capset,
            &hdr as *const CapUserHeader as *const libc::c_void,
            zero_data.as_ptr() as *const libc::c_void,
        );
        if set_ret != 0 && is_privileged {
            libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
        }

        let mut data = [CapUserData::default(); 2];
        let cap_ret = libc::syscall(
            libc::SYS_capget,
            &mut hdr as *mut CapUserHeader as *mut libc::c_void,
            data.as_mut_ptr() as *mut libc::c_void,
        );

        if cap_ret != 0 {
            libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
        }
        if data[0].effective != 0
            || data[1].effective != 0
            || data[0].permitted != 0
            || data[1].permitted != 0
            || data[0].inheritable != 0
            || data[1].inheritable != 0
        {
            libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
        }
    }

    Ok(())
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LandlockRulesetAttr {
    pub handled_access_fs: u64,
    pub handled_access_net: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct LandlockPathBeneathAttr {
    pub allowed_access: u64,
    pub parent_fd: i32,
}

pub const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
pub const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
pub const LANDLOCK_RULE_NET_PORT: u32 = 2;

// Landlock FS access flags
pub const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
// ABI v2
pub const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
// ABI v3
pub const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
// ABI v5
pub const LANDLOCK_ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;

// Landlock Net access flags (ABI v4)
pub const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
pub const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

pub const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
pub const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
pub const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

/// Negotiated Landlock policy profile matching kernel capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LandlockPolicy {
    pub abi_version: i32,
    pub handled_access_fs: u64,
    pub handled_access_net: u64,
}

/// Adaptive Landlock ABI dynamic negotiator.
pub struct LandlockNegotiator;

impl LandlockNegotiator {
    /// Queries the Landlock ABI version supported by the host kernel.
    pub fn probe_abi() -> i32 {
        let res = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        res as i32
    }

    /// Dynamically negotiates the maximum available LSM feature set based on kernel ABI.
    pub fn negotiate() -> LandlockPolicy {
        let abi = Self::probe_abi();
        if abi <= 0 {
            return LandlockPolicy {
                abi_version: 0,
                handled_access_fs: 0,
                handled_access_net: 0,
            };
        }

        // Base ABI v1 access flags
        let mut fs_flags: u64 = (1 << 13) - 1;
        // Do NOT set handled_access_net without explicit LANDLOCK_RULE_NET_PORT rules:
        // on kernels >= 6.7 (ABI v4+), setting BIND_TCP/CONNECT_TCP with zero port rules
        // silently blocks all TCP networking for appliances (browsers, git, curl).
        let net_flags: u64 = 0;

        if abi >= 2 {
            fs_flags |= LANDLOCK_ACCESS_FS_REFER;
        }
        if abi >= 3 {
            fs_flags |= LANDLOCK_ACCESS_FS_TRUNCATE;
        }
        if abi >= 5 {
            fs_flags |= LANDLOCK_ACCESS_FS_IOCTL_DEV;
        }

        LandlockPolicy {
            abi_version: abi,
            handled_access_fs: fs_flags,
            handled_access_net: net_flags,
        }
    }
}

/// Configures unprivileged User Namespace (CLONE_NEWUSER) with unprivileged UID/GID mapping.
/// Fails closed if `unshare` or writing `setgroups`/`uid_map`/`gid_map` fails.
pub fn setup_user_namespace(inside_uid: u32, inside_gid: u32) -> Result<(), KuroganeError> {
    let host_uid = unsafe { libc::geteuid() };
    let host_gid = unsafe { libc::getegid() };

    // 1. Unshare user namespace
    unshare(CloneFlags::CLONE_NEWUSER)
        .map_err(|_| KuroganeError::SandboxError("unshare(CLONE_NEWUSER) failed"))?;

    // 2. Deny setgroups to allow unprivileged GID mapping
    fs::write("/proc/self/setgroups", "deny")
        .map_err(|_| KuroganeError::SandboxError("Failed to write /proc/self/setgroups"))?;

    // 3. Map UID: inside_uid host_uid count
    fs::write(
        "/proc/self/uid_map",
        format!("{} {} 1\n", inside_uid, host_uid),
    )
    .map_err(|_| KuroganeError::SandboxError("Failed to write /proc/self/uid_map"))?;

    // 4. Map GID: inside_gid host_gid count
    fs::write(
        "/proc/self/gid_map",
        format!("{} {} 1\n", inside_gid, host_gid),
    )
    .map_err(|_| KuroganeError::SandboxError("Failed to write /proc/self/gid_map"))?;

    Ok(())
}

/// Linux Landlock LSM wrapper for path-based filesystem confinement.
pub struct LandlockSandbox;

impl LandlockSandbox {
    /// Queries the Landlock ABI version supported by the running kernel.
    /// Returns 0 or negative if unsupported.
    pub fn abi_version() -> i32 {
        let res = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        res as i32
    }

    /// Attempts to apply Landlock path restrictions to current process.
    /// Grants read-only access to `/` and read-write access only to `allowed_rw_paths`.
    /// Fails closed if the kernel does not support Landlock or rule installation fails.
    pub fn restrict_paths(allowed_rw_paths: &[&str]) -> Result<(), KuroganeError> {
        let policy = LandlockNegotiator::negotiate();
        if policy.abi_version <= 0 {
            return Err(KuroganeError::SandboxError(
                "Landlock LSM unsupported on host kernel (fail-closed)",
            ));
        }

        let attr = LandlockRulesetAttr {
            handled_access_fs: policy.handled_access_fs,
            handled_access_net: policy.handled_access_net,
        };

        let attr_size = if policy.handled_access_net != 0 && policy.abi_version >= 4 {
            std::mem::size_of::<LandlockRulesetAttr>()
        } else {
            8 // 8 bytes for handled_access_fs only (compatible with ABI v1-v5)
        };

        let ruleset_fd = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                &attr as *const LandlockRulesetAttr as *const libc::c_void,
                attr_size,
                0,
            )
        };

        if ruleset_fd < 0 {
            return Err(KuroganeError::SandboxError(
                "Failed to create Landlock ruleset",
            ));
        }

        let handled_fs = policy.handled_access_fs;

        // 1. Grant read-only access to root filesystem
        let read_access = handled_fs
            & (LANDLOCK_ACCESS_FS_EXECUTE
                | LANDLOCK_ACCESS_FS_READ_FILE
                | LANDLOCK_ACCESS_FS_READ_DIR);
        let root_path =
            CString::new("/").map_err(|_| KuroganeError::SandboxError("Invalid root path"))?;
        let root_fd = unsafe { libc::open(root_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if root_fd < 0 {
            unsafe { libc::close(ruleset_fd as i32) };
            return Err(KuroganeError::SandboxError("Failed to open / for Landlock"));
        }
        let root_rule = LandlockPathBeneathAttr {
            allowed_access: read_access,
            parent_fd: root_fd,
        };
        let root_add = unsafe {
            libc::syscall(
                SYS_LANDLOCK_ADD_RULE,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &root_rule as *const LandlockPathBeneathAttr as *const libc::c_void,
                0,
            )
        };
        unsafe { libc::close(root_fd) };
        if root_add != 0 {
            unsafe { libc::close(ruleset_fd as i32) };
            return Err(KuroganeError::SandboxError(
                "Failed to add Landlock read-only root rule",
            ));
        }

        // 2. Grant full read-write access to explicitly allowed paths
        for path in allowed_rw_paths {
            let c_path = CString::new(*path)
                .map_err(|_| KuroganeError::SandboxError("Invalid Landlock allowed path"))?;
            let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
            if fd < 0 {
                unsafe { libc::close(ruleset_fd as i32) };
                return Err(KuroganeError::SandboxError(
                    "Failed to open allowed RW path for Landlock",
                ));
            }
            let rule = LandlockPathBeneathAttr {
                allowed_access: handled_fs,
                parent_fd: fd,
            };
            let add_ret = unsafe {
                libc::syscall(
                    SYS_LANDLOCK_ADD_RULE,
                    ruleset_fd,
                    LANDLOCK_RULE_PATH_BENEATH,
                    &rule as *const LandlockPathBeneathAttr as *const libc::c_void,
                    0,
                )
            };
            unsafe { libc::close(fd) };
            if add_ret != 0 {
                unsafe { libc::close(ruleset_fd as i32) };
                return Err(KuroganeError::SandboxError(
                    "Failed to add Landlock RW rule",
                ));
            }
        }

        // 3. Enforce lockdown: require no_new_privs, then restrict_self
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                libc::close(ruleset_fd as i32);
                return Err(KuroganeError::SandboxError(
                    "Failed to set PR_SET_NO_NEW_PRIVS for Landlock",
                ));
            }
            let ret = libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0);
            libc::close(ruleset_fd as i32);
            if ret != 0 {
                return Err(KuroganeError::HardwareError(
                    "Failed to apply landlock_restrict_self",
                ));
            }
        }

        Ok(())
    }
}

/// ASYNC-SIGNAL-SAFE: Zero heap allocations, zero locks, pure stack-allocated raw syscalls.
/// Fails closed: returns 0 only when Landlock confinement is fully enforced, negative on any error.
///
/// # Safety
/// The caller must ensure that `rw_paths` contains valid pointers to null-terminated C strings.
#[inline]
pub unsafe fn apply_landlock_sandbox_raw(rw_paths: &[*const libc::c_char]) -> i32 {
    let policy = LandlockNegotiator::negotiate();
    if policy.abi_version <= 0 {
        return -libc::ENOSYS;
    }

    let attr = LandlockRulesetAttr {
        handled_access_fs: policy.handled_access_fs,
        handled_access_net: policy.handled_access_net,
    };
    let attr_size = if policy.handled_access_net != 0 && policy.abi_version >= 4 {
        std::mem::size_of::<LandlockRulesetAttr>()
    } else {
        8
    };

    let ruleset_fd = libc::syscall(
        SYS_LANDLOCK_CREATE_RULESET,
        &attr as *const _ as *const libc::c_void,
        attr_size,
        0,
    ) as i32;

    if ruleset_fd < 0 {
        return -1;
    }

    // 1. Read-only access to root "/"
    let root_path = c"/".as_ptr();
    let root_fd = libc::open(root_path, libc::O_PATH | libc::O_CLOEXEC);
    if root_fd < 0 {
        libc::close(ruleset_fd);
        return -1;
    }
    let root_rule = LandlockPathBeneathAttr {
        allowed_access: LANDLOCK_ACCESS_FS_EXECUTE
            | LANDLOCK_ACCESS_FS_READ_FILE
            | LANDLOCK_ACCESS_FS_READ_DIR,
        parent_fd: root_fd,
    };
    let root_add = libc::syscall(
        SYS_LANDLOCK_ADD_RULE,
        ruleset_fd,
        LANDLOCK_RULE_PATH_BENEATH,
        &root_rule as *const _ as *const libc::c_void,
        0,
    );
    libc::close(root_fd);
    if root_add != 0 {
        libc::close(ruleset_fd);
        return -1;
    }

    // 2. Read-write access to explicit paths
    for &path in rw_paths {
        if path.is_null() {
            continue;
        }
        let fd = libc::open(path, libc::O_PATH | libc::O_CLOEXEC);
        if fd < 0 {
            continue; // Optional mountpoint absent; do not grant unintended access.
        }
        let rule = LandlockPathBeneathAttr {
            allowed_access: policy.handled_access_fs,
            parent_fd: fd,
        };
        let add_ret = libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &rule as *const _ as *const libc::c_void,
            0,
        );
        libc::close(fd);
        if add_ret != 0 {
            libc::close(ruleset_fd);
            return -1;
        }
    }

    // 3. Enforce confinement
    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
        libc::close(ruleset_fd);
        return -1;
    }
    let ret = libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0) as i32;
    libc::close(ruleset_fd);
    ret
}

/// Drops process into full defense-in-depth isolation:
/// 1. User Namespace mapping (UID 1000)
/// 2. Atomic fail-closed privilege drop
/// 3. Landlock path restriction (only data_path and wayland socket dir allowed for writing)
/// 4. Seccomp-BPF banned syscall filter
pub fn enter_sandbox(uid: u32, gid: u32, data_path: &str) -> Result<(), KuroganeError> {
    // 1. User namespace
    setup_user_namespace(uid, gid)?;

    // 2. Atomic fail-closed privilege drop
    drop_privileges_fail_closed(uid, gid)?;

    // 3. Adaptive Landlock filesystem confinement
    LandlockSandbox::restrict_paths(&[data_path, "/run/user/1000"])?;

    // 4. Seccomp-BPF filter
    crate::seccomp::apply_appliance_confinement()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_landlock_probe_safety() {
        let abi = LandlockSandbox::abi_version();
        println!("Detected Landlock ABI version: {}", abi);
        assert!(abi >= 0);
    }

    #[test]
    fn test_landlock_negotiator_adaptive_policy() {
        let policy = LandlockNegotiator::negotiate();
        println!("Negotiated Landlock policy: {:?}", policy);
        assert!(policy.abi_version >= 0);
        if policy.abi_version >= 1 {
            assert!(policy.handled_access_fs & LANDLOCK_ACCESS_FS_EXECUTE != 0);
            assert!(policy.handled_access_fs & LANDLOCK_ACCESS_FS_READ_FILE != 0);
        }
        if policy.abi_version >= 2 {
            assert!(policy.handled_access_fs & LANDLOCK_ACCESS_FS_REFER != 0);
        }
        if policy.abi_version >= 3 {
            assert!(policy.handled_access_fs & LANDLOCK_ACCESS_FS_TRUNCATE != 0);
        }
    }

    #[test]
    fn test_fail_closed_privilege_drop_invariants() {
        let cur_uid = unsafe { libc::getuid() };
        let cur_gid = unsafe { libc::getgid() };

        let res = drop_privileges_fail_closed(cur_uid, cur_gid);
        assert!(res.is_ok());
    }
}
