# ZipStream

Zero-staging download and extract.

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
