# AGI Stack Kubernetes Operator Guide

The AGI Stack Kubernetes Operator (`agistack-operator`) provides declarative Day-1 and Day-2 lifecycle management for stateless, multi-replica `agistack-host --profile cloud` clusters on Kubernetes.

## Architecture

- **Stateless Multi-Replica Host (`agistack-host --profile cloud`)**:
  - Every pod mounts an ephemeral `emptyDir` for `--data-dir` and `--workspace` and shares state exclusively via PostgreSQL (`identity`, encrypted `plugin_encrypted_secrets`, `client_asset_tickets`, `client_ui_leases`, knowledge graph `graph_entities`/`graph_edges`, sessions, and `LISTEN`/`NOTIFY` device tunnel relay) and S3-compatible object storage.
  - No sticky sessions are required behind Kubernetes Services, Ingress, ALB, or Gateway API.
  - `GET /health` serves zero-I/O liveness checks; `GET /ready` gates on graceful drain state, default plugin bootstrap completion, and PostgreSQL connectivity; internal Prometheus metrics run on an isolated port (`--metrics-bind 0.0.0.0:9090`) that is never exposed by Ingress.
- **Rust `kube-rs` Operator (`apps/operator`)**:
  - Manages five namespaced CRDs under `agistack.io/v1alpha1`:
    - `AgiStackCluster` (`agic`): Reconciles Deployment, ClusterIP Service (`8000` + `9090`), Ingress (`8000` only), HorizontalPodAutoscaler, PodDisruptionBudget, NetworkPolicy, ServiceMonitor, serialized migration Jobs, and scheduled backup retention.
    - `AgiStackBackup` (`agib`): Runs `agistack-operator backup-exec` inside a `batch/v1 Job` (`pg_dump --format=custom --no-owner --no-privileges`, S3 artifact copy, SHA-256 checksums, one-way `vaultKeyFingerprint`, and `manifest.json`), with finalizer-managed S3 cleanup for retention-pruned backups.
    - `AgiStackRestore` (`agir`): Validates manifest checksums and `vaultKeyFingerprint`, acquires a mutual-exclusion maintenance lock on the target `AgiStackCluster`, quiesces HPA and scales replicas to `0`, restores PostgreSQL (filtering `EXTENSION` TOC lines for managed non-superuser databases) and S3 artifacts, runs post-restore migrations, and resumes serving only after readiness checks pass.
    - `AgiStackAdminPortal` (`agiap`): Reconciles the independent SaaS Admin Portal (`agistack-admin-api` + bundled or split `admin-web` UI) as a non-privileged Deployment, ClusterIP Service (`8080` + internal metrics `:9091`), optional Ingress (`8080` only), PDB, default-enabled NetworkPolicy, and opt-in ServiceMonitor.
    - `AgiStackCubeSandbox` (`agics`): Registers externally operated CubeSandbox deployments (`mode: External`) or reconciles ONLY stateless control-plane Deployments and ClusterIP Services (`api`, `master`, `proxy`) in `mode: OperatorManaged` with `computeEnabled: false` (Decision D-1).
  - Supports active-passive HA via `coordination.k8s.io/v1 Lease` leader election and exposes `:8081/healthz` (process liveness), `:8081/readyz` (200 for healthy leader and standby replicas so HA rollouts, PDBs, and Prometheus scraping work cleanly; 503 during shutdown or lease loss), `:8081/leaderz` (200 strictly on the active leader replica; 503 on standby or during shutdown), and `:8081/metrics`.

## Installing the Operator via Helm

Install the thin Helm chart (`charts/agistack-operator/`), which ships CRDs under `crds/`, least-privilege RBAC, hardened non-root Deployment defaults (`uid/gid 10001`, `allowPrivilegeEscalation: false`, `capabilities.drop: ["ALL"]`, `seccompProfile: RuntimeDefault`), Service, and optional PDB and ServiceMonitor.

### Cluster-Wide Mode (Default)

Watches `agistack.io/v1alpha1` resources across all namespaces using a `ClusterRole`/`ClusterRoleBinding` plus a release-namespace `Role`/`RoleBinding` for `coordination.k8s.io/leases` (`get`, `create`, `update`, emitted when `leaderElection.enabled=true`):

