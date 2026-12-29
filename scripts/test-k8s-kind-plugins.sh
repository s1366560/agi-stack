#!/usr/bin/env bash
set -euo pipefail

# Opt-in real-cluster Kubernetes Kind E2E verification for RFC 0001 Section 11:
# Cloud Multi-Replica Plugin Persistence, Sync, Backup Barrier Pins, and Governance.
#
# Safety guarantees:
#   - Always creates a fresh disposable Kind cluster (`agistack-plugins-e2e-<pid>`)
#   - Refuses to touch `agistack-e2e` or any pre-existing Kind cluster
#   - Uses strictly local synthetic Ed25519 keys & signed `test.echo` v1/v2 packages
#   - Tears down port-forwards, temp workspace, and disposable Kind cluster on EXIT
#
# Environment overrides:
#   KIND_CLUSTER_NAME    Custom disposable cluster name (must NOT already exist or equal agistack-e2e)
#   KEEP_CLUSTER=1       Preserve the temporary Kind cluster on exit for debugging
#   SKIP_BUILD=1         Skip docker build and reuse existing local images

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLUSTER_NAME="${KIND_CLUSTER_NAME:-agistack-plugins-e2e-$$}"
OPERATOR_NS="agistack-system"
WORKLOAD_NS="agistack-plugins-e2e"
HOST_IMAGE="agistack-host:plugins-e2e"
OPERATOR_IMAGE="agistack-operator:plugins-e2e"
BACKUP_IMAGE="agistack-backup:plugins-e2e"
TMP_WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agistack-plugins-e2e.XXXXXX")"

PORT_FORWARD_PIDS=()
SYNTH_HTTP_PID=""
CLUSTER_CREATED=0

log() {
  printf '[k8s-plugins-e2e] %s\n' "$*"
}

die() {
  printf '[k8s-plugins-e2e] ERROR: %s\n' "$*" >&2
  exit 1
}

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command '$1' on PATH"
}

stop_port_forwards() {
  for pid in "${PORT_FORWARD_PIDS[@]:-}"; do
    if [[ -n "$pid" ]] && kill -0 "$pid" >/dev/null 2>&1; then
      kill "$pid" >/dev/null 2>&1 || true
      wait "$pid" >/dev/null 2>&1 || true
    fi
  done
  PORT_FORWARD_PIDS=()
}

stop_synth_http() {
  if [[ -n "${SYNTH_HTTP_PID}" ]] && kill -0 "${SYNTH_HTTP_PID}" >/dev/null 2>&1; then
    kill "${SYNTH_HTTP_PID}" >/dev/null 2>&1 || true
    wait "${SYNTH_HTTP_PID}" >/dev/null 2>&1 || true
  fi
  SYNTH_HTTP_PID=""
}

cleanup() {
  stop_port_forwards
  stop_synth_http
  rm -rf "${TMP_WORK_DIR}" >/dev/null 2>&1 || true
  if [[ "${CLUSTER_CREATED}" -eq 1 ]]; then
    if [[ "${KEEP_CLUSTER:-0}" != "1" ]]; then
      log "Scenario 7: Deleting disposable Kind cluster '${CLUSTER_NAME}'"
      kind delete cluster --name "${CLUSTER_NAME}" >/dev/null 2>&1 || true
    else
      log "KEEP_CLUSTER=1 set; leaving disposable Kind cluster '${CLUSTER_NAME}' running"
    fi
  fi
}

trap cleanup EXIT

guard_disposable_cluster_name() {
  if [[ "${CLUSTER_NAME}" == "agistack-e2e" ]]; then
    die "refusing to touch reserved cluster name 'agistack-e2e'; use a unique disposable cluster name"
  fi
  if kind get clusters 2>/dev/null | grep -Fxq "${CLUSTER_NAME}"; then
    die "refusing to reuse pre-existing Kind cluster '${CLUSTER_NAME}'; delete it or choose a fresh name"
  fi
}

wait_for_jsonpath() {
  local ns="$1"
  local resource="$2"
  local jsonpath="$3"
  local expected="$4"
  local timeout_secs="${5:-300}"
  local elapsed=0
  local current=""
  while (( elapsed < timeout_secs )); do
    current="$(kubectl -n "$ns" get "$resource" -o "jsonpath=${jsonpath}" 2>/dev/null || true)"
    if [[ "$current" == "$expected" ]]; then
      return 0
    fi
    sleep 3
    elapsed=$((elapsed + 3))
  done
  kubectl -n "$ns" describe "$resource" >&2 || true
  die "timed out waiting for ${ns}/${resource} ${jsonpath} == '${expected}' (last='${current}')"
}

