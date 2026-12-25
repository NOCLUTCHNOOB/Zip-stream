# ZipStream

### Download and unpack huge archives without needing double the disk space.

[![Latest release](https://img.shields.io/github/v/release/NOCLUTCHNOOB/Zip-stream)](https://github.com/NOCLUTCHNOOB/Zip-stream/releases/latest)
![Windows, macOS and Linux](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-blue)

**[Download ZipStream](https://github.com/NOCLUTCHNOOB/Zip-stream/releases/latest)**

A 50 GB zip normally needs 50 GB for the download, plus room for everything inside it. ZipStream
unpacks while it downloads and never saves the archive. You only need room for the extracted
files. It also unpacks archives that are already on your computer.

```
The usual way:  download the archive  ->  unpack it  ->  delete it     disk: archive + files
ZipStream:      download and unpack at the same time                   disk: just the files
```

![ZipStream unpacking a zip while it downloads](docs/images/demo.gif)

*The app's Linux build extracting a 153 MB test zip from a local server.*

- **Windows app** with a window: paste a link, drop a file, pause, queue, passwords.
- **Command line** for Windows, macOS and Linux.
- **Formats:** zip, 7z, RAR, tar, tar.gz, tar.xz, tar.zst, gzip, xz, zstd.
- **Interrupted? It continues**, even inside a big file in the middle of a zip.
- **Safe by design:** files can only land inside the target folder (see [Safety](#safety)).

## Install

| System | Download from the [latest release](https://github.com/NOCLUTCHNOOB/Zip-stream/releases/latest) | What you get |
| --- | --- | --- |
| Windows | `ZipStream-Setup-<version>.exe` | the window and the command line |
| macOS (Apple silicon) | `zipstream-v<version>-macos-arm64.tar.gz` | command line |
| Linux (x86-64) | `zipstream-v<version>-linux-x86_64.tar.gz` | command line |

**Windows.** Run the installer. It installs for your user only (no administrator prompt) and can
add ZipStream to your PATH and create a Start Menu shortcut that opens a terminal ready to use.
The installer is not code-signed yet (see `docs/SIGNING.md`), so Windows SmartScreen shows
"Windows protected your PC": click **More info**, then **Run anyway**. To be sure the download is
intact, compare it with `SHA256SUMS.txt` from the same release.

**macOS and Linux.** Unpack the `.tar.gz` and run `./zipstream`. On macOS you may need to allow it
once in System Settings > Privacy & Security.

RAR support is built into all of these downloads; there is nothing else to install.

## Quick start

**Windows app:** open ZipStream, paste a download link, and click **Download and extract**.

**Command line:**

```
zipstream extract https://example.com/big.zip ./out
```

## Speed and disk use

| 220 MB zip, simulated network | Time | Peak disk |
| --- | --- | --- |
| 20 MB/s line: curl, then unzip | 13.2 s | 521 MB |
| 20 MB/s line: **ZipStream** | **11.4 s** | **301 MB** |
| 5 MB/s per connection: curl, then unzip | 52.7 s | 521 MB |
| 5 MB/s per connection: **ZipStream** | **7.4 s** | **301 MB** |

The big speed gain appears only when a server limits each connection, because ZipStream uses
several. Otherwise expect a modest saving; the disk saving applies either way.
[More results and how to reproduce them](docs/BENCH.md).

## Why not a downloader and 7-Zip?

| | Downloader, then 7-Zip | ZipStream |
| --- | --- | --- |
| Disk space | the archive and the files | the files (big Zstandard entries in a zip can use extra, to continue after a stop) |
| Steps | download, extract, delete the archive | one |
| Formats | 7-Zip opens many more | zip, 7z, RAR, tar family, gzip, xz, zstd |
| Track record | long established | new |

Use ZipStream when an archive is big compared with your free space, or a server is slow per
connection. If you want to keep the archive, or need a format ZipStream does not open (such as
tar.bz2), use your usual tools.

## The Windows app

![The ZipStream window showing a zip, ready to download and extract](docs/images/app.png)

*Screenshot from the app's Linux build.*

Open **ZipStream** from the Start Menu. Paste a download link, or drop a file or a folder on the
window. It offers what makes sense: **Download and extract**, **Download only**, or **Extract**.
"More options" holds the number of connections, a speed limit and a password box.

- **Pause and resume** carry on from the exact point while the app stays open.
- **Queue.** Click **Add to queue** instead of starting, then paste the next link, and so on.
  **Start queue** runs the items one after another and ends with a summary of what finished and
  what failed. Items can be reordered or removed, and the queue is still there after you close the
  app.
- **Link expired?** The app waits and tells you. Paste a fresh link for the same file and it
  continues. A different file is refused (the new link is compared with what you already have by
  sampling pieces; it does not download everything again).
- **Closed the app?** The run is listed under *Unfinished* and continues from there (details under
  [Stopping and continuing](#stopping-and-continuing)).
- **Done notification.** A pop-up tells you when a run has finished.
- **Passwords** for zip, 7z and RAR are typed into the window and used for that run only.

Where it keeps things (readable only by you), in `%APPDATA%\io.github.noclutchnoob.zipstream\`:
`unfinished.json` (the links of unfinished runs; they can carry access tokens) and `queue.json`.
**A password is never saved.** An item that needs one asks again after a restart.

The window uses Microsoft Edge WebView2, which Windows 11 and current Windows 10 already have.
The macOS and Linux downloads contain the command line only; the app builds on Linux from `app/`
(needs `libwebkit2gtk-4.1-dev`).

## Command line

```
zipstream extract https://example.com/big.zip ./out        # zip: parallel, ranged
zipstream extract https://example.com/src.tar.zst ./out    # tar family: ordered parallel blocks
zipstream extract https://example.com/data.7z ./out        # 7z (needs range support)
zipstream get https://example.com/disk.iso                 # one file, many connections
zipstream probe https://example.com/big.zip                # what is it, how big, no extraction
zipstream extract photos.zip ./out                         # an archive on this computer
zipstream extract ./Downloads ./out                        # every archive in a folder
```

<details>
<summary>Folders and all options</summary>

A folder run takes the archives directly inside the folder (chosen by file ending, so Word,
Excel and APK files are left alone) and extracts each into its own folder under the target. An
archive whose folder already has files is left alone and reported as not extracted. Local files
are never modified.

| Option | What it does |
| --- | --- |
| `--connections auto\|N` | number of parallel connections |
| `--max-speed` | speed limit |
| `--block-size`, `--window`, `--decode-threads` | tuning of the download and decode pipeline |
| `--password` | password of the archive (the `ZS_PASSWORD` environment variable is safer, because other programs can read command-line arguments) |
| `--extra-space` | disk space beyond the extracted files for continuing big zstd entries (default 2 GiB, `0` = none) |
| `--restart` | start over, overwriting files with the same names |
| `--verify` | re-hash files from an earlier run before skipping them |
| `--durable` | flush the resume journal to disk after every entry |
| `--no-space-check` | skip the free-space check before starting |
| `--no-proxy` | ignore proxy environment variables |

Without `--restart` your existing files are not overwritten. Servers without range support work
too (one stream, still 1x disk).

</details>

## What it can open

| Format | Notes |
| --- | --- |
| zip | zip64; stored, deflate and Zstandard entries; passwords (ZipCrypto, WinZip AES-128/192/256). Other methods (bzip2, xz, PPMd) are refused with a clear error. Strong (certificate) encryption is not supported. |
| 7z | AES-256 passwords, also with a hidden file list. Needs a server with range support. |
| RAR | RAR 4 and RAR 5, solid, unicode names; passwords for RAR 2.x to RAR 5, also with hidden names. Multi-volume sets are refused. Symlinks, hard links and file copies are skipped with a warning. |
| tar, tar.gz, tar.xz, tar.zst | read as one ordered stream with parallel block fetching |
| gzip, xz, zstd | single files |

Passwords: a wrong or missing password is reported before anything is downloaded or written. Two
exceptions: a wrong 7z password cannot be told from damaged data until the first file fails its
checksum, and older RAR archives show it after the first protected file is decoded. Protected
zip, 7z and RAR archives need a server with range support (otherwise download first, then extract
the saved file).

## Stopping and continuing

A stopped or failed run keeps what it finished.

<details>
<summary>What continues, format by format</summary>

- **Downloads** continue where they stopped.
- **Zip.** Every finished file is kept. A big file (16 MiB or more; stored, deflate or zstd) that
  was only halfway continues from its last saved point, at most about 16 MiB back. It is written as
  `name.zspart` until complete. A zstd file also keeps its compressed data in `name.zscache`
  meanwhile, limited by `--extra-space`; if it does not fit, that file starts again.
- **7z.** Finished files are kept, and a folder whose files are all done is not downloaded again. A
  big folder that is stored or compressed with LZMA2 in blocks (7-Zip's multi-thread default)
  continues from the last block start, about 16 MB or less behind. Other folders are read again
  from the start: finished files are read through but not written again.
- **RAR and tar.** Finished files are kept; the archive is read again from its start, and the file
  that was in progress starts again.
- **Small files** start again.
- A protected file that is stopped starts again from its beginning (finished files are kept).

</details>

## Safety

Archives are untrusted input. ZipStream never creates symlinks or hard links, never writes outside
the target folder, never sets setuid bits, and limits entry counts, sizes and compression ratios.
Passwords are not written to disk, to logs or to the queue. `docs/SECURITY.md` lists what is
protected and the known limits.

## Building from source

<details>
<summary>Build instructions</summary>

You need Rust (see `rust-toolchain.toml`) and a C compiler (xz support compiles bundled C sources).

```
cargo build --release -p zs-cli        # the command line, in target/release/zipstream
```

**RAR** is behind the cargo feature `rar`, so a default build has no extra C dependency. A
release download already includes it. To build it yourself:

```
cargo build --release -p zs-cli --features rar
```

This links the **system libarchive** with its development files and `pkg-config`
(`apt install libarchive-dev`, `brew install libarchive` or `vcpkg install libarchive`). What a RAR
archive can do then depends on the libarchive version on the build machine; libarchive 3.7, for
example, reports some solid RAR4 archives as unsupported. Without the feature,
`zipstream extract` of a RAR prints `built without RAR support (rebuild with --features rar)`.
`scripts/static-libarchive.sh` builds the static libarchive that the release downloads use.

The window is built from `app/` (a separate Tauri 2 project).

</details>

## Found a problem?

[Open an issue](https://github.com/NOCLUTCHNOOB/Zip-stream/issues) and say what you were
opening, your system and the message you saw. Remove private links and passwords first.

## More documentation

- `docs/ARCHITECTURE.md`: how the pieces fit together
- `docs/SECURITY.md`: what is protected, and the known limits
- `docs/TRACEABILITY.md`: what is tested and what is not
- `docs/BENCH.md`: speed measurements
- `docs/SIGNING.md`: code signing status and options
- `CHANGELOG.md`: what changed in each version

## Licence

`MIT OR Apache-2.0`.
