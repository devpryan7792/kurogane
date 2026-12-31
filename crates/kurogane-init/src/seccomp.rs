//! Seccomp-BPF Kernel Syscall Confinement Engine
//! Compiles and installs strict Linux seccomp-bpf filters to enforce
//! the principle of least privilege on cartridge runtimes.

use crate::KuroganeError;
use libc::{
    c_void, prctl, sock_filter, sock_fprog, BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET,
    BPF_W, PR_SET_NO_NEW_PRIVS, PR_SET_SECCOMP, SECCOMP_MODE_FILTER, SECCOMP_RET_ALLOW,
    SECCOMP_RET_KILL_PROCESS,
};

/// Linux AUDIT_ARCH identifiers
pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e; // (EM_X86_64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE)
pub const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7; // (EM_AARCH64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE)
pub const AUDIT_ARCH_RISCV64: u32 = 0xc000_00f3; // (EM_RISCV | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE)

#[cfg(target_arch = "x86_64")]
pub const NATIVE_AUDIT_ARCH: u32 = AUDIT_ARCH_X86_64;

#[cfg(target_arch = "aarch64")]
pub const NATIVE_AUDIT_ARCH: u32 = AUDIT_ARCH_AARCH64;

#[cfg(target_arch = "riscv64")]
pub const NATIVE_AUDIT_ARCH: u32 = AUDIT_ARCH_RISCV64;

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
pub const NATIVE_AUDIT_ARCH: u32 = AUDIT_ARCH_X86_64;

/// x32 ABI syscall bit on x86_64 Linux (x32 shares AUDIT_ARCH_X86_64).
pub const X32_SYSCALL_BIT: u32 = 0x4000_0000;

// Syscall numbers per architecture
#[cfg(target_arch = "x86_64")]
pub const SYS_PTRACE: u32 = 101;
#[cfg(target_arch = "x86_64")]
pub const SYS_REBOOT: u32 = 169;
#[cfg(target_arch = "x86_64")]
pub const SYS_KEYCTL: u32 = 250;
#[cfg(target_arch = "x86_64")]
pub const SYS_ADD_KEY: u32 = 248;
#[cfg(target_arch = "x86_64")]
pub const SYS_REQUEST_KEY: u32 = 249;
#[cfg(target_arch = "x86_64")]
pub const SYS_BPF: u32 = 321;
#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_SETUP: u32 = 425;
#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_ENTER: u32 = 426;
#[cfg(target_arch = "x86_64")]
pub const SYS_IO_URING_REGISTER: u32 = 427;
#[cfg(target_arch = "x86_64")]
pub const SYS_KEXEC_LOAD: u32 = 246;
#[cfg(target_arch = "x86_64")]
pub const SYS_KEXEC_FILE_LOAD: u32 = 320;
#[cfg(target_arch = "x86_64")]
pub const SYS_INIT_MODULE: u32 = 175;
#[cfg(target_arch = "x86_64")]
pub const SYS_FINIT_MODULE: u32 = 313;
#[cfg(target_arch = "x86_64")]
pub const SYS_DELETE_MODULE: u32 = 176;
#[cfg(target_arch = "x86_64")]
pub const SYS_UNSHARE: u32 = 272;
#[cfg(target_arch = "x86_64")]
pub const SYS_SETNS: u32 = 308;
#[cfg(target_arch = "x86_64")]
pub const SYS_USERFAULTFD: u32 = 323;
#[cfg(target_arch = "x86_64")]
pub const SYS_PERF_EVENT_OPEN: u32 = 298;
#[cfg(target_arch = "x86_64")]
pub const SYS_PROCESS_VM_READV: u32 = 310;
#[cfg(target_arch = "x86_64")]
pub const SYS_PROCESS_VM_WRITEV: u32 = 311;
#[cfg(target_arch = "x86_64")]
pub const SYS_MOUNT: u32 = 165;
#[cfg(target_arch = "x86_64")]
pub const SYS_UMOUNT2: u32 = 166;
#[cfg(target_arch = "x86_64")]
pub const SYS_PIVOT_ROOT: u32 = 155;
#[cfg(target_arch = "x86_64")]
pub const SYS_OPEN_BY_HANDLE_AT: u32 = 304;
#[cfg(target_arch = "x86_64")]
pub const SYS_KCMP: u32 = 312;
#[cfg(target_arch = "x86_64")]
pub const SYS_PERSONALITY: u32 = 135;
#[cfg(target_arch = "x86_64")]
pub const SYS_MODIFY_LDT: u32 = 154;
#[cfg(target_arch = "x86_64")]
pub const SYS_SYSLOG: u32 = 103;
#[cfg(target_arch = "x86_64")]
pub const SYS_CLOCK_SETTIME: u32 = 227;
#[cfg(target_arch = "x86_64")]
pub const SYS_SETTIMEOFDAY: u32 = 164;
#[cfg(target_arch = "x86_64")]
pub const SYS_CLONE: u32 = 56;
#[cfg(target_arch = "x86_64")]
pub const SYS_CLONE3: u32 = 435;
#[cfg(target_arch = "x86_64")]
pub const SYS_IOCTL: u32 = 16;
#[cfg(target_arch = "x86_64")]
pub const SYS_PIDFD_GETFD: u32 = 438;
#[cfg(target_arch = "x86_64")]
pub const SYS_FSOPEN: u32 = 430;
#[cfg(target_arch = "x86_64")]
pub const SYS_CHROOT: u32 = 161;
#[cfg(target_arch = "x86_64")]
pub const SYS_SWAPON: u32 = 167;
#[cfg(target_arch = "x86_64")]
pub const SYS_MKNODAT: u32 = 259;
#[cfg(target_arch = "x86_64")]
pub const SYS_FANOTIFY_INIT: u32 = 300;
#[cfg(target_arch = "x86_64")]
pub const SYS_NAME_TO_HANDLE_AT: u32 = 303;

