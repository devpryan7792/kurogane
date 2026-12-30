//! Continuous 100,000-Sequence Differential Fuzzing Stress Gate for Kurogane Wayland Wire Subsystem.
//! Verifies zero panics and checks concrete structural invariants against reference oracles.

use kurogane_init::wayland_engine::{
    extract_registry_global_interface, parse_registry_bind_payload, StaticObjectRegistry,
    StaticWaylandFrame, WaylandInterface,
};
use kurogane_init::wayland_wire::{
    parse_wayland_string, RegistryGlobal, WaylandHeader, WireStreamBuffer,
};
use std::collections::HashMap;

struct FuzzRng {
    state: u64,
}

impl FuzzRng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0xCAFE_BABE_DEAD_BEEF
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let val = self.next_u64();
            let bytes = val.to_ne_bytes();
            let len = chunk.len().min(8);
            chunk[..len].copy_from_slice(&bytes[..len]);
        }
    }
}

#[test]
fn test_continuous_100k_fuzz_sequences_zero_panics() {
    let mut rng = FuzzRng::new(0x1337_7137_CAFE_FEED);
    let mut ring = WireStreamBuffer::<1024>::new();
    let mut registry = StaticObjectRegistry::<512>::new();
    let mut oracle = HashMap::<u32, WaylandInterface>::new();

    let mut buf = [0u8; 256];
    let mut headers_parsed = 0usize;

    for seq in 0..100_000 {
        let len = (rng.next_u64() as usize % 256).max(1);
        rng.fill_bytes(&mut buf[..len]);

        // 1. WaylandHeader::parse round-trip invariant
        if let Some(hdr) = WaylandHeader::parse(&buf[..len]) {
            assert!(hdr.size as usize >= WaylandHeader::SIZE);
            let mut reencoded = [0u8; 8];
            hdr.serialize(&mut reencoded);
            assert_eq!(WaylandHeader::parse(&reencoded), Some(hdr));
            headers_parsed += 1;
        }

        // 2. Registry parsing invariants
        let _ = RegistryGlobal::parse(&buf[..len]);
        let _ = parse_registry_bind_payload(&buf[..len]);
        let _ = extract_registry_global_interface(&buf[..len]);
        if len >= 4 {
            let offset = (buf[0] as usize) % len;
            if let Some((_s, next)) = parse_wayland_string(&buf[..len], offset) {
                assert!(next >= offset + 4);
                assert!((next - (offset + 4)) % 4 == 0);
            }
        }

        // 3. StaticWaylandFrame construction invariant
        let obj_id = u32::from_ne_bytes([buf[0], buf[1 % len], buf[2 % len], buf[3 % len]]);
        let opcode = u16::from_ne_bytes([buf[4 % len], buf[5 % len]]);
        let frame = StaticWaylandFrame::from_parts(obj_id, opcode, &buf[..len], &[])
            .expect("256-byte frame fits within MAX_WAYLAND_FRAME_BYTES");
        assert_eq!(frame.payload(), &buf[..len]);

        // 4. Circular buffer bounded commit_write invariant
        let before_avail = ring.available();
        let before_free = ring.free_space();
        let space = ring.writable_slice_mut();
        let to_write = len.min(space.len());
        if to_write > 0 {
            space[..to_write].copy_from_slice(&buf[..to_write]);
            ring.commit_write(to_write);
            assert_eq!(ring.available(), before_avail + to_write);
            assert!(ring.free_space() <= before_free);
        }

        while let Some(msg) = ring.next_message() {
            assert!(msg.header.size as usize >= WaylandHeader::SIZE);
            assert_eq!(
                msg.payload.len(),
                msg.header.size as usize - WaylandHeader::SIZE
            );
        }

        // 5. Differential StaticObjectRegistry vs HashMap oracle
        if seq % 10 == 0 {
            let action = rng.next_u64() % 3;
            let key = (rng.next_u64() % 400) as u32;
            match action {
                0 => {
                    let iface = match key % 4 {
                        0 => WaylandInterface::Display,
                        1 => WaylandInterface::Registry,
                        2 => WaylandInterface::Surface,
                        _ => WaylandInterface::Censored,
                    };
                    assert!(registry.insert(key, iface));
                    oracle.insert(key, iface);
                }
                1 => {
                    assert_eq!(registry.get(key), oracle.get(&key).copied());
                }
                _ => {
                    assert_eq!(registry.remove(key), oracle.remove(&key));
                }
            }
            assert_eq!(registry.len(), oracle.len());
        }
    }

    assert!(
        headers_parsed > 0,
        "Fuzzer must exercise valid Wayland headers"
    );
}
