# Progress

Read first every session. Update at the end of every session.

## Next step
Part 8, step 1: `zs-zip/src/units.rs` pure `make_units` (tests first). Also add `zs-testkit/src/synthetic.rs` (`SyntheticStoredZip`) for the 1 GiB entry test.

## Part log

### Part 0: Workspace scaffold and contracts
- Done: workspace, nine crates, contracts in zs-core, unit tests, docs, CI workflow.
- Not done: nothing. CI has not run yet (no remote); verify on first push.
- Gotchas: `zs-core` has no `tokio-util` dependency yet; add it when a crate first needs `CancellationToken`.

### Part 1: Test kit with a Range server and fixtures
- Done: `range_parse`, `TestServer` + `Behavior` (all fields from the plan), request log, `bytes_served`, zip fixture builders (`zip_deflate/stored/mixed/zip64`), `pseudo_random`/`compressible`, `MemSource`. 30 tests pass, stable over 3 runs.
- Not done: `tar_gz`/`tar_zst`/`tar_xz` builders (added with their decoder crates, Parts 10-11); `add_redirect` (Part 3).
- Gotchas: zip crate is v9 (`ZipFile::name()` returns `Result`); reqwest in tests needs `.no_proxy()` because the sandbox sets proxy env vars; `drop_after_bytes` sleeps 30 ms before aborting so earlier bytes flush, and clients may fail at either `send()` or `bytes()`.
### Part 2: HTTP RangeSource with retry
- Done: `header` (range_header, suffix_header, parse_content_range), `client` (build_client, build_client_with), `retry` (backoff, full jitter, Retry-After hint, cancel), `HttpSource` implementing `RangeSource` with all response checks. 24 tests pass.
- Not done: nothing. `Retry-After` parsing exists but is untested end to end (the testkit server cannot send that header yet).
- Gotchas: reqwest has no `no_gzip()` etc. when its decompression features are off (we keep them off), so none are called. `HttpSource::new(client, url, identity, cfg, cancel)` is the constructor; Part 3's probe builds the real one. Tests need `ClientOptions { no_proxy: true, .. }` because the sandbox sets proxy env vars. A `Content-Encoding` other than identity on a range response is rejected with `Unsupported` (pulled forward from Part 16).
### Part 3: Pre-flight probe and format sniffing
- Done: `Container` + `sniff` in zs-core (8 test fns, all signatures, tar at 257, truncated and short input). `zs-net::probe` with `ProbeOutcome::{Ranged, NoRange}`, `probe` and `probe_with(url, cfg, ClientOptions, cancel)`. `TestServer::add_redirect`. 9 probe tests. Workspace: zs-core 25, zs-net 33, zs-testkit 30 tests, stable over 3 runs.
- Not done: nothing.
- Gotchas: the probe sends one `Range: bytes=0-1023` GET (never HEAD). 429/5xx are turned into retryable errors inside the retry closure (returning them as Ok would skip the retry). For `NoRange`, `first_chunk` can be longer than 1 KiB (it is whole chunks read until at least 1 KiB); `first_chunk` + `rest` is the entire object. `ProbeOutcome` carries `#[allow(clippy::large_enum_variant)]`. `body_stream`, `map_reqwest` and `check_encoding` are now `pub(crate)` in `source.rs`. `zs-testkit` dev-dep on zs-net exists via the workspace; the server's redirect check runs before the file lookup.
### Part 4: OrderedRangeReader
- Done: `window.rs` (pure state machine, 15 tests), `gate.rs` (`ConnectionGate`), `driver.rs` (`OrderedRangeReader::{spawn, next_block, stats}`, workers, hedger, 13 tests), `adapters.rs` (`into_stream`, `into_blocking_read` -> `BlockingReader`). 28 tests in zs-reader; the suite passed 20 consecutive runs with no failures. Adversarial review done, no defects found.
- Not done: nothing.
- Gotchas: `Window::next` was renamed `advance` (clippy `should_implement_trait`). `Window::fail(idx, err)` takes the block index: blocks below the failing one are still delivered, the lowest failing index wins, and the error is reported once, then the reader is fused (`Ok(None)`). `release_copy(idx)` tells whether a hedged twin is still running. Hedging is only for the head block (end-game hedging of any block is Part 13b). `peak_buffered_bytes` counts claimed (in flight + ready) bytes, so it is bounded by `window_blocks * block_size` exactly. `into_blocking_read` must only be used from `spawn_blocking` or a plain thread. Dropping the reader cancels its child token and aborts its tasks (checked through `Arc` strong counts). Hedge test timing uses real sleeps (100 ms threshold), so it can be sensitive on a very loaded machine.
### Part 5: ZIP directory parser and planner
- Done: `bytes.rs` (checked LE readers), `eocd.rs` (find_eocd with comment-length check, Zip64 locator and record), `central.rs` (parse_central, Zip64 extra, encrypted rejection), `plan.rs` (`build_plan`, `plan_zip`, `ZipPlan`, `ZipEntryPlan`, `Method`, `EntryKind`). 37 tests in zs-zip. Every fixture plans in at most 3 requests (small zips: 1 request, under 100 KB; 70,000-entry Zip64 archive and a 2,000-entry archive with the directory outside the tail: at most 3).
- Not done: nothing.
- Gotchas: `ZipEntryPlan.index` is the position in offset order (not central-directory order); compare against the `zip` crate by name. `dos_time` holds `(date, time)`. Prepended data is detected when the directory range does not start with a CD header while it ends before the end record: `Unsupported("prepended data")`; a directory that lies beyond the end record is `Corrupt`. Stored entries with differing sizes are `Corrupt`. Entries under 1 MiB are exempt from the ratio check. Tests build hostile archives by patching bytes of real zips (helpers inside `plan.rs` tests). The `zip` crate's `large_file(true)` does not write a Zip64 end record, so a real Zip64 end record is built by `to_zip64_end` in the tests. zs-zip does not depend on the `bytes` crate (a local `bytes` module would clash with it), so `read_suffix` results are used through deref only.
### Part 6: Path safety and disk sink
- Done: `path.rs` (`RelPath`, `sanitize_entry_path`, `sanitize_entry_path_with(raw, windows_rules)`, `check_windows_component`), `writer.rs` (`DestRoot`, `SinkOptions`, `OpenMode`, `EntryWriter`), `limits.rs` (`LimitTracker`), `space.rs` (`available_space`, `preallocate` -> `Prealloc`), `perm.rs` (`dos_to_system_time`, `symlink_target_is_safe`). 28 tests, pass on Linux.
- Not done: macOS and Windows CI results (CI has never run; no remote). The Windows-only name rules are tested on every OS through `sanitize_entry_path_with(.., true)`, but `DestRoot` has not been run on Windows. No symlink-creating function exists: symlink entries are to be skipped by callers, and only the safety check for the opt-in mode is provided.
- Gotchas: an `EntryWriter` that is dropped before `finish` succeeds deletes its file, so every error path cleans up automatically (also on panic unwinding). `create_file` takes `expected: Option<u64>` (plan said `u64`). `resolve_file` records names for the case-collision check, so call it once per file per run (`create_file` does). `create_dir` keeps owner rwx (`| 0o700`) so later children can be written. Exact duplicate names are rejected through the same collision set. `finish` applies mode & 0o777 only on Unix. `dos_to_system_time` treats DOS local time as UTC. The remaining TOCTOU race between the symlink check and the open is accepted until Part 16 (cap-std).
### Part 7: Mode A extractor, core pipeline
- Done: `local.rs` (`read_local_header`), `decode.rs` (`run_entry`, `io_to_error`), `extract.rs` (`prepare`, `extract_zip`, `ExtractOptions`, `ExtractReport`). 62 tests in zs-zip (13 new in extract, 8 in decode, 3 in local), stable over 8 consecutive runs. Real-server tests cover: byte-identical trees (deflate, stored, mixed), empty file and dir, unicode names, 20 files with 4 connections (`requests <= 20`), flipped byte, name mismatch, zip-slip writes nothing at all (not even the root), cancellation, a 16 MiB stored entry with 1 MiB blocks (>= 8 distinct range starts, `bytes_served <= archive + 100 KB`).
- Not done: nothing for this part. Batching of small entries and big-entry tuning are Part 8; resume/journal is Part 9.
- Gotchas: `prepare` validates every name, method and size in a first pass with no filesystem access, so a hostile archive never even creates the destination root. A corrupt deflate stream may decode to MORE than the declared size, so the error can be `LimitExceeded` instead of `Corrupt`/`CrcMismatch` (all three leave no file). `run_entry` drains the rest of its stream, so a shared stream stays aligned (Part 8 must wrap each entry in `take(span.len())`). In the tests, `rustfmt` reflows long assertions, so text-replacing code with `sed`/`replace` silently fails: edit the reflowed text instead. A zip-slip fixture is built by byte-replacing a same-length placeholder name. The probe returns `NoRange` (not an error) for a 200 reply; the CLI must map that to `RangeUnsupported` until Part 10 adds the fallback. `ExtractReport.requests` counts range requests made during extraction only. Local names are compared after lossy UTF-8 decoding (non-UTF-8 CP437 names compare consistently but are not transcoded).
### Part 8: Batching and large entries (not started)
### Part 9: Resume, disk pre-check, CLI (not started)
### Part 10: Mode B gzip/zstd/tar (not started)
### Part 11: xz and block-parallel decode (not started)
### Part 12: Mode C raw writer (not started)
### Part 13: Work-stealing (not started)
### Part 14: 7z (not started)
### Part 15: RAR (not started)
### Part 16: Hardening and release (not started)
