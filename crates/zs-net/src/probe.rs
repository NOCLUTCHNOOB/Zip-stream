//! Pre-flight probe: one `Range: bytes=0-1023` GET that learns Range support, the object's
//! identity (size, strong ETag, final URL after redirects) and its container type.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::header::{CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE, RETRY_AFTER};
use tokio_util::sync::CancellationToken;
use zs_core::{sniff, ByteStream, Config, Container, Error, Result, SourceIdentity};

use crate::client::{build_client_with, ClientOptions};
use crate::header::{content_disposition_name, parse_content_range};
use crate::retry::{retry_with, RetryPolicy};
use crate::source::{body_stream, map_reqwest, HttpSource};

/// Bytes requested by the probe. 1 KiB so the tar `ustar` marker (offset 257) is visible.
pub const PROBE_BYTES: u64 = 1024;

#[allow(clippy::large_enum_variant)] // one value per run, never stored in bulk
pub enum ProbeOutcome {
    /// The server honours ranges. `head` holds the first bytes of the object.
    Ranged {
        source: HttpSource,
        container: Container,
        head: Bytes,
        /// The file name the server suggests (`Content-Disposition`), as sent.
        name: Option<String>,
    },
    /// The server answered 200 to a range request. The open connection is handed over:
    /// `first_chunk` followed by `rest` is the whole object from byte 0.
    NoRange {
        container: Container,
        total_len: Option<u64>,
        first_chunk: Bytes,
        rest: ByteStream,
        /// The file name the server suggests (`Content-Disposition`), as sent.
        name: Option<String>,
    },
}

pub async fn probe(
    url: &reqwest::Url,
    cfg: &Config,
    cancel: &CancellationToken,
) -> Result<ProbeOutcome> {
    probe_with(url, cfg, ClientOptions::default(), cancel).await
}

