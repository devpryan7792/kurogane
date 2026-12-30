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

#[cfg(target_arch = "aarch64")]
pub const SYS_PTRACE: u32 = 117;
#[cfg(target_arch = "aarch64")]
pub const SYS_REBOOT: u32 = 142;
#[cfg(target_arch = "aarch64")]
pub const SYS_KEYCTL: u32 = 219;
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

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("Unsupported architecture for Kurogane seccomp syscall table");

/// Banned system calls that violate appliance sandboxing invariants.
pub const BANNED_SYSCALLS: &[u32] = &[
    SYS_PTRACE,
    SYS_REBOOT,
    SYS_KEYCTL,
    SYS_BPF,
    SYS_IO_URING_SETUP,
    SYS_IO_URING_ENTER,
    SYS_IO_URING_REGISTER,
    SYS_KEXEC_LOAD,
    SYS_KEXEC_FILE_LOAD,
    SYS_INIT_MODULE,
    SYS_FINIT_MODULE,
    SYS_DELETE_MODULE,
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

/// Fluent BPF bytecode instruction compiler with strict architecture gating.
pub struct BpfProgramBuilder {
    arch: u32,
    rules: Vec<(u32, u32)>,
    default_action: u32,
}

impl BpfProgramBuilder {
    pub fn new(arch: u32) -> Self {
        Self {
            arch,
            rules: Vec::new(),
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

        // 3. Match rules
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

/// Standard x86_64 graphical/runtime syscall whitelist helper (opt-in; NOT active by default).
/// Runtime confinement uses `BANNED_SYSCALLS` denylist for cross-arch/desktop compatibility.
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
pub fn apply_seccomp_filter(filter: &[sock_filter]) -> Result<(), KuroganeError> {
    // Lock down privileges: cannot regain root or escalate via suid
    let ret = unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if ret != 0 {
        return Err(KuroganeError::HardwareError(
            "Failed to set PR_SET_NO_NEW_PRIVS",
        ));
    }

    let prog = sock_fprog {
        len: filter.len() as u16,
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
///
/// # Safety
/// The caller must ensure that `filter` contains a valid, well-formed BPF program.
#[inline]
pub unsafe fn apply_seccomp_filter_raw(filter: &[sock_filter]) -> i32 {
    let ret = prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
    if ret != 0 {
        return ret;
    }

    let prog = sock_fprog {
        len: filter.len() as u16,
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
    let filter = compile_bpf_filter(BANNED_SYSCALLS);
    apply_seccomp_filter(&filter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bpf_filter_compilation_sanity() {
        let filter = compile_bpf_filter(BANNED_SYSCALLS);
        // Header check (3 instrs) + load nr (1 instr) + x32 guard on x86_64 (2 instrs) + banned checks (2 * len) + allow (1 instr)
        let x32_guard = if NATIVE_AUDIT_ARCH == AUDIT_ARCH_X86_64 {
            2
        } else {
            0
        };
        let expected_len = 3 + 1 + x32_guard + (BANNED_SYSCALLS.len() * 2) + 1;
        assert_eq!(filter.len(), expected_len);

        // First instruction must load offset 4 (arch)
        assert_eq!(filter[0].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
        assert_eq!(filter[0].k, 4);

        // Last instruction must return ALLOW
        assert_eq!(filter[filter.len() - 1].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(filter[filter.len() - 1].k, SECCOMP_RET_ALLOW);
    }

    #[test]
    fn test_whitelist_filter_compilation_sanity() {
        let filter = compile_whitelist_filter(STANDARD_GRAPHICAL_WHITELIST);
        let x32_guard = if NATIVE_AUDIT_ARCH == AUDIT_ARCH_X86_64 {
            2
        } else {
            0
        };
        // Header (3) + load nr (1) + x32 guard (2 on x86_64) + whitelist entries (2 * len) + default kill (1)
        let expected_len = 3 + 1 + x32_guard + (STANDARD_GRAPHICAL_WHITELIST.len() * 2) + 1;
        assert_eq!(filter.len(), expected_len);

        // Last instruction must return KILL (default deny)
        assert_eq!(filter[filter.len() - 1].code, (BPF_RET | BPF_K) as u16);
        assert_eq!(filter[filter.len() - 1].k, SECCOMP_RET_KILL_PROCESS);
    }

    #[test]
    fn test_multi_arch_bpf_compilation() {
        let test_syscalls = [1, 2, 3];

        for &arch in &[AUDIT_ARCH_X86_64, AUDIT_ARCH_AARCH64, AUDIT_ARCH_RISCV64] {
            let filter = compile_bpf_filter_for_arch(arch, &test_syscalls);
            // Verify architecture instruction
            assert_eq!(filter[0].code, (BPF_LD | BPF_W | BPF_ABS) as u16);
            assert_eq!(filter[0].k, 4); // arch offset
            assert_eq!(filter[1].code, (BPF_JMP | BPF_JEQ | BPF_K) as u16);
            assert_eq!(filter[1].k, arch); // matching architecture
            assert_eq!(filter[1].jt, 1); // skip kill on match
            assert_eq!(filter[1].jf, 0); // fall through to kill on mismatch
            assert_eq!(filter[2].code, (BPF_RET | BPF_K) as u16);
            assert_eq!(filter[2].k, SECCOMP_RET_KILL_PROCESS);
        }
    }

    #[test]
    fn test_bpf_builder_custom_policy() {
        let builder = BpfProgramBuilder::new(AUDIT_ARCH_X86_64)
            .allow_syscall(0) // read
            .allow_syscall(1) // write
            .kill_syscall(101) // ptrace
            .default_action(libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));

        let prog = builder.build();
        // 3 header instrs + 1 load nr + 2 x32 guard + 3 rules (2 instrs each) + 1 default
        assert_eq!(prog.len(), 3 + 1 + 2 + 6 + 1);

        // Architecture check
        assert_eq!(prog[1].k, AUDIT_ARCH_X86_64);

        // Default action at the end
        let last = &prog[prog.len() - 1];
        assert_eq!(last.code, (BPF_RET | BPF_K) as u16);
        assert_eq!(last.k, libc::SECCOMP_RET_ERRNO | (libc::EPERM as u32));
    }
}