```bash
helm upgrade --install agistack-operator charts/agistack-operator \
  --namespace agistack-system \
  --create-namespace \
  --set replicaCount=2 \
  --set pdb.enabled=true
```

### Single-Namespace Watch Mode

Restricts controller RBAC to a single namespace (`Role`/`RoleBinding` in `watchNamespace`) with no `ClusterRole` created:

```bash
helm upgrade --install agistack-operator charts/agistack-operator \
  --namespace agistack-system \
  --create-namespace \
  --set watchNamespace=agistack-prod
```

Verify rollout, readiness, active leadership, and metrics:

```bash
kubectl -n agistack-system rollout status deployment/agistack-operator
kubectl -n agistack-system port-forward svc/agistack-operator 8081:8081
curl -s http://127.0.0.1:8081/healthz
curl -s http://127.0.0.1:8081/readyz
curl -s http://127.0.0.1:8081/leaderz
curl -s http://127.0.0.1:8081/metrics
```

## Deploying an `AgiStackCluster`

### Production (External PostgreSQL, S3, and CubeSandbox)

1. Pre-create the required Secrets in the target namespace (`agistack-prod-auth`, `agistack-prod-postgres`, `agistack-prod-s3`, `agistack-prod-backup-s3`, `agistack-prod-llm`, `agistack-prod-sandbox`).
   - `vaultMasterKey` must be a non-zero 32-byte key encoded as 64 hex characters or base64 (for example, `openssl rand -hex 32`). Store a secure offline copy: encrypted plugin credentials cannot be decrypted without this key.
   - `secretKey` must be a strong random signing secret (at least 32 characters).
2. Customize and apply [cluster-production.yaml](../deploy/examples/cluster-production.yaml):

```bash
kubectl create namespace agistack
kubectl apply -n agistack -f deploy/examples/cluster-production.yaml
kubectl -n agistack get agic -w
```

### Local Evaluation (Kind / Minikube)

Use the development-only single-node PostgreSQL 16 + MinIO stack ([dev-backing-services.yaml](../deploy/examples/dev-backing-services.yaml)) with [cluster-dev.yaml](../deploy/examples/cluster-dev.yaml):

```bash
kubectl create namespace agistack-dev
kubectl apply -n agistack-dev -f deploy/examples/dev-backing-services.yaml
kubectl apply -n agistack-dev -f deploy/examples/cluster-dev.yaml
kubectl -n agistack-dev get agic -w
```

To run the automated end-to-end Kind walkthrough (requires Docker, Kind, Helm, kubectl, curl, and jq):

```bash
./scripts/test-k8s-kind.sh
```

## Controlled Upgrades

Updating `spec.image` triggers the operator upgrade state machine:

1. `PreUpgradeBackup` (when `spec.upgrade.backupBeforeUpgrade: true`): spawns an `AgiStackBackup` CR and blocks rollout until it succeeds.
2. `Migrating` (when `spec.upgrade.runMigrationJob: true`): runs a serialized `agistack-host migrate` Job against PostgreSQL using the target image while existing pods continue serving.
3. `RollingOut` and `Verifying`: updates the Deployment image (`maxUnavailable: 0`, `maxSurge: 1`) with `AGISTACK_SKIP_AUTO_MIGRATE=1` and decoupled `preDrainSeconds` + `preStop` draining so kube-proxy removes terminating pods before WebSockets close.
4. Returns to `upgradePhase: Idle` and updates `status.currentImage` once all updated replicas pass `/ready`.

If a migration Job fails, the Deployment remains untouched on the previous image. If rollout exceeds `spec.upgrade.progressDeadlineSeconds`, set `spec.upgrade.autoRollbackOnRolloutFailure: true` to revert the Deployment image automatically, or update `spec.image` to a fixed release to retry.

## Scheduled and Ad-Hoc Backups

Apply the [AgiStackBackup CRD](../charts/agistack-operator/crds/agistackbackups.yaml) before upgrading the operator. The operator records the effective bucket, prefix, endpoint and credential Secret reference in `status.resolvedDestination` before starting a backup Job. If Kubernetes drops this field, the operator emits `BackupDestinationNotRecorded` and waits for the updated CRD.

