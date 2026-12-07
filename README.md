# ZipStream

Download and extract a remote archive **without ever storing the archive**. Peak disk use is
the extracted tree (1x), not archive plus tree (2x), and there are no `.part` files. Archives
already on your computer can be extracted too.

## Install

- **Windows:** download `ZipStream-Setup-<version>.exe` from the
  [latest release](https://github.com/NOCLUTCHNOOB/Zip-stream/releases/latest) and run it. It installs
  for your user only (no administrator prompt), and can add ZipStream to your PATH and create a Start Menu
  shortcut that opens a terminal ready to use. The installer is not code-signed yet, so Windows
  SmartScreen shows "Windows protected your PC": click **More info**, then **Run anyway**. Check the
  download against `SHA256SUMS.txt` from the same release if you want to be sure.
- **macOS / Linux:** download the `.tar.gz` for your system from the release, unpack it and run
  `./zipstream`. On macOS you may need to allow it once in System Settings > Privacy & Security.

## Use

```
zipstream extract https://example.com/big.zip ./out          # zip: parallel, ranged
zipstream extract https://example.com/src.tar.zst ./out      # tar family: ordered parallel blocks
zipstream extract https://example.com/data.7z ./out          # 7z (needs range support)
zipstream get https://example.com/disk.iso                   # one file, many connections
zipstream probe https://example.com/big.zip                  # what is it, how big, no extraction
zipstream extract photos.zip ./out                           # an archive on this computer
zipstream extract ./Downloads ./out                          # every archive in a folder
```

A folder run takes the archives directly inside the folder (chosen by file ending, so Word,
Excel and APK files are left alone) and extracts each into its own folder under the target. An
archive whose folder already has files is left alone and reported as not extracted. Local files
are never modified. Local files and folders need a build newer than 0.1.3.

Supported: zip (incl. zip64; stored, deflate and Zstandard-compressed entries; zip methods such as
bzip2, xz, PPMd and AES encryption are refused with a clear error), tar, tar.gz, tar.xz, tar.zst, gzip, xz, zstd, 7z, and RAR with
the optional `rar` feature. Servers without range support work too (one stream, still 1x disk).

Useful options: `--connections auto|N`, `--block-size`, `--window`, `--decode-threads`,
`--restart` (start over, overwriting files with the same names), `--no-space-check`. An
interrupted zip or tar run resumes where it stopped (7z and RAR cannot). Without `--restart`
your existing files are not overwritten. Never created: symlinks, hard links, files outside the target,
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
