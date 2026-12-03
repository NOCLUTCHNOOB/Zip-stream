//! Permission, timestamp and symlink helpers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::path::RelPath;

/// Converts stored ZIP `(date, time)` fields (local time, treated as UTC) to a `SystemTime`.
/// Returns `None` for out-of-range fields.
pub fn dos_to_system_time(date: u16, time: u16) -> Option<SystemTime> {
    let (day, month, year) = (
        (date & 0x1F) as i64,
        ((date >> 5) & 0x0F) as i64,
        1980 + (date >> 9) as i64,
    );
    let (sec, min, hour) = (
        ((time & 0x1F) * 2) as i64,
        ((time >> 5) & 0x3F) as i64,
        (time >> 11) as i64,
    );
    if !(1..=31).contains(&day) || !(1..=12).contains(&month) || sec > 59 || min > 59 || hour > 23 {
        return None;
    }
    // Days from civil (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    u64::try_from(secs)
        .ok()
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// True if a symlink at `link_dir/<name>` pointing to `target` stays lexically inside the
/// destination root. Absolute targets, drive prefixes, backslashes and NUL are refused.
/// This is only for the opt-in create mode; by default symlink entries are skipped.
pub fn symlink_target_is_safe(link_dir: &RelPath, target: &str) -> bool {
    if target.is_empty()
        || target.contains('\0')
        || target.contains('\\')
        || target.starts_with('/')
    {
        return false;
    }
    let b = target.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return false;
    }
    let mut depth = link_dir.components().len() as i64;
    for c in target.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::sanitize_entry_path_with;

    fn rel(s: &str) -> RelPath {
        sanitize_entry_path_with(s, false).unwrap()
    }

    #[test]
    fn dos_time_conversion() {
        // 2024-03-15 10:20:30 -> date = (44<<9)|(3<<5)|15, time = (10<<11)|(20<<5)|15
        let date = (44u16 << 9) | (3 << 5) | 15;
        let time = (10u16 << 11) | (20 << 5) | 15;
        let t = dos_to_system_time(date, time).unwrap();
        assert_eq!(
            t.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            1_710_498_030
        );
        // 1980-01-01 00:00:00
        let epoch = dos_to_system_time((1 << 5) | 1, 0).unwrap();
        assert_eq!(
            epoch.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            315_532_800
        );
        assert!(
            dos_to_system_time(0, 0).is_none(),
            "day 0 / month 0 is invalid"
        );
        assert!(
            dos_to_system_time((1 << 5) | 1, 0x1F << 11).is_none(),
            "hour 31"
        );
    }

    #[test]
    fn safe_and_unsafe_symlink_targets() {
        let dir = rel("a/b");
        for t in ["file", "../x", "../../x", "sub/../file", "./c/d"] {
            assert!(symlink_target_is_safe(&dir, t), "{t}");
        }
        for t in [
            "../../../x",
            "/etc/passwd",
            "C:\\x",
            "C:x",
            "..\\..\\x",
            "",
            "a\0b",
            "../../..",
        ] {
            assert!(!symlink_target_is_safe(&dir, t), "{t:?}");
        }
        assert!(!symlink_target_is_safe(&rel("top"), "../../x"));
    }
}
