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
  is the one that matters). `zipstream` does not bundle libarchive.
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

## Not covered yet
- Time-of-check/time-of-use races on the destination directory (symlinks swapped in by
  another process while extracting) are Part 16.
