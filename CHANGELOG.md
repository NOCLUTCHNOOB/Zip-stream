# Changelog

## 0.3.13 (2026-12-25)

Fixes from a further review of the resume code. RAR and tar resume were not covered.

- **A 7z rerun could delete files.** Leftover-file cleanup after a folder had finished could
  remove an extracted entry, or a file of yours, named `<file>.zspart`. Only files that an
  earlier run created are removed now.
- **Read-only entries could leave reruns stuck** (Linux, macOS), even with `--restart`. A file
  that may be overwritten is now made writable first. `--restart` and `--overwrite` therefore
  also replace read-only files.
- **`--overwrite` could delete your `<entry>.zscache`.** A non-empty file that is not zstd data
  is no longer taken over.
- Added `LICENSE-MIT` next to the Apache licence text (now `LICENSE-APACHE`).

## 0.3.12 (2026-12-24)

A third independent review of the zip resume code was started and was cut off by a usage limit
again, with no finding confirmed by the reviewer. Its one theory (a crash when the deflate
decoder is resumed at a block boundary right after new input arrives) was tested directly:
168 resumes with 1-byte, random and 64 KiB input pieces, 140 of them from boundaries in the
middle of a byte, gave no crash and byte-identical output, so it is not a bug. Most of the zip
resume code (the later half of `extract.rs`, `earlier.rs`, odd-input paths) is still not
independently reviewed.

- **The journal-folder name check ignored letter case.** An entry such as
  `.ZipStream/journal.jsonl` was not stopped up front, although on Windows and macOS that is the
  same folder as `.zipstream`. The check now ignores case, like the one in the batch code.
- **Two known limits are now written down** in `docs/SECURITY.md`: without `--verify` (and
  `--durable`) a finished file is trusted by its size, and a journal whose last line is complete
  but lacks its newline is cut back by the next run (the file is then redone or reported as
  "already exists", never wrong).

## 0.3.11 (2026-12-23)

Fixes from the independent review of the zip resume code (the reviewer was cut off by a usage
limit but had already reproduced these three; the rest of the code was not reviewed).

- **Odd entry names got past the 0.3.9 name guard.** An entry called `./big.bin.zspart` or
  `big.bin.zspart\inner.txt` is written as `big.bin.zspart`, but the check that keeps a big file
  off that name used the raw name, so the run failed, or (for the folder form) failed again on
  every rerun until `--restart`. The check now uses the name as it will be written.
- **A file of yours named `<entry>.zscache` could be deleted.** After a zstd entry finished,
  ZipStream deleted that name even when it had not made the file (it had found yours and could
  not use it). It now deletes only a cache it made or continued itself.
- **A full disk could leave the journal unreadable.** A half-written journal line was followed
  by the next line, and together they could not be read, so the next run found nothing to
  continue and stopped with "already exists" until `--restart` (which downloads everything
  again). A failed write now cuts its half line off again; if that is impossible, later writes
  are refused, and a torn last line is already tolerated.

## 0.3.10 (2026-12-23)

- **RAR is built into the Linux and macOS downloads.** libarchive 3.8.9 is linked in statically
  (through vcpkg), as it already is for Windows, so the programs open RAR archives with
  nothing to install. Linux needs only the C library; macOS only `libSystem` and `libiconv`,
  which every Mac has. The licences of libarchive and zlib are in the `licenses` folder of each
  tarball. A new CI job builds both programs and checks that they have no libarchive
  dependency and extract a RAR archive.
- The window is not changed, and there is still no macOS or Linux installer for it.
- **Code signing is prepared, not switched on.** The Windows build can sign the programs, the
  setup wizard and the uninstaller; a CI test proves it with a throwaway certificate. The
  downloads stay unsigned until the owner gets a certificate or a signing service: see
  `docs/SIGNING.md` for the options and what signing will and will not change.

## 0.3.9 (2026-12-16)

Fixes from a review of the 7z and RAR resume code. Nothing new is added. The review found no
case where a continued file ended up with wrong bytes.

