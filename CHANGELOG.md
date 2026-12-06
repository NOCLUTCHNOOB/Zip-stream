# Changelog

## 0.1.0 (unreleased)

First complete version.

- Download and extract zip (entry-parallel, ranged), tar, tar.gz, tar.xz, tar.zst, gzip, xz and
  zstd (ordered parallel blocks, bounded memory), 7z (one unit per folder) and, with the
  `rar` feature, RAR4/RAR5 through the system libarchive, all without ever storing the archive.
- `zipstream get`: multi-connection download of one file with direct offset writes and a
  resume sidecar.
- Adaptive connection count, end-game hedging and sub-block stealing for streamed archives;
  block-parallel decoding for multi-block xz and seekable zstd.
- Resume journal for zip and tar-family runs; free-space check; CRC checks.
- Hardening: path sanitising, no links created, setuid bits stripped, size/ratio/entry limits,
  cap-std confined writes, hostile-server checks (including a changed ETag on a 206),
  a security suite, fuzz targets and a mutation-based robustness test.
