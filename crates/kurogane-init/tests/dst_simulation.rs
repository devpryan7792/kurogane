//! Deterministic Simulation Testing (DST) Harness
//! Drives the real `kurogane_init` state machines (`SupervisorState`, `ClientSession`,
//! `BijectiveFdQueue`, `StaticObjectRegistry`, `SlotManager`) under seeded interleavings
//! and verifies real invariants on every step.

use kurogane_init::storage::{crc32c, Slot, SlotManager};
use kurogane_init::wayland_engine::{
    BijectiveFdQueue, ClientSession, StaticObjectRegistry, WaylandInterface,
};
use kurogane_init::{KuroganeError, SupervisorState};
use std::os::unix::net::UnixStream;

/// Fast, deterministic 64-bit PRNG (Xorshift64*).
#[derive(Debug, Clone)]
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x853c_49e6_748f_ea9b
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_bounded(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.next_u64() % bound
        }
    }
}

fn run_real_dst_seed(seed: u64, steps: usize) -> u32 {
    let mut rng = Rng::new(seed);
    let mut trace = Vec::new();

    // 1. Real SupervisorState machine transitions
    let mut sup = SupervisorState::VfsAssembly;
    let mut hit_recovery = false;

    // 2. Real StaticObjectRegistry vs reference HashMap oracle
    let mut reg = StaticObjectRegistry::<64>::new();
    let mut oracle = std::collections::HashMap::<u32, WaylandInterface>::new();

    // 3. Real BijectiveFdQueue (using synthetic negative-safe? No, test capacity & FIFO ordering
    //    via pop before drop so Drop never closes synthetic fds.)
    let mut fdq = BijectiveFdQueue::<8>::new();
    let mut fd_oracle = std::collections::VecDeque::<i32>::new();

    // 4. Real ClientSession framing + dynamic wl_registry tracking + delete_id reclamation
    let (c1, _c2) = UnixStream::pair().expect("unix pair client");
    let (s1, _s2) = UnixStream::pair().expect("unix pair server");
    let mut session = ClientSession::new(c1, s1).expect("create ClientSession");

    for step in 0..steps {
        match rng.next_bounded(5) {
            0 => {
                // Supervisor state step (real enum)
                let res = if rng.next_bounded(20) == 0 {
                    Err(KuroganeError::HardwareError("injected fault"))
                } else {
                    Ok(())
                };
                if res.is_err() {
                    hit_recovery = true;
                }
                sup = sup.step(res);
                if hit_recovery {
                    assert!(
                        matches!(sup, SupervisorState::Recovery(_)),
                        "Recovery state must be terminal!"
                    );
                }
                trace.push(1);
            }
            1 => {
                // StaticObjectRegistry differential step against HashMap oracle
                let key = (rng.next_bounded(48) + 1) as u32;
                let iface = match rng.next_bounded(4) {
                    0 => WaylandInterface::Surface,
                    1 => WaylandInterface::Keyboard,
                    2 => WaylandInterface::Seat,
                    _ => WaylandInterface::Compositor,
                };
                if rng.next_bounded(3) == 0 {
                    assert_eq!(reg.remove(key), oracle.remove(&key));
                    trace.push(2);
                } else if oracle.contains_key(&key) || oracle.len() < 48 {
                    assert!(reg.insert(key, iface));
                    oracle.insert(key, iface);
                    trace.push(3);
                }
                assert_eq!(reg.len(), oracle.len());
                assert_eq!(reg.get(key), oracle.get(&key).copied());
            }
            2 => {
                // SlotManager deterministic A/B rollback arbitration
                let slot_ch = if rng.next_bounded(2) == 0 { "A" } else { "B" };
                let tries = rng.next_bounded(4) as u32;
                let ok_flag = if rng.next_bounded(2) == 0 {
                    " kurogane.successful=1"
                } else {
                    ""
                };
                let cmdline = format!(
                    "kurogane.slot={} kurogane.tries={}{}",
                    slot_ch, tries, ok_flag
                );
                let status = SlotManager::parse_cmdline_slot(&cmdline);
                let chosen = SlotManager::resolve_slot(&status);
                if tries == 0 && !status.is_successful {
                    assert_eq!(chosen, status.fallback_slot);
                } else {
                    let expected = if slot_ch == "B" { Slot::B } else { Slot::A };
                    assert_eq!(chosen, expected);
                }
                trace.push(4);
            }
            3 => {
                // ClientSession dynamic wl_registry registration + censorship + delete_id
                let reg_id = 10 + (step as u32 % 4);
                let mut get_reg = Vec::with_capacity(12);
                get_reg.extend_from_slice(&1u32.to_ne_bytes()); // wl_display@1
                get_reg.extend_from_slice(&1u16.to_ne_bytes()); // opcode 1: get_registry
                get_reg.extend_from_slice(&12u16.to_ne_bytes());
                get_reg.extend_from_slice(&reg_id.to_ne_bytes());
                session.client_in_buf.extend_from_slice(&get_reg);
                session.step_client_in().expect("step_client_in");
                session.server_out_queue.clear();
                assert!(session.registry_ids.contains(&reg_id));

                // Delete it via wl_display.delete_id (object 1, opcode 1)
                let mut del = Vec::with_capacity(12);
                del.extend_from_slice(&1u32.to_ne_bytes());
                del.extend_from_slice(&1u16.to_ne_bytes());
                del.extend_from_slice(&12u16.to_ne_bytes());
                del.extend_from_slice(&reg_id.to_ne_bytes());
                session.server_in_buf.extend_from_slice(&del);
                session.step_server_in().expect("step_server_in");
                session.client_out_queue.clear();
                assert!(!session.registry_ids.contains(&reg_id));
                trace.push(5);
            }
            _ => {
                // BijectiveFdQueue FIFO ordering (synthetic negative values are never closed by Drop)
                if rng.next_bounded(2) == 0 && !fdq.is_full() {
                    let fake_fd = -((step as i32) + 2);
                    assert!(fdq.push(fake_fd).is_ok());
                    fd_oracle.push_back(fake_fd);
                } else {
                    assert_eq!(fdq.pop(), fd_oracle.pop_front());
                }
                assert_eq!(fdq.len(), fd_oracle.len());
                trace.push(6);
            }
        }
    }

    // Drain synthetic FDs before drop.
    while let Some(v) = fdq.pop() {
        assert_eq!(Some(v), fd_oracle.pop_front());
    }
    assert!(fd_oracle.is_empty());

    crc32c(&trace)
}

#[test]
fn test_dst_10k_randomized_event_interleavings() {
    let seeds = [42, 1337, 0xCAFE_BABE, 0xDEAD_BEEF, 999_999];
    for &seed in &seeds {
        let checksum = run_real_dst_seed(seed, 2_000);
        println!(
            "DST Seed {:#x}: 2,000 real steps verified. Checksum: {:#010x}",
            seed, checksum
        );
    }
}

#[test]
fn test_dst_strict_determinism_invariant() {
    let seed = 0x1234_5678_9ABC_DEF0;
    let trace1 = run_real_dst_seed(seed, 2_000);
    let trace2 = run_real_dst_seed(seed, 2_000);
    assert_eq!(
        trace1, trace2,
        "DST violation: identical seeds produced divergent execution traces!"
    );
}
