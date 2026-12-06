#![no_main]
use libfuzzer_sys::fuzz_target;
use zs_stream::xz::parse_layout;

fuzz_target!(|data: &[u8]| {
    // 12 header bytes, 8 bytes of claimed total length, the rest is the file tail.
    if data.len() < 20 {
        return;
    }
    let mut head = [0u8; 12];
    head.copy_from_slice(&data[..12]);
    let total = u64::from_le_bytes(data[12..20].try_into().unwrap_or([0; 8]));
    let _ = parse_layout(&data[20..], total, &head);
});
