# Security notes

## Rules that hold for every format
- Names are sanitised by `zs-sink` (`sanitize_entry_path`) and every file is written through
  `DestRoot`/`EntryWriter`; no library is ever given a path to extract to.
- Symlinks, hard links and special files in archives are skipped with a warning, never created.
- Existing files are not overwritten unless a resume/restart was asked for.
- Size, ratio and entry-count limits (`Config`) apply to what is decoded, not to what the
  header claims.

## RAR and libarchive (feature `rar`)
RAR is decoded by the system **libarchive**, a C library that parses untrusted input in this
process. A memory-safety bug in it can crash or compromise `zipstream`, and Rust cannot
catch that. Things to know and do:

- **Track libarchive's CVEs and keep it updated.** RAR readers have had a steady flow of
  fixes (out-of-bounds reads and writes, infinite loops, use-after-free). Check
  <https://github.com/libarchive/libarchive/security/advisories> and your distribution's
  advisories whenever you update, and prefer a current release (the build machine's version
  is the one that matters). A source build does not bundle libarchive. **The Windows
  installer does:** it contains libarchive as it was in vcpkg when that release was built
  (3.8.9 for 0.3.5), so a libarchive fix reaches Windows users only with a new ZipStream
  release. A crash inside libarchive ends the whole program, including the window.
- Observed in testing: libarchive 3.7.2 **crashes (SIGSEGV)** on RAR4 archives with
  non-ASCII names when the process locale is the plain `C` locale. `zipstream` therefore
  selects `C.UTF-8` for `LC_CTYPE` before it starts (`zs_stream::rar::ensure_utf8_locale`,
  called by the CLI before any thread exists); library users must call it too, early. If
  `C.UTF-8` does not exist on the machine the crash can still occur.
- Only RAR input is routed to libarchive (by content sniffing); the mtree format handler is
  switched off. libarchive never writes to disk here: every entry is read through the
  iterator and written by our own sink.
- Do not run `zipstream extract` on RAR files from untrusted sources with elevated
  privileges. A sandbox (separate process, seccomp, or container) is the real mitigation; a
  helper process for RAR is a possible future hardening step.
- `unrar` (the crate) is deliberately not used: it needs the archive as a file on disk,
  which breaks the one-times-disk rule.

## Password-protected RAR and the `rars` crate (0.3.6, feature `rar`)
libarchive cannot decrypt RAR, so an archive that needs a password is decoded by `rars`
(`crates/zs-stream/src/rar_crypt.rs`), a pure-Rust RAR decoder. Archives without a password
never reach it. What to know:

- **It is young.** `rars` 0.13.4 appeared in May 2026, is written largely with AI assistance
  (its README says it "started as an agentic development experiment" and "could use more testing
  at volume"), has one maintainer, and has not been independently audited. Other Rust tools
  (`unarc-rs`, `unrars`) build on it. It is pinned by `Cargo.lock`; update it deliberately and
  re-run the RAR tests.
- **Memory safety.** It is Rust, so the class of bug libarchive is known for is much less
  likely, but it contains some `unsafe` code (SIMD and memory mapping) and denies it elsewhere
  by lint. A panic inside it would still end the run; the decode runs in the same process.
- **Resource limits are set.** Entry count, per-file and total output, and the RAR5 dictionary
  (1 GiB) are capped through `ArchiveReadOptions`; ZipStream's own checks (size, ratio, free
  disk space, path sanitising, no symlinks) apply on top, because every byte still goes through
  `zs-sink`.
- **It is only given a password, never a path.** Names pass `sanitize_entry_path`; links are
  skipped. The password is handed over as bytes and kept nowhere (not in logs, the journal,
  the unfinished list or the queue file).
- **Features are minimal:** `default-features = false, features = ["encryption"]` (no writer,
  no rayon threads, no recovery or CJK name detection). The writer is only a dev-dependency
  for tests.
