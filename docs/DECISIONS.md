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
