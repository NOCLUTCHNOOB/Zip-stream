# Decisions

| Date | Part | Decision | Reason |
| --- | --- | --- | --- |
| 2026-12-02 | 0 | Added `NoProgress` no-op `ProgressSink` to zs-core | Handy default for tests and library callers |
| 2026-12-02 | 0 | `Config::validate` reports problems as `Error::Unsupported("invalid config: ...")` | Contracts define no dedicated config error variant |
| 2026-12-02 | 0 | Crates other than zs-core only list the dependencies the layout allows; external deps are added by the part that first needs them | Keeps Part 0 compile-clean and fast |
