# Architecture

```
URL -> zs-net  probe (1 KiB head, Range check, ETag/size identity)
          |
          +-- zs-core sniff -> Container
          |
   ranged zip ---- zs-zip   plan from the central directory -> entries -> units -> N channels (Mode A)
   ranged 7z  ---- zs-stream/sevenz  header -> one unit per folder, RemoteSeek windows (Mode A)
   streamed tar/gz/xz/zst/RAR ---- zs-reader OrderedRangeReader (windowed, hedged, adaptive, stealing)
                         -> zs-stream decode (xz/zstd blocks in parallel) -> tar / libarchive (Mode B)
   `get` ---------- zs-raw  blocks written at their offsets + .zsj sidecar (Mode C)
   no Range support: one stream feeds the same consumers (still 1x disk)
          |
   zs-sink  DestRoot (cap-std Dir) -> EntryWriter: sanitised name, size/CRC check, drop removes partial file
```

## Crates
| Crate | Role |
|---|---|
| zs-core | `Config`, `Error`, `ByteRange` (half-open), `RangeSource`, `sniff`, progress events |
| zs-net | reqwest client, probe, `HttpSource` (validates every response: status, Content-Range, length, ETag, encoding), retries |
| zs-reader | ordered block reader: window, backpressure, hedging, stealing, AIMD concurrency |
| zs-sink | the only code that touches the destination: path rules, limits, cap-std writes, journal dir |
| zs-zip | zip64 central directory, planning, batching, Mode A scheduler, resume journal, saved positions inside big entries |
| zs-stream | Mode B consumers (tar, xz, zstd, gzip), 7z, RAR (feature `rar`) |
| zs-raw | Mode C direct writes |
| zs-engine | what a link or local file is and how to handle it: `open` / `open_file`, then inspect, extract or download; folders of archives. Shared by every front end |
| zs-cli | `zipstream extract | get | probe`: arguments, progress display, exit codes |
| zs-app | what the window does, without a UI toolkit: look, run, progress, plain-language errors, the Unfinished list |
| app/ (own workspace) | the Tauri window: commands, dialogs, and a page with no build step (`app/ui`) |
| zs-testkit | test server with misbehaviours, fixture generators (dev only) |

## Rules that shape the code
- No byte of an archive is ever written to disk; peak disk use is the extracted tree.
- Stateful streams are split only at block boundaries (xz blocks, zstd frames) and reordered
  before decoding; nothing is inserted into a stream.
- Ranges are half-open internally; the inclusive form exists only in `zs-net::range_header`.
- Memory is bounded by the reader window plus decoder buffers (`--window`, decode threads).
- Unsafe code is not used; the one C dependency besides liblzma is the optional libarchive.
