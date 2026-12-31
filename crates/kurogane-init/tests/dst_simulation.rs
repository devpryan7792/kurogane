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

#[test]
fn test_dst_overflow_wrap_and_torn_ledger_boundaries() {
    use kurogane_init::storage::{LedgerBlock, StorageStateLedger, LEDGER_BLOCK_SIZE};
    use kurogane_init::wayland_wire::{StreamDecodeError, WaylandHeader, WireStreamBuffer};
    use nix::errno::Errno;

    // 1. registry_ids > 16 fails closed with EPROTO
    let (c1, _c2) = UnixStream::pair().unwrap();
    let (s1, _s2) = UnixStream::pair().unwrap();
    let mut sess = ClientSession::new(c1, s1).unwrap();
    for id in 2u32..18u32 {
        let mut req = Vec::with_capacity(12);
        req.extend_from_slice(&1u32.to_ne_bytes());
        req.extend_from_slice(&1u16.to_ne_bytes());
        req.extend_from_slice(&12u16.to_ne_bytes());
        req.extend_from_slice(&id.to_ne_bytes());
        sess.client_in_buf.extend_from_slice(&req);
        assert!(sess.step_client_in().is_ok());
    }
    let mut req_overflow = Vec::with_capacity(12);
    req_overflow.extend_from_slice(&1u32.to_ne_bytes());
    req_overflow.extend_from_slice(&1u16.to_ne_bytes());
    req_overflow.extend_from_slice(&12u16.to_ne_bytes());
    req_overflow.extend_from_slice(&99u32.to_ne_bytes());
    sess.client_in_buf.extend_from_slice(&req_overflow);
    assert_eq!(sess.step_client_in(), Err(Errno::EPROTO));

    // 2. Dynamic BoundedObjectRegistry handles > 512 live objects (browsers/toolkits)
    //    and still fails closed with EPROTO when reaching its real capacity limit (65_536).
    let (c3, _c4) = UnixStream::pair().unwrap();
    let (s3, _s4) = UnixStream::pair().unwrap();
    let mut sess2 = ClientSession::new(c3, s3).unwrap();
    sess2.register_interface(2, WaylandInterface::Compositor);
    for id in 3u32..1024u32 {
        let mut req = Vec::with_capacity(12);
        req.extend_from_slice(&2u32.to_ne_bytes());
        req.extend_from_slice(&0u16.to_ne_bytes());
        req.extend_from_slice(&12u16.to_ne_bytes());
        req.extend_from_slice(&id.to_ne_bytes());
        sess2.client_in_buf.extend_from_slice(&req);
        assert!(sess2.step_client_in().is_ok());
        sess2.server_out_queue.clear();
    }
    let cap = sess2.object_interfaces.capacity();
    let mut next_id = 2000u32;
    while sess2.object_interfaces.len() < cap {
        assert!(sess2
            .object_interfaces
            .insert(next_id, WaylandInterface::Surface));
        next_id += 1;
    }
    let mut req_over = Vec::with_capacity(12);
    req_over.extend_from_slice(&2u32.to_ne_bytes());
    req_over.extend_from_slice(&0u16.to_ne_bytes());
    req_over.extend_from_slice(&12u16.to_ne_bytes());
    req_over.extend_from_slice(&999_999u32.to_ne_bytes());
    sess2.client_in_buf.extend_from_slice(&req_over);
    assert_eq!(sess2.step_client_in(), Err(Errno::EPROTO));

    // 3. WireStreamBuffer wrapped > 4096 B frame decodes cleanly; oversized returns Err
    let mut ring = WireStreamBuffer::<8192>::new();
    ring.writable_slice_mut()[..7500].fill(0);
    ring.commit_write(7500);
    assert_eq!(ring.next_raw_slice().len(), 7500);
    let mut big = vec![0xABu8; 4500];
    let mut hdr = [0u8; 8];
    WaylandHeader {
        object_id: 5,
        opcode: 0,
        size: 4500,
    }
    .serialize(&mut hdr);
    big[..8].copy_from_slice(&hdr);
    let (p1, p2) = ring.writable_slices_mut();
    let n1 = p1.len().min(big.len());
    p1[..n1].copy_from_slice(&big[..n1]);
    p2[..big.len() - n1].copy_from_slice(&big[n1..]);
    ring.commit_write(big.len());
    let decoded = ring.try_next_message().unwrap().unwrap();
    assert_eq!(decoded.header.size, 4500);
    assert!(decoded.payload.iter().all(|&b| b == 0xAB));

    let mut tiny = WireStreamBuffer::<32>::new();
    let mut bad = [0u8; 8];
    WaylandHeader {
        object_id: 1,
        opcode: 0,
        size: 64,
    }
    .serialize(&mut bad);
    tiny.writable_slice_mut()[..8].copy_from_slice(&bad);
    tiny.commit_write(8);
    assert_eq!(
        tiny.try_next_message(),
        Err(StreamDecodeError::FrameTooLarge {
            size: 64,
            capacity: 32
        })
    );

    // 4. Torn ledger: seq1 + seq2 -> corrupt slot 0 -> recovers seq2; 0-byte file -> Err
    let tmp = std::env::temp_dir().join(format!("dst_ledger_{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    assert_eq!(StorageStateLedger::write_state(&tmp, b"v1").unwrap(), 1);
    assert_eq!(StorageStateLedger::write_state(&tmp, b"v2").unwrap(), 2);
    let mut raw = std::fs::read(&tmp).unwrap();
    raw[..LEDGER_BLOCK_SIZE].fill(0x55);
    std::fs::write(&tmp, &raw).unwrap();
    let rec = StorageStateLedger::read_latest_state(&tmp)
        .unwrap()
        .unwrap();
    assert_eq!(rec.sequence, 2);
    assert!(LedgerBlock::new(0, b"bad").is_err());
    std::fs::write(&tmp, b"").unwrap();
    assert!(StorageStateLedger::read_latest_state(&tmp).is_err());
    let _ = std::fs::remove_file(&tmp);
}
