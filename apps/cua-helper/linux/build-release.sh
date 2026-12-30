#!/usr/bin/env bash
# Build on the same libc floor as Desktop, using the runner's pinned toolchain.
set -euo pipefail
target=${1:?Expected Rust target}
case "$target" in
  x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu) ;;
  *) echo "Unsupported Linux helper target" >&2; exit 1 ;;
esac
cargo_dir=${CARGO_HOME:-"$HOME/.cargo"}
rustup_dir=${RUSTUP_HOME:-"$HOME/.rustup"}
output="$PWD/target/cua-release"
mkdir -p "$cargo_dir/registry" "$cargo_dir/git" "$output"
docker run --rm \
  -v "$PWD:/workspace:ro" -w /workspace \
  -v "$output:/out" \
  -v "$cargo_dir/registry:/opt/cargo/registry" \
  -v "$cargo_dir/git:/opt/cargo/git" \
  -v "$cargo_dir/bin:/opt/cargo-bin:ro" \
  -v "$rustup_dir:/opt/rustup:ro" \
  -e CARGO_HOME=/opt/cargo -e CARGO_TARGET_DIR=/out \
  -e RUSTUP_HOME=/opt/rustup -e RUSTUP_TOOLCHAIN=1.100.1 \
  -e TARGET="$target" -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  ubuntu:22.04 bash -euo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive PATH="/opt/cargo-bin:$PATH"
    apt-get update
    apt-get install -y --no-install-recommends build-essential ca-certificates util-linux
    export HOME=/home/builder
    mkdir -p "$HOME"
    chown "$HOST_UID:$HOST_GID" "$HOME" /opt/cargo
    runner=(setpriv --reuid="$HOST_UID" --regid="$HOST_GID" --clear-groups)
    args=(--locked --release --bins --target "$TARGET" -p agistack-cua-helper)
    "${runner[@]}" cargo clippy "${args[@]}" -- -D warnings
    "${runner[@]}" cargo build "${args[@]}"
  '
node scripts/desktop-stage-resources.mjs check-glibc \
  --binary "$output/$target/release/agistack-cua-helper-linux" --max 2.35