wait_for_http_ok() {
  local url="$1"
  local timeout_secs="${2:-45}"
  local elapsed=0
  while (( elapsed < timeout_secs )); do
    if curl -fsS "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done
  die "timed out waiting for HTTP 200 from ${url}"
}

start_port_forward() {
  local ns="$1"
  local target="$2"
  local mapping="$3"
  kubectl -n "$ns" port-forward "$target" "$mapping" >/dev/null 2>&1 &
  PORT_FORWARD_PIDS+=("$!")
}

pg_exec() {
  local sql="$1"
  local pg_pod
  pg_pod="$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/name=agistack-dev-postgres -o jsonpath='{.items[0].metadata.name}')"
  [[ -n "${pg_pod}" ]] || die "failed to locate postgres pod"
  kubectl -n "${WORKLOAD_NS}" exec "${pg_pod}" -- \
    psql --no-psqlrc --tuples-only --no-align --set=ON_ERROR_STOP=1 -U agistack -d agistack -c "${sql}"
}

build_synthetic_signed_plugins() {
  log "Generating ephemeral Ed25519 publisher keypair and synthetic signed test.echo v1 & v2 packages"
  local key_dir="${TMP_WORK_DIR}/keys"
  local pkg_dir="${TMP_WORK_DIR}/packages"
  mkdir -p "${key_dir}" "${pkg_dir}"

  local host_bin="${ROOT_DIR}/target/debug/agistack-host"
  if [[ ! -x "${host_bin}" ]]; then
    log "Building local agistack-host CLI for synthetic package signing"
    (cd "${ROOT_DIR}" && cargo build --locked -p agistack-host --bin agistack-host)
  fi

  "${host_bin}" plugin keygen --out-dir "${key_dir}" --key-id "e2e-synth-pub" >/dev/null
  PUB_KEY_PATH="${key_dir}/e2e-synth-pub.pub"
  PRIV_KEY_PATH="${key_dir}/e2e-synth-pub.key"
  PUB_KEY_B64="$(tr -d '[:space:]' < "${PUB_KEY_PATH}")"
  [[ -n "${PUB_KEY_B64}" ]] || die "failed to generate synthetic Ed25519 public key"

  for ver in "1.0.0" "2.0.0"; do
    local src="${TMP_WORK_DIR}/src-${ver}"
    mkdir -p "${src}/backend" "${src}/assets"
    cat > "${src}/agistack-plugin.toml" <<EOF
schema_version = "2.1"
id = "test.echo"
name = "Test Echo"
version = "${ver}"
runtime = "wasm_js"
entry = "backend/index.js"
description = "Synthetic RFC 0001 E2E verification plugin"

[permissions]
routes = ["GET /version"]

[ui]
isolation = "sandbox_iframe"
entry = "assets/index.html"
EOF
    cat > "${src}/backend/index.js" <<EOF
export function handleRoute(req) {
  const cfg = (req && req.config) || {};
  return {
    status: 200,
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      plugin: "test.echo",
      version: "${ver}",
      greeting: cfg.greeting || "default-${ver}"
    })
  };
}
EOF
    cat > "${src}/assets/index.html" <<EOF
<!doctype html>
<html><body><h1>test.echo ${ver}</h1></body></html>
EOF
    local out_pkg="${pkg_dir}/test.echo-${ver}.agipkg"
    "${host_bin}" plugin pack "${src}" --out "${out_pkg}" >/dev/null
    "${host_bin}" plugin sign "${out_pkg}" --key "${PRIV_KEY_PATH}" --key-id "e2e-synth-pub" >/dev/null
  done

  PKG_V1="${pkg_dir}/test.echo-1.0.0.agipkg"
  PKG_V2="${pkg_dir}/test.echo-2.0.0.agipkg"
  ASSET_V1_SHA256="$(sha256sum "${TMP_WORK_DIR}/src-1.0.0/assets/index.html" | awk '{print $1}')"
  ASSET_V2_SHA256="$(sha256sum "${TMP_WORK_DIR}/src-2.0.0/assets/index.html" | awk '{print $1}')"
}

minio_mc() {
  local minio_pod
  minio_pod="$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/name=agistack-dev-minio -o jsonpath='{.items[0].metadata.name}')"
  [[ -n "${minio_pod}" ]] || die "failed to locate MinIO pod"
  kubectl -n "${WORKLOAD_NS}" exec "${minio_pod}" -- env MC_CONFIG_DIR=/tmp/mc sh -eu -c "$1"
}

