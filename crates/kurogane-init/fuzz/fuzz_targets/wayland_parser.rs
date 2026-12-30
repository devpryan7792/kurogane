#![no_main]

use libfuzzer_sys::fuzz_target;
use kurogane_init::wayland_wire::{WaylandHeader, WireStreamBuffer, RegistryGlobal, parse_wayland_string};
use kurogane_init::wayland_engine::{StaticWaylandFrame, parse_registry_bind_payload, extract_registry_global_interface};

fuzz_target!(|data: &[u8]| {
    // 1. Header parsing fuzzing
    let _ = WaylandHeader::parse(data);

    // 2. Registry parsing fuzzing
    let _ = RegistryGlobal::parse(data);
    let _ = parse_registry_bind_payload(data);
    let _ = extract_registry_global_interface(data);
    if data.len() >= 4 {
        let _ = parse_wayland_string(data, 0);
    }

    // 3. Circular ring-buffer stream ingestion
    let mut ring = WireStreamBuffer::<1024>::new();
    let chunk_size = if !data.is_empty() { (data[0] as usize % 64).max(1) } else { 1 };
    for chunk in data.chunks(chunk_size) {
        let space = ring.writable_slice_mut();
        let to_copy = chunk.len().min(space.len());
        if to_copy > 0 {
            space[..to_copy].copy_from_slice(&chunk[..to_copy]);
            ring.commit_write(to_copy);
        }
        while let Some(msg) = ring.next_message() {
            let _ = StaticWaylandFrame::from_parts(msg.header.object_id, msg.header.opcode, msg.payload, &[]);
        }
    }
});
