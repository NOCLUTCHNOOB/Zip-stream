# Contracts

Source of truth lives in `crates/zs-core`. Later parts only append here. Never change a
signature without a `DECISIONS.md` entry.

```rust
pub type Result<T> = std::result::Result<T, Error>;

pub enum Error {
    HttpStatus(u16), RangeUnsupported, RemoteChanged, Network(String), Corrupt(String),
    Unsupported(String), UnsafePath(String), LimitExceeded(String),
    CrcMismatch { path: String }, Io(std::io::Error), Cancelled,
}
impl Error { pub fn is_retryable(&self) -> bool; } // 429, 500, 502, 503, 504 and Network only

/// Half-open byte range [start, end). Internal code never uses inclusive ends.
pub struct ByteRange { pub start: u64, pub end: u64 }
impl ByteRange {
    pub fn new(start: u64, end: u64) -> Self;
    pub fn len(&self) -> u64;
    pub fn is_empty(&self) -> bool;
    pub fn split_blocks(&self, block: u64) -> Vec<ByteRange>; // block 0 returns the range whole
}

pub struct SourceIdentity {
    pub total_len: u64,
    pub etag: Option<String>,          // strong ETags only
    pub last_modified: Option<String>,
    pub accepts_ranges: bool,
}

#[async_trait::async_trait]
pub trait RangeSource: Send + Sync {
    fn identity(&self) -> &SourceIdentity;
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes>; // exact length or Err
    async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes>;
    async fn open_full_stream(&self) -> Result<ByteStream>;
}
pub type ByteStream = futures::stream::BoxStream<'static, Result<bytes::Bytes>>;

pub struct Config {
    pub connections: usize,            // 8
    pub block_size: u64,               // 4 MiB
    pub window_bytes: u64,             // 128 MiB, >= 2 * block_size
    pub retries: u32,                  // 5
    pub request_timeout: Duration,     // 30 s
    pub stall_timeout: Duration,       // 10 s
    pub max_entry_uncompressed: u64,   // 64 GiB
    pub max_total_uncompressed: u64,   // 1 TiB
    pub max_ratio: u64,                // 2000
    pub max_entries: u64,              // 5_000_000
}
impl Config { pub fn validate(&self) -> Result<()>; }

pub enum ProgressEvent {
    Planned { entries: u64, compressed: u64, uncompressed: u64 },
    BytesFetched(u64),
    Resumed { entries: u64, compressed: u64 }, // done by an earlier run; counts to the bar, not the speed
    EntryStarted { path: String },
    EntryDone { path: String, bytes: u64 },
    Warning(String),
}
pub trait ProgressSink: Send + Sync { fn on_event(&self, ev: ProgressEvent); }
pub struct NoProgress; // no-op sink (added in Part 0)
```

Cancellation uses `tokio_util::sync::CancellationToken`, passed explicitly into every
long-running function. `ZipEntryPlan` and `DecodeUnit` are added by Parts 5 and 7.

## Added in Part 3

```rust
// zs-core
pub enum Container { Zip, SevenZ, Rar4, Rar5, Gzip, Zstd, Xz, Bzip2, Tar, Raw }
pub fn sniff(head: &[u8]) -> Container;

// zs-net
pub const PROBE_BYTES: u64 = 1024;
pub enum ProbeOutcome {
    Ranged { source: HttpSource, container: Container, head: Bytes },
    NoRange { container: Container, total_len: Option<u64>, first_chunk: Bytes, rest: ByteStream },
}
pub async fn probe(url: &reqwest::Url, cfg: &Config, cancel: &CancellationToken) -> Result<ProbeOutcome>;
pub async fn probe_with(url: &reqwest::Url, cfg: &Config, opts: ClientOptions, cancel: &CancellationToken) -> Result<ProbeOutcome>;
```

## Added in Part 4 (zs-reader)

```rust
pub struct ReaderParams { pub range: ByteRange, pub block_size: u64, pub window_blocks: usize, pub workers: usize, pub hedge_after: Duration }
impl ReaderParams { pub fn from_config(range: ByteRange, cfg: &Config) -> Self; } // hedge_after = 3 s
pub struct ReaderStats { pub peak_buffered_bytes: u64, pub hedges: u64, pub blocks_fetched: u64 }
#[derive(Clone)] pub struct ConnectionGate(/* Semaphore */);
impl ConnectionGate { pub fn new(permits: usize) -> Self; pub async fn acquire(&self) -> Result<OwnedSemaphorePermit>; }
pub struct OrderedRangeReader { /* private */ }
impl OrderedRangeReader {
    pub fn spawn(src: Arc<dyn RangeSource>, p: ReaderParams, gate: ConnectionGate, cancel: CancellationToken) -> Self;
    pub async fn next_block(&mut self) -> Result<Option<Bytes>>;   // ascending; None at end and after an error
    pub fn stats(&self) -> ReaderStats;
    pub fn into_stream(self) -> impl Stream<Item = Result<Bytes>>;
    pub fn into_blocking_read(self, handle: Handle) -> BlockingReader; // impl std::io::Read; errors are io::Error::other(zs_core::Error)
}
```