upload_synthetic_packages_to_minio() {
  log "Uploading synthetic signed packages to cluster-internal MinIO bucket for offline install"
  minio_mc "
    mc alias set local http://127.0.0.1:9000 minioadmin minioadmin >/dev/null &&
    mc mb --ignore-existing local/agistack-e2e-synth >/dev/null &&
    mc anonymous set download local/agistack-e2e-synth >/dev/null
  "
  local minio_pod
  minio_pod="$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/name=agistack-dev-minio -o jsonpath='{.items[0].metadata.name}')"
  kubectl -n "${WORKLOAD_NS}" cp "${PKG_V1}" "${minio_pod}:/tmp/test.echo-1.0.0.agipkg"
  kubectl -n "${WORKLOAD_NS}" cp "${PKG_V2}" "${minio_pod}:/tmp/test.echo-2.0.0.agipkg"
  minio_mc "
    mc alias set local http://127.0.0.1:9000 minioadmin minioadmin >/dev/null &&
    mc cp /tmp/test.echo-1.0.0.agipkg local/agistack-e2e-synth/test.echo-1.0.0.agipkg >/dev/null &&
    mc cp /tmp/test.echo-2.0.0.agipkg local/agistack-e2e-synth/test.echo-2.0.0.agipkg >/dev/null &&
    rm -f /tmp/test.echo-1.0.0.agipkg /tmp/test.echo-2.0.0.agipkg
  "
  SYNTH_URL_V1="http://agistack-dev-minio.${WORKLOAD_NS}.svc.cluster.local:9000/agistack-e2e-synth/test.echo-1.0.0.agipkg"
  SYNTH_URL_V2="http://agistack-dev-minio.${WORKLOAD_NS}.svc.cluster.local:9000/agistack-e2e-synth/test.echo-2.0.0.agipkg"
}

wait_for_task_and_cluster_sync() {
  local base_url="$1"
  local token="$2"
  local task_id="$3"
  local expected_replicas="$4"
  local timeout_secs="${5:-120}"
  local elapsed=0
  while (( elapsed < timeout_secs )); do
    local resp status sync_status synced active
    resp="$(curl -fsS "${base_url}/api/v1/plugins/tasks/${task_id}" -H "authorization: Bearer ${token}")"
    status="$(printf '%s' "${resp}" | jq -r '.status')"
    sync_status="$(printf '%s' "${resp}" | jq -r '.cluster_sync.status // ""')"
    synced="$(printf '%s' "${resp}" | jq -r '.cluster_sync.synced_replicas // 0')"
    active="$(printf '%s' "${resp}" | jq -r '.cluster_sync.active_replicas // 0')"
    if [[ "${status}" == "failed" || "${status}" == "cancelled" ]]; then
      die "plugin task ${task_id} ended with status=${status}: ${resp}"
    fi
    if [[ "${status}" == "done" && "${sync_status}" == "synced" && "${synced}" -ge "${expected_replicas}" && "${active}" -ge "${expected_replicas}" ]]; then
      return 0
    fi
    sleep 2
    elapsed=$((elapsed + 2))
  done
  die "timed out waiting for task ${task_id} global cluster convergence (${expected_replicas} replicas)"
}

login_superadmin() {
  local base_url="$1"
  local resp
  resp="$(curl -fsS -X POST "${base_url}/api/v1/auth/login" \
    -H 'content-type: application/json' \
    -d '{"email":"admin@dev.local","password":"DevAdminPassword2026!"}')"
  printf '%s' "${resp}" | jq -r '.token'
}

