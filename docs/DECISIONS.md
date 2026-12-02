# Decisions

| Date | Part | Decision | Reason |
| --- | --- | --- | --- |
| 2026-12-02 | 0 | Added `NoProgress` no-op `ProgressSink` to zs-core | Handy default for tests and library callers |
| 2026-12-02 | 0 | `Config::validate` reports problems as `Error::Unsupported("invalid config: ...")` | Contracts define no dedicated config error variant |
| 2026-12-02 | 0 | Crates other than zs-core only list the dependencies the layout allows; external deps are added by the part that first needs them | Keeps Part 0 compile-clean and fast |
| 2026-12-02 | 1 | `zs-testkit` fixture builders use `expect` with messages | Dev-only test-support crate; failures mean bad fixture input, and returning Result everywhere would burden every test |
| 2026-12-02 | 1 | `zip` dependency uses `default-features = false, features = ["deflate"]` | Avoids C-backed codecs (bzip2, zstd) in the test kit |