## Added in Part 5 (zs-zip)

```rust
pub enum Method { Stored, Deflate, Other(u16) }
pub enum EntryKind { File, Dir, Symlink }
pub struct ZipEntryPlan {
    pub index: usize,            // position in offset order
    pub name: String,            // decoded only; sanitised in zs-sink
    pub kind: EntryKind,
    pub method: Method,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub crc32: u32,
    pub local_offset: u64,
    pub span: ByteRange,         // [local_offset, next entry's offset or cd.start)
    pub unix_mode: Option<u32>,
    pub dos_time: (u16, u16),    // (date, time) as stored
}
pub struct ZipPlan { pub entries: Vec<ZipEntryPlan>, pub cd: ByteRange, pub total_compressed: u64, pub total_uncompressed: u64 }
pub async fn plan_zip(src: &dyn RangeSource, cfg: &Config) -> Result<ZipPlan>;
pub fn build_plan(raw: Vec<RawEntry>, cd: ByteRange, cfg: &Config) -> Result<ZipPlan>;
```

## Added in Part 6 (zs-sink)

```rust
pub struct RelPath;  // components(), to_unix_string(), to_path_buf(), parent(), is_empty()
pub fn sanitize_entry_path(raw: &str) -> Result<RelPath>;
pub fn sanitize_entry_path_with(raw: &str, windows_rules: bool) -> Result<RelPath>;
pub struct SinkOptions { pub detect_case_collisions: bool } // Default: true
pub enum OpenMode { CreateNew, Truncate }
pub struct DestRoot;
impl DestRoot {
    pub fn new(root: &Path, opts: SinkOptions) -> Result<Self>;
    pub fn root(&self) -> &Path;
    pub fn resolve_file(&self, rel: &RelPath) -> Result<PathBuf>;
    pub fn create_dir(&self, rel: &RelPath, mode: Option<u32>) -> Result<()>;
    pub fn create_file(&self, rel: &RelPath, expected: Option<u64>, mode: OpenMode) -> Result<EntryWriter>;
}
pub struct EntryWriter;
impl EntryWriter {
    pub fn write_all(&mut self, b: &[u8]) -> Result<()>;   // LimitExceeded past `expected`
    pub fn finish(self, expected_crc: Option<u32>, mtime: Option<SystemTime>, mode: Option<u32>) -> Result<u64>;
    pub fn written(&self) -> u64;
}
pub struct LimitTracker; // new(&Config), check_entry(declared, compressed), total_declared()
pub enum Prealloc { Reserved, SparseFallback }
pub fn preallocate(file: &File, len: u64) -> Result<Prealloc>;
pub fn available_space(path: &Path) -> Result<u64>;
pub fn dos_to_system_time(date: u16, time: u16) -> Option<SystemTime>;
pub fn symlink_target_is_safe(link_dir: &RelPath, target: &str) -> bool;
```

## Added in Part 7 (zs-zip)

```rust
pub struct ExtractOptions { pub cfg: Config, pub dest: PathBuf, pub sink: SinkOptions, pub progress: Arc<dyn ProgressSink>, pub cancel: CancellationToken }
pub struct ExtractReport { pub files: u64, pub dirs: u64, pub skipped: u64, pub bytes_written: u64, pub requests: u64 }
pub async fn extract_zip(src: Arc<dyn RangeSource>, plan: ZipPlan, opts: ExtractOptions) -> Result<ExtractReport>;
pub fn run_entry<R: Read>(stream: R, entry: &ZipEntryPlan, writer: EntryWriter) -> Result<u64>; // stream starts at the local header
pub fn read_local_header<R: Read>(r: &mut R, expected_name: &[u8]) -> Result<u64>;
pub fn io_to_error(e: io::Error) -> Error;  // unwraps zs_core::Error carried inside io::Error
```

## Added in Part 8 (zs-core, zs-zip)

