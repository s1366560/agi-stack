#!/usr/bin/env bash
# One job-local binary set, two independent publishers and three host processes.
set -euo pipefail
umask 077
: "${TEST_DATABASE_URL:?supply a dedicated disposable PostgreSQL database}"
case "${AGISTACK_DELIVERY_BUILD:-standalone}" in
  standalone|migration) profile=debug ;;
  release) profile=release ;;
  *) echo "Unknown delivery build" >&2; exit 1 ;;
esac
build_dir=$(cd "${CARGO_TARGET_DIR:-target}/$profile" && pwd)
export AGISTACK_PLUGIN_WASM_TARGET_DIR="${AGISTACK_PLUGIN_WASM_TARGET_DIR:-$PWD/target/plugin-wasm}"
export AGISTACK_E2E_PACK_TIMEOUT_MS="${AGISTACK_E2E_PACK_TIMEOUT_MS:-1200000}"
export AGISTACK_E2E_HOST_TIMEOUT_MS="${AGISTACK_E2E_HOST_TIMEOUT_MS:-180000}"
export AGISTACK_E2E_TIMEOUT_MS="${AGISTACK_E2E_TIMEOUT_MS:-180000}"
unset AGISTACK_E2E_UNSIGNED_CACHE
stage=$(mktemp -d)
container=''
cleanup() {
  if [[ -n "$container" ]]; then docker stop --time 5 "$container" >/dev/null; fi
  rm -rf -- "$stage"
}
trap cleanup EXIT
export AGISTACK_E2E_DELIVERY_INPUTS="$stage/unsigned"
export AGISTACK_E2E_PUBLISHER_BIN="$build_dir/agistack-plugin"
for binary in "$AGISTACK_E2E_PUBLISHER_BIN" "$build_dir/agistack-plugin-host"; do
  if [[ ! -x "$binary" ]]; then
    echo "Missing executable in publisher toolchain $binary" >&2
    exit 1
  fi
done
node tests/e2e/lib/prepare_delivery.mjs

# Keep the publisher and native package inputs out of executable lookup.
# Desktop ships only the host pair. The Cloud image adds the execution daemon.
mkdir "$stage/consumer"
unset AGISTACK_CUA_HELPER_BIN AGISTACK_BROWSER_MCP_BIN AGISTACK_CUA_MCP_BIN AGISTACK_EXECD_BIN
unset AGISTACK_DELIVERY_IMAGE
if [[ "$profile" == release ]]; then
  dist="$PWD/target/delivery-release"
  if [[ -z "${AGISTACK_HISTORY_WRITER:-}" ]]; then
    bash scripts/build-delivery-history.sh "$stage/history"
    export AGISTACK_HISTORY_WRITER="$stage/history/agistack-host"
  fi
  root=$(cat "$dist/desktop-root")
  export AGISTACK_HOST_BIN="$root/resources/agistack-host"
  export AGISTACK_WEB_DIST="$root/resources/web-dist"
  test -f "$AGISTACK_WEB_DIST/plugin-frame.html"
  migration_host="$(dirname "$AGISTACK_HISTORY_WRITER")/migration/agistack-host"
  test -x "$migration_host"
  AGISTACK_MIGRATION_HOST="$migration_host" AGISTACK_E2E_UNSIGNED_CACHE="$stage/unsigned/base" \
    node --test tests/e2e/plugin_stream_upgrade.mjs
  AGISTACK_E2E_UNSIGNED_CACHE="$stage/unsigned/base" AGISTACK_PACKAGED_DESKTOP="$root/agi-stack" \
    xvfb-run -a node --test tests/e2e/desktop_mcp_first_run.mjs
else
  cp "$build_dir"/{agistack-host,agistack-plugin-host} "$stage/consumer/"
  export AGISTACK_HOST_BIN="$stage/consumer/agistack-host"
fi
AGISTACK_E2E_UNSIGNED_CACHE="$stage/unsigned/base" node --test tests/e2e/plugin_bound_views_ui.mjs
node --test tests/e2e/lib/delivery_cycle.mjs
if [[ "$profile" == release ]]; then
  AGISTACK_PACKAGED_DESKTOP="$root/agi-stack" xvfb-run -a node --test tests/e2e/plugin_delivery_roundtrip.mjs
else
  node --test tests/e2e/plugin_delivery_roundtrip.mjs
fi

if [[ "$profile" == release ]]; then
  export AGISTACK_DELIVERY_IMAGE
  AGISTACK_DELIVERY_IMAGE=$(cat "$dist/cloud-image")
  # Keep a copy only for host digest checks. Every request goes to the image.
  cid=$(docker create "$AGISTACK_DELIVERY_IMAGE")
  docker cp "$cid:/usr/local/bin/agistack-host" "$stage/consumer/agistack-host"
  docker rm "$cid" >/dev/null
  export AGISTACK_HOST_BIN="$stage/consumer/agistack-host"
  DATABASE_URL="$TEST_DATABASE_URL" docker run --rm --network host -e DATABASE_URL "$AGISTACK_DELIVERY_IMAGE" migrate
  if [[ "${GITHUB_ACTIONS:-}" == true ]]; then
    : "${TEST_HISTORY_DATABASE_URL:?}" "${TEST_RETIREMENT_DATABASE_URL:?}"
  fi
  if [[ -n "${TEST_HISTORY_DATABASE_URL:-}" ]]; then
    test "$TEST_HISTORY_DATABASE_URL" != "$TEST_DATABASE_URL"
    if [[ -n "${TEST_RETIREMENT_DATABASE_URL:-}" ]]; then
      test "$TEST_RETIREMENT_DATABASE_URL" != "$TEST_DATABASE_URL"
      # Seed 0020 and 0021 independently. The new image runs all subsequent
      # migrations twice before either historical writer touches these databases.
      cargo test --locked -p agistack-storage-pg --test delivery_migration -- --ignored --nocapture
    else
      DATABASE_URL="$TEST_HISTORY_DATABASE_URL" docker run --rm --network host -e DATABASE_URL "$AGISTACK_DELIVERY_IMAGE" migrate
    fi
  fi
else
  cp "$build_dir/agistack-execd" "$stage/consumer/"
  DATABASE_URL="$TEST_DATABASE_URL" "$AGISTACK_HOST_BIN" migrate
fi
AGISTACK_MINIO_FIXTURE_ACCESS=$(openssl rand -hex 10)
AGISTACK_MINIO_FIXTURE_SECRET=$(openssl rand -hex 24)
export AGISTACK_MINIO_FIXTURE_ACCESS AGISTACK_MINIO_FIXTURE_SECRET
container=$(MINIO_ROOT_USER="$AGISTACK_MINIO_FIXTURE_ACCESS" MINIO_ROOT_PASSWORD="$AGISTACK_MINIO_FIXTURE_SECRET" \
  docker run --rm -d --tmpfs /data:rw,size=512m -e MINIO_ROOT_USER -e MINIO_ROOT_PASSWORD \
  -e MINIO_BROWSER=off -p 127.0.0.1::9000 pgsty/minio:latest server /data)
AGISTACK_MINIO_FIXTURE_ENDPOINT="http://$(docker port "$container" 9000/tcp | head -1)"
export AGISTACK_MINIO_FIXTURE_ENDPOINT
curl --silent --fail --retry 15 --retry-all-errors --retry-delay 1 "$AGISTACK_MINIO_FIXTURE_ENDPOINT/minio/health/ready"
node --test tests/e2e/plugin_cloud_delivery.mjs
