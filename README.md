# ZipStream

Download and extract a remote archive **without ever storing the archive**. Peak disk use is
the extracted tree (1x), not archive plus tree (2x), and there are no `.part` files. Archives
already on your computer can be extracted too.

## Install

- **Windows:** download `ZipStream-Setup-<version>.exe` from the
  [latest release](https://github.com/NOCLUTCHNOOB/Zip-stream/releases/latest) and run it. It installs
  for your user only (no administrator prompt), and can add ZipStream to your PATH and create a Start Menu
  shortcut that opens a terminal ready to use. The installer is not code-signed yet (see `docs/SIGNING.md`), so Windows
  SmartScreen shows "Windows protected your PC": click **More info**, then **Run anyway**. Check the
  download against `SHA256SUMS.txt` from the same release if you want to be sure.
- **macOS / Linux:** download the `.tar.gz` for your system from the release, unpack it and run
  `./zipstream`. On macOS you may need to allow it once in System Settings > Privacy & Security.

## The app (Windows)

Open **ZipStream** from the Start Menu. Paste a download link, or drop a file or a folder on the
window. It offers what makes sense: **Download and extract**, **Download only**, or **Extract**.

- **Pause / Resume** carries on from the exact point while the app stays open.
- **Queue.** Click **Add to queue** instead of starting, paste the next link, and so on. The
  *Queue* list on the start screen shows what waits; reorder or remove items, then **Start
  queue** runs them one after another and ends with a summary of what finished and what
  failed. Stop ends the run and leaves the rest waiting. The queue is saved after every change,
  so it is still there after closing ZipStream (next to the unfinished list, in
  `%APPDATA%\io.github.noclutchnoob.zipstream\queue.json`, readable only by you). A password
  is never saved: an item that needs one shows a password box after a restart, and an item
  without its password fails with a note instead of running.
- **Link expired?** The app waits and tells you. Copy a fresh link for the same file, paste it
  and it continues. The new file is compared with what you already have; a different file is
  refused. The comparison samples pieces, it does not re-download everything.
- **Closed the app?** The run is listed under *Unfinished*. A download continues where it
  stopped. A zip extraction keeps every finished file, and a big file that was only halfway
  (stored, deflate or zstd; 16 MiB or more) continues from its last saved point, at most about
  16 MiB back; it is written as `name.zspart` until it is complete. A zstd file keeps its
  downloaded compressed data in `name.zscache` meanwhile and is decoded again from that; this
  is limited by the "extra disk space" setting (default 2 GB, `--extra-space` on the command
  line): a zstd file whose compressed data does not fit starts again.
  "More options" in the window also has the number of connections and a speed limit
  (`--connections` and `--max-speed` on the command line). Small files and tar
  archives start again. A 7z or RAR archive keeps its finished files: a 7z folder whose files
  are all done is not downloaded again. A big 7z folder that is stored or compressed with LZMA2 in
  blocks (7-Zip's multi-thread default) also continues from the last block start before you
  stopped, about 16 MB or less behind, without fetching what came before. Any other 7z folder,
  and every RAR archive, is read again from its start: finished files are read through but not
  written again, and the file that was in progress starts again.
- The links of unfinished runs are kept in a file only your user can read
  (`%APPDATA%\io.github.noclutchnoob.zipstream\unfinished.json`).

The window uses Microsoft Edge WebView2, which Windows 11 and current Windows 10 already have.
macOS and Linux releases contain the command line only; the app builds on Linux from `app/`
(needs `libwebkit2gtk-4.1-dev`).

## Command line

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
are never modified. Local files and folders need version 0.1.4 or newer.

Supported: zip (incl. zip64; stored, deflate and Zstandard-compressed entries; password-protected
zips with ZipCrypto or WinZip AES, see below; zip methods such as bzip2, xz and PPMd are refused
with a clear error), tar, tar.gz, tar.xz, tar.zst, gzip, xz, zstd, 7z, and RAR with
the optional `rar` feature. Servers without range support work too (one stream, still 1x disk).

Useful options: `--connections auto|N`, `--block-size`, `--window`, `--decode-threads`,
`--restart` (start over, overwriting files with the same names), `--no-space-check`. An
interrupted run resumes where it stopped (a big zip file continues inside the file, so does a big stored or
block-compressed 7z folder; other 7z folders, RAR and tar keep their finished files). Without `--restart`
your existing files are not overwritten. Never created: symlinks, hard links, files outside the target,
setuid bits. See `docs/ARCHITECTURE.md`, `docs/SECURITY.md`, `docs/BENCH.md`, and
`docs/TRACEABILITY.md` for what is tested and what is not.

## Build requirements

xz support uses `liblzma`, which compiles bundled C sources: a C compiler is required.

### RAR support (optional)

**The Windows installer and the Linux and macOS downloads include RAR support** (libarchive is
linked into the program; there is nothing to install, and its licence is in the `licenses`
folder). The Linux program depends only on the C library; the macOS program only on the
system's `libSystem` and `libiconv`.

RAR (v4 and v5) is behind the cargo feature `rar`, so a default build has no extra C
dependency:

```
cargo build --release --features rar      # in crates/zs-cli, or: -p zs-cli --features rar
```

When you build it yourself it links the **system libarchive** (with its development files and
`pkg-config`):
`apt install libarchive-dev`, `brew install libarchive`, or `vcpkg install libarchive`.
What a RAR archive can do therefore depends on the libarchive version installed on the build
machine (and, for shared builds, on the one found at run time). For example libarchive 3.7
reports some solid RAR4 archives as unsupported; newer versions may read them. Without the
feature, `zipstream extract` of a RAR prints
`built without RAR support (rebuild with --features rar)`.

Supported RAR input: stored and compressed RAR4/RAR5, solid RAR5, unicode names, read as one
sequential stream (ordered parallel block fetching on servers with ranges, no entry
parallelism; an interrupted run keeps its finished files but reads the archive again from its
start). Symlinks, hard links and file copies are skipped with a warning.
Multi-volume RAR archives are refused. A password-protected RAR is decoded by a second,
pure-Rust decoder instead of libarchive (see Passwords below and `docs/SECURITY.md`).

Passwords: a zip protected with a password (ZipCrypto, or WinZip AES-128/192/256), a 7z protected
with AES-256 (also when its file list is hidden) or a RAR (RAR 2.x to RAR5, also with hidden file
names) extracts when you give the password: the window shows a Password box, the command line takes `--password` or the
`ZS_PASSWORD` environment variable (safer, because other programs can read arguments). A wrong
or missing password is reported before anything is downloaded or written. The password is used
for one run and never saved. A protected file that is stopped starts again from its beginning
(finished files are kept). A wrong 7z password cannot be told apart from damaged data until a file
fails its checksum, so it is reported once the first file has been read. Not supported: strong
(certificate) zip encryption, and protected zips, 7z and RAR archives on servers without range
support (download first, then extract the saved file). A protected RAR needs random access, so it
is read in big pieces fetched ahead (not one stream); a wrong RAR password is reported before
anything is written for RAR5, and after the first protected file is decoded for older RAR.
