# ZipStream

Download and extract a remote archive **without ever storing the archive**. Peak disk use is
the extracted tree (1x), not archive plus tree (2x), and there are no `.part` files.

```
zipstream extract https://example.com/big.zip ./out          # zip: parallel, ranged
zipstream extract https://example.com/src.tar.zst ./out      # tar family: ordered parallel blocks
zipstream extract https://example.com/data.7z ./out          # 7z (needs range support)
zipstream get https://example.com/disk.iso                   # one file, many connections
zipstream probe https://example.com/big.zip                  # what is it, how big, no extraction
```

Supported: zip (incl. zip64; stored, deflate and Zstandard-compressed entries; zip methods such as
bzip2, xz, PPMd and AES encryption are refused with a clear error), tar, tar.gz, tar.xz, tar.zst, gzip, xz, zstd, 7z, and RAR with
the optional `rar` feature. Servers without range support work too (one stream, still 1x disk).

Useful options: `--connections auto|N`, `--block-size`, `--window`, `--decode-threads`,
`--restart` (ignore an earlier interrupted run), `--no-space-check`. An interrupted zip or tar
run resumes where it stopped. Never created: symlinks, hard links, files outside the target,
setuid bits. See `docs/ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/BENCH.md`, and
`docs/TRACEABILITY.md` for what is tested and what is not.

## Build requirements

xz support uses `liblzma`, which compiles bundled C sources: a C compiler is required.

### RAR support (optional)

RAR (v4 and v5) is behind the cargo feature `rar`, so the default build has no extra C
dependency:

```
cargo build --release --features rar      # in crates/zs-cli, or: -p zs-cli --features rar
```

It links the **system libarchive** (with its development files and `pkg-config`):
`apt install libarchive-dev`, `brew install libarchive`, or `vcpkg install libarchive`.
What a RAR archive can do therefore depends on the libarchive version installed on the build
machine (and, for shared builds, on the one found at run time). For example libarchive 3.7
reports some solid RAR4 archives as unsupported; newer versions may read them. Without the
feature, `zipstream extract` of a RAR prints
`built without RAR support (rebuild with --features rar)`.

Supported RAR input: stored and compressed RAR4/RAR5, solid RAR5, unicode names, read as one
sequential stream (ordered parallel block fetching on servers with ranges, no entry
parallelism and no resume). Symlinks, hard links and file copies are skipped with a warning.
Encrypted and multi-volume archives are refused. See `docs/SECURITY.md` for the C-library risk.