#[cfg(target_arch = "aarch64")]
pub const SYS_PTRACE: u32 = 117;
#[cfg(target_arch = "aarch64")]
pub const SYS_REBOOT: u32 = 142;
#[cfg(target_arch = "aarch64")]
pub const SYS_KEYCTL: u32 = 219;
#[cfg(target_arch = "aarch64")]
pub const SYS_ADD_KEY: u32 = 217;
#[cfg(target_arch = "aarch64")]
pub const SYS_REQUEST_KEY: u32 = 218;
#[cfg(target_arch = "aarch64")]
pub const SYS_BPF: u32 = 280;
#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_SETUP: u32 = 425;
#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_ENTER: u32 = 426;
#[cfg(target_arch = "aarch64")]
pub const SYS_IO_URING_REGISTER: u32 = 427;
#[cfg(target_arch = "aarch64")]
pub const SYS_KEXEC_LOAD: u32 = 104;
#[cfg(target_arch = "aarch64")]
pub const SYS_KEXEC_FILE_LOAD: u32 = 294;
#[cfg(target_arch = "aarch64")]
pub const SYS_INIT_MODULE: u32 = 105;
#[cfg(target_arch = "aarch64")]
pub const SYS_FINIT_MODULE: u32 = 273;
#[cfg(target_arch = "aarch64")]
pub const SYS_DELETE_MODULE: u32 = 106;
#[cfg(target_arch = "aarch64")]
pub const SYS_UNSHARE: u32 = 97;
#[cfg(target_arch = "aarch64")]
pub const SYS_SETNS: u32 = 268;
#[cfg(target_arch = "aarch64")]
pub const SYS_USERFAULTFD: u32 = 282;
#[cfg(target_arch = "aarch64")]
pub const SYS_PERF_EVENT_OPEN: u32 = 241;
#[cfg(target_arch = "aarch64")]
pub const SYS_PROCESS_VM_READV: u32 = 270;
#[cfg(target_arch = "aarch64")]
pub const SYS_PROCESS_VM_WRITEV: u32 = 271;
#[cfg(target_arch = "aarch64")]
pub const SYS_MOUNT: u32 = 40;
#[cfg(target_arch = "aarch64")]
pub const SYS_UMOUNT2: u32 = 39;
#[cfg(target_arch = "aarch64")]
pub const SYS_PIVOT_ROOT: u32 = 41;
#[cfg(target_arch = "aarch64")]
pub const SYS_OPEN_BY_HANDLE_AT: u32 = 265;
#[cfg(target_arch = "aarch64")]
pub const SYS_KCMP: u32 = 272;
#[cfg(target_arch = "aarch64")]
pub const SYS_PERSONALITY: u32 = 92;
#[cfg(target_arch = "aarch64")]
pub const SYS_SYSLOG: u32 = 116;
#[cfg(target_arch = "aarch64")]
pub const SYS_CLOCK_SETTIME: u32 = 112;
#[cfg(target_arch = "aarch64")]
pub const SYS_SETTIMEOFDAY: u32 = 170;
#[cfg(target_arch = "aarch64")]
pub const SYS_CLONE: u32 = 220;
#[cfg(target_arch = "aarch64")]
pub const SYS_CLONE3: u32 = 435;
#[cfg(target_arch = "aarch64")]
pub const SYS_IOCTL: u32 = 29;
#[cfg(target_arch = "aarch64")]
pub const SYS_PIDFD_GETFD: u32 = 438;
#[cfg(target_arch = "aarch64")]
pub const SYS_FSOPEN: u32 = 430;
#[cfg(target_arch = "aarch64")]
pub const SYS_CHROOT: u32 = 51;
#[cfg(target_arch = "aarch64")]
pub const SYS_SWAPON: u32 = 224;
#[cfg(target_arch = "aarch64")]
pub const SYS_MKNODAT: u32 = 33;
#[cfg(target_arch = "aarch64")]
pub const SYS_FANOTIFY_INIT: u32 = 262;
#[cfg(target_arch = "aarch64")]
pub const SYS_NAME_TO_HANDLE_AT: u32 = 264;

