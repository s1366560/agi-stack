# SaaS Admin Portal Guide

This guide documents the architecture, deployment topology, security model, and local development workflows for the AGI Stack SaaS Admin Portal (`agistack-admin-api` + `@agistack/admin-web`).

## 1. Architecture Overview

The SaaS Admin Portal is an independent platform control plane separated cleanly from the tenant-facing runtime (`agistack-host` + `apps/web`):

- **Backend (`apps/admin-api`, binary `agistack-admin-api`)**: Dedicated Rust/Axum service exposing `/admin/api/v1/*`, `/healthz`, and `/readyz` on `--bind` (default `0.0.0.0:8080`), optional static SPA delivery via `--web-dist`, and an isolated internal listener on `--metrics-bind` (default `127.0.0.1:9091`) for Prometheus `/metrics` and probes.
- **Frontend (`apps/admin-web`, package `@agistack/admin-web`)**: Independent React 19 + Vite SPA built with `@agistack/ui-primitives` and 100% generated TypeScript DTOs from `@agistack/admin-contracts/generated/*` (`ts-rs`). It shares zero runtime bundle or routing surface with the tenant SPA (`apps/web`).
- **Shared Governance State (`crates/saas-governance` + PostgreSQL 16)**: `agistack-admin-api` and `agistack-host --profile cloud` share the same PostgreSQL 16 database and HMAC `SECRET_KEY` (>= 32 bytes) so identity, tenant lifecycle, server-tracked sessions, API keys, platform role bindings, quota policies, reservations, usage ledger, double-confirmation challenges, external sandbox providers/instances, and immutable audit events have a single source of truth.
- **Zero-Second Live Revocation**: Every request to `agistack-host` (HTTP, WebSocket `/api/v1/ws`, SSE `/api/v1/events/stream`, `/api/v1/ui/stream`, `/api/v1/p/{id}/events/stream`, and pre-minted plugin module/lease/asset cookies) verifies live governance state against PostgreSQL. Disabling a user, revoking a session, suspending a tenant, or revoking a promoted `PlatformSuperadmin` takes effect immediately on the next request, command, published event, or stream recheck tick.
- **Zero-Privilege Separation**: `agistack-admin-api` never holds a static god-credential to `agistack-host`, never shares tenant browser sessions, and encrypts external provider API keys at rest using `AGISTACK_VAULT_MASTER_KEY` (AES-256-GCM).

## 2. Kubernetes Operator CRDs and Decision D-1 Boundary

Platform infrastructure operations are driven declaratively through Kubernetes CRDs reconciled by `agistack-operator`:

- **`AgiStackCluster`**: Manages tenant-facing `agistack-host` clusters (shared multi-tenant clusters or dedicated single-tenant clusters), allowlisted image/replica specs, maintenance locks (`forceResumeToken`), and ad-hoc backups/restores (`AgiStackBackup`, `AgiStackRestore`).
- **`AgiStackAdminPortal`**: Deploys `agistack-admin-api` bundled with `apps/admin-web/dist` (built from `Dockerfile.admin`) with non-root UID/GID `10001:10001`, read-only static assets under `/srv/agistack/admin-web-dist`, isolated `:9091` metrics, and namespace-scoped Operator RBAC. See `deploy/examples/admin-portal.yaml`.
- **`AgiStackCubeSandbox` (Decision D-1 Stateless Boundary)**:
  - `mode: External`: Tracks an externally hosted CubeSandbox / E2B-compatible endpoint without reconciling Kubernetes workloads.
  - `mode: OperatorManaged`: Reconciles strictly the 3 stateless CubeSandbox control-plane components (`cube-api`, `cube-master`, and `cube-proxy`) as Kubernetes Deployments and Services.
  - **Honest Compute Boundary**: Neither `agistack-operator` nor `apps/admin-web` ever offers or reconciles `computeEnabled: true` for `OperatorManaged` deployments. CubeSandbox compute nodes require bare-metal/VM hosts with KVM/Firecracker, FUSE, and kernel-level network isolation and must be provisioned outside the Kubernetes Operator control loop.

### `AgiStackCubeSandbox` Secret Key Convention

Operators should note the exact Kubernetes Secret key contract across both creation paths:

1. **Created via Admin Portal API (`POST /admin/api/v1/cubesandbox-deployments`)**: `apps/admin-api/src/kube_mapping.rs` automatically sets `spec.apiKeySecretRef` to `{ name: <api_key_secret_name>, key: "CUBE_API_KEY" }`. Pre-create the referenced Kubernetes Secret in the target namespace with a `CUBE_API_KEY` data entry.
2. **Authored directly as CR YAML** (for example `deploy/examples/cubesandbox-stateless.yaml`): You specify `spec.apiKeySecretRef.key` explicitly (such as `key: apiKey`) to match your existing Secret's key name.

## 3. Decision D-2 Multi-Cluster Observability and Host Forwarding

In v1, multi-cluster plugin and workspace posture follows a split read/write topology:

- **Read-Only Aggregation (Shared PG)**:
  - `GET /admin/api/v1/clusters/{ns}/{name}/plugins` aggregates RFC 0001 `plugin_desired_state`, replica convergence matrix, active installation/sync tasks, and version pins directly from PostgreSQL.
  - `GET /admin/api/v1/clusters/{ns}/{name}/workspaces` aggregates RFC 0002 tenant workspaces and volume GC queues directly from PostgreSQL.
- **Host Write Forwarding (`PlatformSuperadmin` Only)**:
  - `POST /admin/api/v1/clusters/{ns}/{name}/plugins/forward` forwards allowlisted Host plugin mutations.
  - `POST /admin/api/v1/clusters/{ns}/{name}/workspaces/{workspace_id}/recover` triggers Host workspace recovery.
  - Forwarding is strictly restricted to `PlatformSuperadmin`, forwards strictly the caller's own live-verified admin bearer token (zero static service tokens or impersonation), validates targets through the SSRF guard (`--allowed-internal-hosts`), and supports `--host-url-override` for single-host or local E2E environments.

## 4. Three-Tier Platform RBAC Matrix

Tenant-level users (`owner`, `admin`, `member`, `viewer`) without an active entry in `platform_role_bindings` (or legacy bootstrap superadmin status) are denied `403 Forbidden` on `/admin/api/v1/auth/login` and all protected routes.