- **A folder named like a working file.** An archive with a big file `data.bin` and a folder
  `data.bin.zspart` (7z or zip) could not be extracted: the working name collided with the
  folder. The names of folders, and of the folders above each file, are now counted as taken,
  so such a file is written straight to its own name.
- **Extra data after a 7z folder.** The continue path did not check that the stream ends where
  the folder says; it does now, as the usual path does.
- **A leftover `name.zspart`.** If one run saved a position and a later run could not continue
  (for instance because the setting for the smallest continued file changed), the working file
  stayed behind for good. It is removed once the real files are done.
- **Durable runs** (`--durable`) now flush a finished file's data to disk before the journal
  records it as finished.
- Not changed, and written in `docs/SECURITY.md`: `--restart` and `--overwrite` also replace a
  file of yours named exactly like `<archive file>.zspart`; and if a power cut loses the end
  of the journal, the next run stops with "already exists" and needs `--restart`.

## 0.3.8 (2026-12-15)

Fixes from a review of the password code. Nothing new is added.

- **A protected RAR that starts with folders** (or empty files) was treated as not protected when
  the first bytes were read, so a password given for it was ignored and the unprotected reader
  ran. The first-bytes check now decides "not protected" only after it has seen a file with
  data, or the end of the archive.
- **Damage in a protected 7z folder** was reported as "wrong password" even after a file in it
  had already passed its checksum. Once a file has passed, later damage is reported as damage.
- **Error messages.** Any error whose text contained "password" or "encrypt" (a file called
  `passwords.txt`, a link with `encrypted` in it) was shown as "protected in a way ZipStream
  can't open yet". Only real "unsupported encryption" errors say that now. A RAR checksum
  failure, which cannot tell a wrong password from damage, now says so and asks for the
  password again. The "download the file first" advice for a protected RAR is no longer
  replaced by that message.
- **RAR dictionary limit** is 1 GiB (was 2 GiB), because the decoder allocates it up front.
  An archive that needs a bigger one is refused with a message.
- **The window clears the password boxes** as soon as a run starts, and forgets the password
  when the run ends without a failure to retry.

## 0.3.7 (2026-12-14)

- **Continuing inside a big 7z folder.** A 7z folder of 16 MB or more that is stored without
  compression, or compressed with LZMA2 in independent blocks (what 7-Zip's multi-thread
  compressor writes, one every few hundred MB), now saves its position about every 16 MB. After a
  restart the run checks the half-written file against the saved length and CRC, fetches only the
  rest of the packed data, and carries on, so neither the files before the place nor the data
  before it are downloaded again. Before, a solid folder was read again from its start.
  - Not covered, so these start the folder again as before: a single LZMA2 stream with no block
    restarts (7-Zip with one thread), plain LZMA, PPMd, BZip2, filters such as BCJ, and
    encrypted folders. The file being written at the restart point loses at most one block.
  - **RAR is unchanged.** libarchive can only read forward and the `rars` decoder offers no
    saved state, so a compressed RAR file cannot continue inside itself.
  - While such a folder runs, its files are written as `name.zspart` and renamed when complete,
    like big zip files.

## 0.3.6 (2026-12-13)

- **Passwords for RAR.** A password-protected RAR4 or RAR5 archive (including old RAR 2.x and
  archives that hide their file names) extracts when you give the password: the window shows the
  Password box as soon as you paste the link or choose the file, and the command line takes
  `--password` or `ZS_PASSWORD`. A missing password is reported before anything is written; a
  wrong one is reported before any file is written for RAR5, and after the first protected file
  has been decoded for older RAR versions.
  - libarchive cannot decrypt RAR, so these archives are decoded by a second, pure-Rust decoder
    (the `rars` crate). Archives without a password still use libarchive, and a password given
    for an archive that is not encrypted is ignored. See `docs/SECURITY.md` for the new
    dependency.
  - The decoder needs random access: it works for a link whose server supports range requests
    and for a file on this computer. A server without range support gets a message to download
    the file first and then extract the saved file. Bigger pieces are fetched ahead, several at a
    time.
  - A stopped run keeps its finished files, as before; the file in progress starts again.
  - Only archives that are encrypted from their first file are noticed up front; one that is
    protected only further in asks for the password when it reaches that file.
  - Still not supported: multi-volume RAR archives, and RAR for the Linux and macOS downloads
    (build with `--features rar`).