- **Wrong password versus damage.** RAR5 has a password check value and is refused at open.
  RAR 2.x to 4.x have none, so the first protected file is decoded (up to 64 KiB) before
  anything is written; a wrong password there still looks like damage to the decoder.

## Destination confinement (Part 16)
`DestRoot` holds a `cap_std::fs::Dir` on the destination. Directories and files are created,
chmod-ed, timestamped and removed through it, so the kernel keeps every operation inside the
root even if another process swaps a directory for a symlink between our check and our use
(test `swapping_a_directory_for_a_symlink_never_writes_outside`). Our own check still runs
first, for a clear error and because it also refuses symlinks that would stay inside the root.
Setuid, setgid and sticky bits are never applied.

## Hostile servers
`HttpSource` rejects: a 200 answer to a range request, a Content-Range that is not the slice
asked for, a body longer or shorter than announced, a changed total size, a changed ETag on a
206, and any `Content-Encoding`. Stalled and drip-feeding connections hit the stall timeout.
Tests: `crates/zs-net/tests/hostile.rs`.

## Verification
- `crates/zs-cli/tests/security.rs`: hostile zip/tar/7z archives (traversal in every spelling,
  links, size and header lies, overlapping entries, duplicates, case collisions, bombs) run
  through the binary; the parent directory is snapshotted before and after, and peak memory is
  checked on Linux.
- `crates/zs-cli/tests/robust.rs`: mutation fuzzing of every parser on stable.
- `fuzz/`: libFuzzer targets (nightly toolchain), run nightly by CI. They have not been run in
  the development sandbox (no nightly toolchain there); only type-checked.
- `cargo deny` (licences, advisories, bans, sources) and `cargo audit` run in CI.

## Known limits
- No entry-count limit test through the CLI (covered by library tests in zs-zip and zs-stream);
  the CLI has no flags for the limits yet.
- Deflate cannot exceed about 1032:1, below the ratio limit (2000), so gzip/zip bombs are
  bounded by streaming and the total-size limit, not by the ratio check.
- Windows and macOS: the suite is written to run there, but has not been run there.
- `--restart` and `--overwrite` replace whatever has the working name `<archive file>.zspart`,
  even a file of the user's that the archive never had.
- If a power cut loses the end of the journal (without `--durable`), the next run finds working
  files it cannot show to be its own and stops with "already exists"; `--restart` clears it.
  It fails safe: no wrong bytes were produced in 32 simulated cuts.
- A file the journal lists as finished is checked by its size only, unless `--verify` is given.
  Without `--durable`, a power cut on some file systems (NTFS, for example) can leave a file of
  the right size whose data was never written; the next run would keep it. Use `--verify` (or
  `--durable`) when that matters.
- A journal whose last line is complete JSON but has no newline (a cut right at the end) is
  read, and the next run then cuts that line off. The effect is that one entry is downloaded
  again or stops with "already exists"; it never gives wrong bytes.
- Passwords are never written to disk, but they are not wiped from memory either: they live in
  an `Arc<str>` (and, for zip, in the key state) until the run's data is freed, and the window
  holds the typed one in a script variable until the run ends. The old zip password check has a
  1 in 256 false-pass rate, so a wrong password can occasionally show as plain damage. A 7z
  archive with stored (Copy) files cannot tell a wrong password before the first file is read.
- The app keeps the links of unfinished runs (they can carry access tokens) in `unfinished.json`
  in the user's app-data folder; mode 0600 on Unix.
- A replacement link is accepted on an identical strong ETag, or when sampled pieces of what was
  already fetched match (first 8 fetches, then one per 1/32 of the file, 64 KiB each). A same-size
  file that differs only outside those pieces would be accepted. Zip extraction also checks every
  entry's CRC; a raw download has no such check unless a CRC32 is given.
- The window loads only its own files under a strict CSP, shows names as text, and can open only
  the folder of the run that just finished.
- `app/Cargo.lock` is audited in CI but not covered by `cargo deny`.

