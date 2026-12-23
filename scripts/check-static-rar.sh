#!/usr/bin/env bash
# Proves a built `zipstream` carries RAR support itself: it must not depend on a libarchive
# file, and it must extract a RAR archive. Usage: check-static-rar.sh path/to/zipstream
set -euo pipefail
exe="$1"
here="$(cd "$(dirname "$0")/.." && pwd)"
case "$(uname -s)" in
  Linux) needs=$(ldd "$exe") ;;
  Darwin) needs=$(otool -L "$exe") ;;
esac
echo "$needs"
if echo "$needs" | grep -qi archive; then
  echo "::error::$exe still depends on a libarchive library" >&2
  exit 1
fi
out="$(mktemp -d)/rar-out"
"$exe" extract "$here/tests/fixtures/rar5_tree.rar" "$out"
leaf=$(tr -d '[:space:]' < "$out/tree/branch1/leaf")
[ "$leaf" = "HelloWorld" ] || { echo "::error::unexpected content from the RAR archive: '$leaf'" >&2; exit 1; }
echo "RAR is built in: ok"