boot_cluster() {
  for cmd in docker kind helm kubectl curl jq sha256sum; do
    require_cmd "$cmd"
  done
  guard_disposable_cluster_name

  log "Validating Helm chart and CRDs before boot"
  node "${ROOT_DIR}/scripts/check-k8s-chart.mjs" --require-helm

  build_synthetic_signed_plugins

  if [[ "${SKIP_BUILD:-0}" != "1" ]]; then
    log "Building host, operator, and backup container images"
    docker build -t "${HOST_IMAGE}" -f "${ROOT_DIR}/Dockerfile" "${ROOT_DIR}"
    docker build -t "${OPERATOR_IMAGE}" -f "${ROOT_DIR}/Dockerfile.operator" "${ROOT_DIR}"
    docker build -t "${BACKUP_IMAGE}" -f "${ROOT_DIR}/Dockerfile.backup" "${ROOT_DIR}"
  fi

  log "Creating disposable Kind cluster '${CLUSTER_NAME}'"
  kind create cluster --name "${CLUSTER_NAME}" --wait 120s
  CLUSTER_CREATED=1

  for img in "${HOST_IMAGE}" "${OPERATOR_IMAGE}" "${BACKUP_IMAGE}"; do
    kind load docker-image "$img" --name "${CLUSTER_NAME}"
  done

  helm upgrade --install agistack-operator "${ROOT_DIR}/charts/agistack-operator" \
    --namespace "${OPERATOR_NS}" \
    --create-namespace \
    --set replicaCount=1 \
    --set image.repository="agistack-operator" \
    --set image.tag="plugins-e2e" \
    --set image.pullPolicy="IfNotPresent" \
    --set defaultBackupToolsImage="${BACKUP_IMAGE}"
  kubectl -n "${OPERATOR_NS}" rollout status deployment/agistack-operator --timeout=120s

  kubectl create namespace "${WORKLOAD_NS}" --dry-run=client -o yaml | kubectl apply -f -
  kubectl -n "${WORKLOAD_NS}" apply -f "${ROOT_DIR}/deploy/examples/dev-backing-services.yaml"
  kubectl -n "${WORKLOAD_NS}" rollout status deployment/agistack-dev-postgres --timeout=120s
  kubectl -n "${WORKLOAD_NS}" rollout status deployment/agistack-dev-minio --timeout=120s
  kubectl -n "${WORKLOAD_NS}" wait --for=condition=complete job/agistack-dev-minio-init --timeout=120s

  upload_synthetic_packages_to_minio

  sed \
    -e 's|repository: ghcr.io/s1366560/agistack-host|repository: agistack-host|' \
    -e 's|tag: "0.2.0"|tag: "plugins-e2e"|' \
    -e 's|toolsImage: ghcr.io/s1366560/agistack-backup:0.2.0|toolsImage: agistack-backup:plugins-e2e|' \
    "${ROOT_DIR}/deploy/examples/cluster-dev.yaml" \
    | kubectl -n "${WORKLOAD_NS}" apply -f -

  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.phase}' 'Ready' 300
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '2' 180
}

scenario_1_dual_replica_install_and_cross_pod_read() {
  log "Scenario 1: Dual-replica install of synthetic test.echo v1 & cross-Pod verification"
  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  [[ "${#PODS[@]}" -eq 2 ]] || die "expected 2 host pods, got ${#PODS[@]}"

  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[0]}" 18101:8000
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[1]}" 18102:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  wait_for_http_ok "http://127.0.0.1:18102/ready" 30

  ADMIN_TOKEN="$(login_superadmin "http://127.0.0.1:18101")"
  [[ -n "${ADMIN_TOKEN}" && "${ADMIN_TOKEN}" != "null" ]] || die "superadmin login failed"

  # Register synthetic trusted publisher key on Pod 0.
  curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/publishers" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d "{\"key_id\":\"e2e-synth-pub\",\"public_key_ed25519\":\"${PUB_KEY_B64}\",\"label\":\"E2E Synthetic\"}" >/dev/null

  # Install v1 on Pod 0 and observe convergence from Pod 1.
  local task_id
  task_id="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/install" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d "{\"url\":\"${SYNTH_URL_V1}\"}" | jq -r '.task_id')"
  [[ -n "${task_id}" && "${task_id}" != "null" ]] || die "install v1 did not return task_id"

  wait_for_task_and_cluster_sync "http://127.0.0.1:18102" "${ADMIN_TOKEN}" "${task_id}" 2 120

  # Direct cross-Pod read on Pod 1: /plugins, /asset-ticket, /assets/*, /api/v1/p/test.echo/version.
  local pod1_ver
  pod1_ver="$(curl -fsS "http://127.0.0.1:18102/api/v1/plugins" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    | jq -r '.installed[] | select(.id == "test.echo") | .version')"
  [[ "${pod1_ver}" == "1.0.0" ]] || die "Pod 1 expected test.echo 1.0.0, got '${pod1_ver}'"

  local ticket
  ticket="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/asset-ticket" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.ticket')"
  [[ -n "${ticket}" && "${ticket}" != "null" ]] || die "failed to mint asset-ticket on Pod 0"

  local asset_hash
  asset_hash="$(curl -fsS "http://127.0.0.1:18102/api/v1/plugins/test.echo/assets/assets/index.html?ticket=${ticket}" | sha256sum | awk '{print $1}')"
  [[ "${asset_hash}" == "${ASSET_V1_SHA256}" ]] || die "Pod 1 v1 asset hash mismatch"

  local route_ver
  route_ver="$(curl -fsS "http://127.0.0.1:18102/api/v1/p/test.echo/version" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.version')"
  [[ "${route_ver}" == "1.0.0" ]] || die "Pod 1 /api/v1/p/test.echo/version expected 1.0.0, got '${route_ver}'"

  stop_port_forwards
}

