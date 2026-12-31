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
/// 1. When running as root, drops all capabilities from the bounding set (`PR_CAPBSET_DROP`)
///    when `CAP_SETPCAP` is held, and clears supplementary groups via `setgroups(0, NULL)`.
/// 2. `setresgid(target_gid, target_gid, target_gid)` and `setresuid(target_uid, target_uid, target_uid)` must succeed.
/// 3. `getresuid`/`getresgid` must confirm real, effective, and saved IDs all equal target (and are non-zero).
/// 4. Capability Zeroing: `capset` must succeed and `capget` must confirm effective/permitted/inheritable sets are all 0.
/// 5. Sets `PR_SET_DUMPABLE=0` to block ptrace/core-dump inspection of the sandboxed process.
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

        // 0. Drop capability bounding set before relinquishing CAP_SETPCAP (when held).
        let mut pre_hdr = CapUserHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut pre_data = [CapUserData::default(); 2];
        let has_setpcap = libc::syscall(
            libc::SYS_capget,
            &mut pre_hdr as *mut CapUserHeader as *mut libc::c_void,
            pre_data.as_mut_ptr() as *mut libc::c_void,
        ) == 0
            && (pre_data[0].effective & (1 << 8)) != 0; // CAP_SETPCAP == 8
        if has_setpcap {
            for cap in 0..=63i32 {
                let present = libc::prctl(libc::PR_CAPBSET_READ, cap as libc::c_ulong, 0, 0, 0);
                if present > 0 {
                    if libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) != 0 {
                        libc::_exit(exit_code::PRIVILEGE_RETAINED_ROOT);
                    }
                } else if present < 0 {
                    break; // Reached beyond kernel cap_last_cap
                }
            }
        }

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

        // 6. Disallow ptrace attach & core dumps on the dropped-privilege process.
        if libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) != 0 {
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

// Scoped Landlock permission profiles (masked against negotiated kernel ABI flags).
pub const LANDLOCK_RO_EXEC_FS: u64 =
    LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR;

/// Writable data/runtime directory access: strictly excludes EXECUTE, MAKE_CHAR, MAKE_BLOCK, and IOCTL_DEV.
pub const LANDLOCK_DATA_RW_FS: u64 = LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_DIR
    | LANDLOCK_ACCESS_FS_REMOVE_FILE
    | LANDLOCK_ACCESS_FS_MAKE_DIR
    | LANDLOCK_ACCESS_FS_MAKE_REG
    | LANDLOCK_ACCESS_FS_MAKE_SOCK
    | LANDLOCK_ACCESS_FS_MAKE_FIFO
    | LANDLOCK_ACCESS_FS_MAKE_SYM
    | LANDLOCK_ACCESS_FS_REFER
    | LANDLOCK_ACCESS_FS_TRUNCATE;

/// Runtime IPC/tmp directory access: same least-privilege boundary (no EXECUTE, device creation, or IOCTL_DEV).
pub const LANDLOCK_RUNTIME_DIR_FS: u64 = LANDLOCK_DATA_RW_FS;

/// Device node access (`/dev`): RW + IOCTL_DEV for DRM/evdev/ALSA, strictly no EXECUTE, MAKE_*, or REMOVE_*.
pub const LANDLOCK_DEV_RW_FS: u64 = LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_DIR
    | LANDLOCK_ACCESS_FS_TRUNCATE
    | LANDLOCK_ACCESS_FS_IOCTL_DEV;

/// Socket client connect directory access (e.g. proxy connecting to `/run/kurogane-comp/wayland-0`).
pub const LANDLOCK_SOCK_CONNECT_FS: u64 =
    LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_READ_DIR;

/// Raw async-signal-safe path rule descriptor for `apply_landlock_rules_raw`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LandlockPathRuleRaw {
    pub path: *const libc::c_char,
    pub allowed_access: u64,
    pub required: bool,
}

/// Adaptive Landlock ABI dynamic negotiator.
pub struct LandlockNegotiator;

