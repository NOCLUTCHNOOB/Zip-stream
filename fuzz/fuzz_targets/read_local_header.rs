#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;
use zs_zip::local::read_local_header;

fuzz_target!(|data: &[u8]| {
    for name in [&b"a.txt"[..], b"dir/file.bin", b""] {
        let _ = read_local_header(&mut Cursor::new(data), name);
    }
});
