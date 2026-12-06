#![no_main]
use libfuzzer_sys::fuzz_target;
use zs_zip::eocd::{find_eocd, parse_zip64_eocd};

fuzz_target!(|data: &[u8]| {
    let _ = find_eocd(data);
    let _ = parse_zip64_eocd(data);
});
