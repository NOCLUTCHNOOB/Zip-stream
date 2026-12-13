# Test fixtures

Small archives used by the feature-gated RAR tests (`cargo test -p zs-stream --features rar`).
Creating RAR needs the proprietary `rar` tool, which is not available in CI, so these are
real files made by others, copied unchanged. Contents are tiny text files; the tests check
sizes, CRC32 and text.

| File | What it is | Source |
|------|-----------|--------|
| `rar4_stored.rar` | RAR4, stored (method 0), nested directories, spaces and unicode in names | rarfile `test/files/rar3-subdirs.rar` |
| `rar4_solid.rar` | RAR4, solid, compressed (libarchive 3.7 reports it as unsupported; the test accepts either result) | rarfile `rar3-solid.rar` |
| `rar5_compressed.rar` | RAR5, one compressed and one stored file, comment | rarfile `rar5-crc.rar` |
| `rar5_solid.rar` | RAR5, solid, compressed | rarfile `rar5-solid.rar` |
| `rar5_tree.rar` | RAR5, two files in two directories | compress-tools 0.16.1 `tests/fixtures/tree.rar` |
| `rar5_encrypted.rar` | RAR5, files encrypted with a password | rarfile `rar5-psw.rar` |
| `rar5_encrypted_headers.rar` | RAR5, file names and data encrypted (password `password`) | rarfile `rar5-hpsw.rar` |
| `rar5_encrypted_blake2.rar` | RAR5, data encrypted, BLAKE2sp checksum (password `password`) | rarfile `rar5-psw-blake.rar` |
| `rar4_encrypted.rar` | RAR 3/4 (v2.9), data encrypted, two empty files (password `password`) | rarfile `rar3-comment-psw.rar` |
| `rar4_encrypted_headers.rar` | RAR 3/4, headers and data encrypted (password `password`) | rarfile `rar3-comment-hpsw.rar` |
| `rar2_encrypted.rar` | RAR 2.0, data encrypted, two 7-byte files (password `password`) | rarfile `rar202-comment-psw.rar` |
| `rar5_volume1.rar` | first volume of a multi-volume RAR5 set | rarfile `rar5-vols.part1.rar` |
| `rar5_symlinks.rar` | RAR5 with two symlinks and one file | rarfile `rar5-symlink-unix.rar` |
| `rar5_hardlinks.rar` | RAR5 with two hard links to one file | rarfile `rar5-hlink.rar` |
| `rar5_symlink_traversal.rar` | RAR5: symlink `up -> ..` then `up/pwned.txt` | rarfile `rar5-evil-symlink-traversal.rar` |

Provenance:
- rarfile 4.5 (PyPI sdist `rarfile-4.5.tar.gz`, directory `test/files/`), ISC licence,
  copyright (c) 2005-2024 Marko Kreen. The archives were made with the real `rar` tool.
- compress-tools 0.16.1 (crates.io), MIT OR Apache-2.0.

Archives the real tool would not write (names such as `../escape.txt`, big stored files for
the parallel-fetch tests) are built at test time by `zs-testkit::rar::rar5_stored`, a minimal
stored-only RAR5 writer.