pub async fn probe_with(
    url: &reqwest::Url,
    cfg: &Config,
    opts: ClientOptions,
    cancel: &CancellationToken,
) -> Result<ProbeOutcome> {
    cfg.validate()?;
    let client = build_client_with(cfg, opts)?;
    let retry_after = AtomicU64::new(0);
    let policy = RetryPolicy::default();
    let hint = || match retry_after.swap(0, Ordering::SeqCst) {
        0 => None,
        ms => Some(Duration::from_millis(ms)),
    };

    let resp = retry_with(cfg, &policy, cancel, &hint, || async {
        let req = client
            .get(url.clone())
            .header(RANGE, format!("bytes=0-{}", PROBE_BYTES - 1));
        let resp = tokio::select! {
            _ = cancel.cancelled() => Err(Error::Cancelled),
            r = tokio::time::timeout(cfg.request_timeout, req.send()) => match r {
                Err(_) => Err(Error::Network("request timeout".into())),
                Ok(Err(e)) => Err(map_reqwest(e)),
                Ok(Ok(resp)) => Ok(resp),
            },
        }?;
        let code = resp.status().as_u16();
        if code == 429 || code == 503 {
            if let Some(s) = resp
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                retry_after.store(s.saturating_mul(1000), Ordering::SeqCst);
            }
        }
        if matches!(code, 429 | 500 | 502 | 503 | 504) {
            return Err(Error::HttpStatus(code));
        }
        Ok(resp)
    })
    .await?;

    // Resolve redirects once: later range requests go straight to the final URL.
    let final_url = resp.url().clone();
    let status = resp.status().as_u16();
    HttpSource::check_encoding(resp.headers())?;
    let headers = resp.headers().clone();
    let name = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| content_disposition_name(&String::from_utf8_lossy(v.as_bytes())));
    let limiter = crate::rate::shared(cfg.max_rate);
    let cr = headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);

    let make_identity = |total_len: u64| SourceIdentity {
        total_len,
        // Weak ETags cannot validate byte ranges, so they are dropped.
        etag: headers
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.trim_start().starts_with("W/"))
            .map(str::to_string),
        last_modified: headers
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        accepts_ranges: true,
    };
    let make_source = |identity: SourceIdentity| {
        let source = HttpSource::new(
            client.clone(),
            final_url.clone(),
            identity,
            cfg.clone(),
            cancel.clone(),
        );
        source.control().set_original(url.clone());
        source
    };

    match status {
        206 => {
            let total = cr
                .and_then(|c| c.total)
                .ok_or_else(|| Error::Network("206 without a usable Content-Range total".into()))?;
            let mut stream = body_stream(resp, cfg.stall_timeout, cancel.clone(), None);
            let mut head = BytesMut::new();
            while let Some(chunk) = stream.next().await {
                head.extend_from_slice(&chunk?);
                if head.len() as u64 > PROBE_BYTES {
                    return Err(Error::Network(
                        "probe body longer than requested range".into(),
                    ));
                }
            }
            let head = head.freeze();
            let container = sniff(&head);
            Ok(ProbeOutcome::Ranged {
                source: make_source(make_identity(total)),
                container,
                head,
                name,
            })
        }
        // An empty object: `bytes 0-1023` is unsatisfiable and the server says `*/0`.
        416 if cr.as_ref().and_then(|c| c.total) == Some(0) => Ok(ProbeOutcome::Ranged {
            source: make_source(make_identity(0)),
            container: Container::Raw,
            head: Bytes::new(),
            name,
        }),
        200 => {
            let total_len = resp.content_length();
            let mut stream = body_stream(resp, cfg.stall_timeout, cancel.clone(), limiter);
            let mut first = BytesMut::new();
            while (first.len() as u64) < PROBE_BYTES {
                match stream.next().await {
                    Some(chunk) => first.extend_from_slice(&chunk?),
                    None => break,
                }
            }
            let first_chunk = first.freeze();
            let container = sniff(&first_chunk);
            Ok(ProbeOutcome::NoRange {
                container,
                total_len,
                first_chunk,
                rest: stream,
                name,
            })
        }
        code => Err(Error::HttpStatus(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_testkit::fixtures::{pseudo_random, zip_deflate};
    use zs_testkit::{Behavior, TestServer};

    const OPTS: ClientOptions = ClientOptions {
        force_http1: false,
        no_proxy: true,
    };

    async fn run(s: &TestServer, path: &str) -> Result<ProbeOutcome> {
        let url = reqwest::Url::parse(&s.url(path)).unwrap();
        probe_with(&url, &Config::default(), OPTS, &CancellationToken::new()).await
    }

    fn sample_zip() -> Vec<u8> {
        zip_deflate(&[("a.txt", b"hello hello hello".to_vec())])
    }

    #[tokio::test]
    async fn ranged_server_gives_identity_and_one_request() {
        let data = sample_zip();
        let s = TestServer::start().await;
        s.add_file(
            "/f.bin",
            data.clone(),
            Behavior {
                etag: Some("\"v1\"".into()),
                ..Behavior::default()
            },
        );
        let ProbeOutcome::Ranged {
            source,
            container,
            head,
            ..
        } = run(&s, "/f.bin").await.unwrap()
        else {
            panic!("expected Ranged");
        };
        use zs_core::RangeSource;
        assert_eq!(container, Container::Zip);
        assert_eq!(source.identity().total_len, data.len() as u64);
        assert_eq!(source.identity().etag.as_deref(), Some("\"v1\""));
        assert!(source.identity().accepts_ranges);
        assert_eq!(&head[..], &data[..data.len().min(1024)]);
        let log = s.requests();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].range.as_deref(), Some("bytes=0-1023"));
    }

    #[tokio::test]
    async fn no_range_server_hands_over_the_open_stream() {
        let data = pseudo_random(7, 50_000);
        let s = TestServer::start().await;
        s.add_file(
            "/f.bin",
            data.clone(),
            Behavior {
                ranges: false,
                ..Behavior::default()
            },
        );
        let ProbeOutcome::NoRange {
            container,
            total_len,
            first_chunk,
            mut rest,
            ..
        } = run(&s, "/f.bin").await.unwrap()
        else {
            panic!("expected NoRange");
        };
        assert_eq!(container, Container::Raw);
        assert_eq!(total_len, Some(50_000));
        let mut all = first_chunk.to_vec();
        while let Some(c) = rest.next().await {
            all.extend_from_slice(&c.unwrap());
        }
        assert_eq!(all, data);
        assert_eq!(s.requests().len(), 1);
    }

    #[tokio::test]
    async fn weak_etag_is_stored_as_none() {
        let s = TestServer::start().await;
        s.add_file(
            "/f.bin",
            vec![1; 100],
            Behavior {
                etag: Some("W/\"abc\"".into()),
                ..Behavior::default()
            },
        );
        let ProbeOutcome::Ranged { source, .. } = run(&s, "/f.bin").await.unwrap() else {
            panic!("expected Ranged");
        };
        use zs_core::RangeSource;
        assert_eq!(source.identity().etag, None);
    }

    #[tokio::test]
    async fn redirect_is_followed_once_and_final_url_reused() {
        let data = pseudo_random(3, 5_000);
        let s = TestServer::start().await;
        s.add_file("/final.bin", data.clone(), Behavior::default());
        s.add_redirect("/r", "/final.bin");
        let ProbeOutcome::Ranged { source, .. } = run(&s, "/r").await.unwrap() else {
            panic!("expected Ranged");
        };
        use zs_core::{ByteRange, RangeSource};
        let got = source.read_range(ByteRange::new(10, 20)).await.unwrap();
        assert_eq!(&got[..], &data[10..20]);
        assert_eq!(s.requests_for("/r").len(), 1);
        assert_eq!(s.requests_for("/final.bin").len(), 2);
    }

    #[tokio::test]
    async fn empty_file_is_raw_with_zero_length() {
        let s = TestServer::start().await;
        s.add_file("/f.bin", Vec::new(), Behavior::default());
        let ProbeOutcome::Ranged {
            source,
            container,
            head,
            ..
        } = run(&s, "/f.bin").await.unwrap()
        else {
            panic!("expected Ranged");
        };
        use zs_core::RangeSource;
        assert_eq!(container, Container::Raw);
        assert_eq!(source.identity().total_len, 0);
        assert!(head.is_empty());
    }

    #[tokio::test]
    async fn lying_name_and_content_type_are_ignored() {
        let s = TestServer::start().await;
        s.add_file("/notes.txt", sample_zip(), Behavior::default());
        let ProbeOutcome::Ranged { container, .. } = run(&s, "/notes.txt").await.unwrap() else {
            panic!("expected Ranged");
        };
        assert_eq!(container, Container::Zip);
    }

    #[tokio::test]
    async fn one_503_then_success() {
        let s = TestServer::start().await;
        s.add_file(
            "/f.bin",
            sample_zip(),
            Behavior {
                fail_first: Some((1, 503)),
                ..Behavior::default()
            },
        );
        assert!(matches!(
            run(&s, "/f.bin").await.unwrap(),
            ProbeOutcome::Ranged { .. }
        ));
        assert_eq!(s.requests().len(), 2);
    }

    #[tokio::test]
    async fn missing_file_is_404_without_retry() {
        let s = TestServer::start().await;
        let r = run(&s, "/nope").await;
        assert!(matches!(r, Err(Error::HttpStatus(404))));
        assert_eq!(s.requests().len(), 1);
    }

    #[tokio::test]
    async fn gzip_and_tar_are_recognised_from_the_head() {
        let s = TestServer::start().await;
        let mut gz = vec![0x1F, 0x8B, 8, 0];
        gz.extend(pseudo_random(1, 500));
        s.add_file("/a", gz, Behavior::default());
        let mut tar = vec![0u8; 2048];
        tar[257..262].copy_from_slice(b"ustar");
        s.add_file("/b", tar, Behavior::default());
        let ProbeOutcome::Ranged { container: c1, .. } = run(&s, "/a").await.unwrap() else {
            panic!()
        };
        let ProbeOutcome::Ranged { container: c2, .. } = run(&s, "/b").await.unwrap() else {
            panic!()
        };
        assert_eq!(c1, Container::Gzip);
        assert_eq!(c2, Container::Tar);
    }

    #[tokio::test]
    async fn the_servers_file_name_comes_out_of_the_probe() {
        for ranges in [true, false] {
            let s = TestServer::start().await;
            s.add_file(
                "/download/abc",
                sample_zip(),
                Behavior {
                    ranges,
                    content_disposition: Some(r#"attachment; filename="Real Name.zip""#.into()),
                    ..Behavior::default()
                },
            );
            let name = match run(&s, "/download/abc").await.unwrap() {
                ProbeOutcome::Ranged { name, .. } | ProbeOutcome::NoRange { name, .. } => name,
            };
            assert_eq!(name.as_deref(), Some("Real Name.zip"), "ranges: {ranges}");
        }
        let s = TestServer::start().await;
        s.add_file("/f.zip", sample_zip(), Behavior::default());
        match run(&s, "/f.zip").await.unwrap() {
            ProbeOutcome::Ranged { name, .. } => assert_eq!(name, None),
            ProbeOutcome::NoRange { .. } => panic!("expected Ranged"),
        }
    }
}