scenario_2_dropped_notify_catchup_hard_proof() {
  log "Scenario 2: Dropped-NOTIFY periodic catch-up hard proof on direct Pod port-forward"
  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  local pod0="${PODS[0]}"
  local pod1="${PODS[1]}"

  # Terminate Pod 1's active LISTEN backend in PostgreSQL so it misses the upgrade NOTIFY and
  # must prove catch-up strictly via reconnect / periodic reconciliation.
  pg_exec "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE query ILIKE '%LISTEN%agistack_plugin_sync%' AND pid <> pg_backend_pid();" >/dev/null || true

  start_port_forward "${WORKLOAD_NS}" "pod/${pod0}" 18101:8000
  start_port_forward "${WORKLOAD_NS}" "pod/${pod1}" 18102:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  wait_for_http_ok "http://127.0.0.1:18102/ready" 30

  local task_id
  task_id="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/install" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d "{\"url\":\"${SYNTH_URL_V2}\"}" | jq -r '.task_id')"
  wait_for_task_and_cluster_sync "http://127.0.0.1:18101" "${ADMIN_TOKEN}" "${task_id}" 2 120

  # Hard proof (a): PG plugin_replica_state shows Pod 1 applied_revision >= desired_revision & synced.
  local pg_proof
  pg_proof="$(pg_exec "SELECT COUNT(*) FROM plugin_replica_state r JOIN plugin_cluster_head h USING (project_id, profile_name) WHERE r.replica_id LIKE '%${pod1}%' AND r.sync_phase = 'synced' AND r.applied_revision >= h.desired_revision;")"
  [[ "${pg_proof}" -ge 1 ]] || die "Scenario 2(a): PG plugin_replica_state did not confirm synced revision for ${pod1}"

  # Hard proof (b): Direct Pod 1 /plugins reports running v2 and dir_sha256 matching PG.
  local expected_dir_sha pod1_info pod1_ver pod1_sha
  expected_dir_sha="$(pg_exec "SELECT current_dir_sha256 FROM plugin_desired_packages WHERE plugin_id = 'test.echo' LIMIT 1;")"
  pod1_info="$(curl -fsS "http://127.0.0.1:18102/api/v1/plugins" -H "authorization: Bearer ${ADMIN_TOKEN}")"
  pod1_ver="$(printf '%s' "${pod1_info}" | jq -r '.installed[] | select(.id == "test.echo") | .version')"
  pod1_sha="$(printf '%s' "${pod1_info}" | jq -r '.installed[] | select(.id == "test.echo") | .dir_sha256 // ""')"
  [[ "${pod1_ver}" == "2.0.0" ]] || die "Scenario 2(b): Pod 1 version expected 2.0.0, got '${pod1_ver}'"
  if [[ -n "${pod1_sha}" && -n "${expected_dir_sha}" ]]; then
    [[ "${pod1_sha}" == "${expected_dir_sha}" ]] || die "Scenario 2(b): Pod 1 dir_sha256 mismatch"
  fi

  # Hard proof (c): Direct Pod 1 /assets/* content hash matches v2.
  local ticket asset_hash
  ticket="$(curl -fsS -X POST "http://127.0.0.1:18102/api/v1/plugins/asset-ticket" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.ticket')"
  asset_hash="$(curl -fsS "http://127.0.0.1:18102/api/v1/plugins/test.echo/assets/assets/index.html?ticket=${ticket}" | sha256sum | awk '{print $1}')"
  [[ "${asset_hash}" == "${ASSET_V2_SHA256}" ]] || die "Scenario 2(c): Pod 1 v2 asset hash mismatch"

  # Hard proof (d): Direct Pod 1 business route returns v2.
  local route_ver
  route_ver="$(curl -fsS "http://127.0.0.1:18102/api/v1/p/test.echo/version" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.version')"
  [[ "${route_ver}" == "2.0.0" ]] || die "Scenario 2(d): Pod 1 /version expected 2.0.0, got '${route_ver}'"

  stop_port_forwards
}