/// All Linux namespace-creation flags checked on `clone(2)` `args[0]`:
/// `CLONE_NEWNS | CLONE_NEWCGROUP | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID | CLONE_NEWNET`.
pub const CLONE_ALL_NEWNS_FLAGS: u32 = 0x7E02_0000;
/// `TIOCLINUX` virtual console ioctl checked on `ioctl(2)` `args[1]`.
pub const IOCTL_TIOCLINUX: u32 = 0x541C;

/// `CLONE_NEWUSER` flag checked on `clone(2)` `args[0]`.
pub const CLONE_NEWUSER_FLAG: u32 = 0x1000_0000;
/// `TIOCSTI` terminal injection ioctl checked on `ioctl(2)` `args[1]`.
pub const IOCTL_TIOCSTI: u32 = 0x5412;

/// Offset of `seccomp_data.args[i]` (lower 32 bits on little-endian 64-bit Linux).
const SECCOMP_DATA_ARGS0_LO: u32 = 16;
const SECCOMP_DATA_ARGS1_LO: u32 = 24;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("Unsupported architecture for Kurogane seccomp syscall table");

/// Banned system calls that violate appliance sandboxing invariants.
/// Note: `clone(CLONE_NEWUSER)`, `clone3 -> ENOSYS`, and `ioctl(TIOCSTI)` are enforced
/// in addition by `compile_appliance_bpf_filter()`.
pub const BANNED_SYSCALLS: &[u32] = &[
    SYS_PTRACE,
    SYS_REBOOT,
    SYS_KEYCTL,
    SYS_ADD_KEY,
    SYS_REQUEST_KEY,
    SYS_BPF,
    SYS_IO_URING_SETUP,
    SYS_IO_URING_ENTER,
    SYS_IO_URING_REGISTER,
    SYS_KEXEC_LOAD,
    SYS_KEXEC_FILE_LOAD,
    SYS_INIT_MODULE,
    SYS_FINIT_MODULE,
    SYS_DELETE_MODULE,
    SYS_UNSHARE,
    SYS_SETNS,
    SYS_USERFAULTFD,
    SYS_PERF_EVENT_OPEN,
    SYS_PROCESS_VM_READV,
    SYS_PROCESS_VM_WRITEV,
    SYS_MOUNT,
    SYS_UMOUNT2,
    SYS_PIVOT_ROOT,
    SYS_OPEN_BY_HANDLE_AT,
    SYS_KCMP,
    SYS_PERSONALITY,
    #[cfg(target_arch = "x86_64")]
    SYS_MODIFY_LDT,
    SYS_SYSLOG,
    SYS_CLOCK_SETTIME,
    SYS_SETTIMEOFDAY,
    SYS_PIDFD_GETFD,
    SYS_FSOPEN,
    SYS_CHROOT,
    SYS_SWAPON,
    SYS_MKNODAT,
    SYS_FANOTIFY_INIT,
    SYS_NAME_TO_HANDLE_AT,
];

