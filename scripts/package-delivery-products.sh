#!/usr/bin/env bash
# Exercise the actual Linux distributions. No GitHub Release or registry push.
set -euo pipefail
export TARGET=x86_64-unknown-linux-gnu
export AGISTACK_RELEASE_VERSION
AGISTACK_RELEASE_VERSION=$(node -p "require('./apps/desktop/package.json').version")
dist="$PWD/target/delivery-release"
mkdir -p "$dist"
repo=s1366560/agi-stack-releases

bash scripts/desktop-linux-host.sh
pnpm --filter @agistack/web build
pnpm --filter @agistack/desktop build
node scripts/desktop-stage-resources.mjs stage --desktop-dir apps/desktop \
  --host-bin "target/$TARGET/release/agistack-host" \
  --plugin-host-bin "target/$TARGET/release/agistack-plugin-host" \
  --web-dist apps/web/dist --platform linux --arch x64 --os-signed false --release-repo "$repo"
pnpm --filter @agistack/desktop exec electron-builder --linux --x64 \
  --config staged/builder-override.json --publish never
app="$PWD/apps/desktop/release/AGI-Stack-$AGISTACK_RELEASE_VERSION-linux-x64.AppImage"
sha256sum "$app"
# Extract a fresh filesystem, not electron-builder's prepackaged staging tree.
desktop=$(mktemp -d "$dist/appimage-XXXXXXXX")
(cd "$desktop" && "$app" --appimage-extract >/dev/null)
root="$desktop/squashfs-root"
test -x "$root/agi-stack"
test -x "$root/resources/agistack-host"
test -x "$root/resources/agistack-plugin-host"
node scripts/desktop-stage-resources.mjs verify-packaged --resources-dir "$root/resources" \
  --platform linux --release-repo "$repo" --channel latest --os-signed false
printf '%s\n' "$root" > "$dist/desktop-root"

# Keep the release entrypoint, system libraries, web bundle and execution
# daemon together. The matrix launches every replica by immutable image ID.
if [[ -n "${AGISTACK_IMAGE_INPUT:-}" ]]; then
  docker load -i "$AGISTACK_IMAGE_INPUT/cloud.tar"
  cp "$AGISTACK_IMAGE_INPUT/cloud-image" "$dist/cloud-image"
  expected=$(cat "$dist/cloud-image")
  [[ "$expected" =~ ^sha256:[a-f0-9]{64}$ ]]
  test "$(docker image inspect --format '{{.Id}}' "$expected")" = "$expected"
else
  docker build --target runtime --iidfile "$dist/cloud-image" .
fi
image=$(cat "$dist/cloud-image")
docker run --rm "$image" export-contracts --require-plugin-host > "$dist/cloud-contracts.json"
echo "Cloud distribution $image"
