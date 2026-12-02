# Progress

Read first every session. Update at the end of every session.

## Next step
Part 4, step 1: `zs-reader/src/window.rs` pure state machine, tests first (needs `tokio`, `tokio-util`, `bytes`, `futures` added to zs-reader).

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
### Part 4: OrderedRangeReader (not started)
### Part 5: ZIP directory parser (not started)
### Part 6: Path safety and disk sink (not started)
### Part 7: Mode A extractor (not started)
### Part 8: Batching and large entries (not started)
### Part 9: Resume, disk pre-check, CLI (not started)
### Part 10: Mode B gzip/zstd/tar (not started)
### Part 11: xz and block-parallel decode (not started)
### Part 12: Mode C raw writer (not started)
### Part 13: Work-stealing (not started)
### Part 14: 7z (not started)
### Part 15: RAR (not started)
### Part 16: Hardening and release (not started)