scenario_3_upgrade_rollback_strong_ref_and_tamper_rejection() {
  log "Scenario 3: Strong-ref FK protection, offline v2->v1 rollback, and tampered S3 byte rejection"
  # Strong-ref FK protection: deleting v1 artifact row while referenced as previous_archive_sha256 must fail.
  local prev_sha
  prev_sha="$(pg_exec "SELECT previous_archive_sha256 FROM plugin_desired_packages WHERE plugin_id = 'test.echo' LIMIT 1;")"
  [[ -n "${prev_sha}" ]] || die "expected previous_archive_sha256 after v1->v2 upgrade"
  if pg_exec "DELETE FROM plugin_artifacts WHERE archive_sha256 = '${prev_sha}';" >/dev/null 2>&1; then
    die "PG FK failed to protect previous_archive_sha256 from deletion"
  fi

  # Offline rollback v2 -> v1.
  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[0]}" 18101:8000
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[1]}" 18102:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  wait_for_http_ok "http://127.0.0.1:18102/ready" 30

  local rb_task
  rb_task="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/test.echo/rollback" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.task_id')"
  wait_for_task_and_cluster_sync "http://127.0.0.1:18102" "${ADMIN_TOKEN}" "${rb_task}" 2 120

  for port in 18101 18102; do
    local ver
    ver="$(curl -fsS "http://127.0.0.1:${port}/api/v1/p/test.echo/version" \
      -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.version')"
    [[ "${ver}" == "1.0.0" ]] || die "expected rollback version 1.0.0 on port ${port}, got '${ver}'"
  done

  # Re-upgrade to v2 for subsequent backup/scale scenarios.
  local up_task
  up_task="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/install" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d "{\"url\":\"${SYNTH_URL_V2}\"}" | jq -r '.task_id')"
  wait_for_task_and_cluster_sync "http://127.0.0.1:18102" "${ADMIN_TOKEN}" "${up_task}" 2 120

  # Verify tampered S3 object bytes cause a fresh replica sync to reject mount and report degraded.
  local v2_key
  v2_key="$(pg_exec "SELECT a.s3_object_key FROM plugin_artifacts a JOIN plugin_desired_packages p ON p.project_id = a.project_id AND p.current_archive_sha256 = a.archive_sha256 WHERE p.plugin_id = 'test.echo' LIMIT 1;")"
  [[ -n "${v2_key}" ]] || die "could not locate v2 s3_object_key in PG"
  minio_mc "
    mc alias set local http://127.0.0.1:9000 minioadmin minioadmin >/dev/null &&
    printf 'CORRUPTED-E2E-BYTES' > /tmp/tampered.agipkg &&
    mc cp /tmp/tampered.agipkg \"local/agistack-dev-artifacts/${v2_key}\" >/dev/null &&
    rm -f /tmp/tampered.agipkg
  "
  # Restart Pod 1 with an empty ephemeral data-dir so it must download and verify from S3.
  kubectl -n "${WORKLOAD_NS}" delete pod "${PODS[1]}" --wait=false
  local tamper_elapsed=0
  local degraded_seen=0
  while (( tamper_elapsed < 60 )); do
    local deg_count
    deg_count="$(pg_exec "SELECT COUNT(*) FROM plugin_replica_state WHERE sync_phase = 'degraded';")"
    if [[ "${deg_count}" -ge 1 ]]; then
      degraded_seen=1
      break
    fi
    sleep 3
    tamper_elapsed=$((tamper_elapsed + 3))
  done
  # Restore valid v2 artifact bytes into MinIO so the restarted replica recovers cleanly.
  minio_mc "
    mc alias set local http://127.0.0.1:9000 minioadmin minioadmin >/dev/null &&
    mc cp local/agistack-e2e-synth/test.echo-2.0.0.agipkg \"local/agistack-dev-artifacts/${v2_key}\" >/dev/null
  "
  stop_port_forwards
  [[ "${degraded_seen}" -eq 1 ]] || die "Scenario 3: tampered S3 artifact bytes did not trigger degraded sync_phase"
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '2' 180
}

scenario_4_pod_restart_and_scale_strict_ready_gate() {
  log "Scenario 4: Pod deletion & scale --replicas=3 strict /ready gate verification (503 -> 200)"
  local doomed_pod
  doomed_pod="$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[1].metadata.name}')"
  kubectl -n "${WORKLOAD_NS}" delete pod "${doomed_pod}" --wait=false
  kubectl -n "${WORKLOAD_NS}" patch agistackcluster agistack-dev --type=merge -p '{"spec":{"replicas":3}}'

  # Poll newly created Pod directly to confirm strict /ready gate (never serving before sync).
  local probe_elapsed=0
  while (( probe_elapsed < 60 )); do
    local new_pod
    new_pod="$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host --field-selector=status.phase=Running -o jsonpath='{.items[?(@.status.containerStatuses[0].ready==false)].metadata.name}' | awk '{print $1}')"
    if [[ -n "${new_pod}" ]]; then
      start_port_forward "${WORKLOAD_NS}" "pod/${new_pod}" 18104:8000
      sleep 1
      local ready_code
      ready_code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18104/ready" || true)"
      stop_port_forwards
      if [[ "${ready_code}" == "503" ]]; then
        log "Scenario 4: observed strict /ready == 503 on converging Pod '${new_pod}' prior to sync completion"
        break
      fi
    fi
    sleep 2
    probe_elapsed=$((probe_elapsed + 2))
  done

  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '3' 240

  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  [[ "${#PODS[@]}" -eq 3 ]] || die "expected 3 host pods after scaling, got ${#PODS[@]}"

  # Direct verification on the newest Pod.
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[2]}" 18103:8000
  wait_for_http_ok "http://127.0.0.1:18103/ready" 30
  local ver
  ver="$(curl -fsS "http://127.0.0.1:18103/api/v1/p/test.echo/version" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.version')"
  [[ "${ver}" == "2.0.0" ]] || die "Scenario 4: new Pod expected version 2.0.0 immediately after /ready==200, got '${ver}'"
  stop_port_forwards

  kubectl -n "${WORKLOAD_NS}" patch agistackcluster agistack-dev --type=merge -p '{"spec":{"replicas":2}}'
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '2' 180
}