```rust
// zs-core Config: pub batch_target: u64 (8 MiB), pub unit_concurrency: usize (8)
pub struct Unit { pub range: ByteRange, pub entries: Vec<(ZipEntryPlan, RelPath)> }
pub fn make_units(work: Vec<(ZipEntryPlan, RelPath)>, batch_target: u64) -> Vec<Unit>;
pub struct MemoryPlan { pub concurrency: usize, pub window_blocks: usize }
pub fn memory_plan(cfg: &Config, units: usize) -> MemoryPlan;
pub fn peak_unit_buffered_bytes(cfg: &Config, units: usize) -> u64;
pub fn run_unit<R: Read>(stream: R, unit: &Unit, root: &DestRoot, progress: &dyn ProgressSink) -> Result<(u64, u64)>; // (files, bytes)
// zs-testkit::synthetic: many_small(n, size), one_large(size), small_name(i), small_data(i, size)
```

## Added in Part 9

```rust
// zs-sink
pub const JOURNAL_DIR: &str = ".zipstream";
pub struct JournalHeader { pub v: u32, pub container: String, pub total_len: u64, pub etag: Option<String>, pub last_modified: Option<String>, pub entries: u64, pub plan_crc: u32 }
pub struct JournalEntry { pub i: usize, pub name: String, pub size: u64, pub crc: u32 }
impl Journal { pub fn create(dir: &Path, h: &JournalHeader, durable: bool) -> Result<Journal>; pub fn load(dir: &Path) -> Result<Option<Loaded>>;  // (header, finished entries, names of files still ours)
  pub fn open_append(dir: &Path, durable: bool) -> Result<Journal>; pub fn append(&self, e: &JournalEntry) -> Result<()>; pub fn flush(&self) -> Result<()>;
  pub fn finish(self) -> Result<()>; pub fn discard(dir: &Path) -> Result<()>; }
pub fn check_header(old: &JournalHeader, new: &JournalHeader) -> Result<()>;   // Err(RemoteChanged)
pub fn ensure_space(dest: &Path, needed: u64, free_override: Option<u64>) -> Result<()>;  // needed + max(needed/50, 64 MiB) > free => LimitExceeded("need ..")
// zs-zip
pub struct JournalOptions { pub restart: bool, pub verify: bool, pub durable: bool }
// ExtractOptions += journal: Option<JournalOptions>, check_space: bool;  ExtractReport += resumed_files: u64, resumed_bytes: u64
pub fn plan_with_resume(plan: &ZipPlan, dest: &Path, done: &[JournalEntry], verify: bool) -> (Vec<usize>, u64);
pub fn header_for(plan: &ZipPlan, id: &SourceIdentity) -> JournalHeader;
pub struct UnitCtx<'a> { pub root: &'a DestRoot, pub progress: &'a dyn ProgressSink, pub mode: OpenMode, pub journal: Option<&'a Journal>, pub abort_after: Option<(&'a AtomicU64, u64)> }
pub fn run_unit<R: Read>(stream: R, unit: &Unit, ctx: &UnitCtx<'_>) -> Result<(u64, u64)>;
```
CLI: `zipstream extract <URL> <DEST> [--connections N] [--block-size S] [--window S] [--restart] [--verify] [--durable] [--no-space-check] [--no-proxy] [-v|-vv]`, `zipstream probe <URL>`. Exit codes: 0 ok, 1 error, 2 usage, 130 interrupted.

## Added in Part 10 (zs-stream, zs-reader, zs-zip, zs-testkit)

```rust
// zs-stream
pub async fn extract_stream(outcome: ProbeOutcome, name_hint: String, opts: ExtractOptions) -> Result<ExtractReport>;  // gzip, zstd, tar; zip only when the probe said NoRange
pub fn single_file_name(url: &reqwest::Url, container: Container) -> String;
pub fn open_stream(outcome: ProbeOutcome, cfg: &Config, cancel: &CancellationToken) -> OpenedStream;  // { reader, container, identity, stats: Option<StatsHandle>, counting: Option<Arc<CountingSource>> }
pub fn make_decoder(container: Container, r: Reader) -> Result<Reader>;  pub fn detect_inner(r: Reader) -> io::Result<(Inner, Reader)>;  // Inner::{Tar, Single}
pub struct Meter;  // produced(n, entry_so_far) -> Result<()>: ratio, entry/total caps, cancel, free space every 256 MiB
// zs-reader: OrderedRangeReader::stats_handle() -> StatsHandle { get() -> ReaderStats }
// zs-zip: pub struct CountingSource { new(Arc<dyn RangeSource>), requests() }, resume::file_crc(path) -> Option<u32>
// zs-testkit::fixtures: tar(&[TarItem]), tar_gz, tar_zst, tar_raw_name(name, data), gzip, zstd_bytes, gzip_zeros(n), zip_streamed(entries, deflate); enum TarItem { File(&str, Vec<u8>), Dir(&str), Symlink(&str, &str) }
```
CLI routing: ranged zip -> Mode A; unranged zip, gzip, zstd, tar -> `extract_stream`; everything else "not supported yet (planned in Part N)".