#[inline]
pub fn bpf_stmt(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

#[inline]
pub fn bpf_jump(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

#[derive(Clone, Copy)]
struct ArgRule {
    nr: u32,
    arg_offset: u32,
    jmp_op: u32,
    value: u32,
    action: u32,
}

/// Fluent BPF bytecode instruction compiler with strict architecture gating.
pub struct BpfProgramBuilder {
    arch: u32,
    rules: Vec<(u32, u32)>,
    arg_rules: Vec<ArgRule>,
    default_action: u32,
}

impl BpfProgramBuilder {
    pub fn new(arch: u32) -> Self {
        Self {
            arch,
            rules: Vec::new(),
            arg_rules: Vec::new(),
            default_action: SECCOMP_RET_KILL_PROCESS,
        }
    }

    pub fn native() -> Self {
        Self::new(NATIVE_AUDIT_ARCH)
    }

    pub fn allow_syscall(mut self, nr: u32) -> Self {
        self.rules.push((nr, SECCOMP_RET_ALLOW));
        self
    }

    pub fn kill_syscall(mut self, nr: u32) -> Self {
        self.rules.push((nr, SECCOMP_RET_KILL_PROCESS));
        self
    }

    pub fn syscall_action(mut self, nr: u32, action: u32) -> Self {
        self.rules.push((nr, action));
        self
    }

    /// Kills the process if `nr` is called with `(args[arg_idx] & mask) != 0`.
    pub fn kill_syscall_if_arg_bitmask(mut self, nr: u32, arg_offset: u32, mask: u32) -> Self {
        self.arg_rules.push(ArgRule {
            nr,
            arg_offset,
            jmp_op: libc::BPF_JSET,
            value: mask,
            action: SECCOMP_RET_KILL_PROCESS,
        });
        self
    }

    /// Kills the process if `nr` is called with `args[arg_idx] == value`.
    pub fn kill_syscall_if_arg_eq(mut self, nr: u32, arg_offset: u32, value: u32) -> Self {
        self.arg_rules.push(ArgRule {
            nr,
            arg_offset,
            jmp_op: BPF_JEQ,
            value,
            action: SECCOMP_RET_KILL_PROCESS,
        });
        self
    }

    pub fn default_action(mut self, action: u32) -> Self {
        self.default_action = action;
        self
    }

    pub fn build(self) -> Vec<sock_filter> {
        let mut filter = vec![
            // 1. Validate architecture (offset 4 of seccomp_data)
            bpf_stmt(BPF_LD | BPF_W | BPF_ABS, 4),
            // If arch == expected_arch, jump over KILL (skip 1), else proceed to KILL (skip 0)
            bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, self.arch, 1, 0),
            bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
            // 2. Load system call number (offset 0 of seccomp_data)
            bpf_stmt(BPF_LD | BPF_W | BPF_ABS, 0),
        ];

        // 2b. On x86_64, reject x32 ABI syscalls (nr >= X32_SYSCALL_BIT) because x32 shares AUDIT_ARCH_X86_64.
        if self.arch == AUDIT_ARCH_X86_64 {
            filter.push(bpf_jump(
                BPF_JMP | libc::BPF_JGE | BPF_K,
                X32_SYSCALL_BIT,
                0,
                1,
            ));
            filter.push(bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS));
        }

        // 3a. Argument-inspected rules (reload syscall nr after arg check so subsequent rules work).
        for rule in self.arg_rules {
            filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, rule.nr, 0, 4));
            filter.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, rule.arg_offset));
            filter.push(bpf_jump(BPF_JMP | rule.jmp_op | BPF_K, rule.value, 0, 1));
            filter.push(bpf_stmt(BPF_RET | BPF_K, rule.action));
            filter.push(bpf_stmt(BPF_LD | BPF_W | BPF_ABS, 0));
        }

        // 3b. Match syscall-number rules
        for (nr, action) in self.rules {
            filter.push(bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, nr, 0, 1));
            filter.push(bpf_stmt(BPF_RET | BPF_K, action));
        }

        // 4. Default policy
        filter.push(bpf_stmt(BPF_RET | BPF_K, self.default_action));

        filter
    }
}

/// Compiles a raw BPF filter for a specific architecture.
pub fn compile_bpf_filter_for_arch(arch: u32, banned: &[u32]) -> Vec<sock_filter> {
    let mut builder = BpfProgramBuilder::new(arch).default_action(SECCOMP_RET_ALLOW);
    for &nr in banned {
        builder = builder.kill_syscall(nr);
    }
    builder.build()
}

