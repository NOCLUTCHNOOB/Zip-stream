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

/// The file name a server suggests in `Content-Disposition` (`filename*=UTF-8''...` first,
/// then `filename=...`), cut down to its last path component. `None` if there is none or
/// nothing usable is left. The caller still has to make it safe for its file system.
pub fn content_disposition_name(value: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;
    for (key, val) in disposition_params(value) {
        match key.to_ascii_lowercase().as_str() {
            "filename*" => extended = extended.or_else(|| decode_ext_value(&val)),
            "filename" => plain = plain.or(Some(val)),
            _ => {}
        }
    }
    let name = extended.or(plain)?;
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().to_string();
    (!cleaned.is_empty() && cleaned != "." && cleaned != ".." && cleaned.len() <= 255)
        .then_some(cleaned)
}

/// `key=value` pairs after the first `;`, with quotes removed and `\x` unescaped.
fn disposition_params(value: &str) -> Vec<(String, String)> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted && c == '\\' && matches!(chars.peek(), Some('"' | '\\')) {
            // A quoted pair. Any other backslash is kept: some servers send Windows paths
            // unescaped, and those must still be cut at the separator.
            cur.extend(chars.next());
        } else if c == '"' {
            quoted = !quoted;
        } else if c == ';' && !quoted {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    parts
        .into_iter()
        .skip(1)
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((k.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// RFC 5987: `charset'language'percent-encoded`. UTF-8 and ISO-8859-1 only.
fn decode_ext_value(v: &str) -> Option<String> {
    let mut it = v.splitn(3, '\'');
    let charset = it.next()?.to_ascii_lowercase();
    let _language = it.next()?;
    let encoded = it.next()?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let raw = encoded.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = raw
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            bytes.push(raw[i]);
            i += 1;
        }
    }
    match charset.as_str() {
        "utf-8" => String::from_utf8(bytes).ok(),
        "iso-8859-1" => Some(bytes.into_iter().map(char::from).collect()),
        _ => None,
    }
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

    #[test]
    fn names_from_content_disposition() {
        let n = content_disposition_name;
        assert_eq!(
            n(r#"attachment; filename="Dirt-Town.zip""#).as_deref(),
            Some("Dirt-Town.zip")
        );
        assert_eq!(
            n("attachment; filename=game.zip").as_deref(),
            Some("game.zip")
        );
        assert_eq!(
            n(r#"attachment; filename="a;b.zip"; size=3"#).as_deref(),
            Some("a;b.zip")
        );
        assert_eq!(
            n(r#"attachment; filename="say \"hi\".zip""#).as_deref(),
            Some(r#"say "hi".zip"#)
        );
        // The extended form wins, in either order.
        assert_eq!(
            n("attachment; filename=\"x.zip\"; filename*=UTF-8''na%C3%AFve%20file.zip").as_deref(),
            Some("naïve file.zip")
        );
        assert_eq!(
            n("attachment; filename*=iso-8859-1''caf%E9.zip; filename=\"x.zip\"").as_deref(),
            Some("café.zip")
        );
        // Folders are dropped, so a server cannot point outside the download folder.
        assert_eq!(
            n(r#"attachment; filename="..\..\evil/pay.zip""#).as_deref(),
            Some("pay.zip")
        );
        assert_eq!(
            n(r#"attachment; filename="..\..\evil\pay.zip""#).as_deref(),
            Some("pay.zip")
        );
        assert_eq!(n(r#"attachment; filename="..""#), None);
        assert_eq!(n(r#"attachment; filename="/""#), None);
        assert_eq!(n(r#"attachment; filename="""#), None);
        assert_eq!(n("attachment"), None);
        assert_eq!(n("inline; filename*=UTF-8''%ZZ.zip"), None);
        assert_eq!(n("attachment; filename*=klingon''abc"), None);
        assert_eq!(
            n("attachment; filename=\"a\u{7}b.zip\"").as_deref(),
            Some("ab.zip")
        );
    }
}
