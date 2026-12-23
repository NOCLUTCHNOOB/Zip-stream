#!/usr/bin/env bash
# Installs libarchive as a static library (through vcpkg, which the Linux and macOS GitHub
# runners already have) and points the build at it, so RAR support is part of the program and
# nothing has to be installed next to it. Used by CI and by the release build.
#
# Only the core of libarchive is needed: RAR is the one format ZipStream hands to it. It is
# not given to cargo through libarchive's own pkg-config file, because compress-tools only
# links the library itself from there; a small file written here also names zlib (which
# libarchive uses) and, on macOS, the system's libiconv.
set -euo pipefail

root="${VCPKG_INSTALLATION_ROOT:-/usr/local/share/vcpkg}"
[ -x "$root/vcpkg" ] || { echo "vcpkg not found at $root" >&2; exit 1; }

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) triplet=x64-linux ;;
  Darwin-arm64) triplet=arm64-osx ;;
  Darwin-x86_64) triplet=x64-osx ;;
  *) echo "no static libarchive recipe for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

"$root/vcpkg" install "libarchive[core]:$triplet" --clean-after-build
prefix="$root/installed/$triplet"
[ -f "$prefix/lib/libarchive.a" ] || { echo "no libarchive.a under $prefix/lib" >&2; exit 1; }

version=$(sed -n 's/^Version: *//p' "$prefix/lib/pkgconfig/libarchive.pc" | head -1)
[ -n "$version" ] || { echo "cannot read the libarchive version" >&2; exit 1; }

extra=""
[ "$(uname -s)" = Darwin ] && extra=" -liconv"
pc="${RUNNER_TEMP:-/tmp}/zs-pkgconfig"
mkdir -p "$pc"
cat > "$pc/libarchive.pc" <<PC
Name: libarchive
Description: libarchive, built static by vcpkg
Version: $version
Libs: -L$prefix/lib -larchive -lz$extra
Cflags: -I$prefix/include
PC

# libarchive and zlib are built into the program, so their licences travel with it.
mkdir -p "$(dirname "$0")/third-party"
for port in libarchive zlib; do
  cp "$root/installed/$triplet/share/$port/copyright" "$(dirname "$0")/third-party/$port-license.txt"
done

if [ -n "${GITHUB_ENV:-}" ]; then
  echo "PKG_CONFIG_PATH=$pc" >> "$GITHUB_ENV"
  # No pkg-config path of the machine itself: the one file above is the only libarchive.
  echo "PKG_CONFIG_LIBDIR=$pc" >> "$GITHUB_ENV"
fi
echo "libarchive $version (static, $triplet) at $prefix"
