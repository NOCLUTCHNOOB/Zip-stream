#![no_main]
use libfuzzer_sys::fuzz_target;
use zs_stream::zstd_seekable::parse_table;

fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let total = u64::from_le_bytes(data[..8].try_into().unwrap_or([0; 8]));
    let _ = parse_table(&data[8..], total);
});
