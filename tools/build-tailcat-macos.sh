#!/usr/bin/env bash
# Builds Portside's unified in-process TailCat shared library for macOS
# (vendor/macos/libportside_net.dylib) from voip-helper/, where it is bundled
# into KittyConnect.app/Contents/Frameworks/. Used by build-macos.sh and the
# CI/release workflows. Needs Go (https://go.dev/dl/) and Xcode CLI tools.
#
#   tools/build-tailcat-macos.sh [universal|arm64|amd64]     (default: universal)

set -euo pipefail

ARCH="${1:-universal}"
case "$ARCH" in universal|arm64|amd64) ;; *) echo "Unknown architecture: $ARCH" >&2; exit 1 ;; esac

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
HELPER="$ROOT/voip-helper"
OUT="$ROOT/vendor/macos"
LIC="$OUT/licenses"

command -v go >/dev/null || { echo "Go is not installed. Get it from https://go.dev/dl/" >&2; exit 1; }
command -v clang >/dev/null || { echo "clang not found (install Xcode's command line tools)." >&2; exit 1; }
if [ "$ARCH" = universal ] && ! command -v lipo >/dev/null; then
  echo "lipo not found (install Xcode's command line tools), or pass arm64 or amd64." >&2
  exit 1
fi

# Verify src/tailcat.rs VERSION and voip-helper/go.mod TailCat version match.
app="$(sed -n 's/^pub const VERSION: &str = "\([^"]*\)";/\1/p' "$ROOT/src/tailcat.rs" | head -n1)"
library="$(sed -n 's/^[[:space:]]*\(require[[:space:]]\{1,\}\)\{0,1\}github\.com\/tailscale\/tailcat[[:space:]]\{1,\}v\([^[:space:]]*\).*/\2/p' "$HELPER/go.mod" | head -n1)"
if [ -z "$library" ] || [ "$app" != "$library" ]; then
  echo "TailCat versions differ: src/tailcat.rs has '$app', voip-helper/go.mod has '$library'. Update them together." >&2
  exit 1
fi
VERSION="$library"

(cd "$HELPER" && go mod download)
src="$(cd "$HELPER" && go list -m -f '{{.Dir}}' github.com/tailscale/tailcat)"
[ -d "$src" ] || { echo "Couldn't get TailCat $VERSION's source." >&2; exit 1; }
TAGS="$(tr -d '\n' < "$src/build-tags.txt")"

work="$(mktemp -d)"
trap 'chmod -R u+w "$work" 2>/dev/null; rm -rf "$work"' EXIT

rm -rf "$OUT"
mkdir -p "$OUT" "$LIC"

# build_arch <goarch> <clang_arch> <out_dylib>
build_arch() {
  (
    cd "$HELPER" &&
      CGO_ENABLED=1 GOOS=darwin GOARCH="$1" \
      CC="clang -arch $2" \
      CGO_CFLAGS="-mmacosx-version-min=11.0" \
      CGO_LDFLAGS="-mmacosx-version-min=11.0" \
      go build -buildmode=c-shared -trimpath -tags "$TAGS" \
        -ldflags "-extldflags '-Wl,-install_name,@loader_path/libportside_net.dylib'" \
        -o "$3" .
  )
  rm -f "${3%.dylib}.h"
}

if [ "$ARCH" = universal ]; then
  build_arch arm64 arm64 "$work/libportside_net-arm64.dylib"
  build_arch amd64 x86_64 "$work/libportside_net-amd64.dylib"
  lipo -create -output "$OUT/libportside_net.dylib" \
    "$work/libportside_net-arm64.dylib" \
    "$work/libportside_net-amd64.dylib"
elif [ "$ARCH" = arm64 ]; then
  build_arch arm64 arm64 "$OUT/libportside_net.dylib"
else
  build_arch amd64 x86_64 "$OUT/libportside_net.dylib"
fi

chmod 755 "$OUT/libportside_net.dylib"
if command -v codesign >/dev/null 2>&1; then
  codesign --force --sign - "$OUT/libportside_net.dylib"
fi

# Collect licenses for everything compiled into libportside_net.dylib + Go stdlib.
to="$LIC/portside-net"
mkdir -p "$to"
mods="$(cd "$HELPER" && CGO_ENABLED=1 GOOS=darwin go list -tags "$TAGS" -deps -f '{{with .Module}}{{if not .Main}}{{.Path}}|{{.Version}}|{{.Dir}}{{end}}{{end}}' .)"
mods="$(printf '%s\ngo|%s|%s\n' "$mods" "$(go env GOVERSION)" "$(go env GOROOT)" | sed '/^$/d' | sort -u)"
while IFS='|' read -r path ver dir; do
  dest="$to/$(printf '%s' "$path" | tr '/\\:' '___')"
  found=0
  mkdir -p "$dest"
  for f in "$dir"/*; do
    case "$(basename "$f")" in
      LICENSE|LICENSE.txt|LICENSE.md|LICENCE|LICENCE.txt|LICENCE.md|COPYING|COPYING.txt|COPYING.md|NOTICE|NOTICE.txt|NOTICE.md|PATENTS|PATENTS.txt|PATENTS.md)
        cp "$f" "$dest/"; found=1 ;;
    esac
  done
  [ "$found" = 1 ] || { echo "No license file found for $path $ver in $dir" >&2; exit 1; }
  printf '%s %s\n' "$path" "${ver:-v$VERSION}" > "$dest/VERSION.txt"
done <<< "$mods"

printf '%s\n' "$VERSION" > "$OUT/tailcat.version"
echo "Built portside_net (TailCat $VERSION) for macOS ($ARCH) -> vendor/macos/libportside_net.dylib"