Restore and optional remote cleanup use the recorded location even after a change to the cluster defaults. Keep the referenced Secret available while you retain the backup. For legacy backups, an explicit destination in an unchanged spec can still be used. If the original destination is unknown, the operator keeps remote objects and emits `RemoteCleanupSkipped` on cleanup. Verify the original bucket and prefix against the backup Job or your storage records, then restore using `spec.externalSource` with the original destination and manifest key.

- **Scheduled Backups**: Configure `spec.backup.schedule` using standard 5-field Kubernetes cron syntax (for example, `"0 2 * * *"`). The cluster controller creates owned `AgiStackBackup` CRs with `deleteRemoteOnDelete: true` and prunes completed scheduled backups exceeding `retention.maxBackups` or `retention.maxAgeDays`.
- **Ad-Hoc Backups**: Apply [backup-adhoc.yaml](../deploy/examples/backup-adhoc.yaml):

```bash
kubectl apply -n agistack -f deploy/examples/backup-adhoc.yaml
kubectl -n agistack get agib -w
```

- **Streaming Transfer Limits**: `backup-exec` and `restore-exec` stream PostgreSQL dumps to/from S3 via bounded multipart transfers (`AGISTACK_BACKUP_MAX_DUMP_BYTES`, default `8 GiB`) and enforce symmetric per-object caps (`AGISTACK_BACKUP_MAX_OBJECT_BYTES`, default `512 MiB`) before publishing `manifest.json`, preventing unrestorable backups from succeeding or triggering retention cleanup of older restorable backups.
- **Plugin Artifact Backup Barrier & Completeness Gate**: When `plugin_artifact_pins` (migration `0016+`) is installed, `backup-exec` acquires a project-scoped `backup_snapshot` barrier pin under the per-project FNV-1a advisory lock (`AGISTACK_PG_PROJECT_ID`, inherited from `spec.storage.postgres.projectId`, defaulting to `default`) and waits up to 30 seconds for in-flight `plugin_s3_gc_queue` S3 deletions to drain before running `pg_dump`. Before writing `manifest.json`, `backup-exec` verifies that every plugin artifact referenced by `plugin_desired_packages.{current,previous}_archive_sha256` or active `plugin_artifact_pins.archive_sha256` was copied into the backup with a matching SHA-256 digest, failing closed if any artifact is missing or mismatched. The `backup_snapshot` pin is always released on completion, failure, or cancellation.

Note: Optional external Neo4j graph databases are not backed up by `AgiStackBackup`; back up Neo4j out of band with native Neo4j/AuraDB tooling.

## Safe Quiesced Restore and Disaster Recovery

Apply [restore.yaml](../deploy/examples/restore.yaml) to restore from an existing `AgiStackBackup` CR:

```bash
kubectl apply -n agistack -f deploy/examples/restore.yaml
kubectl -n agistack get agir -w
```

The restore state machine enforces safety invariants:

- **Mutual Exclusion**: Waits in `Pending` if an upgrade is active, and blocks new upgrades while `status.maintenanceOwner` is set.
- **Pre-Mutation Validation**: Runs `agistack-operator restore-exec --validate-only` before scaling pods down to verify every SHA-256 checksum and confirm `vaultKeyFingerprint` matches the target cluster's `AGISTACK_VAULT_MASTER_KEY` (override only intentionally with `ignoreVaultKeyMismatch: true`).
- **Quiesce Before Mutate**: When `suspendClusterDuringRestore: true` (default), pauses HPA and scales the Deployment to `0` until `readyReplicas == 0` before running `pg_restore` and S3 artifact restore. When a PostgreSQL 17+ backup runner client restores a compatible backup into a PostgreSQL 16 (or older) server, `restore-exec` detects the client and target `server_version_num` and streams TOC-filtered SQL through `psql -v ON_ERROR_STOP=1`, stripping only the single generated `SET transaction_timeout = 0;` statement in the `pg_restore` session preamble and passing all post-preamble DDL, multiline metadata, function bodies, `COPY` rows, and `\restrict`/`\unrestrict` guards through untouched. This is not general major-version SQL downgrading: any server-incompatible DDL or runtime error still fails closed and keeps the cluster in `Maintenance`.
- **Post-Restore Plugin Registry Cleanup**: Strictly in Phase 2 after PostgreSQL restore succeeds (never during `--validate-only`), `restore-exec` atomically deletes stale `plugin_replica_state` rows and leftover `backup_snapshot` pins for the target `AGISTACK_PG_PROJECT_ID`, clears stale `plugin_s3_gc_queue` worker leases, and transitions any interrupted `running` `plugin_tasks` to `failed` before replicas scale back up.
- **Safe S3 Merge Default**: `purgeS3PrefixBeforeRestore` defaults to `false` (upsert/merge). Setting `true` is rejected unless `spec.storage.s3.keyPrefix` is non-empty and strictly disjoint from the backup destination prefix.
- **Cross-Cluster Disaster Recovery**: Omit `spec.backupRef` and set `spec.externalSource` (`destination` + `manifestKey`) to restore directly from S3 into a newly provisioned cluster.