| Capability | `PlatformSuperadmin` | `PlatformOperator` | `PlatformAuditor` |
| --- | --- | --- | --- |
| Read overview, tenants, users, sessions, API keys, quotas, usage, ledger, audit | Allowed (global) | Allowed (read-only on tenant/identity/quota/audit) | Allowed (read-only) |
| Read clusters, pods, backups, restores, CubeSandbox CRs, D-2 plugins/workspaces | Allowed (all namespaces or `--watch-namespace`) | Allowed strictly within `allowed_namespaces` (**fail-closed** if empty) | Allowed (global or `allowed_namespaces` if set) |
| Tenant CRUD, suspend/reactivate, cluster binding | Allowed | Denied (`403`) | Denied (`403`) |
| User active toggle, memberships, revoke sessions/API keys, platform roles | Allowed | Denied (`403`) | Denied (`403`) |
| Quota policy updates (`PUT /tenants/{id}/quota`) | Allowed | Denied (`403`) | Denied (`403`) |
| Cluster spec patch, maintenance lock, backup, restore, CubeSandbox CR mutations | Allowed | Allowed strictly within `allowed_namespaces` | Denied (`403`) |
| Register external provider (`POST /providers`) | Allowed | Denied (`403`) | Denied (`403`) |
| Sync templates, reconcile instances, force-terminate sandbox | Allowed | Allowed | Denied (`403`) |
| D-2 Host write forwarding (`plugins/forward`, `workspaces/{id}/recover`) | Allowed (caller's own bearer token) | Denied (`403`) | Denied (`403`) |

Every allowed and denied write (and sensitive read) is persisted to the immutable `platform_audit_events` table with `trace_id`, actor metadata, outcome, and redacted JSON summaries (passwords, API keys, and tokens are never stored in audit payloads).

## 5. Double-Confirmation Anti-Replay Protocol

High-risk mutations require an explicit two-step confirmation flow:

1. Call `POST /admin/api/v1/confirm-challenges` with `{ action, target_ref, payload }`.
2. The server computes and returns `{ confirm_token, required_phrase, impact_summary, affected_tenants, rollback_guidance, expires_at_ms }`, binding the token cryptographically to the caller, action, target, and canonical JSON payload.
3. Submit the mutation with `{ confirm_token, confirm_phrase, idempotency_key }`.

Protected actions include:
- Tenant suspension (`tenant.suspend`) and deprovisioning (`tenant.deprovision`)
- Cluster maintenance pause/resume (`cluster.maintenance`)
- Cluster image upgrade/downgrade or scale-to-zero (`cluster.spec_update`)
- Cluster restore (`cluster.restore`)
- `AgiStackCubeSandbox` CR deletion (`cubesandbox.delete`)
- External sandbox force-termination (`sandbox.terminate`)

Tokens are single-use and expire promptly. Replaying any previously redeemed `(confirm_token, confirm_phrase, idempotency_key)` is rejected with `409 Conflict` (`confirm_replay`).

## 6. Quotas, Metering Disclosure, and Freshness

- **10 Quota Dimensions**: `TenantQuotaLimitsDto` governs `max_members`, `max_api_keys`, `max_sessions`, `max_ui_leases`, `max_concurrent_turns`, `max_concurrent_sandboxes`, `max_storage_bytes`, `max_monthly_model_tokens`, `max_sandbox_vcpu_millis`, and `max_sandbox_memory_mb`, with optimistic concurrency (`expected_revision`) and `enforce` or `audit_only` enforcement modes. Exceeded enforced quotas return `429 Too Many Requests` (`QUOTA_EXCEEDED`) on `agistack-host`, record reservations in `/admin/api/v1/tenants/{id}/reservations`, and emit metered records in `/admin/api/v1/tenants/{id}/ledger`.
- **Truthful Metering Disclosure (`QuotaMeteringSupport`)**: Each dimension in `TenantUsageSummaryDto` carries an explicit support indicator (`authoritative`, `estimated`, or `unsupported`) surfaced directly in the Admin Web SPA so operators never confuse uninstrumented dimensions with zero usage.
- **Explicit Telemetry Freshness (`FreshnessState`)**: Operator status, cluster Host metrics, and external sandbox provider health explicitly distinguish `fresh`, `stale`, and `unknown` states rather than fabricating healthy defaults when telemetry is unreachable.

## 7. Security Headers, Isolated `:9091/metrics`, and `Dockerfile.admin`

- **Strict Public Response Headers (`:8080`)**: Every response on the main router sets `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Content-Security-Policy: default-src 'self'; frame-ancestors 'none'; object-src 'none'; base-uri 'self'`, and `X-Request-Id`. All `/admin/api/*` responses also set `Cache-Control: no-store`. CORS is fail-closed unless `--cors-origins` is explicitly configured (wildcards are stripped).
- **Session Transport Note (Follow-Up)**: In v1, `@agistack/admin-web` holds the short-lived Admin bearer token in `sessionStorage` under strict CSP (`default-src 'self'`). Migrating Admin Portal browser authentication to `HttpOnly; Secure; SameSite=Strict` cookies with CSRF double-submit tokens is tracked as a planned security hardening follow-up.
- **Isolated Internal Metrics (`:9091`)**: `/metrics` and `/metrics/*` are explicitly rejected with `404 Not Found` on all HTTP methods on the public `:8080` listener (even when `--web-dist` SPA fallback is active). Prometheus metrics (`agistack_admin_*`) and internal `/healthz` / `/readyz` probes are served strictly on `--metrics-bind` (`127.0.0.1:9091` by default, or `0.0.0.0:9091` via container `ENV`).
- **Hardened Image (`Dockerfile.admin`)**:
  - Stage 1 (`node:26-slim`, `pnpm@12.30.1`): builds `@agistack/admin-web` with `--frozen-lockfile`.
  - Stage 2 (`rust:1.100.1-trixie`): compiles `agistack-admin-api --locked --release`.
  - Stage 3 (`debian:trixie-slim`): installs only `ca-certificates`, `curl`, and `tini`; copies `/srv/agistack/admin-web-dist` owned by `root:root` (`0755`/`0644`, read-only to runtime user); switches to numeric `USER 10001:10001`; configures `AGISTACK_ADMIN_BIND=0.0.0.0:8080` and `AGISTACK_ADMIN_METRICS_BIND=0.0.0.0:9091` via `ENV` (so `AgiStackAdminPortal` Operator overrides are never clobbered by hardcoded `CMD` flags); exposes `8080 9091`; runs `HEALTHCHECK` against `http://127.0.0.1:9091/healthz`; launches via `ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/agistack-admin-api"]` with `CMD ["--web-dist", "/srv/agistack/admin-web-dist"]`.

## 8. Local Development and Verification

### Build and Run Locally

```bash
# Build @agistack/admin-web SPA and agistack-admin-api binary
make build-admin

# Terminal 1: Start agistack-admin-api in-memory on :8080 with seeded dual-tenant fixture
SECRET_KEY="dev-local-admin-secret-key-at-least-32-bytes-long" \
  cargo run --locked -p agistack-admin-api -- \
  --in-memory --seed-dual-tenant-fixture \
  --bind 127.0.0.1:8080 --metrics-bind 127.0.0.1:9091

# Terminal 2: Start Vite dev server for @agistack/admin-web on :3001 (proxying /admin/api to :8080)
make dev-admin
```

In `--seed-dual-tenant-fixture` mode (strictly opt-in for dev/E2E, never enable in production), `apps/admin-api/src/seed.rs` seeds the following accounts with the fixed fixture password `AgistackTest!123` (`FIXTURE_DEFAULT_PASSWORD`):

| Email | Tenant | Tenant Role | Platform Role | Scope |
| --- | --- | --- | --- | --- |
| `superadmin@agistack.test` | `tenant-alpha` | `superadmin` | `PlatformSuperadmin` | All namespaces |
| `operator@agistack.test` | `tenant-alpha` | `admin` | `PlatformOperator` | `agistack-alpha` |
| `auditor@agistack.test` | `tenant-alpha` | `viewer` | `PlatformAuditor` | Read-only (all namespaces) |
| `alpha-admin@agistack.test` | `tenant-alpha` | `admin` | None (Host only) | `tenant-alpha` |
| `alpha-member@agistack.test` | `tenant-alpha` | `member` | None (Host only) | `tenant-alpha` |
| `beta-admin@agistack.test` | `tenant-beta` | `admin` | None (Host only) | `tenant-beta` |

### Unit and Compiled Live E2E Tests

```bash
# Run admin-api Rust tests + admin-web typecheck, Vitest unit suite, and production build
make test-admin

# Run live compiled dual-tenant isolation E2E against a disposable PostgreSQL 16 instance
docker run -d --name agistack-e2e-pg \
  -e POSTGRES_USER=agistack \
  -e POSTGRES_PASSWORD=agistack \
  -e POSTGRES_DB=agistack_e2e \
  -p 127.0.0.1:55432:5432 \
  postgres:16-alpine

TEST_DATABASE_URL="postgres://agistack:agistack@127.0.0.1:55432/agistack_e2e" \
  make test-admin-e2e

docker rm -f agistack-e2e-pg
```

`tests/e2e/admin_portal_isolation.mjs` launches compiled `target/debug/agistack-admin-api` (serving `apps/admin-web/dist`) and compiled `target/debug/agistack-host --profile cloud` sharing the same PG16 database and verifies all 6 end-to-end guarantees: dual-tenant isolation, 0-second live revocation (HTTP/WS/SSE/assets/superadmin demotion), Host `429 QUOTA_EXCEEDED` enforcement with reservations and usage ledger, double-confirmation `409` anti-replay, 3-tier RBAC and D-2 forwarding boundaries with redacted audit records, and SPA security headers + isolated `:9091/metrics`.

## 9. Physical Deployment Notes

- **Shared `SECRET_KEY` and Isolated `AGISTACK_VAULT_MASTER_KEY`**: Both `agistack-host` and `agistack-admin-api` must mount the same `SECRET_KEY` (>= 32 bytes) from your secret manager so signed sessions issued on either plane verify uniformly against `user_sessions`. Mount a dedicated 32-byte `AGISTACK_VAULT_MASTER_KEY` on `agistack-admin-api` for encrypting external provider API keys.
- **PostgreSQL 16 and Schema Migrations**: Run `agistack-host migrate` (or an Operator migration Job) before rolling out `agistack-host` with `AGISTACK_SKIP_AUTO_MIGRATE=1`. Avoid enabling `--auto-migrate` across multiple concurrent `agistack-admin-api` replicas in production.
- **Network Policy Isolation**: Expose only `:8080` through an internal corporate/VPN TLS Ingress or identity-aware proxy. Restrict `:9091` strictly to in-cluster Prometheus scraping and kubelet probes via Kubernetes `NetworkPolicy`.
- **CubeSandbox Compute Fleet**: Provision physical or nested-virtualization KVM/Firecracker/FUSE compute nodes outside Kubernetes and register the external or Operator-managed `cube-api` endpoint in the Admin Portal. Keep `--allowed-internal-hosts` restricted strictly to explicitly approved in-cluster service DNS names.
