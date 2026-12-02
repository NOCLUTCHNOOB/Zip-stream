//! HTTP Range header helpers. `range_header` is the only place inclusive ends appear.

use zs_core::ByteRange;

/// `Range` request value for a half-open range: `0..1` gives `bytes=0-0`.
pub fn range_header(r: ByteRange) -> String {
    format!("bytes={}-{}", r.start, r.end.saturating_sub(1).max(r.start))
}

/// `Range` request value for the last `n` bytes.
pub fn suffix_header(n: u64) -> String {
    format!("bytes=-{n}")
}

/// A parsed `Content-Range` response header. `start`/`end_inclusive` are `None` for the
/// unsatisfied form `bytes */total`; `total` is `None` when the server sent `*`.
#[derive(Debug, PartialEq, Eq)]
pub struct ContentRange {
    pub start: Option<u64>,
    pub end_inclusive: Option<u64>,
    pub total: Option<u64>,
}

/// Parses `bytes a-b/total`, `bytes a-b/*` and `bytes */total`.
pub fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    let span = span.trim();
    if span == "*" {
        return Some(ContentRange {
            start: None,
            end_inclusive: None,
            total,
        });
    }
    let (a, b) = span.split_once('-')?;
    let (start, end) = (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?);
    if end < start {
        return None;
    }
    Some(ContentRange {
        start: Some(start),
        end_inclusive: Some(end),
        total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_header_is_inclusive() {
        assert_eq!(range_header(ByteRange::new(0, 1)), "bytes=0-0");
        assert_eq!(range_header(ByteRange::new(10, 20)), "bytes=10-19");
        assert_eq!(
            range_header(ByteRange::new(0, 4_194_304)),
            "bytes=0-4194303"
        );
    }

    #[test]
    fn suffix() {
        assert_eq!(suffix_header(65536), "bytes=-65536");
    }

    #[test]
    fn content_range_forms() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange {
                start: Some(0),
                end_inclusive: Some(99),
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("bytes 5-9/*"),
            Some(ContentRange {
                start: Some(5),
                end_inclusive: Some(9),
                total: None
            })
        );
        assert_eq!(
            parse_content_range("bytes */1000"),
            Some(ContentRange {
                start: None,
                end_inclusive: None,
                total: Some(1000)
            })
        );
    }

    #[test]
    fn content_range_rejects_garbage() {
        for v in [
            "",
            "bytes",
            "bytes 0-9",
            "items 0-9/10",
            "bytes a-b/10",
            "bytes 9-0/10",
            "bytes 0-9/x",
        ] {
            assert_eq!(parse_content_range(v), None, "{v:?}");
        }
    }
}