## Recovering from a Failed Restore (`forceResumeToken`)

If a restore fails during `Restoring` or `PostRestoreMigrate`, the database or S3 prefix may be in a partially restored state. Deleting the failed `AgiStackRestore` CR intentionally does **not** automatically unquiesce the cluster; the cluster remains safely at `replicas: 0` with `status.phase: Maintenance` to prevent split-brain writes.

You have two recovery paths:

1. **Retry with another restore**: Create a new `AgiStackRestore` CR targeting the same cluster (for example, pointing at an earlier backup). The new restore automatically preempts the failed `maintenanceOwner` while keeping the cluster quiesced.
2. **Resume after manual repair**: After repairing PostgreSQL/S3 manually, set a fresh unique token on `spec.maintenance.forceResumeToken` (no manual `/status` edits required):

```bash
kubectl -n agistack patch agistackcluster agistack-prod --type=merge \
  -p '{"spec":{"maintenance":{"paused":false,"forceResumeToken":"resume-2026-12-22-01"}}}'
```

The cluster controller records the token in `status.acknowledgedResumeToken`, clears `status.maintenanceOwner`, restores HPA/replicas, and resumes normal reconciliation.

## HPA, NetworkPolicy, and Prometheus Metrics

- **HPA Compatibility**: When `spec.autoscaling.enabled: true`, the operator omits `spec.replicas` from Deployment Server-Side Apply patches (except during quiesced maintenance), preventing SSA/HPA fights. Configure optional `targetActiveWsPerPod` when Prometheus Adapter exposes `agistack_active_ws_connections`.
- **Host Metrics (`:9090/metrics`)**: Exposes `agistack_up`, `agistack_ready`, `agistack_active_ws_connections`, `agistack_active_sse_connections`, `agistack_http_requests_total`, `agistack_active_plugins`, and `agistack_uptime_seconds`. Enable `spec.monitoring.serviceMonitor.enabled: true` for Prometheus Operator discovery.
- **Operator Metrics (`:8081/metrics`)**: Exposes `agistack_operator_reconciles_total`, `agistack_operator_reconcile_errors_total`, `agistack_operator_leader`, and `agistack_operator_uptime_seconds`.
- **NetworkPolicy**: Set `spec.networkPolicy.enabled: true`. Default `egressMode: RestrictedPublicHttps` allows DNS (53) and public HTTPS (443) while blocking RFC 1918 ranges, link-local ranges, and cloud IMDS (`169.254.169.254/32`), plus any explicit `extraEgressRules` (for PostgreSQL, S3/MinIO, or CubeSandbox). Use `egressMode: DenyAllExceptExtra` for air-gapped clusters.

## Multi-Replica Plugin Governance & Air-Gapped Seed Plugins

### Plugin Management Mode (`spec.plugins.managementMode`)

Control runtime plugin mutations per cluster via `AgiStackCluster.spec.plugins.managementMode` (injected into Host pods as `AGISTACK_PLUGIN_MANAGEMENT_MODE`):

