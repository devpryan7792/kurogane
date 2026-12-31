#![no_main]

use kurogane_init::input::InputManager;
use kurogane_init::storage::LedgerBlock;
use kurogane_init::wayland_engine::{
    extract_registry_global_interface, parse_registry_bind_payload, BijectiveFdQueue,
    ClientSession, StaticWaylandFrame,
};
use kurogane_init::wayland_wire::{
    parse_wayland_string, RegistryGlobal, WaylandHeader, WireStreamBuffer,
};
use libfuzzer_sys::fuzz_target;

// Note: Running `cargo fuzz` requires `cargo-fuzz`, nightly, and network access
// to populate `fuzz/Cargo.lock` (not pre-generated offline).
fuzz_target!(|data: &[u8]| {
    // 1. Header & string parsing fuzzing
    let _ = WaylandHeader::parse(data);
    let _ = RegistryGlobal::parse(data);
    let _ = parse_registry_bind_payload(data);
    let _ = extract_registry_global_interface(data);
    if data.len() >= 4 {
        let _ = parse_wayland_string(data, 0);
    }

    // 2. Circular ring-buffer stream ingestion via fallible try_next_message
    let mut ring = WireStreamBuffer::<1024>::new();
    let chunk_size = if !data.is_empty() {
        (data[0] as usize % 64).max(1)
    } else {
        1
    };
    for chunk in data.chunks(chunk_size) {
        let space = ring.writable_slice_mut();
        let to_copy = chunk.len().min(space.len());
        if to_copy > 0 {
            space[..to_copy].copy_from_slice(&chunk[..to_copy]);
            ring.commit_write(to_copy);
        }
        while let Ok(Some(msg)) = ring.try_next_message() {
            let _ = StaticWaylandFrame::from_parts(
                msg.header.object_id,
                msg.header.opcode,
                msg.payload,
                &[],
            );
        }
    }

    // 3. ClientSession::try_extract_frames fuzzing
    let mut buf = data.to_vec();
    let mut fds = BijectiveFdQueue::<8>::new();
    let _ = ClientSession::try_extract_frames(&mut buf, &mut fds, |_, _| 0);

    // 4. LedgerBlock & sysfs cap mask fuzzing
    let _ = LedgerBlock::from_bytes(data);
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = InputManager::parse_sysfs_cap_mask(s);
    }
});