/// Compiles a raw BPF bytecode program enforcing strict architecture matching
/// and instant process termination (SECCOMP_RET_KILL_PROCESS) on banned syscalls.
pub fn compile_bpf_filter(banned: &[u32]) -> Vec<sock_filter> {
    compile_bpf_filter_for_arch(NATIVE_AUDIT_ARCH, banned)
}

/// Compiles the full tightened runtime confinement filter:
/// - Rejects foreign architectures and x32 syscalls (`SECCOMP_RET_KILL_PROCESS`).
/// - Kills `BANNED_SYSCALLS` (`unshare`, `setns`, `ptrace`, `mount`, `userfaultfd`, etc.).
/// - Kills `clone()` when `CLONE_NEWUSER` is set in `flags`.
/// - Returns `ENOSYS` on `clone3()` so glibc falls back to inspected `clone()`.
/// - Kills `ioctl()` with `TIOCSTI`.
pub fn compile_appliance_bpf_filter() -> Vec<sock_filter> {
    let mut builder = BpfProgramBuilder::native()
        .default_action(SECCOMP_RET_ALLOW)
        .kill_syscall_if_arg_bitmask(SYS_CLONE, SECCOMP_DATA_ARGS0_LO, CLONE_ALL_NEWNS_FLAGS)
        .kill_syscall_if_arg_eq(SYS_IOCTL, SECCOMP_DATA_ARGS1_LO, IOCTL_TIOCSTI)
        .kill_syscall_if_arg_eq(SYS_IOCTL, SECCOMP_DATA_ARGS1_LO, IOCTL_TIOCLINUX)
        .syscall_action(SYS_CLONE3, libc::SECCOMP_RET_ERRNO | (libc::ENOSYS as u32));
    for &nr in BANNED_SYSCALLS {
        builder = builder.kill_syscall(nr);
    }
    builder.build()
}

/// Standard x86_64 graphical/runtime syscall whitelist helper (opt-in; NOT active by default).
/// Runtime confinement uses `compile_appliance_bpf_filter()` (hardened denylist + arg checks)
/// for cross-arch/desktop compatibility.
#[allow(dead_code)]
pub const STANDARD_GRAPHICAL_WHITELIST: &[u32] = &[
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    28, 32, 33, 35, 39, 41, 42, 43, 44, 45, 46, 47, 48, 49, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60,
    61, 62, 72, 73, 74, 75, 78, 79, 80, 96, 102, 104, 107, 108, 131, 158, 202, 213, 217, 219, 228,
    231, 232, 233, 234, 257, 262, 273, 274, 281, 283, 286, 287, 290, 291, 302, 318, 319, 332, 436,
    439,
];

/// Compiles a raw BPF whitelist program for a specific architecture.
pub fn compile_whitelist_filter_for_arch(arch: u32, whitelist: &[u32]) -> Vec<sock_filter> {
    let mut builder = BpfProgramBuilder::new(arch).default_action(SECCOMP_RET_KILL_PROCESS);
    for &nr in whitelist {
        builder = builder.allow_syscall(nr);
    }
    builder.build()
}

/// Compiles a raw BPF whitelist program: only syscalls in `whitelist` are allowed;
/// all other syscalls return `SECCOMP_RET_KILL_PROCESS`.
pub fn compile_whitelist_filter(whitelist: &[u32]) -> Vec<sock_filter> {
    compile_whitelist_filter_for_arch(NATIVE_AUDIT_ARCH, whitelist)
}

/// Installs the compiled BPF filter on the calling process and all its future descendants.
/// Requires PR_SET_NO_NEW_PRIVS to allow unprivileged execution.
/// Fails closed if `filter.len() > u16::MAX` (never truncates).
pub fn apply_seccomp_filter(filter: &[sock_filter]) -> Result<(), KuroganeError> {
    let filter_len = u16::try_from(filter.len()).map_err(|_| {
        KuroganeError::SandboxError("Seccomp BPF program exceeds u16::MAX instruction limit")
    })?;

    // Lock down privileges: cannot regain root or escalate via suid
    let ret = unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if ret != 0 {
        return Err(KuroganeError::HardwareError(
            "Failed to set PR_SET_NO_NEW_PRIVS",
        ));
    }

    let prog = sock_fprog {
        len: filter_len,
        filter: filter.as_ptr() as *mut sock_filter,
    };

    let ret = unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &prog as *const sock_fprog as *const c_void,
            0,
            0,
        )
    };

    if ret != 0 {
        return Err(KuroganeError::HardwareError(
            "Failed to install seccomp filter",
        ));
    }

    Ok(())
}

