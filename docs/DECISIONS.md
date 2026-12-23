# Decisions

| Date | Part | Decision | Reason |
| --- | --- | --- | --- |
| 2026-12-02 | 0 | Added `NoProgress` no-op `ProgressSink` to zs-core | Handy default for tests and library callers |
| 2026-12-02 | 0 | `Config::validate` reports problems as `Error::Unsupported("invalid config: ...")` | Contracts define no dedicated config error variant |
| 2026-12-02 | 0 | Crates other than zs-core only list the dependencies the layout allows; external deps are added by the part that first needs them | Keeps Part 0 compile-clean and fast |
| 2026-12-02 | 1 | `zs-testkit` fixture builders use `expect` with messages | Dev-only test-support crate; failures mean bad fixture input, and returning Result everywhere would burden every test |
| 2026-12-02 | 1 | `zip` dependency uses `default-features = false, features = ["deflate"]` | Avoids C-backed codecs (bzip2, zstd) in the test kit |
| 2026-12-02 | 2 | `ContentRange` has `Option` fields (`start`, `end_inclusive`, `total`) | One type covers `bytes a-b/total`, `bytes a-b/*` and `bytes */total` |
| 2026-12-02 | 2 | Added `build_client_with(cfg, ClientOptions)`; `build_client(cfg, force_http1)` kept as in the plan | Tests need `no_proxy` |
| 2026-12-02 | 2 | Added `retry_with(cfg, policy, cancel, hint, op)` beside `retry(cfg, cancel, op)`; `RetryPolicy` holds base, cap and max Retry-After | Lets tests use millisecond backoff and carries the Retry-After hint |
| 2026-12-02 | 2 | `HttpSource` rejects non-identity `Content-Encoding` now, not in Part 16 | Cheap, and protects every later part |
| 2026-12-02 | 3 | Added `probe_with(url, cfg, ClientOptions, cancel)`; `probe` calls it with defaults | Tests must bypass proxy env vars |
| 2026-12-02 | 3 | `NoRange.first_chunk` may exceed 1 KiB; `first_chunk` + `rest` is the full object | Avoids splitting a chunk and re-chaining a stream |
| 2026-12-02 | 3 | `Container` and `sniff` also recognise `Bzip2` (`BZh`), as in the contract list | Plan enum includes it |
| 2026-12-02 | 3 | `ProbeOutcome` allows `clippy::large_enum_variant` | Signature fixed by the plan; one instance per run |
| 2026-12-03 | 4 | `Window::next` named `advance` | clippy `should_implement_trait` under `-D warnings` |
| 2026-12-03 | 4 | `Window::fail(idx, err)`: failure is tied to a block index; lower blocks are still delivered first | Matches the required test "error on block 5 surfaces after blocks 0 to 4" even with several workers |
| 2026-12-03 | 4 | Added `ReaderParams::from_config(range, cfg)`, `ReaderStats.blocks_fetched`, and `BlockingReader` as the named return type of `into_blocking_read` | `impl Read` return type was not nameable by callers that store it |
| 2026-12-03 | 4 | The reader fuses after an error (`next_block` returns `Ok(None)`) | Avoids a second error and makes `into_stream` terminate |
| 2026-12-03 | 5 | Zip64 parsing is split into `find_zip64_locator` + `parse_zip64_eocd` (plan said `parse_zip64(tail, eocd_pos)`) | The Zip64 record may lie outside the tail buffer and then needs its own range read |
| 2026-12-03 | 5 | `ZipEntryPlan.index` = position in offset order | Part 7 and the Part 9 journal iterate in offset order |
| 2026-12-03 | 5 | Stored entries whose compressed and uncompressed sizes differ are rejected as `Corrupt` | Cannot be valid, and it blocks a size-confusion trick |
| 2026-12-03 | 5 | zs-zip has dev-dependencies on `zs-testkit`, `zip`, `tokio`, `async-trait`, `bytes` only | Test-only; production deps stay core, reader, sink, futures |
| 2026-12-03 | 6 | `create_file(rel, expected: Option<u64>, mode)` instead of `expected: u64` | Mode B single compressed files have no known size (Part 10) |
| 2026-12-03 | 6 | `preallocate` returns `Prealloc::{Reserved, SparseFallback}` instead of `()` | Part 12 must warn when only a sparse `set_len` worked |
| 2026-12-03 | 6 | Added `dos_to_system_time` and `sanitize_entry_path_with(raw, windows_rules)` | Part 7 needs the mtime conversion; Windows rules must be testable on Linux |
| 2026-12-03 | 6 | Case-collision check uses `to_lowercase()` on the whole relative path, and also rejects exact duplicates | Simple and conservative; duplicate names are an error per the security suite |
| 2026-12-03 | 6 | TOCTOU between symlink check and open accepted for now | Closing it needs `cap-std`/`openat`; scheduled for Part 16 |
| 2026-12-03 | 6 | Dropped unfinished `EntryWriter` removes its file | One mechanism covers errors, cancellation and panics |
| 2026-12-03 | 7 | `prepare` runs in two passes: validation with no filesystem access, then directories/empty files/symlink warnings | A zip-slip or over-limit archive must write nothing at all, including the destination root |
| 2026-12-03 | 7 | Entry concurrency is capped by reaping a `JoinSet` when `len >= connections` instead of a second semaphore | One fewer primitive; the shared `ConnectionGate` still caps total requests |
| 2026-12-03 | 7 | `run_entry(stream, entry, writer)` derives mtime and mode from the plan; owner-unreadable modes are not applied | Keeps the signature from the plan and avoids unreadable output files |
| 2026-12-03 | 7 | zs-zip gains normal deps `tokio`, `tokio-util`, `flate2`, `bytes`, `async-trait`; dev-deps `zs-net`, `reqwest`, `tempfile` | Needed by the orchestration and the end-to-end tests |
| 2026-12-03 | 8 | New `Config` fields `batch_target`, `unit_concurrency` | Needed to size batches and bound concurrent units; both have validated defaults |
| 2026-12-03 | 8 | One `Unit {range, entries}` type for batches and large entries; large = unit with one entry | One decode path (`run_unit`) instead of two |
| 2026-12-03 | 8 | Memory plan divides `window_bytes` among in-flight units instead of per-kind budgets | A single unit gets the whole window for max parallelism; many units share it; bound holds by construction |
| 2026-12-03 | 8 | Skipped `BlockingReader::stats()` | No consumer; reader-level stats already exist |
| 2026-12-03 | 8 | Entry concurrency now `unit_concurrency` (via memory plan) instead of `connections` | Supersedes the Part 7 JoinSet cap; `ConnectionGate` still caps requests |
| 2026-12-04 | 9 | `ExtractOptions` gains `journal: Option<JournalOptions>` and `check_space: bool`; `ExtractReport` gains `resumed_files`, `resumed_bytes` | Resume and the space check live inside `extract_zip` so validation, journal and file creation stay in the required order |
| 2026-12-04 | 9 | `run_unit(stream, unit, &UnitCtx)` replaces the 4-argument form | The context (root, progress, open mode, journal, test hook) grows too long for positional arguments |
| 2026-12-04 | 9 | `plan_with_resume` as specified (`-> (Vec<usize>, u64)`) but indices are positions in `plan.entries`; takes `dest`, journal entries and `verify` | Needs the file system to confirm that a journaled file still exists with the right size |
| 2026-12-04 | 9 | `prepare` split into `validate` + `materialize`; `prepare` kept for tests only | Journal reading and the space check must happen between the two passes |
| 2026-12-04 | 9 | `OpenMode::Truncate` for any run that resumes or restarts | A rerun finds the empty files and directories the first run created |
| 2026-12-04 | 9 | Archive entries under `.zipstream/` are rejected as `UnsafePath` | The journal directory must not collide with archive content |
| 2026-12-04 | 9 | Test hooks are behind the `test-hooks` cargo feature of zs-zip, enabled only through zs-cli's dev-dependencies | Release binaries cannot be steered by environment variables |
| 2026-12-04 | 9 | `zs-net` (outside the part's file list): `read_suffix` sends an explicit range; client adds roots from `SSL_CERT_FILE` | Found on a real host (501 for `bytes=-N`) and behind a re-signing proxy |
| 2026-12-04 | 9 | Dependencies added: serde, serde_json (zs-sink); clap, indicatif, tracing-subscriber (zs-cli); assert_cmd (dev) | As the plan lists |
| 2026-12-04 | 10 | `zs-stream` depends on `zs-zip` and reuses `ExtractOptions`/`ExtractReport`/`JournalOptions` and `decode::io_to_error` | One options type for the CLI; avoids a second error-mapping copy. `resumed_*` doubles as the plan's `bytes_skipped` |
| 2026-12-04 | 10 | `extract_stream(outcome, name_hint, opts)` takes the output name for single files | The plan's two-argument form has no way to name `data.csv.gz`'s output |
| 2026-12-04 | 10 | Extra file `zs-stream/src/meter.rs` | Limits for unplanned data are shared by tar, single-file and zip-stream paths |
| 2026-12-04 | 10 | `zs-reader`: `StatsHandle`/`OrderedRangeReader::stats_handle` instead of `BlockingReader::stats` | The reader is boxed as `dyn Read`; a cloneable handle survives that |
| 2026-12-04 | 10 | `zs_zip::CountingSource` made public; `resume::file_crc` made public | Reused by zs-stream |
| 2026-12-04 | 10 | Tar journal entries store our own CRC32 | tar has none; lets `--verify` work for streams |
| 2026-12-04 | 10 | Zip over a stream: no resume, data-descriptor zips unsupported | zip crate's stream reader needs sizes in the local header (checked: deflate with descriptors fails too) |
| 2026-12-04 | 10 | Dependencies added: tar, zstd (workspace; zs-stream, zs-testkit), zip (zs-stream) | As the plan lists |
| 2026-12-04 | 11 | `Config.decode_threads` (default min(cpus,4)) and CLI `--decode-threads` | Plan says threads = min(cpus, 4); needs to be tunable for the timing gate |
| 2026-12-04 | 11 | Dependency added: liblzma 0.4 (default-features=false) | xz decoding; needs a C compiler, noted in README |
| 2026-12-04 | 11 | `source::open_stream` is async and takes `Taps`; returns `OpenedStream{decoded, notes,..}` | Parallel path yields already-decoded bytes and needs a tail read before choosing |
| 2026-12-04 | 11 | Extra files `xz.rs`, `zstd_seekable.rs`, `parallel.rs`, `zs-reader/src/ordered_map.rs` | Parsing, choice logic and the ordered map are separately testable |
| 2026-12-04 | 11 | `zs-net` `body_stream` fused | Probe can hit end-of-body before handing `rest` on |
| 2026-12-05 | 12 | `RawOptions{cfg,out,overwrite,partial_suffix,crc32,progress,cancel}` and `RawReport{bytes,blocks,resumed_blocks}`; extra `download_sequential(first, rest, total_len, opts)` | The plan's snippet was truncated; the no-range path needs the probe's open stream, not a RangeSource |
| 2026-12-05 | 12 | Sidecar is `<out>.zsj` also with `--partial-suffix` (data in `<out>.zsdl`) | One predictable sidecar name |
| 2026-12-05 | 12 | Test hook env `ZIPSTREAM_TEST_ABORT_AFTER_BLOCKS` behind zs-raw feature `test-hooks`, enabled via zs-cli dev-dependencies | Same pattern as zs-zip |
| 2026-12-05 | 12 | New dependencies: crc32fast, futures, bytes, tokio (zs-raw); crc32fast (zs-cli dev) | Per-block CRC and combine |
| 2026-12-05 | 12 | New CLI subcommand `get`; `extract` on `Container::Raw` errors with a hint | As the plan says |
| 2026-12-05 | 13 | `RangeSource` gains defaults `read_range_ctl`, `throttle_events`, `bytes_received`; new `zs_core::RangeCtl` | Stealing needs a cancellable partial fetch; the controller needs throttle and byte counters (HttpSource counts 429/503/timeouts per attempt, incl. retried ones) |
| 2026-12-05 | 13 | `Config.adaptive_connections` (default false); `ReaderParams` gains `adaptive: Option<AdaptiveParams>` and `steal: bool` (Mode A sets both off) | Adaptivity is a Mode B reader feature for now |
| 2026-12-05 | 13 | Controller reverts a useless step (gain < 5%) instead of only freezing; a 5-10% gain freezes and keeps it | Plan says "freeze"; a capped-at-4 server would otherwise settle at 6 |
| 2026-12-05 | 13 | `pick_steal` takes `elapsed` per candidate instead of `now`/slots; extra `pick_hedge` (projected-finish duplicate) | Pure and testable without clocks; measured: stealing alone was not enough to beat hedge-only timing for a slow block already cut short |
| 2026-12-05 | 13 | `--connections auto|N`: `auto` only adapts streamed archives; ranged zip and `get` use 8 | Mode A and Mode C have no controller yet |
| 2026-12-05 | 13 | zs-testkit: `global_bps`, `slow_connections` (axum ConnectInfo); zs-net/zs-zip forward the new trait methods | Plan allows testkit and zs-core/source.rs edits |
| 2026-12-05 | 14 | Fixtures are generated at test time by sevenz-rust2's writer (zs-testkit `sevenz.rs`), not by `scripts/make_7z_fixtures.sh` with committed binaries | No `7z` binary in the sandbox. Weakness: writer and reader share a library, so interop is only checked by the real 7-Zip archive in BENCH |
| 2026-12-05 | 14 | New dependency sevenz-rust2 0.27 (default-features off; bzip2, deflate, ppmd, aes256), zs-testkit adds its `compress` feature | Plan |
| 2026-12-05 | 14 | `extract_sevenz(src, ExtractOptions)` reuses zs-zip's `ExtractOptions`/`ExtractReport`/`CountingSource`/`memory_plan`; `journal` only selects overwrite (`restart`), no 7z journal | Keeps one scheduler shape; resume is a later job |
| 2026-12-05 | 14 | Folders with several pack streams are buffered (<= 256 MiB) rather than streamed | The decoder jumps between pack streams |
| 2026-12-05 | 14 | `zs-zip::decode` is used for `io_to_error`; ratio check is per folder (`unpack/pack > max_ratio`, folders over 1 MiB), per-file checks use `LimitTracker::check_entry(size, size)` | 7z has no per-file compressed size in a solid folder |
| 2026-12-05 | 14 | 7z over a server without ranges returns `Unsupported` | The header is at the end of the file |
| 2026-12-05 | 15 | RAR behind cargo feature `rar` (zs-stream, passed through by zs-cli); optional dependency `compress-tools` 0.16 (default features off) on the system libarchive | Plan; default build keeps no extra C dependency |
| 2026-12-05 | 15 | `zs_stream::rar::extract_rar(outcome, opts)` (public path `zs_stream::rar`, also re-exported as `zs_stream::extract_rar`); no resume, journal option ignored with a warning | libarchive cannot restart mid-stream |
| 2026-12-05 | 15 | `RewindHead` shim: `ArchiveIterator` needs `Read + Seek` but the source is forward-only | compress-tools seeks to 0 after sniffing; the shim replays the first 64 KiB and errors on any real backward seek |
| 2026-12-05 | 15 | Extra file `zs-stream/src/rar_scan.rs`: passive RAR4/RAR5 header walker on the same bytes | compress-tools' `stat` cannot tell hard links/file copies from empty files (they were being written as empty files), libarchive's text for encrypted RAR5 is unrecognisable, and an archive cut between two entries looks like an empty tail |
| 2026-12-05 | 15 | Truncation check: success requires the end-of-archive block to have been seen (unless the scan lost sync) | Otherwise a cut archive silently "succeeds" |
| 2026-12-05 | 15 | `ensure_utf8_locale()` sets `LC_ALL`/`LC_CTYPE` to `C.UTF-8` once if the environment names no UTF-8 locale (Linux) | libarchive 3.7.2 segfaults on RAR4 unicode names in the C locale; CLI calls it before spawning threads |
| 2026-12-05 | 15 | Fixtures: real archives from rarfile 4.5 and compress-tools (provenance in `tests/fixtures/README.md`); `zs-testkit::rar::rar5_stored` writes stored RAR5 | No `rar` tool; the plan's hand-made compressed/solid files are not reproducible, real ones are |
| 2026-12-05 | 15 | zs-testkit gains `crc32fast`; workspace gains `compress-tools` | Writer needs CRC32; shared version |
| 2026-12-05 | 15 | `zs-cli` `unsupported(Rar*)` now says "built without RAR support (rebuild with --features rar)"; other containers say "not supported yet (no plan yet)" | Plan; e2e and unit tests updated |
| 2026-12-05 | 15 | libarchive error text is classified by keyword: passphrase/password/encrypt -> `Unsupported("encrypted")`; volume/split -> multi-volume `Unsupported`; unsupported/unavailable -> `Unsupported`; else `Corrupt` | libarchive offers no error codes for these |
| 2026-12-06 | 16 | `HttpSource` returns `RemoteChanged` for a 206 whose ETag differs from the probed identity | Servers ignoring If-Range would otherwise let us mix two versions of the file |
| 2026-12-06 | 16 | `DestRoot` uses `cap-std` (new workspace dep, `filetime` dropped); mtime/mode set through the open file handle | Kernel-enforced confinement; closes the check/use race |
| 2026-12-06 | 16 | `fuzz/` is a separate workspace (`exclude` in the root); stable `robust.rs` test mirrors its targets | libFuzzer needs nightly; keep stable CI green |
| 2026-12-06 | 16 | `rust-version = "1.97"` (the version it was built with, not a measured minimum); `[profile.release]` lto=thin, codegen-units=1, panic=unwind | Writers clean up on drop, so unwind is kept |
| 2026-12-06 | 16 | `deny.toml`: wildcards denied except path deps; `unrar` banned; `pin-project-lite` bumped (0.2.18 was yanked) | Plan; supply chain |
| 2026-12-06 | 16 | zs-cli dev-dep `tar`; zs-testkit unchanged | Hard-link tar fixture in the security suite |

## First CI run (2026-12-06): what it found and what changed
CI uses the newest stable Rust (1.100.1) and Homebrew's libarchive (3.8.11); development used
Rust 1.97 and libarchive 3.7.2.
- `Atomic::fetch_update` is deprecated on newer Rust; replaced by `compare_exchange` loops
  (builds on both). Unused workspace keys removed; crates inherit `rust-version`.
- Windows: `Journal::open_append` truncated a torn tail through an append-only handle, which
  Windows refuses (os error 5). It now truncates through a separate write handle. This was a
  real resume bug on Windows. The streamed-zip test fixture now sets explicit permissions so
  the zip crate takes the same (seek-free) path on every host.
- The stealing timing test keeps its 1.5x bound on Linux and uses 2.5x elsewhere (shared runners
  have noisy timers; without stealing the slow channel costs ~50 s, so 2.5x still proves it).
  It can also fail on Linux when the whole workspace is tested in parallel on a loaded box; it
  passes when run alone.
- libarchive 3.8.10+ opens a RAR4 archive only if it can seek from the end (its ZIP probe runs
  for RAR4, whose bid is lower than RAR5's). `RewindHead` now supports lazy forward seeks and
  seeks from the end, but only when the whole archive fits in the 16 MiB replay window, because
  the probes read the tail and then rewind to 0. Larger RAR4 archives from a forward-only stream
  fail on libarchive 3.8.10+ with an `Unsupported` error that says so; RAR5 and libarchive
  <= 3.8.9 are unaffected. A proper fix is a random-access source (range reads) for RAR4;
  not done. Verified by building libarchive 3.8.9 and 3.8.11 locally.

## Progress counts bytes as they are read (0.1.3)

`BytesFetched` used to be sent when a whole unit (a zip batch or entry, a 7z folder) finished.
For archives with a few very large entries the bar sat near zero and then jumped, so speed and
ETA were wrong. Units now wrap their reader in a counter that reports every 256 KiB, and send
only the not-yet-counted remainder when the unit finishes, so the total stays exact. The same
wrapper pattern is used for 7z folders. Real throughput is unchanged by this fix.

## The app: one program with three actions (2026-12-07)

The owner asked whether to split into an extractor, a downloader and the combined tool. Decided:
one app on one engine. The input selects the default action (link to an archive: download and
extract, or download only; other links: download only; local archive: extract). Three programs
would triple the installers to build, sign and test.

Plan: (1) shared engine crate, (2) extract local files, (3) Tauri window with progress and
cancel, (4) later: queue, passwords, RAR in releases.

## zs-engine (step 1)

- Routing, probing, URL scrubbing and default names moved from `zs-cli/src/run.rs` into
  `zs-engine`. `zs-cli` now only depends on it (the other crates are dev-dependencies for tests).
- Two stages (`open`, then `prepare_extract`, then `run`) so a front end can show what was found
  before starting, and so errors still appear before any progress display.
- `Inspection::zip` is a `Result` inside the value: an encrypted zip still reports type and size.
- Command line output is unchanged (85 old/new comparisons). Only the `-v` log lines now name
  `zs_engine` as their source.

## Local archives (step 2, 2026-12-07)

- Zip and 7z read the file through a `RangeSource` (`zs-engine/src/local.rs`) and so use the same
  extractors as the web. Tar family and RAR get the file as a `ProbeOutcome::NoRange` stream.
  Local multi-block xz and seekable zstd therefore decode on one thread (possible later speed-up).
- The file source has its own reader thread. Using the runtime's blocking pool would deadlock,
  because decoders sit in that pool while they wait for the reads.
- The journal identifies a local archive by size and modification time.
- Folder runs choose by file ending, not content (docx, xlsx, apk and jar are zips). Only the top
  level of the folder. A filled target folder counts as "not extracted" (exit 1): we cannot know
  it is complete, and folder names can shift when archives are added. A marker file to tell the
  two apart was tried and removed: it only covered folder runs.

## Resume must not overwrite the user's files (2026-12-07)

Found while testing step 2; present since resume was added. A run that failed on an existing file
left a journal, and the next run opened every file with truncate. Now the journal records each
file the extraction creates (and removes the record when a partial file is deleted), and
`OpenMode::Resume` truncates only those, or empty files. Kept on purpose: a file the earlier run
*finished* and that has since changed size is extracted again (that is how resume repairs).
Journals from older versions have no such records, so resuming one after a hard kill can stop
with "already exists"; `--restart` gets past it.

## The window, pause and new links (step 3, 2026-12-08)

- Tauri 2 in `app/`, its own workspace, so the engine builds and tests without a desktop toolkit.
  Logic is in `crates/zs-app`. The binary is `ZipStreamApp` because Windows would not tell
  `ZipStream.exe` from `zipstream.exe`.
- Pause is not stop: requests wait inside `HttpSource` (`zs-net/src/control.rs`), so every reader,
  decoder and half-written file keeps its place. The scheduler skips measurements while held.
- Expiry (401/403/404/410, or a web page instead of the file) first retries the link the user
  gave, which may redirect to a fresh address; then it waits for a new one. Outages are retried
  every 15 s. Only front ends that call `hold_on_failure` do this.
- Mirrors stamp the same file differently, so an ETag mismatch is checked by comparing bytes
  rather than refused. The samples are saved with the unfinished run; without them a resume after
  closing could not tell a mirror from another file (and unstamped servers only offer the size).
- "Replace files" on a new run means start over; on a resumed run it only permits replacing what
  is in the way, never discarding progress.
- Not done: 7z/RAR resume, passwords, a queue, a pop-up notification (taskbar flash only).


## Continuing a big zip entry after a restart (2026-12-09)

- Entries with 16 MiB or more compressed data (`checkpoint_min`; first 64 MiB, lowered in 0.2.2), stored or deflate, are
  written as `<name>.zspart` and renamed when complete. Every 16 MiB of output
  (`checkpoint_every`) the file is synced and a line `{part,name,data_start,consumed,len,crc,
  bits,bit_buf}` is appended to `.zipstream/journal.jsonl` (data first, note second).
- Deflate can only be continued at a block boundary. `miniz_oxide` (the backend flate2 already
  used here) with its `block-boundary` feature stops there; the state is two small fields, and
  the 32 KiB window is read back from the partial file. Zstd has no such point; see 0.2.5 below.
- Saving a position does not fsync (unless the run is `durable`): a stopped or killed app loses
  nothing from the OS cache, and a power cut is caught by the CRC check below. A 64 MiB fsync
  stalled a Windows CI run for minutes, which a restart-safe design should not depend on.
- Before continuing, the partial file is re-read up to the saved length and its CRC32 compared
  with the note (a crash can leave data the disk never stored). A mismatch means that entry
  starts again. The whole-entry CRC is still checked at the end, and a bad one deletes the
  partial file and the note's meaning with it.
- A file already at the final name is never replaced by the rename unless the run may overwrite
  (same rule as before). Finished data stays under `.zspart` if the name got taken meanwhile.
- A partial file is kept when a run ends for any reason except bad data (network, stop, disk
  full); it is deleted on bad data or a limit error.
- The per-file limit went from 64 GiB to 1 TiB; the total limit, ratio check and free-space
  check still bound a hostile archive.
- Seen while testing, not changed: when a source fails for good near the end of a unit, the
  reader's end-game keeps asking again for the failed blocks, so the error can take long to
  surface (stop still works at once). Real sources retry a few times first.
- 0.2.2: a stored entry also saves its position at the moment a run is interrupted (any byte
  works there), and the app reads the journal after a stop to tell the user how much of the
  half-written file is kept. A user's 200 MB file restarted from its beginning in 0.2.1; the
  cause was not found (not reproducible with stored or deflate entries), so the window now says
  what happened.

## Continuing a zstd zip entry: keep the compressed data (2026-12-10, 0.2.5)

- A user's game zip had a ~200 MB `data.pack` that restarted from zero every time: the journal
  showed it created and removed at its final name with no `.zspart` and no positions, i.e. it
  was not eligible (not stored/deflate). Zstd is the likely method; not confirmed from their
  file (their link cannot be fetched from here).
- libzstd cannot snapshot a decoder (window, entropy tables and repeat offsets are internal),
  and writing our own decoder to do it is far too much risk. Instead the entry's *compressed*
  bytes are written to `<name>.zscache` as they arrive. Every `checkpoint_every` (16 MiB) of
  them a `Checkpoint` with `cache: true` is journaled (`consumed` = bytes kept, `crc` = their
  CRC32, `len` = output decoded so far, informational). Also saved when a run is interrupted.
- Resume: check the cache against its CRC, truncate it to the saved length, decode it again
  from disk (zstd does >1 GB/s, so a 20 GB resume costs seconds of CPU), then carry on from
  `data_start + consumed` over the network. The output `.zspart` is **not** kept for zstd
  (deleted on interruption) and is rewritten from the start each time; simpler and always
  correct, at the cost of rewriting the decoded part (disk, not network).
- Cost: up to the entry's compressed size of extra disk while it is in progress, per entry in
  progress at once; it is not included in the free-space check. If writing the cache fails
  (disk full, name taken) it is dropped and the entry is just not continuable.
- The cache is removed after the entry finishes, and on bad data (a bad cache must not be
  reused). A damaged cache fails its CRC check and that entry starts again.
- Rejected: keeping the decoded output as well and skipping it on resume (saves rewriting, adds
  a second state to validate); a size cap on the cache (nothing sensible to do past it).

### Amendment, 0.2.6: the kept data is capped (2026-12-10)

- The owner's aim is extracting with little extra disk (like HashZip's "extra space" setting:
  about 2 GB beyond the files themselves). 0.2.5 kept up to the whole compressed entry, which
  for a 300 GB file is hundreds of GB. Wrong for this project.
- `Config::extra_space` (default 2 GiB; `Settings::extra_space`; CLI `--extra-space`; app field
  "Extra disk space for continuing big files (GB)", remembered in localStorage and sent with
  every run). A shared `CachePool` in `continuing.rs`: an entry reserves its **whole compressed
  size** before keeping anything, and keeps nothing if that does not fit. Not a rolling or
  partial cache: with a single zstd frame the decoder state cannot be rebuilt from part of the
  stream, so a partial cache would not let a run continue anywhere useful.
- Consequence, stated plainly: a zstd entry whose compressed size is over the limit cannot be
  continued after a restart (it starts again). Stored and deflate need no extra space.
- A cache that is already on disk when a run resumes counts against the pool whatever the
  limit is now. The early free-space check adds `min(limit, sum of the zstd entries that fit)`.
- Not done, would remove the limit: a zstd decoder whose state at a block boundary can be
  saved (repeat offsets, last Huffman and FSE tables; the window is already in the output
  file). That means vendoring and patching a pure-Rust decoder such as `ruzstd` (slower than
  libzstd, bigger risk). Also possible: if an entry holds several frames, restart at the last
  completed frame with no cache; not checked on the user's file.

## Server file name, speed limit and connections in the app (2026-12-10, 0.2.7)

- The owner's links look like `host/download/<signed token>`; the app named the file "download".
  `probe` now keeps the `Content-Disposition` name (`ProbeOutcome::{Ranged,NoRange}.name`,
  parsed by `zs_net::content_disposition_name`: `filename*` first, then `filename`, last path
  component only, unescaped backslashes kept so Windows paths are cut at the separator).
  `Opened::server_name()` hands it on; `zs-app` `look` makes it safe (`server_file_name`:
  Windows-invalid characters become `_`, reserved device names and empty results fall back to
  the link's own name). The server's name wins over the link's, as in browsers. The engine's
  single-file `.gz`/`.zst` naming from the URL is unchanged.
- Speed limit: `Config::max_rate` (bytes/s, 0 = none), `zs_net::rate::shared(rate)` is one
  process-wide pacer (a time-slot scheme, no saved-up idle time), used by `HttpSource` reads
  and by the single-stream (no ranges) body. Process-wide on purpose: a limit means total
  speed of the app, not per connection. Pacing sleeps after a chunk arrives and before it is
  passed on, so TCP back-pressure does the actual slowing; it respects cancellation.
- App `Job` gained `connections` (0/None = automatic, max 64) and `max_rate`; the window keeps
  the three options (connections, speed, extra space) under "More options" in localStorage.

## Passwords for zip (0.2.8, 2026-12-11)

- Decided with the owner: "Zip passwords" was picked from queue / passwords / notification /
  7z-RAR resume.
- Formats: ZipCrypto (general purpose bit 0) and WinZip AES (method 99 with extra field 0x9901,
  AE-1 and AE-2, 128/192/256 bit). Strong/certificate encryption (bit 6) stays `Unsupported`.
  `central.rs` reads the encryption (the AES field replaces method 99 with the real method),
  `plan.rs` carries `flags` and `Encryption` per entry, `crypt.rs` has the ciphers.
- Crypto crates: RustCrypto (`aes`, `ctr`, `hmac`, `sha1`, `pbkdf2`), all already in the tree
  through `sevenz-rust2` or small; SHA-1 is required by the WinZip format (PBKDF2-HMAC-SHA1,
  1000 rounds, a 2-byte password verifier, a 10-byte HMAC-SHA1 tag). The tag is compared with
  `verify_truncated_left` (constant time). Passwords are used as UTF-8 bytes, like WinZip and
  Info-ZIP do.
- ZipCrypto's 12-byte header check accepts the CRC byte, or the DOS time byte when bit 3 (data
  descriptor) is set, because writers differ. One in 256 wrong passwords still passes that
  check; the data then fails to decode or fails its CRC, and the error says "damaged or the
  password is wrong".
- AE-2 stores a zero CRC, so the entry's CRC is not checked (`has_crc`); the HMAC is the check.
  AES `finish()` drains unread ciphertext into the HMAC, since decoders stop early.
- Ahead of any download or write, `crypt::check_early` reads the local header and the first
  `12` or `salt + 2` bytes of the first protected file (two small ranged reads) and checks the
  password. `Error::PasswordRequired` / `Error::WrongPassword` are new; the app's `Failure`
  has `password: true` so the window shows a prompt and "Try again".
- Protected entries are never continued mid-file (`can_continue` is false for them): the cipher
  state is not saved, and extra bookkeeping for a rare case was not worth it. Finished files
  are kept as for every zip. With `verify`, AE-2 files cannot be re-checked by CRC and are
  extracted again.
- The password type is `zs_core::Password`: `Debug` prints "hidden", no `Serialize`. The app's
  `Job.password` is a `Secret` with the same properties; `Unfinished::of` copies named fields
  only, and a test checks the saved list never contains it. The window keeps it in a JS
  variable, never in localStorage, and clears it when another source is looked at. A run from
  the Unfinished list passes an empty password, so a protected one asks again.
- Zips served without ranges use the `zip` crate's streaming reader, which cannot open protected
  entries; its error is mapped to a message that says to download first.
- Not done: passwords for 7z and RAR (the 7z library supports them; wiring it is separate work),
  strong encryption, saving the cipher position inside a big protected file.
- Tests use archives made by Info-ZIP and 7-Zip (`crates/zs-zip/tests/data`, README there lists
  the commands). A zip with an AES password containing non-ASCII letters could not be made with
  7-Zip (it refuses them), so only ZipCrypto covers that case.

## Done notification (0.2.9, 2026-12-11)

- `tauri-plugin-notification` (Rust side only: no page permission is needed, the page cannot
  pop anything up). `notify_finished` in `app/src/main.rs` runs when a run ends: nothing if the
  window has focus or the user pressed Stop; "Done" / "Done, with problems" with the
  headline, or "Couldn't finish" with the failure message (already scrubbed of link secrets).
  Errors from showing it are ignored. Not seen on Windows or Linux by hand: this sandbox has no
  notification service, so only that it builds and does not break a run is tested.



## Queue (0.3.0, 2026-12-11)

- Decided with the owner (chosen from queue / 7z-RAR continue / 7z-RAR passwords / signing).
- The queue is page logic only: `app/ui/queue.js` (a pure list: add, move, remove, retry,
  clear finished; tested with `node app/ui/queue.test.js` in CI) and `runQueue` in `main.js`,
  which runs each item through the same `start` command as a single run. No Rust change: one
  run at a time already is the engine's rule, and every run is tracked under *Unfinished* as
  before. Options are captured when the item is added, so changing "More options" later does
  not change queued items.
- Memory only in 0.3.0; saved from 0.3.2 (see below). A password is kept in the item while it
  can still run and dropped when it is done. Retry keeps it for a failed item.
- A failed item does not stop the queue; Stop does. A stopped item is "Stopped" and can be
  retried; waiting items stay waiting.
- Tested by driving the real page script against a stubbed backend (add, reorder, remove,
  run, a failure, Stop); not run on Windows by hand.

- Fix in 0.3.1: on Windows the plugin shows the toast under the app's `identifier` as its
  AppUserModelID, and Windows drops toasts whose ID is not registered. The Inno script now sets
  `AppUserModelID` on the Start Menu and desktop shortcuts and writes
  `HKCU\Software\Classes\AppUserModelId\<identifier>` (DisplayName), removed on uninstall.
  `installer/verify.ps1` checks the key and that `tauri.conf.json` still has the same
  identifier. Cause found by reading the plugin source, not by seeing a toast on a desktop.

## Saving the queue (0.3.2, 2026-12-12)

- `queue.js` reports every real change (`onChange`) and `main.js` sends `queue.snapshot()` to the
  `queue_save` command; `queue_load` gives it back before the first screen. The Rust side is
  `crates/zs-app/src/queue.rs` (`SavedQueue`): it stores a list of `{ job, label, state,
  message, needs_password }` in `queue.json` through the same private writer as the unfinished
  list (`write_private`: temp file, rename, mode 0600 on unix).
- Job is kept as JSON and checked by deserializing it into `Job` on the way in and out, so a
  damaged or hand-edited file can only drop items, never run something odd. A `password` key is
  removed on both sides, and `needs_password` tells the window to ask again. At most 200 items.
- Only `waiting`, `failed` and `stopped` are kept. `running` becomes `stopped` in the snapshot:
  the program may have been closed mid-run, and the run's own progress is under Unfinished.
- A restored item that needs a password and has none is not run: it is marked failed with a
  note ("type it in the list, then Retry") and the queue goes on with the others.
- Tests: Rust unit tests for the store (round trip, no password in the file, bad items
  dropped, damaged file, size cap, file mode), `queue.test.js` for snapshot/restore, and a
  scripted run of the real page against a stub backend (restore, missing password, Retry,
  what gets saved). Not run on Windows by hand.

## Continuing 7z and RAR (0.3.3)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-12 | 1 | Both formats reuse the zip/tar journal (`.zipstream/journal.jsonl`) through `zs_stream::earlier::Earlier`: header (container `7z` or `rar`), one line per finished file (index, name, size, CRC), `created` lines through the sink | One resume mechanism; the sink already knows which files are ours and may be overwritten |
| 2026-12-12 | 2 | Resume is at file level only. 7z: a folder whose files are all finished is skipped without fetching; otherwise it is decoded from its start and finished files are read through, not written. RAR: read again from the start, finished files read through | A solid 7z folder and a RAR stream cannot be entered in the middle; saving decoder state was judged too big for the gain |
| 2026-12-12 | 3 | The 7z journal header carries the entry count and a CRC over every name, size and checksum; RAR has no listing up front, so it carries 0 and relies on the ETag/size/date | A different archive must never be resumed over |
| 2026-12-12 | 4 | A finished file counts as done only when the journal lists it with the same index, name and size and the file on disk has that size (`--verify` also its CRC) | Same rule as zip and tar |
| 2026-12-12 | 5 | The free-space check for 7z counts only what is not finished | Resuming a big archive should not demand its whole size again |

## Continuing inside a big 7z folder (0.3.7)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-14 | 1 | Only folders with one coder, Copy or LZMA2, no encryption, unpacked size at least `checkpoint_min` (16 MB), are continued; everything else keeps the 0.3.3 behaviour | These are the only two with places where a new decoder can start from a position alone; filters and other coders carry state that is not saved |
| 2026-12-14 | 2 | LZMA2 restart places are the chunks that reset the dictionary (control byte 1 or at least 0xE0). They are found by reading chunk headers off the packed bytes as they pass (`Lzma2Tracker`); the decoder (`lzma-rust2`) is not changed | No fork and no new decoder; the headers are a tiny, fixed format. A dictionary reset needs no preset window, so nothing has to be read back from the output file |
| 2026-12-14 | 3 | The output is cut exactly at the place before a position is saved (the buffer is split there), so the file on disk ends where the new decoder starts and `save_position` gives the right length and CRC | Avoids hashing a prefix at resume time; a file longer than the note would be cut back anyway |
| 2026-12-14 | 4 | A position is one journal line per folder (`part = FOLDER_KEY + folder index`, `at` = unpacked offset, `consumed` = packed offset, `len`/`crc` of the file in progress). Finishing a file does not drop it | A solid folder has thousands of files; the latest place must outlive the file it was saved in |
| 2026-12-14 | 5 | A saved place is used only if every file before it is finished, and the file it is in matches `len` and `crc` on disk (or is finished, in which case its tail is read and dropped); otherwise the folder starts again | A wrong place must never produce a wrong file; the per-file CRC still checks the result |
| 2026-12-14 | 6 | Files in such a folder are written under `name.zspart`, like big zip entries, only when a journal exists | A saved length needs a file that is not mistaken for finished |
| 2026-12-14 | 7 | RAR is not continued inside a file | libarchive only reads forward; `rars` has no saved state; a stored-entry path would need its own header walker and extraction route, which was not worth the risk now |

## Passwords for 7z (0.3.4)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-12 | 1 | 7z AES-256 is supported through `sevenz-rust2`'s `Password` (the user's text as UTF-16, as 7-Zip does); `zs_core::Password` gained `as_str()` | The library already decodes it; only the plumbing was missing |
| 2026-12-12 | 2 | RAR passwords are not supported. libarchive's RAR/RAR5 reader reports "Encryption is not supported" (checked against 3.7.2 and the upstream pull request that added the message), so passing a passphrase changes nothing | Supporting it needs another RAR decoder: a new dependency (and licence/audit review) the owner has not asked for |
| 2026-12-12 | 3 | A missing password is found while planning (header or a folder with the AES coder), before any data is fetched. A wrong one cannot be known earlier: with AES a wrong key gives garbage, so in an encrypted folder any decode error or CRC mismatch is reported as `WrongPassword` | Same ambiguity as 7-Zip's "Data error in encrypted file. Wrong password?"; the other choice would be calling every damaged encrypted archive "damaged" |
| 2026-12-12 | 4 | Looking at a 7z link reads its header once (`zs_stream::sevenz::needs_password`) so the window shows the Password box up front | The retry prompt after a failure still works for everything else (RAR, odd cases) |

## Passwords for RAR (0.3.6)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-13 | 1 | Password-protected RAR is decoded by the pure-Rust `rars` crate (0.13.4, Apache-2.0, `default-features = false`, feature `encryption`); everything else stays on libarchive. `rars` is an optional dependency pulled in by the `rar` feature | libarchive cannot decrypt RAR. `rars` is the only complete pure-Rust decoder (`unarc-rs` uses it; `rar` 0.4 reads only stored RAR5; `unrar` needs a file path and has a licence that bans it here) |
| 2026-12-13 | 2 | Routing is in `zs_stream::rar::extract_rar_from`: the first bytes decide (`rar_scan::head_encrypted`). Encrypted and no password: `PasswordRequired`. Password given and not known to be plain: `rars`, over random access. A password for a plain archive is ignored | One entry point; the window already shows the Password box from `Found.encrypted` |
| 2026-12-13 | 3 | `rars` needs `Read + Seek`, so the new path needs a range-capable link or a local file; a link without ranges gets "download the file first". The engine passes a local file's range source next to its stream (`Route::Rar(outcome, Some(source))`) | RAR4/5 headers sit between the data, so a forward-only stream cannot be parsed up front; staging the whole archive would break the one-times-disk rule |
| 2026-12-13 | 4 | `ReadAhead` reads small windows (256 KiB) while headers are parsed and switches to large windows (the configured block size, at least 1 MiB) with up to 8 fetched ahead once extraction starts | Parsing seeks across the archive, so large windows would download it once for nothing; extraction is sequential and one connection would be slow |
| 2026-12-13 | 5 | The writer side uses `Archive::extract_to_with_options` (callback per file), so solid archives are decoded once in order. Files go through `DestRoot`/`EntryWriter`, names through `sanitize_entry_path`, links are skipped with a warning, and `Meter`/`LimitTracker` apply as for every format | One set of safety checks; no per-file `open_member`, which would be quadratic for solid archives |
| 2026-12-13 | 6 | Resume is file level, with the same journal header as the libarchive path (container `rar`, entries 0, plan CRC 0), so a run can be continued on either path | A local file with an empty first chunk starts on the libarchive path and fails there; the next run must not call that "a different archive" |
| 2026-12-13 | 7 | The first protected file is decoded for up to 64 KiB before anything is written; a truncated archive (`Archive::truncation`) is refused | RAR 2.x to 4.x have no password check value, and the decoder otherwise extracts what is left of a cut archive without saying so |
| 2026-12-13 | 8 | The test archives: real ones from rarfile 4.5 (RAR2, RAR3/4, RAR5, with and without header encryption, BLAKE2sp) for interoperability, plus archives written with `rars`'s own writer (dev-dependency, `write` feature) for size, solid, unicode, resume and damage | No `rar` tool; the writer and reader share a library, so the real archives are what proves compatibility |
| 2026-12-13 | 9 | The libarchive path now answers an encrypted archive with `PasswordRequired` instead of `Unsupported("encrypted")` | The window can ask for the password and retry; with a password the retry takes the new path |

## RAR in the Windows release (0.3.5)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-12 | 1 | The Windows installer (app and `zipstream.exe`) is built with `--features rar`; libarchive comes from vcpkg `libarchive[core]:x64-windows-static-md` (static libraries, dynamic C runtime) and is linked in by compress-tools' own MSVC path | One download that opens RAR with nothing to install |
| 2026-12-12 | 2 | Linux and macOS release tarballs stay without RAR | Dynamic linking would make the program fail to start where libarchive is missing, and static linking its dependencies there is its own project. Build from source with the feature |
| 2026-12-12 | 3 | `installer/vcpkg-libarchive.ps1` installs it and copies the libarchive and zlib licence texts to `installer/third-party` (ignored by git), which the installer ships under `licenses` | libarchive is BSD-licensed: binary downloads must carry its notice |
| 2026-12-12 | 4 | CI gained a Windows leg for the `rar` job (clippy and the RAR tests), and the installer job builds with RAR and extracts a RAR with the *installed* program (`verify.ps1`) | The released file is the one that is tested |
| 2026-12-12 | 5 | The libarchive version is whatever vcpkg has on the build machine (3.8.9 when this was written); it is not pinned | A pin would also pin its security fixes. If vcpkg moves to 3.8.10 or later, large RAR4 archives read through a forward-only stream stop working (see the 3.8.10 note above); the Windows RAR tests would show that |


### RAR in the Linux and macOS downloads (0.3.10)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-23 | 1 | The Linux and macOS tarballs are built with `--features rar` and libarchive 3.8.9 linked in statically, installed by `scripts/static-libarchive.sh` (vcpkg `libarchive[core]` for `x64-linux` and `arm64-osx`, which the GitHub runners already have). It replaces the "no RAR" row of 2026-12-12 #2 | The same recipe as Windows; static linking is what makes the program start where no libarchive is installed |
| 2026-12-23 | 2 | The script writes its own `libarchive.pc` (`Libs: -L<vcpkg lib> -larchive -lz`, plus `-liconv` on macOS) and sets `PKG_CONFIG_PATH`/`PKG_CONFIG_LIBDIR` to it | `compress-tools` calls pkg-config in non-static mode, which links only `-larchive` and would leave zlib unresolved; a directory that holds only `.a` files makes the linker take the static library |
| 2026-12-23 | 3 | `scripts/check-static-rar.sh` fails if `ldd` (Linux) or `otool -L` (macOS) lists an `archive` library, and extracts `tests/fixtures/rar5_tree.rar`; CI runs it for every push and the release workflow runs it before packaging | A static link that silently fell back to the system library would pass every other test on the build machine |
| 2026-12-23 | 4 | The libarchive version is whatever vcpkg has (3.8.9), not pinned; licences go to `licenses/` in each tarball | As on Windows (2026-12-12 #5, #3) |
| 2026-12-23 | 5 | x86_64 macOS and aarch64 Linux have no download; the script knows `x64-osx` but nothing builds it | There was never a release build for them |

### Code signing (prepared in 0.3.10)

| Date | # | Decision | Why |
|---|---|---|---|
| 2026-12-23 | 1 | Signing is optional and driven by the environment: `installer/sign.ps1` signs one file with `signtool` from `ZS_SIGN_PFX` / `ZS_SIGN_PFX_PASSWORD` / `ZS_SIGN_TIMESTAMP`; `build.ps1 -Sign` signs the programs, then has Inno Setup sign the wizard and the uninstaller (`SignTool=sign`, `SignedUninstaller=yes`, only when `/DSigning` is given) | One place that knows how to sign, so a different service means changing one file |
| 2026-12-23 | 2 | The release workflow signs only when the secrets exist, and says so in the log when it builds unsigned | Releases keep working before there is a certificate |
| 2026-12-23 | 3 | CI proves the chain with a self-signed certificate (`installer/test-signing.ps1`): programs, wizard, installed programs and the uninstaller must carry a signature from that certificate, and `sign.ps1` must fail without a certificate | Nothing else can show the plumbing works before a real certificate exists |
| 2026-12-23 | 4 | The `.pfx`-from-secrets route is kept although new certificates no longer come as files (key in hardware or the authority's cloud, since 2023-06-01) | It is what the test uses and it fits older certificates; `docs/SIGNING.md` says plainly that most owners will have to replace the body of `sign.ps1` |
| 2026-12-23 | 5 | Linux and macOS tarballs stay unsigned and not notarized | Needs an Apple Developer account; not asked for |
