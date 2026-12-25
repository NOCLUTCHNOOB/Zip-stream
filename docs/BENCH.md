# Benchmarks

Local loopback test server, release build, 2 vCPU container. Reproduce with
`cargo test --release -p zs-zip --test batching -- --ignored --nocapture --test-threads=1`.

## Part 8 (2026-12-03)

| Case | Result |
|---|---|
| 100,000 stored files x 1 KiB | 2.53 s, 26 range requests |
| One stored 1 GiB entry, 8 connections | 0.81 s (~1270 MiB/s), 257 requests |
| 48 MiB entry, 16 MiB/s per connection, 1 connection | 6.53 s |
| Same, 8 connections | 1.16 s (5.6x faster) |

Loopback numbers measure orchestration and disk overhead only, not real network behaviour.

## Part 9: MVP acceptance, real public zip (2026-12-04)

`PowerShell-7.4.6-win-x64.zip` from GitHub releases: 111,161,483 bytes, 913 entries, 279,896,091 bytes
extracted. Run from a cloud sandbox through its egress proxy (so absolute speeds are indicative only).

| Run | Time | Requests |
|---|---|---|
| `--connections 8` | 2.0 s | 31 |
| `--connections 1` | 9.0 s | 31 |

Both trees are byte-identical to `unzip` of a separately downloaded copy (`diff -r`). Ctrl-C after 3 s with one
connection exited 130 and left a 394-line journal; the rerun reported `393 resumed` and removed `.zipstream`.
Also on a 2 MB ripgrep zip: identical to `unzip`.

## Part 10: Mode B (2026-12-04)

Real host (GitHub release asset, through the sandbox proxy; speeds are indicative only):
`powershell-7.4.6-linux-x64.tar.gz`: 71,645,796 bytes compressed, 610 files + 49 dirs, 182,777,452 bytes extracted.

| Run | Time | Requests |
|---|---|---|
| `--connections 8` | 1.53 s | 18 |
| `--connections 1` | 6.46 s | 18 |

Both trees are identical to `tar xzf` of a separately downloaded copy (`diff -r`). The plan's gate asks for a real
tar.gz of at least 200 MB: not met on a real host here (`codeload.github.com` answers 403 through the proxy and no ranged
200 MB tar.gz was found), so that size was run on loopback instead.

Loopback, release build (`cargo test --release -p zs-stream --test stream -- --ignored --nocapture`):
224 MiB tar.gz (28 incompressible files), 57 requests: 8 connections 0.26 s (850 MiB/s compressed), 1 connection
0.20 s (1129 MiB/s). Loopback has no latency to hide, so this only measures orchestration and decode overhead.

## Part 11: block-parallel xz (loopback, 2-core sandbox, release build)

64 MiB of highly compressible text in 4 MiB xz blocks (archive 5 MiB):
decode_threads=1 326 ms, decode_threads=4 237 ms (1.4x; the machine has only 2 cores and
the data decodes very fast, so this under-states the gain). Re-run on a real multi-core
host with a large .tar.xz before relying on the number. Test: `xz_threads_1_vs_4` (ignored).

## Part 12: Mode C direct offset writes (loopback, 2-core sandbox, release build)

- 1 GiB, 4 MiB blocks: 8 connections 2.39 s (428 MiB/s), 1 connection 2.20 s (466 MiB/s). On
  loopback the disk and CPU are the limit, so more connections do not help; the gain
  appears on a latency- or per-connection-throttled link.
- Throttled server (2 MiB/s per response, 16 MiB): 1 connection 10.08 s, 8 connections
  1.21 s, 8.3x (gate: at least 5x).
- Not done: a 1 GiB `get` against a real internet host (sandbox allowlist). Tests:
  `one_gib_over_loopback`, `throttled_server_is_at_least_5x_faster_with_8_connections` (ignored).

## Part 13: adaptive concurrency, end-game hedging, sub-block stealing (loopback, release build)

Server: 2 MiB/s per connection, 8 workers.

| Case | 16 MiB, 1 MiB blocks | 32 MiB, 4 MiB blocks |
|---|---|---|
| all channels fast | 1.18 s | 2.35 s |
| 1 of 8 channels at 20 KiB/s, stealing + hedging | 1.72 s (1.46x) | 4.60 s (1.96x) |
| same, stealing disabled (hedging only) | not measured | 6.89 s (2.93x) |

- With 1 MiB blocks the gate (within 1.5x of all-fast) holds; with 4 MiB blocks the slow
  channel still costs about 2x, but stealing cuts the hedge-only time by a third.
- Rates are estimated per block from received bytes, so a slow block is recognised after
  about 200 ms, not after a fixed hedge timeout.
- Auto concurrency (per-connection throttle 256 KiB/s, 10 MiB): auto reached the 8-channel
  time within 25% (test `auto_mode_reaches_80_percent...`); against a shared 2 MiB/s pipe
  it never went above 8 workers (it settled at 4).
- HTTP/2 multiplexes requests as streams on one connection: all of this still works, but
  per-connection throttles and "slow channel" are not the same thing there, so gains will
  differ. Not measured.

## Part 14: 7z (real archive, by hand)

`zipstream extract https://github.com/ip7z/7zip/releases/download/24.09/7z2409-src.7z`
(made by 7-Zip itself, one solid folder, LZMA2): 1290 files, 9.9 MB unpacked, 1.17 s wall,
1 data request after the header, every file CRC-checked. Non-solid fan-out is only measured
on synthetic archives (tests: at most folders + 4 requests for 40 folders).

## Part 16: connections table (loopback, release build, 2 MiB/s per connection)

16 MiB tar.gz of incompressible data, 1 MiB blocks, 16 MiB window
(`cargo test --release -p zs-cli --test e2e -- --ignored --nocapture connections_table`):

| connections | time | requests |
|---|---|---|
| 1 | 9.28 s | 18 |
| 4 | 2.35 s | 18 |
| 8 | 1.20 s | 18 |
| auto | 2.35 s | 18 |

`auto` took as long as 4 fixed connections on this short (16-block) run (it ramps up from few
channels), so a fixed 8 is faster here; it should pay off on longer transfers (not measured). Loopback with a per-connection throttle: not a real network.

## Against download-then-extract (2026-12-25)

`scripts/bench-compare.py`: local server with simulated speed limits, 2 vCPU Linux container,
200 files, median of 3 runs. Version 0.3.12 plus the unreleased resume fixes.

| Network | Archive (220 MB) | Method | Time | Peak disk |
| --- | --- | --- | --- | --- |
| 20 MB/s line | zip | curl, then unzip | 13.7 s | 521 MB |
| 20 MB/s line | zip | ZipStream | 11.5 s | 301 MB |
| 20 MB/s line | tar.gz | curl, then tar | 13.5 s | 521 MB |
| 20 MB/s line | tar.gz | ZipStream | 11.3 s | 301 MB |
| 40 MB/s line, 5 MB/s per connection | zip | curl, then unzip | 52.6 s | 521 MB |
| 40 MB/s line, 5 MB/s per connection | zip | ZipStream | 7.5 s | 301 MB |
| 40 MB/s line, 5 MB/s per connection | tar.gz | curl, then tar | 52.8 s | 521 MB |
| 40 MB/s line, 5 MB/s per connection | tar.gz | ZipStream | 8.1 s | 301 MB |

Simulated, not a real internet host. curl uses one connection; a multi-connection downloader
would narrow the per-connection result.
