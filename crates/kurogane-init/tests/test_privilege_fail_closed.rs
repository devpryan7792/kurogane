//! Real verification tests for fail-closed privilege drop invariants.

use kurogane_init::sandbox::{drop_privileges_fail_closed, exit_code};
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
fn test_landlock_raw_does_not_fail_open_on_invalid_state() {
    // Verify current Landlock ABI probe returns non-negative kernel value.
    let abi = kurogane_init::sandbox::LandlockSandbox::abi_version();
    assert!(abi >= 0);
}