## 0.3.5 (2026-12-12)

- **RAR is built into the Windows installer.** The program and the window open RAR4 and RAR5
  archives without installing anything: libarchive (3.8.9) is linked in statically. The
  installer checks this by extracting a RAR archive with the installed program, and ships the
  libarchive and zlib licences in the `licenses` folder.
  - The Linux and macOS downloads stay without RAR: they would need the system libarchive just
    to start. Build with `--features rar` there.
  - Same limits as before: no passwords for RAR (libarchive cannot decrypt it), no
    multi-volume archives, a stopped run keeps its finished files but reads the archive again
    from its start.
  - A libarchive fix reaches Windows users with the next ZipStream release.

## 0.3.4 (2026-12-12)

- **Passwords for 7z.** An AES-256 protected 7z extracts when you give the password, also when
  the archive hides its file list. The window shows the Password box as soon as you paste the
  link; the command line takes `--password` or `ZS_PASSWORD`. A missing password is reported
  before anything is downloaded.
  - A wrong password cannot be told apart from damaged data until a file fails its checksum, so
    it is reported once the first file has been read (7-Zip says the same: "wrong password?").
    No partly written file is left behind.
  - RAR is unchanged: libarchive, the library ZipStream uses for RAR, cannot decrypt RAR
    archives, so a protected RAR is still refused.

## 0.3.3 (2026-12-12)

- **7z and RAR continue after a restart.** An interrupted 7z or RAR extraction now keeps the
  files it finished and a later run does not write them again (the journal lists them and each
  file is checked on disk; `--verify` re-hashes them, `--restart` starts over).
  - 7z: a folder whose files are all finished is not downloaded again. In a folder that is only
    partly finished (a solid archive is one folder), the finished files are decoded through but
    not written again, so the data before the file you stopped at is fetched again.
  - RAR: libarchive reads forward only, so the archive is read again from its start; finished
    files are decoded through and not written again.
  - The file that was in progress when the run stopped starts again (no position inside a file
    for these formats). A journal that belongs to a different archive is refused.
  - Passwords for 7z and RAR are still not supported.

## 0.3.2 (2026-12-12)

- **The queue is saved.** Closing ZipStream no longer loses the items that were waiting. The
  queue is written after every change to `queue.json` next to the unfinished list (readable only
  by you). What is done is not kept; a failed or stopped item stays so it can be retried; an item
  that was running when the program closed comes back as stopped (its work is under
  *Unfinished*, and Retry carries on from it).
- **Passwords are still never saved.** A zip item that needs a password shows a Password box
  in the list after a restart. If you start the queue without typing it, that item fails with
  "Needs its password" and the others still run; type it and press Retry.

## 0.3.1 (2026-12-12)

- **Fix: the pop-up notification from 0.2.9 never appeared on Windows.** Windows only shows
  notifications from a program registered under a notification name, and the installer did not
  register one. The installer now gives the Start Menu and desktop shortcuts that name and also
  registers it for your user (removed again on uninstall). Install 0.3.1 over the old version
  (no need to uninstall first). The installer test now checks that it is registered.
- If it still does not show: check that Windows notifications are on (Settings, System,
  Notifications) and that "Do not disturb" / Focus assist is off. ZipStream shows nothing while
  its own window is in front, or after you pressed Stop.

## 0.3.0 (2026-12-11)

- **A queue.** "Add to queue" next to the start button puts the link, what to do with it and
  its options (and password, if it needs one) on a list on the start screen. Items can be moved
  up and down, removed, and put back after a failure or a stop ("Retry", which carries on from
  what was saved). "Start queue" runs the waiting items one after another, then shows a
  summary of what finished and what failed. A failed item does not stop the ones after it;
  Stop does, and leaves the rest waiting. The pop-up from 0.2.9 appears for each item when the
  window is in the background.
- The queue is kept in memory only. If you close ZipStream, items that were still waiting are
  gone; the one that was running is under *Unfinished* as before.

## 0.2.9 (2026-12-11)

