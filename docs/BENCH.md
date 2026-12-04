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