- **`Dynamic` (default)**: Platform `superadmin` users can install, upgrade, rollback, toggle, configure, and uninstall signed plugins via the Host API/Web UI. Desired state persists in PostgreSQL (`0022+`) and immutable `.agipkg` artifacts persist in S3, converging across all replicas via `LISTEN`/`NOTIFY` plus periodic reconciliation.
- **`DeclarativeOnly`**: Locks the cluster against runtime plugin mutations. All mutating plugin endpoints return HTTP `403` with `code: "PLUGIN_MANAGEMENT_DECLARATIVE_ONLY"` (even for `superadmin`), and the Web Plugin Hub displays a read-only governance banner with write buttons paused. Replicas continue to bootstrap and synchronize verified seed/desired state strictly before `/ready` returns `200`.

### Retaining and deleting data for managed plugins

Run the migration Job through `0022_plugin_release_fences.sql` before deploying the new Host. Drain pending update, rollback and uninstall tasks before the rollout. New workers reject older requests that lack an installation ID or release revision. Resubmit any rejected requests after checking the installed version. Complete the Host rollout before performing uninstalls to prevent older workers from using their previous cleanup procedure. Configure the same `AGISTACK_VAULT_MASTER_KEY` and `AGISTACK_REQUIRE_SHARED_VAULT=1` on every replica. A worker with a pod-local Vault cannot revoke credentials across replicas and rejects managed uninstalls.

In `Dynamic` mode, uninstall removes the desired package, grants, and configuration for this profile. PostgreSQL revokes the profile's scoped credentials in the same transaction. Shared credentials stay available while another project, profile, or seed owns the plugin. Dynamic installations sharing this namespace must use the same publisher and be able to read each other’s data versions. When its last owner leaves, PostgreSQL removes those credentials and records a new retirement generation. Business KV remains in place. Revoke externally issued credentials at their provider as needed.

A live replica still reporting the plugin or lagging behind its retirement revision delays data deletion and reinstallation. A reinstall receives a new installation ID and a release revision above the retired pair, even after permanent KV deletion. After convergence, a trusted package in the same project and profile can reclaim retained KV when the signer matches and the package can read the recorded data version.

Permanent deletion requires a platform `superadmin` with both `host:plugins:manage` and `host:permissions:manage`. The operation affects **every tenant sharing this database**.

1. Read `GET /api/v1/plugins/retirements` and verify the plugin ID, version and `plugin_kv_all_cluster_tenants` scope. Wait for both counts to become available.
2. To delete the plugin's KV, send `DELETE /api/v1/plugins/{id}/data` with `confirm_plugin_id`, `generation`, `expected_tenants` and `expected_keys` from the reviewed entry. If the generation, counts or ownership change, refresh the inventory and review it again.
3. Verify the entry has disappeared. The operation leaves external services, backups and other plugins untouched. Shared retirement commits atomically. The cleanup retry endpoint applies to local installations only.

### Air-Gapped Seed Plugins

By default, fresh pods bootstrap signed plugins before `GET /ready` returns `200` (paired with a 180-second `startupProbe`). For air-gapped or deterministic multi-replica clusters without outbound internet access:

1. Package verified `.agipkg` seed files into a container image at `/seed-plugins/` (or a `ReadOnlyMany` PVC).
2. Configure `spec.plugins.seedImage` (or `spec.plugins.seedVolumeClaimName`, mutually exclusive) on `AgiStackCluster`.
3. Set both `spec.plugins.disableExternalPlugins` and `spec.plugins.skipDefaultPlugins` to `false`. Safe mode disables external packages, including local seeds. Skipping default installation also skips seeds. The operator rejects either flag combined with a seed source.
4. Enable `spec.networkPolicy.enabled` and set `spec.networkPolicy.egressMode` to `DenyAllExceptExtra`. Use a CNI that enforces the policy and allow only the required internal endpoints through `extraEgressRules`.
5. Provide every default package for the profile and its dependencies, signed by trusted publishers. Name archives `<plugin-id>.agipkg` or `<plugin-id>-<stable-version>.agipkg`. A missing seed can trigger a market lookup. Keep outbound restrictions in place and check the authenticated `GET /api/v1/plugins/bootstrap` response for `installed_plugins`, `failed_plugins` and `skip_reason`. A completed startup with a skip reason installed no default packages.

The operator mounts the seed directory read-only at `/var/lib/agistack/seed-plugins` and sets `AGISTACK_SEED_PLUGINS_DIR` so every replica boots deterministically from identical verified packages.

