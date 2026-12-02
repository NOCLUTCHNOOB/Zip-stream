# Progress

Read first every session. Update at the end of every session.

## Next step
Part 2, step 1: `zs-net/src/header.rs` (pure functions, tests first).

## Part log

### Part 0: Workspace scaffold and contracts
- Done: workspace, nine crates, contracts in zs-core, unit tests, docs, CI workflow.
- Not done: nothing. CI has not run yet (no remote); verify on first push.
- Gotchas: `zs-core` has no `tokio-util` dependency yet; add it when a crate first needs `CancellationToken`.

### Part 1: Test kit with a Range server and fixtures
- Done: `range_parse`, `TestServer` + `Behavior` (all fields from the plan), request log, `bytes_served`, zip fixture builders (`zip_deflate/stored/mixed/zip64`), `pseudo_random`/`compressible`, `MemSource`. 30 tests pass, stable over 3 runs.
- Not done: `tar_gz`/`tar_zst`/`tar_xz` builders (added with their decoder crates, Parts 10-11); `add_redirect` (Part 3).
- Gotchas: zip crate is v9 (`ZipFile::name()` returns `Result`); reqwest in tests needs `.no_proxy()` because the sandbox sets proxy env vars; `drop_after_bytes` sleeps 30 ms before aborting so earlier bytes flush, and clients may fail at either `send()` or `bytes()`.
### Part 2: HTTP RangeSource (not started)
### Part 3: Probe and sniffing (not started)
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
