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
