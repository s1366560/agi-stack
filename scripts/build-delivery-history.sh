#!/usr/bin/env bash
# Compile the historical application and guest sources together. No keys or
# signed archives leave the job that consumes this directory.
set -euo pipefail
revision=c6711c96fd997705ec37f6cca3f00cba03ed32d4
out=${1:?supply an empty output directory}
mkdir -p "$out"
out=$(cd "$out" && pwd)
if [[ -n "${2:-}" ]]; then
  tree=$2
  test "$(git -C "$tree" rev-parse HEAD)" = "$revision"
else
  tree=$(mktemp -d)
  trap 'rm -rf -- "$tree"' EXIT
  git archive "$revision" | tar -xf - -C "$tree"
fi
(
  cd "$tree"
  export CARGO_PROFILE_DEV_DEBUG=0 ELECTRON_SKIP_BINARY_DOWNLOAD=1
  export AGISTACK_SDK_ROOT="$PWD" CARGO_TARGET_DIR="$PWD/target"
  export AGISTACK_PLUGIN_WASM_TARGET_DIR="$PWD/target/plugin-wasm"
  pnpm install --frozen-lockfile
  cargo build --locked -p agistack-host -p agistack-plugin-host -p agistack-execd -p agistack-plugin-cli
  cp target/debug/{agistack-host,agistack-plugin-host,agistack-execd,agistack-plugin} "$out/"
  for id in agent-runtime workflows orchestration; do
    target/debug/agistack-plugin pack "plugins/agistack.$id" --locked --out-dir "$out"
  done
)

# Preserve the old writer before compiling the current temporary adapters.
# The migration test boots this pair and then opens its data in the AppImage.
mkdir -p "$out/migration"
# Both worktrees use the same crate names and versions. Never reuse the
# historical compiler fingerprints for the current runtime and contracts.
CARGO_PROFILE_DEV_DEBUG=0 CARGO_TARGET_DIR="$tree/target-migration" \
  cargo build --locked -p agistack-host -p agistack-plugin-host \
    --features agistack-host/legacy-services,agistack-host/legacy-bot-agent-bridge
cp "$tree"/target-migration/debug/{agistack-host,agistack-plugin-host} "$out/migration/"
