#!/usr/bin/env bash
# Shared by Desktop Release and the independent delivery matrix.
workspace=$PWD
set -euo pipefail
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
RUSTUP_DIR="${RUSTUP_HOME:-$HOME/.rustup}"
mkdir -p "$CARGO_DIR/registry" "$CARGO_DIR/git" target
docker run --rm \
  -v "$workspace:$workspace" \
  -v "$CARGO_DIR/registry:/opt/cargo/registry" \
  -v "$CARGO_DIR/git:/opt/cargo/git" \
  -v "$CARGO_DIR/bin:/opt/cargo-bin:ro" \
  -v "$RUSTUP_DIR:/opt/rustup:ro" \
  -w "$workspace" \
  -e CARGO_HOME=/opt/cargo \
  -e RUSTUP_HOME=/opt/rustup \
  -e RUSTUP_TOOLCHAIN=1.100.1 \
  -e WORKSPACE="$workspace" \
  -e TARGET="$TARGET" \
  -e AGISTACK_RELEASE_VERSION="$AGISTACK_RELEASE_VERSION" \
  -e CARGO_PROFILE_RELEASE_LTO=false \
  -e CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 \
  -e HOST_UID="$(id -u)" \
  -e HOST_GID="$(id -g)" \
  -e CARGO_TERM_COLOR=always \
  ubuntu:22.04 \
  bash -euo pipefail -c '
    trap "chown -R \"$HOST_UID:$HOST_GID\" \"$WORKSPACE/target\" /opt/cargo/registry /opt/cargo/git 2>/dev/null || true" EXIT
    export DEBIAN_FRONTEND=noninteractive
    export PATH="/opt/cargo-bin:$PATH"
    apt-get update
    apt-get install -y --no-install-recommends build-essential pkg-config libssl-dev ca-certificates
    rustc --version
    cargo build --locked --release -p agistack-host -p agistack-plugin-host --target "$TARGET"
  '
node scripts/desktop-stage-resources.mjs check-glibc \
  --binary "target/$TARGET/release/agistack-host" \
  --max 2.35
node scripts/desktop-stage-resources.mjs check-glibc \
  --binary "target/$TARGET/release/agistack-plugin-host" \
  --max 2.35