- **A pop-up when a run ends.** When a download or extraction finishes (or fails) while the
  ZipStream window is not in front, Windows shows a notification, for example "Done: Extracted
  143 files". Nothing is shown if you are looking at the window, or pressed Stop. It is
  best effort: if the system refuses the pop-up, nothing else changes. The taskbar still
  flashes when a link has expired.

## 0.2.8 (2026-12-11)

- **Password-protected zips.** ZipStream now opens zips protected with the old zip password
  ("ZipCrypto", what Info-ZIP and Windows Explorer make) and with WinZip AES (AES-128, -192 and
  -256, what 7-Zip makes). When a zip needs a password the window shows a Password box (command
  line: `--password`, or the `ZS_PASSWORD` environment variable, which is safer because other
  programs can read command-line arguments).
- A missing or wrong password is reported **before anything is downloaded or written**: the
  app reads the first few bytes of the first protected file and checks the password against
  them. A wrong password never leaves half-extracted files behind. If it is missing or wrong
  at that point, the result screen asks for it and offers "Try again".
- AES data is checked with its own authentication code, so changed or damaged data is caught
  even if the password was right.
- **The password is never saved.** It is used for the run only: not in the unfinished list, the
  resume journal or logs, and it is shown as "hidden" if the program prints its own state. An
  unfinished run from the Unfinished list asks for the password again.
- **Limits.** A protected file that is stopped starts again from its beginning when resumed
  (files that finished are kept); the position inside a big file is not saved for protected
  files. Zips that need the whole file read in order (servers without range support) cannot
  be opened while downloading: the app says to download first, then extract the saved file.
  Strong ("certificate") zip encryption, and passwords for 7z and RAR, are not supported yet.
- ZipCrypto is weak by design and is supported only so old archives can be opened.

## 0.2.7 (2026-12-10)

- **Downloads are named by the server.** A link like `.../download/<long code>` used to be saved
  as "download". The app now uses the file name the server sends (`Content-Disposition`) for
  the file and for the folder it extracts to, and falls back to the link's name when there is
  none. Folders in the name are dropped and characters Windows refuses become `_`, so a server
  cannot send a file outside the folder you chose.
- **Speed limit.** New "Speed limit (MB/s)" option (CLI: `--max-speed 5MiB`), shared by all
  connections, so other things keep some of the line. 0 means no limit.
- **Connections.** New "Connections" option (CLI: `--connections`, already there). 0 chooses
  for you.
- The three options are under "More options" in the window, together with the extra disk
  space setting, and are remembered.

## 0.2.6 (2026-12-10)

- **Extra disk space is now limited.** 0.2.5 kept a Zstandard file's whole compressed data on
  disk (up to its full size) so it could continue after a restart. That is now capped by a new
  setting, "Extra disk space for continuing big files", default 2 GB (CLI: `--extra-space`, `0`
  keeps nothing). A Zstandard file keeps its data only if *all* of its compressed data fits in
  what is left of that space; otherwise it is not kept and starts again if stopped. The extra
  space is never passed, and the free-space check at the start counts it.
- Stored and deflate files, which are the common case, never need extra space.

## 0.2.5 (2026-12-10)

- **Zstandard files inside a zip now continue after a restart too.** A big zip file compressed
  with Zstandard (7-Zip and some other programs make these) used to start again from its
  beginning, because that decoder cannot be saved. Now its compressed data is kept in
  `name.zscache` while it downloads (a position is saved every 16 MB), and a later run decodes
  that again from disk, with no network, and fetches only the rest. The decoded file is made
  again each time. The cache is deleted when the file is complete, and it needs disk space up
  to the file's compressed size while the file is in progress.
- If the cache cannot be written (disk full, name taken), the file is simply not continuable;
  extraction itself goes on.

## 0.2.4 (2026-12-10)

- **The long access code from a link is no longer shown** as the title while running, pausing
  or waiting. A link that ends in a real file name still shows it; one that ends in a token or a
  generic word such as "download" shows just "Extracting", "Downloading", "Paused" and so on.

## 0.2.3 (2026-12-10)

