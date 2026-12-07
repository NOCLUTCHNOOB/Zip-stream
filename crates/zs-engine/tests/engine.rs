//! The engine the way a front end uses it: open a link, then inspect, extract or download.

use std::sync::{Arc, Mutex};

use zs_engine::{
    open, parse_url, CancellationToken, Connections, Container, DownloadRequest, Error,
    ExtractRequest, ProgressEvent, ProgressSink, Settings, Url,
};
use zs_testkit::fixtures::{compressible, zip_deflate};
use zs_testkit::{Behavior, TestServer};

#[derive(Default)]
struct Events(Mutex<Vec<ProgressEvent>>);

impl ProgressSink for Events {
    fn on_event(&self, ev: ProgressEvent) {
        self.0.lock().unwrap().push(ev);
    }
}

fn settings() -> Settings {
    Settings {
        no_proxy: true,
        ..Settings::default()
    }
}

async fn serve(path: &str, body: Vec<u8>, b: Behavior) -> (TestServer, Url) {
    let s = TestServer::start().await;
    s.add_file(path, body, b);
    let url = parse_url(&s.url(path)).unwrap();
    (s, url)
}

#[tokio::test]
async fn a_zip_link_is_described_then_extracted_or_downloaded() {
    let data = compressible(1, 200_000);
    let zip = zip_deflate(&[("a.txt", data.clone()), ("dir/b.txt", data.clone())]);
    let (_s, url) = serve("/f.zip", zip.clone(), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();

    let found = open(&url, &settings(), CancellationToken::new())
        .await
        .unwrap()
        .inspect()
        .await;
    assert_eq!(found.container, Container::Zip);
    assert_eq!(found.total_len, Some(zip.len() as u64));
    assert!(found.ranged);
    assert_eq!(found.zip.unwrap().unwrap().entries, 2);

    let opened = open(&url, &settings(), CancellationToken::new())
        .await
        .unwrap();
    opened.check_extractable().unwrap();
    let job = opened.prepare_extract().await.unwrap();
    assert_eq!(job.summary().unwrap().uncompressed, 400_000);
    let events = Arc::new(Events::default());
    let dest = tmp.path().join("out");
    let report = job
        .run(ExtractRequest::new(&dest), events.clone())
        .await
        .unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(std::fs::read(dest.join("dir/b.txt")).unwrap(), data);
    assert!(events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, ProgressEvent::Planned { entries: 2, .. })));

    // The same link can also be saved without extracting.
    let out = tmp.path().join("f.zip");
    let report = open(&url, &settings(), CancellationToken::new())
        .await
        .unwrap()
        .download(DownloadRequest::new(&out), Arc::new(Events::default()))
        .await
        .unwrap();
    assert_eq!(report.bytes, zip.len() as u64);
    assert_eq!(std::fs::read(out).unwrap(), zip);
}

#[tokio::test]
async fn a_plain_file_can_only_be_downloaded() {
    let (_s, url) = serve("/notes.bin", vec![7u8; 5000], Behavior::default()).await;
    let opened = open(&url, &settings(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(opened.container(), Container::Raw);
    assert!(matches!(
        opened.check_extractable(),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        opened.prepare_extract().await,
        Err(Error::Unsupported(_))
    ));
}

#[tokio::test]
async fn cancelling_after_open_stops_the_job() {
    let zip = zip_deflate(&[("a.txt", compressible(2, 100_000))]);
    let (_s, url) = serve("/f.zip", zip, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let job = open(&url, &settings(), cancel.clone())
        .await
        .unwrap()
        .prepare_extract()
        .await
        .unwrap();
    cancel.cancel();
    let r = job
        .run(
            ExtractRequest::new(tmp.path().join("out")),
            Arc::new(Events::default()),
        )
        .await;
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
}

#[tokio::test]
async fn bad_settings_are_rejected_before_any_request() {
    let (s, url) = serve("/f.bin", vec![0u8; 10], Behavior::default()).await;
    let bad = Settings {
        connections: Connections::Fixed(1000),
        ..settings()
    };
    assert!(open(&url, &bad, CancellationToken::new()).await.is_err());
    assert_eq!(s.requests().len(), 0);
}

/// The app runs these on a multi-threaded runtime, so the futures must be `Send`.
#[test]
fn futures_can_move_between_threads() {
    fn send<T: Send>(_: T) {}
    let url = parse_url("http://localhost/x").unwrap();
    let settings = settings();
    send(open(&url, &settings, CancellationToken::new()));
    #[allow(dead_code)]
    fn never_called(a: zs_engine::Opened, b: zs_engine::Opened, c: zs_engine::Opened) {
        send(a.inspect());
        send(b.prepare_extract());
        send(c.download(DownloadRequest::new("x"), Arc::new(Events::default())));
    }
    #[allow(dead_code)]
    fn never_run(job: zs_engine::ExtractJob) {
        send(job.run(ExtractRequest::new("x"), Arc::new(Events::default())));
    }
}
