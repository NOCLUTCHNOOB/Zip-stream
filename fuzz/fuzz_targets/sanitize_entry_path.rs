#![no_main]
use libfuzzer_sys::fuzz_target;
use zs_sink::{sanitize_entry_path, sanitize_entry_path_with};

fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let _ = sanitize_entry_path(&s);
    let _ = sanitize_entry_path_with(&s, true);
});
