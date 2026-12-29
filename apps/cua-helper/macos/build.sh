#!/usr/bin/env bash
# Only the CI publisher replaces this ad hoc signature with a Developer ID.
set -euo pipefail
out=${1:?Expected output file}
arch=${2:-$(uname -m)}
case "$arch" in
  arm64|x86_64) ;;
  *) echo "Unsupported Mac architecture" >&2; exit 1 ;;
esac
src=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$(dirname "$out")"
xcrun swiftc -target "$arch-apple-macos14.0" -O -warnings-as-errors "$src"/*.swift -o "$out"
codesign --force --sign - --identifier com.agistack.cua.helper --options runtime "$out"
codesign --verify --strict "$out"
