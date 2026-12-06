#![no_main]
use libfuzzer_sys::fuzz_target;
use zs_core::Config;
use zs_zip::central::parse_central;

fuzz_target!(|data: &[u8]| {
    // The first two bytes pick the claimed entry count; the rest is the central directory.
    if data.len() < 2 {
        return;
    }
    let n = u64::from(u16::from_le_bytes([data[0], data[1]]));
    let cfg = Config { max_entries: 10_000, ..Config::default() };
    let _ = parse_central(&data[2..], n, &cfg);
});
