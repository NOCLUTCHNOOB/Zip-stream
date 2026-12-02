//! Parsing of the HTTP `Range` request header (single range only).

use zs_core::ByteRange;

#[derive(Debug, PartialEq, Eq)]
pub enum RangeParse {
    /// No usable range: serve the whole body with 200.
    Full,
    /// Serve this half-open range with 206.
    Partial(ByteRange),
    /// Respond 416.
    Unsatisfiable,
}

/// Parses `bytes=a-b`, `bytes=a-` and `bytes=-n` against an object of `total` bytes.
/// Multi-range and malformed values give `Full`.
pub fn parse_range_header(value: &str, total: u64) -> RangeParse {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeParse::Full;
    };
    if spec.contains(',') {
        return RangeParse::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return RangeParse::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (true, true) => RangeParse::Full,
        // suffix: last n bytes
        (true, false) => {
            let Ok(n) = b.parse::<u64>() else {
                return RangeParse::Full;
            };
            if n == 0 || total == 0 {
                return RangeParse::Unsatisfiable;
            }
            RangeParse::Partial(ByteRange::new(total.saturating_sub(n), total))
        }
        // open ended: a-
        (false, true) => {
            let Ok(start) = a.parse::<u64>() else {
                return RangeParse::Full;
            };
            if start >= total {
                return RangeParse::Unsatisfiable;
            }
            RangeParse::Partial(ByteRange::new(start, total))
        }
        (false, false) => {
            let (Ok(start), Ok(last)) = (a.parse::<u64>(), b.parse::<u64>()) else {
                return RangeParse::Full;
            };
            if last < start {
                return RangeParse::Full;
            }
            if start >= total {
                return RangeParse::Unsatisfiable;
            }
            RangeParse::Partial(ByteRange::new(start, last.min(total - 1) + 1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: u64, b: u64) -> RangeParse {
        RangeParse::Partial(ByteRange::new(a, b))
    }

    #[test]
    fn closed_range() {
        assert_eq!(parse_range_header("bytes=0-9", 100), p(0, 10));
        assert_eq!(parse_range_header("bytes=5-5", 100), p(5, 6));
    }

    #[test]
    fn closed_range_clamped() {
        assert_eq!(parse_range_header("bytes=90-500", 100), p(90, 100));
    }

    #[test]
    fn open_ended() {
        assert_eq!(parse_range_header("bytes=50-", 100), p(50, 100));
    }

    #[test]
    fn suffix() {
        assert_eq!(parse_range_header("bytes=-10", 100), p(90, 100));
        assert_eq!(parse_range_header("bytes=-1000", 100), p(0, 100));
    }

    #[test]
    fn unsatisfiable() {
        assert_eq!(
            parse_range_header("bytes=100-110", 100),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=200-", 100),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=-0", 100),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_range_header("bytes=0-0", 0),
            RangeParse::Unsatisfiable
        );
        assert_eq!(parse_range_header("bytes=-5", 0), RangeParse::Unsatisfiable);
    }

    #[test]
    fn multi_range_is_full() {
        assert_eq!(parse_range_header("bytes=0-1,5-6", 100), RangeParse::Full);
    }

    #[test]
    fn malformed_is_full() {
        for v in [
            "",
            "bytes=",
            "bytes=-",
            "bytes=abc",
            "bytes=a-b",
            "items=0-1",
            "bytes=9-3",
            "0-1",
        ] {
            assert_eq!(parse_range_header(v, 100), RangeParse::Full, "{v:?}");
        }
    }

    #[test]
    fn whitespace_tolerated() {
        assert_eq!(parse_range_header(" bytes=0-3 ", 100), p(0, 4));
    }
}