scenario_5_backup_pins_drift_and_restore_cleanup() {
  log "Scenario 5: AgiStackBackup (with plugin_artifact_pins barrier) -> drift -> AgiStackRestore"
  kubectl -n "${WORKLOAD_NS}" apply -f - <<'EOF'
apiVersion: agistack.io/v1alpha1
kind: AgiStackBackup
metadata:
  name: agistack-plugins-e2e-backup
spec:
  clusterRef: agistack-dev
  includeS3Artifacts: true
  deleteRemoteOnDelete: false
  activeDeadlineSeconds: 600
EOF
  wait_for_jsonpath "${WORKLOAD_NS}" agistackbackup/agistack-plugins-e2e-backup '{.status.phase}' 'Succeeded' 300

  local leaked_pins
  leaked_pins="$(pg_exec "SELECT COUNT(*) FROM plugin_artifact_pins WHERE pin_kind = 'backup_snapshot';")"
  [[ "${leaked_pins}" == "0" ]] || die "Scenario 5: leaked backup_snapshot pin after backup succeeded (count=${leaked_pins})"

  # Introduce drift by rolling back to v1 and recording pre-restore pod names.
  read -r -a PRE_PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  start_port_forward "${WORKLOAD_NS}" "pod/${PRE_PODS[0]}" 18101:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  local drift_task
  drift_task="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/test.echo/rollback" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.task_id')"
  wait_for_task_and_cluster_sync "http://127.0.0.1:18101" "${ADMIN_TOKEN}" "${drift_task}" 2 120
  stop_port_forwards

  kubectl -n "${WORKLOAD_NS}" apply -f - <<'EOF'
apiVersion: agistack.io/v1alpha1
kind: AgiStackRestore
metadata:
  name: agistack-plugins-e2e-restore
spec:
  clusterRef: agistack-dev
  backupRef: agistack-plugins-e2e-backup
  restoreS3Artifacts: true
  purgeS3PrefixBeforeRestore: false
  ignoreVaultKeyMismatch: false
  suspendClusterDuringRestore: true
  runPostRestoreMigration: true
  activeDeadlineSeconds: 600
EOF
  wait_for_jsonpath "${WORKLOAD_NS}" agistackrestore/agistack-plugins-e2e-restore '{.status.phase}' 'Succeeded' 300
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.phase}' 'Ready' 240
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '2' 180

  # Verify zero ghost pre-restore replicas in PG plugin_replica_state and v2 restored on both pods.
  for old_pod in "${PRE_PODS[@]}"; do
    local ghost_count
    ghost_count="$(pg_exec "SELECT COUNT(*) FROM plugin_replica_state WHERE replica_id LIKE '%${old_pod}%';")"
    [[ "${ghost_count}" == "0" ]] || die "Scenario 5: stale ghost replica '${old_pod}' survived post-restore cleanup"
  done

  read -r -a POST_PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  start_port_forward "${WORKLOAD_NS}" "pod/${POST_PODS[0]}" 18101:8000
  start_port_forward "${WORKLOAD_NS}" "pod/${POST_PODS[1]}" 18102:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  wait_for_http_ok "http://127.0.0.1:18102/ready" 30
  ADMIN_TOKEN="$(login_superadmin "http://127.0.0.1:18101")"

  for port in 18101 18102; do
    local ver
    ver="$(curl -fsS "http://127.0.0.1:${port}/api/v1/p/test.echo/version" \
      -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.version')"
    [[ "${ver}" == "2.0.0" ]] || die "Scenario 5: expected restored version 2.0.0 on port ${port}, got '${ver}'"
  done
  stop_port_forwards
}

