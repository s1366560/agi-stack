#!/usr/bin/env bash
# A temporary keychain on a dedicated macOS publisher. The private key and
# notary credentials are never provided to the compiler or to the artifact job.
set -euo pipefail
umask 077
bin=${1:?Expected built executable}
: "${APPLE_CERT_B64:?Missing Developer ID certificate}"
: "${APPLE_CERT_PASSWORD:?Missing Developer ID certificate password}"
: "${APPLE_API_KEY_ID:?Missing App Store Connect key ID}"
: "${APPLE_API_ISSUER:?Missing App Store Connect issuer}"
work=$(mktemp -d "${RUNNER_TEMP:?}/cua-sign.XXXXXXXX")
chain="$work/temporary.keychain-db"
cleanup() {
  security delete-keychain "$chain" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT
pass=$(openssl rand -hex 32)
printf '%s' "$APPLE_CERT_B64" | base64 -D > "$work/cert.p12"
if [[ -n "${APPLE_API_KEY_B64:-}" ]]; then
  printf '%s' "$APPLE_API_KEY_B64" | base64 -D > "$work/key.p8"
else
  printf '%s' "${APPLE_API_KEY:?Missing App Store Connect key}" > "$work/key.p8"
fi
unset APPLE_CERT_B64 APPLE_API_KEY_B64 APPLE_API_KEY
security create-keychain -p "$pass" "$chain"
security unlock-keychain -p "$pass" "$chain"
security import "$work/cert.p12" -k "$chain" -P "$APPLE_CERT_PASSWORD" -T /usr/bin/codesign >/dev/null
unset APPLE_CERT_PASSWORD
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$pass" "$chain" >/dev/null
identity=$(security find-identity -v -p codesigning "$chain" | awk '/Developer ID Application:/ {print $2}')
[[ "$identity" =~ ^[0-9A-Fa-f]{40}$ ]] || { echo "Expected one Developer ID Application identity" >&2; exit 1; }
codesign --force --keychain "$chain" --sign "$identity" --options runtime --timestamp \
  --identifier com.agistack.cua.helper "$bin"
codesign --verify --strict -R='anchor apple generic and identifier "com.agistack.cua.helper"' "$bin"
# Standalone Mach-O executables support online notarization, not stapling.
ditto -c -k --keepParent "$bin" "$work/helper.zip"
xcrun notarytool submit "$work/helper.zip" --wait --timeout 15m \
  --key "$work/key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER" \
  --output-format json > "$work/result.json"
test "$(plutil -extract status raw "$work/result.json")" = Accepted || {
  echo "Computer Use helper did not pass Apple notarization" >&2
  exit 1
}