impl LandlockNegotiator {
    /// Queries the Landlock ABI version supported by the host kernel.
    /// Returns a positive ABI version, or negative errno (`-ENOSYS`, `-EOPNOTSUPP`, etc.) if unavailable.
    pub fn probe_abi() -> i32 {
        let res = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if res < 0 {
            let errno = nix::errno::Errno::last_raw();
            if errno > 0 {
                -errno
            } else {
                -libc::ENOSYS
            }
        } else {
            res as i32
        }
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

/// Configures User Namespace (CLONE_NEWUSER) with UID/GID mapping.
/// When invoked as root (`euid == 0`), maps both `0 -> 0` and `inside_uid -> inside_uid`
/// so `drop_privileges_fail_closed` retains `CAP_SETUID`/`CAP_SETGID` to drop cleanly
/// (falling back to single-ID `inside_uid -> 0` if parent userns lacks subordinate IDs).
/// Fails closed if `unshare` or writing `uid_map`/`gid_map` fails.
pub fn setup_user_namespace(inside_uid: u32, inside_gid: u32) -> Result<(), KuroganeError> {
    let host_uid = unsafe { libc::geteuid() };
    let host_gid = unsafe { libc::getegid() };

    // 1. Unshare user namespace
    unshare(CloneFlags::CLONE_NEWUSER)
        .map_err(|_| KuroganeError::SandboxError("unshare(CLONE_NEWUSER) failed"))?;

    if host_uid == 0 && host_gid == 0 && inside_uid != 0 && inside_gid != 0 {
        // Attempt identity mapping for both root (0) and target (inside_uid) so
        // drop_privileges_fail_closed can call setgroups(0, NULL) and setresuid/setresgid.
        let uid_dual = format!("0 0 1\n{} {} 1\n", inside_uid, inside_uid);
        let gid_dual = format!("0 0 1\n{} {} 1\n", inside_gid, inside_gid);
        if fs::write("/proc/self/uid_map", &uid_dual).is_ok()
            && fs::write("/proc/self/gid_map", &gid_dual).is_ok()
        {
            return Ok(());
        }
    }

    // 2. Deny setgroups to allow unprivileged GID mapping (and restricted container root fallback).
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
    /// Returns a positive ABI version, or negative errno if unsupported.
    pub fn abi_version() -> i32 {
        LandlockNegotiator::probe_abi()
    }

    /// Applies Landlock confinement with explicit per-path access flags.
    pub fn restrict_path_rules(rules: &[(&str, u64)]) -> Result<(), KuroganeError> {
        let mut c_paths = Vec::with_capacity(rules.len());
        for (p, _) in rules {
            c_paths.push(
                CString::new(*p)
                    .map_err(|_| KuroganeError::SandboxError("Invalid Landlock allowed path"))?,
            );
        }
        let raw_rules: Vec<LandlockPathRuleRaw> = c_paths
            .iter()
            .zip(rules.iter())
            .map(|(cp, (_, access))| LandlockPathRuleRaw {
                path: cp.as_ptr(),
                allowed_access: *access,
                required: true,
            })
            .collect();

        let ret = unsafe { apply_landlock_rules_raw(&raw_rules) };
        if ret == -libc::ENOSYS || ret == -libc::EOPNOTSUPP {
            return Err(KuroganeError::SandboxError(
                "Landlock LSM unsupported on host kernel (fail-closed)",
            ));
        }
        if ret < 0 {
            return Err(KuroganeError::SandboxError(
                "Failed to apply Landlock filesystem confinement rules",
            ));
        }
        Ok(())
    }

    /// Attempts to apply Landlock path restrictions to current process.
    /// Grants read-only+exec access to `/` and least-privilege RW (no EXECUTE/MAKE_CHAR/MAKE_BLOCK/IOCTL_DEV)
    /// access only to `allowed_rw_paths`.
    /// Fails closed if the kernel does not support Landlock or rule installation fails.
    pub fn restrict_paths(allowed_rw_paths: &[&str]) -> Result<(), KuroganeError> {
        let rules: Vec<(&str, u64)> = allowed_rw_paths
            .iter()
            .map(|p| (*p, LANDLOCK_DATA_RW_FS))
            .collect();
        Self::restrict_path_rules(&rules)
    }
}

/// ASYNC-SIGNAL-SAFE: Applies Landlock confinement with explicit per-path access flags.
/// Fails closed (`< 0`) if Landlock is unsupported, any required path cannot be opened, or any rule fails.
///
/// # Safety
/// The caller must ensure that every non-null `path` pointer in `rules` is a valid NUL-terminated C string.
#[inline]
pub unsafe fn apply_landlock_rules_raw(rules: &[LandlockPathRuleRaw]) -> i32 {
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

    // 1. Read-only + execute access to root "/"
    let root_path = c"/".as_ptr();
    let root_fd = libc::open(root_path, libc::O_PATH | libc::O_CLOEXEC);
    if root_fd < 0 {
        libc::close(ruleset_fd);
        return -1;
    }
    let root_rule = LandlockPathBeneathAttr {
        allowed_access: policy.handled_access_fs & LANDLOCK_RO_EXEC_FS,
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

    // 2. Scoped per-path rules (fail closed if a required path is missing/inaccessible)
    for rule_spec in rules {
        if rule_spec.path.is_null() {
            if rule_spec.required {
                libc::close(ruleset_fd);
                return -libc::EINVAL;
            }
            continue;
        }
        let fd = libc::open(rule_spec.path, libc::O_PATH | libc::O_CLOEXEC);
        if fd < 0 {
            if rule_spec.required {
                libc::close(ruleset_fd);
                return -libc::ENOENT;
            }
            continue;
        }
        let masked_access = policy.handled_access_fs & rule_spec.allowed_access;
        if masked_access == 0 {
            libc::close(fd);
            libc::close(ruleset_fd);
            return -libc::EINVAL;
        }
        let rule = LandlockPathBeneathAttr {
            allowed_access: masked_access,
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

/// ASYNC-SIGNAL-SAFE: Grants least-privilege data RW access (no EXECUTE/MAKE_CHAR/MAKE_BLOCK/IOCTL_DEV)
/// to every required path in `rw_paths`. Fails closed on any missing or null path.
///
/// # Safety
/// The caller must ensure that `rw_paths` contains valid pointers to null-terminated C strings.
#[inline]
pub unsafe fn apply_landlock_sandbox_raw(rw_paths: &[*const libc::c_char]) -> i32 {
    const MAX_STACK_RULES: usize = 16;
    if rw_paths.len() > MAX_STACK_RULES {
        return -libc::E2BIG;
    }
    let mut rules = [LandlockPathRuleRaw {
        path: std::ptr::null(),
        allowed_access: 0,
        required: true,
    }; MAX_STACK_RULES];
    for (i, &path) in rw_paths.iter().enumerate() {
        rules[i] = LandlockPathRuleRaw {
            path,
            allowed_access: LANDLOCK_DATA_RW_FS,
            required: true,
        };
    }
    apply_landlock_rules_raw(&rules[..rw_paths.len()])
}

/// Drops process into full defense-in-depth isolation:
/// 1. User Namespace mapping (UID 1000)
/// 2. Atomic fail-closed privilege drop (with bounding set drop & dumpable=0)
/// 3. Least-privilege Landlock path restriction (`data_path` and `/run/user/1000` only)
/// 4. Tightened Seccomp-BPF filter
pub fn enter_sandbox(uid: u32, gid: u32, data_path: &str) -> Result<(), KuroganeError> {
    // 1. User namespace
    setup_user_namespace(uid, gid)?;

    // 2. Atomic fail-closed privilege drop
    drop_privileges_fail_closed(uid, gid)?;

    // 3. Adaptive Landlock filesystem confinement (least-privilege per path)
    let mut rules = vec![(data_path, LANDLOCK_DATA_RW_FS)];
    if std::path::Path::new("/run/user/1000").exists() {
        rules.push(("/run/user/1000", LANDLOCK_RUNTIME_DIR_FS));
    }
    LandlockSandbox::restrict_path_rules(&rules)?;

    // 4. Tightened Seccomp-BPF filter
    crate::seccomp::apply_appliance_confinement()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_landlock_probe_safety() {
        let abi = LandlockSandbox::abi_version();
        assert!(
            abi > 0 || abi == -libc::ENOSYS || abi == -libc::EOPNOTSUPP,
            "Unexpected Landlock ABI probe return: {}",
            abi
        );
    }

    #[test]
    fn test_landlock_negotiator_adaptive_policy() {
        let policy = LandlockNegotiator::negotiate();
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
        // Least-privilege profiles must never grant EXECUTE, MAKE_CHAR, MAKE_BLOCK, or IOCTL_DEV on data/runtime dirs
        assert_eq!(LANDLOCK_DATA_RW_FS & LANDLOCK_ACCESS_FS_EXECUTE, 0);
        assert_eq!(LANDLOCK_DATA_RW_FS & LANDLOCK_ACCESS_FS_MAKE_CHAR, 0);
        assert_eq!(LANDLOCK_DATA_RW_FS & LANDLOCK_ACCESS_FS_MAKE_BLOCK, 0);
        assert_eq!(LANDLOCK_DATA_RW_FS & LANDLOCK_ACCESS_FS_IOCTL_DEV, 0);
        assert_eq!(LANDLOCK_DEV_RW_FS & LANDLOCK_ACCESS_FS_EXECUTE, 0);
        assert_eq!(LANDLOCK_DEV_RW_FS & LANDLOCK_ACCESS_FS_MAKE_CHAR, 0);
        assert_eq!(LANDLOCK_DEV_RW_FS & LANDLOCK_ACCESS_FS_MAKE_BLOCK, 0);
    }

    #[test]
    fn test_fail_closed_privilege_drop_invariants() {
        assert!(drop_privileges_fail_closed(0, 1000).is_err());
        assert!(drop_privileges_fail_closed(1000, 0).is_err());
    }
}