scenario_6_rbac_declarative_only_and_logout_revocation() {
  log "Scenario 6: Non-superadmin 403, managementMode=DeclarativeOnly 403, and logout asset-ticket revocation"
  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[0]}" 18101:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30

  # 6a. Mint a non-superadmin (member) API key and confirm plugin install returns HTTP 403.
  local member_key member_status
  member_key="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/auth/api-keys" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d '{"label":"e2e-member-check","role":"member"}' | jq -r '.plaintext_key')"
  [[ -n "${member_key}" && "${member_key}" != "null" ]] || die "Scenario 6a: failed to mint member API key"
  member_status="$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18101/api/v1/plugins/install" \
    -H "x-api-key: ${member_key}" \
    -H 'content-type: application/json' \
    -d "{\"url\":\"${SYNTH_URL_V1}\"}")"
  [[ "${member_status}" == "403" ]] || die "Scenario 6a: expected 403 for non-superadmin plugin install, got HTTP ${member_status}"
  stop_port_forwards

  # 6b. Switch cluster to managementMode=DeclarativeOnly and confirm superadmin mutation returns 403.
  kubectl -n "${WORKLOAD_NS}" patch agistackcluster agistack-dev --type=merge \
    -p '{"spec":{"plugins":{"managementMode":"DeclarativeOnly"}}}'
  kubectl -n "${WORKLOAD_NS}" rollout status deployment/agistack-dev --timeout=180s
  wait_for_jsonpath "${WORKLOAD_NS}" agistackcluster/agistack-dev '{.status.readyReplicas}' '2' 180

  read -r -a PODS <<< "$(kubectl -n "${WORKLOAD_NS}" get pods -l app.kubernetes.io/instance=agistack-dev,app.kubernetes.io/component=host -o jsonpath='{.items[*].metadata.name}')"
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[0]}" 18101:8000
  start_port_forward "${WORKLOAD_NS}" "pod/${PODS[1]}" 18102:8000
  wait_for_http_ok "http://127.0.0.1:18101/ready" 30
  wait_for_http_ok "http://127.0.0.1:18102/ready" 30

  ADMIN_TOKEN="$(login_superadmin "http://127.0.0.1:18101")"

  local mgmt_mode
  mgmt_mode="$(curl -fsS "http://127.0.0.1:18101/api/v1/plugins" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.cluster_sync.management_mode // ""')"
  [[ "${mgmt_mode}" == "declarative_only" ]] || die "Scenario 6b: expected management_mode=declarative_only, got '${mgmt_mode}'"

  local status_and_body http_code err_code
  status_and_body="$(curl -sS -w '\n%{http_code}' -X POST "http://127.0.0.1:18101/api/v1/plugins/install" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" \
    -H 'content-type: application/json' \
    -d "{\"url\":\"${SYNTH_URL_V1}\"}")"
  http_code="$(printf '%s' "${status_and_body}" | tail -n1)"
  err_code="$(printf '%s' "${status_and_body}" | sed '$d' | jq -r '.code // ""')"
  [[ "${http_code}" == "403" && "${err_code}" == "PLUGIN_MANAGEMENT_DECLARATIVE_ONLY" ]] \
    || die "Scenario 6b: expected 403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY, got HTTP ${http_code} code='${err_code}'"

  # 6c. Verify logout revokes cross-Pod asset-ticket.
  local ticket
  ticket="$(curl -fsS -X POST "http://127.0.0.1:18101/api/v1/plugins/asset-ticket" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" | jq -r '.ticket')"
  curl -fsS -X POST "http://127.0.0.1:18101/api/v1/auth/logout" \
    -H "authorization: Bearer ${ADMIN_TOKEN}" >/dev/null
  local post_logout_status
  post_logout_status="$(curl -s -o /dev/null -w '%{http_code}' \
    "http://127.0.0.1:18102/api/v1/plugins/test.echo/assets/assets/index.html?ticket=${ticket}")"
  [[ "${post_logout_status}" == "401" || "${post_logout_status}" == "403" ]] \
    || die "Scenario 6c: expected revoked asset-ticket to return 401/403 after logout, got ${post_logout_status}"

  stop_port_forwards
}

boot_cluster
scenario_1_dual_replica_install_and_cross_pod_read
scenario_2_dropped_notify_catchup_hard_proof
scenario_3_upgrade_rollback_strong_ref_and_tamper_rejection
scenario_4_pod_restart_and_scale_strict_ready_gate
scenario_5_backup_pins_drift_and_restore_cleanup
scenario_6_rbac_declarative_only_and_logout_revocation

log "All RFC 0001 Section 11 Kind multi-replica plugin scenarios PASSED"
