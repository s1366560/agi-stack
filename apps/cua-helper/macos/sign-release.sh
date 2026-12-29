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
created=false
restore=(security list-keychains -d user -s)
search=(security list-keychains -d user -s "$chain")
cleanup() {
  local result=$?
  if "$created"; then
    "${restore[@]}" || result=1
    security delete-keychain "$chain" || result=1
  fi
  rm -rf "$work" || result=1
  exit "$result"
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
echo 'Preparing isolated helper signing keychain'
# codesign --keychain limits identity lookup. Certificate chain building
# still uses the user search list, including the runner's original keychains.
security list-keychains -d user > "$work/original"
while read -r item; do
  [[ -n "$item" ]] || continue
  item=${item#\"}
  item=${item%\"}
  # Decode security's escaped quotes and backslashes without shell evaluation.
  IFS= read -r entry < <(printf '%s\n' "$item" | sed 's/\\\(.\)/\1/g')
  restore+=("$entry")
  search+=("$entry")
done < "$work/original"
security create-keychain -p "$pass" "$chain"
created=true
security unlock-keychain -p "$pass" "$chain"
security set-keychain-settings -lut 21600 "$chain"
"${search[@]}"
echo 'Importing the Developer ID identity'
security import "$work/cert.p12" -k "$chain" -P "$APPLE_CERT_PASSWORD" -f pkcs12 -T /usr/bin/codesign >/dev/null
unset APPLE_CERT_PASSWORD
echo 'Authorizing codesign for the imported signing key'
security set-key-partition-list -S apple-tool:,apple: -s -k "$pass" "$chain" >/dev/null
identity=$(security find-identity -v -p codesigning "$chain" | awk '/Developer ID Application:/ {print $2}')
[[ "$identity" =~ ^[0-9A-Fa-f]{40}$ ]] || { echo "Expected one Developer ID Application identity" >&2; exit 1; }
echo 'Signing and verifying the Computer Use helper'
codesign --force --sign "$identity" --keychain "$chain" --options runtime --timestamp \
  --identifier com.agistack.cua.helper "$bin"
codesign --verify --strict -R='anchor apple generic and identifier "com.agistack.cua.helper"' "$bin"
# Standalone Mach-O executables support online notarization, not stapling.
ditto -c -k --keepParent "$bin" "$work/helper.zip"
echo 'Submitting the signed helper to Apple for notarization'
xcrun notarytool submit "$work/helper.zip" --wait --timeout 15m \
  --key "$work/key.p8" --key-id "$APPLE_API_KEY_ID" --issuer "$APPLE_API_ISSUER" \
  --output-format json > "$work/result.json"
test "$(plutil -extract status raw "$work/result.json")" = Accepted || {
  echo "Computer Use helper did not pass Apple notarization" >&2
  exit 1
}