/// ASYNC-SIGNAL-SAFE: Installs a pre-compiled raw BPF filter. Zero heap allocations.
/// Fails closed (`-EINVAL`) if `filter.len() > u16::MAX`.
///
/// # Safety
/// The caller must ensure that `filter` contains a valid, well-formed BPF program.
#[inline]
pub unsafe fn apply_seccomp_filter_raw(filter: &[sock_filter]) -> i32 {
    let filter_len = match u16::try_from(filter.len()) {
        Ok(n) => n,
        Err(_) => return -libc::EINVAL,
    };

    let ret = prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    if ret != 0 {
        return ret;
    }

    let prog = sock_fprog {
        len: filter_len,
        filter: filter.as_ptr() as *mut sock_filter,
    };

    prctl(
        PR_SET_SECCOMP,
        SECCOMP_MODE_FILTER,
        &prog as *const sock_fprog as *const c_void,
        0,
        0,
    )
}

/// Applies standard Kurogane appliance security confinement policy.
pub fn apply_appliance_confinement() -> Result<(), KuroganeError> {
    let filter = compile_appliance_bpf_filter();
    apply_seccomp_filter(&filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bpf_filter_compilation_sanity() {
        let filter = compile_bpf_filter(BANNED_SYSCALLS);
        let x32_guard = if NATIVE_AUDIT_ARCH == AUDIT_ARCH_X86_64 {
            2
        } else {
            0
        };
        let expected_len = 3 + 1 + x32_guard + (BANNED_SYSCALLS.len() * 2) + 1;
        assert_eq!(filter.len(), expected_len);

        assert_eq!(filter[0].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(filter[0].k, 4);

        assert_eq!(filter[filter.len() - 1].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(filter[filter.len() - 1].k, SECCOMP_RET_ALLOW);
    }

    #[test]
    fn test_appliance_filter_includes_arg_guards_and_matches_libc_numbers() {
        let filter = compile_appliance_bpf_filter();
        assert!(filter.len() <= u16::MAX as usize);
        assert!(filter.len() < 4096);
        assert_eq!(
            CLONE_ALL_NEWNS_FLAGS & CLONE_NEWUSER_FLAG,
            CLONE_NEWUSER_FLAG
        );
        assert!(filter.iter().any(|ins| ins.k == CLONE_ALL_NEWNS_FLAGS
            && ins.code == (BPF_JMP | libc::BPF_JSET | BPF_K) as u16));
        assert!(filter
            .iter()
            .any(|ins| ins.k == IOCTL_TIOCLINUX && ins.code == (BPF_JMP | BPF_JEQ | BPF_K) as u16));
        assert!(filter
            .iter()
            .any(|ins| ins.k == IOCTL_TIOCSTI && ins.code == (BPF_JMP | BPF_JEQ | BPF_K) as u16));
        assert!(filter.iter().any(|ins| ins.k == SYS_CLONE3));

        #[cfg(target_arch = "x86_64")]
        {
            assert_eq!(SYS_UNSHARE as i64, libc::SYS_unshare);
            assert_eq!(SYS_SETNS as i64, libc::SYS_setns);
            assert_eq!(SYS_USERFAULTFD as i64, libc::SYS_userfaultfd);
            assert_eq!(SYS_PERF_EVENT_OPEN as i64, libc::SYS_perf_event_open);
            assert_eq!(SYS_PROCESS_VM_READV as i64, libc::SYS_process_vm_readv);
            assert_eq!(SYS_PROCESS_VM_WRITEV as i64, libc::SYS_process_vm_writev);
            assert_eq!(SYS_ADD_KEY as i64, libc::SYS_add_key);
            assert_eq!(SYS_REQUEST_KEY as i64, libc::SYS_request_key);
            assert_eq!(SYS_MOUNT as i64, libc::SYS_mount);
            assert_eq!(SYS_UMOUNT2 as i64, libc::SYS_umount2);
            assert_eq!(SYS_PIVOT_ROOT as i64, libc::SYS_pivot_root);
            assert_eq!(SYS_OPEN_BY_HANDLE_AT as i64, libc::SYS_open_by_handle_at);
            assert_eq!(SYS_KCMP as i64, libc::SYS_kcmp);
            assert_eq!(SYS_PERSONALITY as i64, libc::SYS_personality);
            assert_eq!(SYS_MODIFY_LDT as i64, libc::SYS_modify_ldt);
            assert_eq!(SYS_SYSLOG as i64, libc::SYS_syslog);
            assert_eq!(SYS_CLOCK_SETTIME as i64, libc::SYS_clock_settime);
            assert_eq!(SYS_SETTIMEOFDAY as i64, libc::SYS_settimeofday);
            assert_eq!(SYS_CLONE as i64, libc::SYS_clone);
            assert_eq!(SYS_CLONE3 as i64, libc::SYS_clone3);
            assert_eq!(SYS_IOCTL as i64, libc::SYS_ioctl);
        }
    }

    #[test]
    fn test_oversized_filter_fails_closed() {
        let huge = vec![bpf_stmt(BPF_RET | BPF_K, SECCOMP_RET_ALLOW); (u16::MAX as usize) + 1];
        assert!(apply_seccomp_filter(&huge).is_err());
        assert_eq!(unsafe { apply_seccomp_filter_raw(&huge) }, -libc::EINVAL);
    }

    #[test]
    fn test_whitelist_filter_compilation_sanity() {
        let filter = compile_whitelist_filter(STANDARD_GRAPHICAL_WHITELIST);
        let x32_guard = if NATIVE_AUDIT_ARCH == AUDIT_ARCH_X86_64 {
            2
        } else {
            0
        };
        let expected_len = 3 + 1 + x32_guard + (STANDARD_GRAPHICAL_WHITELIST.len() * 2) + 1;
        assert_eq!(filter.len(), expected_len);

        assert_eq!(filter[filter.len() - 1].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(filter[filter.len() - 1].k, SECCOMP_RET_KILL_PROCESS);
    }

    #[test]
    fn test_multi_arch_bpf_compilation() {
        let test_syscalls = [1, 2, 3];

        for &arch in &[AUDIT_ARCH_X86_64, AUDIT_ARCH_AARCH64, AUDIT_ARCH_RISCV64] {
            let filter = compile_bpf_filter_for_arch(arch, &test_syscalls);
            assert_eq!(filter[0].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
            assert_eq!(filter[0].k, 4);
            assert_eq!(filter[1].code, (BPF_JMP | BPF_JEQ | BPF_K) as u16);
            assert_eq!(filter[1].k, arch);
            assert_eq!(filter[1].jt, 1);
            assert_eq!(filter[1].jf, 0);
            assert_eq!(filter[2].code, (BPF_RET | BPF_K) as u16);
            assert_eq!(filter[2].k, SECCOMP_RET_KILL_PROCESS);
        }
    }

    #[test]
    fn test_bpf_builder_custom_policy() {
        let builder = BpfProgramBuilder::new(AUDIT_ARCH_X86_64)
            .allow_syscall(0)
            .allow_syscall(1)
            .kill_syscall(101)
            .kill_syscall_if_arg_bitmask(libc::SYS_clone as u32, 16, CLONE_NEWUSER_FLAG)
            .default_action(libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));

        let prog = builder.build();
        assert_eq!(prog.len(), 3 + 1 + 2 + 5 + 6 + 1);
        assert_eq!(prog[0].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(prog[1].code, (BPF_JMP | BPF_JEQ | BPF_K) as u16);
        assert_eq!(prog[1].k, AUDIT_ARCH_X86_64);
        assert_eq!(prog[2].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(prog[3].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(prog[4].code, (BPF_JMP | libc::BPF_JGE | BPF_K) as u16);
        assert_eq!(prog[5].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(prog[5].k, SECCOMP_RET_KILL_PROCESS);
        assert_eq!(prog[6].code, (BPF_JMP | BPF_JEQ | BPF_K) as u16);
        assert_eq!(prog[6].k, libc::SYS_clone as u32);
        assert_eq!(prog[7].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(prog[7].k, 16);
        assert_eq!(prog[8].code, (BPF_JMP | libc::BPF_JSET | BPF_K) as u16);
        assert_eq!(prog[8].k, CLONE_NEWUSER_FLAG);
        assert_eq!(prog[9].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(prog[9].k, SECCOMP_RET_KILL_PROCESS);
        assert_eq!(prog[10].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(prog[10].k, 0);

        let last = &prog[prog.len() - 1];
        assert_eq!(last.code, (BPF_RET | BPF_K) as u16);
        assert_eq!(last.k, libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));
    }
}