## Added in Part 15 (zs-stream feature `rar`, zs-testkit)

```rust
// zs-stream, only with `--features rar`
pub async fn extract_rar(outcome: ProbeOutcome, opts: ExtractOptions) -> Result<ExtractReport>;  // Container::Rar4 | Rar5; sequential; no resume
pub mod rar { fn ensure_utf8_locale(); fn extract_rar_blocking<R: Read>(r: R, ctx: &mut RarCtx) -> Result<RarReport>; fn is_volume(head: &[u8]) -> bool; struct RewindHead<R>; }
pub mod rar_scan { struct Scan; struct Shared { pending, encrypted, ended, lost }; struct HeaderInfo { name, redirect } }
// zs-testkit::rar: rar5_stored(&[RarItem]) -> Vec<u8>;  enum RarItem { File(&str, &[u8]), Dir(&str) }
```
CLI: `--features rar` on zs-cli routes `Container::Rar4/Rar5` to `extract_rar`; without it the message is `built without RAR support (rebuild with --features rar)`.
Errors: encrypted -> `Unsupported("encrypted")`, multi-volume -> `Unsupported`, truncated/other libarchive failures -> `Corrupt`, names -> `UnsafePath`.

## Added for the app (zs-engine)

```rust
pub fn init();                                   // once, before any thread starts
pub struct Settings { connections: Connections, block_size, window_bytes, decode_threads: Option<usize>, no_proxy }
impl Settings { pub fn validate(&self) -> Result<()>; }
pub async fn open(url: &Url, settings: &Settings, cancel: CancellationToken) -> Result<Opened>;
impl Opened {
    pub fn container(&self) -> Container;  pub fn ranged(&self) -> bool;  pub fn total_len(&self) -> Option<u64>;
    pub fn check_extractable(&self) -> Result<()>;             // no request; Err says why only "download" is possible
    pub async fn inspect(self) -> Inspection;                  // zip: Option<Result<ZipSummary>>
    pub async fn prepare_extract(self) -> Result<ExtractJob>;  // nothing written yet
    pub async fn download(self, DownloadRequest, Arc<dyn ProgressSink>) -> Result<RawReport>;
}
impl ExtractJob {
    pub fn summary(&self) -> Option<ZipSummary>;
    pub async fn run(self, ExtractRequest, Arc<dyn ProgressSink>) -> Result<ExtractReport>;
}
pub fn parse_url(&str) -> Result<Url>;  pub fn scrub(&str) -> String;  pub fn default_out_name(&Url) -> String;  pub fn container_name(Container) -> &'static str;
```
All futures are `Send`. The token given to `open` cancels everything that follows.

## Added for local files (step 2)

```rust
// zs-sink
SinkOptions += protect: Option<PathBuf>                     // never truncated: the archive being read
pub enum OpenMode { CreateNew, Resume, Truncate }           // Truncate only for an explicit restart
impl DestRoot { pub fn tracking(self, journal: Option<&Arc<Journal>>, owned: HashSet<String>) -> Self; }
impl Journal { pub fn created(&self, name); pub fn removed(&self, name); }
// zs-stream
pub fn extract_stream_versioned(outcome, name_hint, version: Option<String>, opts);
pub fn single_name(file_name: &str, container) -> String;
// zs-engine
pub enum Input { Link(Url), Path(PathBuf) }  pub fn parse_input(&str) -> Result<Input>;
pub fn open_file(path: &Path, settings: &Settings, cancel) -> Result<Opened>;   // download() is refused
Opened::is_local();  Inspection += local: bool
pub fn find_archives(dir) -> Result<Vec<FolderItem { archive, folder_name }>>;
pub fn default_folder_name(archive) -> String;  pub fn holds_other_files(dest) -> bool;
```

## Added for the app: pause and link replacement (zs-net, zs-core, zs-engine)

```rust
// zs-core: RangeSource::held(&self) -> bool { false }   // waiting on purpose; do not measure
// zs-net
pub enum LinkState { Running, Paused, Expired, Offline }
impl LinkControl {   // HttpSource::control()
    pub fn state(&self) -> LinkState;
    pub fn hold_on_failure(&self);          // off by default: the CLI still fails
    pub fn pause(&self);  pub fn resume(&self);
    pub async fn replace(&self, url: Url) -> Result<()>;   // RemoteChanged: a different file
    pub fn fingerprint(&self) -> Fingerprint;              // serde; keep beside resume data
}
impl HttpSource { pub async fn continue_from(&mut self, then: &Fingerprint) -> Result<()>; }
// zs-engine: Opened::{control, continue_from}; ExtractRequest::overwrite; DownloadRequest::replace
```