- **The Stopped screen explains a restart.** If the file in progress had no saved position, it
  says how far the file got and that a position is saved every 16 MB, so "stop a bit later" is
  the fix, instead of only saying it starts again.
- Saved positions remember the file's real path on disk, so the report finds files whose names
  were made safe when extracted.

## 0.2.2 (2026-12-10)

- **Positions inside a big zip file are saved more often**: every 16 MB for files of 16 MB or
  more (was 64 MB). A stored (uncompressed) file is kept up to the exact point where you
  pressed Stop.
- **The Stopped screen says what was kept**, for example "disk.img is saved up to 120 MB and
  continues from there", or that the file in progress will start again.
- Saving a position no longer forces the file to disk each time; the CRC check before
  continuing still protects against a power cut. This also fixed a stall on slow disks.

## 0.2.1 (2026-12-09)

- **A big file inside a zip continues after a restart.** Stored or deflate files of 64 MiB or
  more are saved as `name.zspart` and renamed when complete, so an unfinished file never looks
  finished. Every 64 MiB the position is saved, and what is on disk is checked against it before
  continuing. Small files, zstd-compressed files and tar archives start again; 7z and RAR start
  from the beginning.
- **Fix:** a single file larger than 64 GiB inside an archive was refused. The limit is now
  1 TiB (the same as the total limit).

## 0.2.0 (2026-12-09)

- **A window.** The Windows installer now adds a ZipStream app beside the command line: paste a
  link or drop a file or folder, then extract, download only, or extract a folder of archives.
- **Pause and resume** from the exact point while the app stays open.
- **Expired links:** the app pauses, flashes in the taskbar and takes a fresh link for the same
  file. A lost connection is retried instead of ending the run.
- **Unfinished** runs are listed after a restart, with Resume and New link. A download carries on
  where it stopped; a zip or tar extraction keeps its finished files, and a file that was only
  halfway starts again (0.2.1 improves this for big zip files). 7z and RAR start from the
  beginning.
- **Fix:** resuming `get` (with a `.zsdl` working file) could replace a file that had appeared
  under the final name. It now stops and keeps the partial download.
- A resumed zip or download starts its progress bar where it was left.

## 0.1.4 (2026-12-08)

The 0.1.4 programs report `0.1.3` with `--version`: the number in the source was not raised.

- **Fix (data loss):** after an extraction stopped because one of your files already had the
  same name as an entry, running the same command again silently overwrote that file. A resumed
  run now overwrites only files that the earlier run created itself. Versions up to 0.1.3 are
  affected (zip and tar extraction). The error now names the file that is in the way.
- `extract` and `probe` accept an archive on this computer; `extract` also accepts a folder and
  extracts every archive directly inside it. The archive being read is never overwritten.

## 0.1.3 (2026-12-07)

- Progress: the speed, ETA and byte counter now move while large zip entries and 7z folders
  download. Before, a big entry was counted only when it finished, so an archive with a few
  huge files showed a tiny, wrong speed (for example 0.6 MiB/s at 140/143 entries) and a
  misleading ETA even while the link was running at full speed.

## 0.1.2 (2026-12-07)

- Windows: the release is now a setup wizard (`ZipStream-Setup-<version>.exe`) instead of a
  tarball. Per-user install by default, optional PATH entry and Start Menu shortcut, uninstaller,
  upgrades in place. CI installs, upgrades and uninstalls it on every push.
- Releases now include `SHA256SUMS.txt`.

## 0.1.1 (2026-12-07)

- zip: Zstandard-compressed entries (zip method 93, written by 7-Zip and newer Info-ZIP) are
  now extracted, both with parallel range requests and from a single stream. Before, such an
  archive stopped with "unsupported: zip method 93". Other methods (bzip2, xz, PPMd, AES) are
  still refused with a clear error.

## 0.1.0 (2026-12-06)

First complete version. Verified by CI on Linux, macOS and Windows and by a 10-minute fuzz run
of each of the eight fuzz targets.

Known limits: RAR is behind the `rar` cargo feature (the release binaries are built without it);
RAR4 larger than 16 MiB from a server without range support fails on libarchive 3.8.10+; no
resume for 7z or RAR; benchmarks are loopback only.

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