Before rolling out the Host, run the migration Job from the target image. Pods with `AGISTACK_SKIP_AUTO_MIGRATE=1` require PostgreSQL migration `0022` or later. Each replica verifies the publisher and package locally. Fresh installations of the same signed bootstrap package in one project then share an installation ID through PostgreSQL. A browser can acquire a UI lease on one replica and fetch its modules on another without sticky sessions.

Keep the signed packages identical across replicas. After rolling out fresh pods, reopen panels with leases issued by older installations. Existing installations on persistent volumes retain their local IDs.

Uninstalling a shared installation retires its ID and invalidates leases that pin it, including dependent panels. A subsequent bootstrap of the same package gets a new ID. A seed replica may remove its local code and local credentials. It has no authority to erase shared PostgreSQL KV or shared Vault records. If a database commit is interrupted after local removal, the Host retries that retirement on the next profile update or restart with the same data directory. Replacing an ephemeral volume discards its pending retry.

## CubeSandbox Durable Workspaces (RFC 0002)

When `spec.sandbox.mode` is `CubeSandbox`, optional fields under `spec.sandbox.cubeSandbox` configure multi-replica durable workspace persistence without expanding Operator RBAC or container privileges (`runAsNonRoot: true`, `cap_drop: ["ALL"]`):

- `persistenceMode` (`DurableVolume` | `EphemeralLocalDev`, optional): Emits `AGISTACK_SANDBOX_PERSISTENCE_MODE` (`durable_volume` or `ephemeral_local_dev`). When omitted in Cloud PG+S3 mode, the Host defaults to `durable_volume`.
- `defaultVolumeDriver` (`string`, optional, 1-64 lowercase ASCII `[a-z0-9_-]`): Emits `AGISTACK_CUBESANDBOX_VOLUME_DRIVER`. When omitted, the Host defaults to `juicefs`.
- `requireDurableWorkspace` (`bool`, default `false`): Emits `AGISTACK_REQUIRE_DURABLE_WORKSPACE=1` when `true`. The Host fails closed on startup and runtime `POST /api/v1/p/agistack.cloud-sandbox/configure` calls unless durable CubeSandbox workspaces are active and fallback downgrade to Docker/DinD is disabled.

CRD schema validation (both Kubernetes CEL rules and Rust Operator validation) rejects contradictory configurations:
- `spec.sandbox.cubeSandbox.requireDurableWorkspace == true` with `persistenceMode == EphemeralLocalDev`
- `spec.sandbox.mode == DinD` with `spec.sandbox.cubeSandbox.requireDurableWorkspace == true`

Tenant-scoped workspace lifecycle, separated VM snapshots (`covers_external_volume = false`) vs external volume versions, safe 3-phase deletion, and audited platform-superadmin `reconciling` recovery are served exclusively by the scoped `agistack.cloud-sandbox` plugin under `/api/v1/p/agistack.cloud-sandbox/workspaces*`.

### Verification Scope & Physical Linux KVM Boundary

Local and CI test suites verify PostgreSQL 16 fencing/leases/GC (`agistack-storage-pg`, `agistack-host`), AES-256-GCM Vault secret storage, CRD/Helm parity (`make test-k8s`), scoped plugin API/UI behavior, and loopback TCP CubeAPI + `envd` wire protocols (`WS-V1` through `WS-V5`).

The following physical data-plane layers are **Unverified-Linux-KVM** in local/CI environments and require verification on a real Linux KVM cluster running CubeSandbox `v0.9.1+` with JuiceFS and Cubestor:
- Linux KVM / QEMU MicroVM boot and `virtiofs` external volume passthrough
- `/dev/fuse`, `juicefs mount --subdir`, and `juicefs umount --flush` writeback behavior on host Cubelet nodes
- Real `cubestorcli sync` remote upload timing and cross-node VM snapshot migration

## SaaS Admin Portal (`AgiStackAdminPortal`)

Deploy the independent SaaS Admin Portal (`apps/admin-api` + `apps/admin-web`) via [admin-portal.yaml](../deploy/examples/admin-portal.yaml):

```bash
kubectl apply -n agistack-admin -f deploy/examples/admin-portal.yaml
kubectl -n agistack-admin get agiap -w
```

