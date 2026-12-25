# Package manifests (for v0.3.12)

None of these is published yet.

- **winget:** copy the three files in `winget/` to `manifests/n/NOCLUTCHNOOB/ZipStream/0.3.12/` in a
  fork of `microsoft/winget-pkgs`, run `winget validate` and `winget install --manifest` on that
  folder, then open a pull request.
- **Scoop:** create a repository named `scoop-bucket` with `scoop/zipstream.json` in `bucket/`.
- **Homebrew:** create a repository named `homebrew-tap` with `homebrew/zipstream.rb` in `Formula/`.

For a new release, update the version, links and checksums (from `SHA256SUMS.txt`).