Security invariants enforced by the `AgiStackAdminPortal` reconciler:
- Every container runs non-root (`UID/GID 10001`), `readOnlyRootFilesystem: true`, `allowPrivilegeEscalation: false`, `capabilities.drop: ["ALL"]`, `seccompProfile: RuntimeDefault`, with bounded `/tmp` `emptyDir` storage.
- `automountServiceAccountToken` defaults to `false` and is enabled ONLY when `spec.operatorControl.enabled: true` AND an explicit non-default `spec.operatorControl.serviceAccountName` is configured (CRD CEL and Rust validation reject `serviceAccountName: default`).
- All credentials (`SECRET_KEY`, `DATABASE_URL`, optional `AGISTACK_VAULT_MASTER_KEY`, optional `AGISTACK_BOOTSTRAP_ADMIN_PASSWORD`) are injected exclusively through Kubernetes `secretKeyRef` environment variables — never CLI flags or plaintext spec values.
- Internal metrics (`spec.monitoring.metricsPort`, default `9091`, validated in `1024..=65535` and `!= 8080`) are never exposed via Ingress; `NetworkPolicy` is enabled by default with strict egress restricted to cluster DNS, in-cluster Host/Operator metrics, and configured rules.

## CubeSandbox Deployment & Registration (`AgiStackCubeSandbox`, Decision D-1)

`AgiStackCubeSandbox` (`agics`) enforces **Decision D-1** to keep `agistack-operator` strictly stateless and zero-privilege:

- **`mode: External`** ([cubesandbox-external.yaml](../deploy/examples/cubesandbox-external.yaml)): Registers an externally operated CubeSandbox deployment (`externalApiUrl`, `domain`, optional `apiKeySecretRef` and `webhookReceiverUrl`) and populates `.status` (`apiEndpoint`, `proxyEndpoint`, `webhookConfigured`, optional read-only compute node annotations) while creating **zero** child workloads.
- **`mode: OperatorManaged` with `computeEnabled: false`** ([cubesandbox-stateless.yaml](../deploy/examples/cubesandbox-stateless.yaml)): Reconciles ONLY the stateless, non-privileged control-plane Deployments and ClusterIP Services (`<name>-api` on `:3000`, `<name>-master` on `:8081`, `<name>-proxy` on `:8080`) plus optional `NetworkPolicy`.
- **Fail-Closed Compute Boundary**: Setting `mode: OperatorManaged` with `computeEnabled: true` is rejected at **three layers** — Kubernetes CRD CEL `x-kubernetes-validations`, Rust `validate()`, and `reconcile_cubesandbox` (`phase: Invalid`, `Ready=False (ComputeNodesUnsupported)`, zero child workloads created). Privileged Linux KVM / FUSE compute nodes MUST be deployed independently via infrastructure automation or the upstream CubeSandbox Helm chart.

## Zero-Privilege Helm RBAC

The Helm chart (`charts/agistack-operator/templates/_helpers.tpl`) grants least-privilege RBAC strictly covering `agistack.io` CRDs (`agistackclusters`, `agistackbackups`, `agistackrestores`, `agistackadminportals`, `agistackcubesandboxes`, their `/status`, and their `/finalizers`) and stateless workload/network primitives (`deployments`, `services`, `pods` list-only, `events.k8s.io/events`, `jobs`, `ingresses`, `networkpolicies`, `horizontalpodautoscalers`, `poddisruptionbudgets`, opt-in `servicemonitors`, and scoped `coordination.k8s.io/leases`).

CI chart validation (`scripts/lib/k8s-rbac-check.mjs`, `make test-k8s`) explicitly forbids wildcard `*` rules and any verb on `secrets`, `daemonsets`, `statefulsets`, `configmaps`, `persistentvolumeclaims`, or `nodes`.

## Developer Validation Commands

```bash
make build-operator              # Build agistack-operator binary
make generate-crds               # Regenerate charts/agistack-operator/crds/*.yaml from Rust CRDs
make test-k8s                    # Run byte-for-byte CRD parity, example validation, chart checks, and helm lint/template matrix
./scripts/test-k8s-kind.sh       # End-to-end operator lifecycle Kind walkthrough
./scripts/test-k8s-kind-plugins.sh # Disposable Kind dual-replica plugin persistence, sync, backup pins, and DeclarativeOnly E2E
```
