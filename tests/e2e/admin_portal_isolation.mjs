// Live compiled dual-tenant isolation E2E for the SaaS Admin Portal (`agistack-admin-api`
// + `apps/admin-web/dist`) paired with `agistack-host --profile cloud` sharing one PG16 database.
//
// Proves all 6 end-to-end security and isolation guarantees:
//   1. Dual-tenant data isolation (tenant-alpha vs tenant-beta).
//   2. 0-second live revocation across HTTP, WebSocket, SSE, assets, and superadmin demotion.
//   3. Authoritative quota enforcement (`429 QUOTA_EXCEEDED` on Host + usage/ledger on Admin API).
//   4. Double-confirmation anti-replay (`409 Conflict` on replayed confirmation submission).
//   5. 3-tier RBAC (`PlatformAuditor` / `PlatformOperator` / `PlatformSuperadmin`) & D-2 forwarding
//      boundary, with redacted immutable audit log verification.
//   6. Admin SPA served on `:8080` with strict security headers and `/metrics` isolated to `:9091`.

import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";

import {
  adminLogin,
  allocatePort,
  apiJson,
  expectSseClosedWithoutLeaking,
  expectWsRejectedOnCommand,
  hostLogin,
  issueChallenge,
  mintAssetCookie,
  mintWsAndConnect,
  openSseAndReadConnected,
  spawnLogged,
  startMockCubeSandboxServer,
  startMockS3Server,
  stopChild,
  waitForHttpOk,
} from "./lib/admin_portal_harness.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..", "..");

const DATABASE_URL =
  process.env.TEST_DATABASE_URL || process.env.AGISTACK_TEST_DATABASE_URL || "";
// Matches FIXTURE_DEFAULT_PASSWORD in apps/admin-api/src/seed.rs.
const FIXTURE_PASSWORD = "AgistackTest!123";
const SHARED_SECRET =
  "agistack-e2e-shared-hmac-secret-key-at-least-48-bytes-long-012345";
const VAULT_MASTER_KEY =
  "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const MOCK_CUBE_API_KEY = "mock-cube-secret-api-key-9876543210";

const ADMIN_BIN = path.join(REPO_ROOT, "target", "debug", "agistack-admin-api");
const HOST_BIN = path.join(REPO_ROOT, "target", "debug", "agistack-host");
const WEB_DIST_DIR = path.join(REPO_ROOT, "apps", "admin-web", "dist");

describe("SaaS Admin Portal Live Dual-Tenant Isolation E2E", () => {
  let tmpDir = "";
  let s3Mock = null;
  let cubeMock = null;
  let adminProc = null;
  let hostProc = null;
  let adminUrl = "";
  let adminMetricsUrl = "";
  let hostUrl = "";

  let superadminToken = "";
  let operatorToken = "";
  let auditorToken = "";
  let alphaAdminUserId = "";
  let alphaMemberUserId = "";
  let betaAdminUserId = "";

  before(async () => {
    assert.ok(
      DATABASE_URL.startsWith("postgres://") || DATABASE_URL.startsWith("postgresql://"),
      "TEST_DATABASE_URL (or AGISTACK_TEST_DATABASE_URL) must be set to a live PostgreSQL 16 URL",
    );
    await fs.access(ADMIN_BIN);
    await fs.access(HOST_BIN);
    await fs.access(path.join(WEB_DIST_DIR, "index.html"));

    tmpDir = await fs.mkdtemp(path.join(os.tmpdir(), "agistack-admin-e2e-"));
    const dataDir = path.join(tmpDir, "host-data");
    const workspaceDir = path.join(tmpDir, "workspace");
    await fs.mkdir(dataDir, { recursive: true });
    await fs.mkdir(workspaceDir, { recursive: true });

    s3Mock = await startMockS3Server();
    cubeMock = await startMockCubeSandboxServer(MOCK_CUBE_API_KEY);

    const adminPort = await allocatePort();
    const adminMetricsPort = await allocatePort();
    const hostPort = await allocatePort();
    const hostMetricsPort = await allocatePort();

    adminUrl = `http://127.0.0.1:${adminPort}`;
    adminMetricsUrl = `http://127.0.0.1:${adminMetricsPort}`;
    hostUrl = `http://127.0.0.1:${hostPort}`;

    adminProc = spawnLogged(
      REPO_ROOT,
      ADMIN_BIN,
      [
        "--bind", `127.0.0.1:${adminPort}`,
        "--metrics-bind", `127.0.0.1:${adminMetricsPort}`,
        "--database-url", DATABASE_URL,
        "--auto-migrate",
        "--seed-dual-tenant-fixture",
        "--web-dist", WEB_DIST_DIR,
        "--allowed-internal-hosts", "127.0.0.1",
        "--host-url-override", hostUrl,
      ],
      {
        SECRET_KEY: SHARED_SECRET,
        AGISTACK_VAULT_MASTER_KEY: VAULT_MASTER_KEY,
        RUST_LOG: "info",
      },
      "agistack-admin-api",
    );
    await waitForHttpOk(`${adminMetricsUrl}/readyz`, adminProc);

    hostProc = spawnLogged(
      REPO_ROOT,
      HOST_BIN,
      [
        "--profile", "cloud",
        "--bind", `127.0.0.1:${hostPort}`,
        "--metrics-bind", `127.0.0.1:${hostMetricsPort}`,
        "--data-dir", dataDir,
        "--workspace", workspaceDir,
        "--skip-default-plugins",
      ],
      {
        DATABASE_URL,
        SECRET_KEY: SHARED_SECRET,
        AGISTACK_SKIP_AUTO_MIGRATE: "1",
        AGISTACK_S3_BUCKET: "agistack-e2e-bucket",
        AGISTACK_S3_ENDPOINT: s3Mock.url,
        AGISTACK_S3_REGION: "us-east-1",
        AGISTACK_S3_ACCESS_KEY: "e2e-access-key",
        AGISTACK_S3_SECRET_KEY: "e2e-secret-key",
        AGISTACK_S3_FORCE_PATH_STYLE: "true",
        RUST_LOG: "info",
      },
      "agistack-host",
    );
    await waitForHttpOk(`${hostUrl}/ready`, hostProc);

    superadminToken = (await adminLogin(adminUrl, "superadmin@agistack.test", FIXTURE_PASSWORD)).access_token;
    operatorToken = (await adminLogin(adminUrl, "operator@agistack.test", FIXTURE_PASSWORD)).access_token;
    auditorToken = (await adminLogin(adminUrl, "auditor@agistack.test", FIXTURE_PASSWORD)).access_token;

    const usersRes = await apiJson(adminUrl, "/admin/api/v1/users", { token: superadminToken });
    assert.equal(usersRes.status, 200);
    const byEmail = new Map(usersRes.json.map((u) => [u.email, u.id]));
    alphaAdminUserId = byEmail.get("alpha-admin@agistack.test") || "";
    alphaMemberUserId = byEmail.get("alpha-member@agistack.test") || "";
    betaAdminUserId = byEmail.get("beta-admin@agistack.test") || "";
    assert.ok(alphaAdminUserId && alphaMemberUserId && betaAdminUserId);
  });

  after(async () => {
    await stopChild(hostProc);
    await stopChild(adminProc);
    await new Promise((r) => (s3Mock ? s3Mock.server.close(r) : r()));
    await new Promise((r) => (cubeMock ? cubeMock.server.close(r) : r()));
    if (tmpDir) await fs.rm(tmpDir, { recursive: true, force: true });
  });

  it("1. enforces strict dual-tenant isolation between tenant-alpha and tenant-beta", async () => {
    const alphaLogin = await hostLogin(hostUrl, "alpha-admin@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");
    const betaLogin = await hostLogin(hostUrl, "beta-admin@agistack.test", FIXTURE_PASSWORD, "tenant-beta");

    const alphaTenants = await apiJson(hostUrl, "/api/v1/tenants", { token: alphaLogin.access_token });
    assert.equal(alphaTenants.status, 200);
    assert.deepEqual(alphaTenants.json.map((t) => t.id), ["tenant-alpha"]);

    const betaTenants = await apiJson(hostUrl, "/api/v1/tenants", { token: betaLogin.access_token });
    assert.equal(betaTenants.status, 200);
    assert.deepEqual(betaTenants.json.map((t) => t.id), ["tenant-beta"]);

    const alphaUsers = await apiJson(hostUrl, "/api/v1/users", { token: alphaLogin.access_token });
    assert.equal(alphaUsers.status, 200);
    assert.equal(alphaUsers.json.some((u) => u.email === "beta-admin@agistack.test"), false);

    assert.equal((await apiJson(hostUrl, "/api/v1/tenants/tenant-beta/members", { token: alphaLogin.access_token })).status, 403);
    assert.equal((await apiJson(hostUrl, "/api/v1/tenants/tenant-alpha/members", { token: betaLogin.access_token })).status, 403);

    const alphaKeyRes = await apiJson(hostUrl, "/api/v1/auth/api-keys", {
      method: "POST",
      token: alphaLogin.access_token,
      body: { label: "alpha-isolation-key", role: "member" },
    });
    assert.equal(alphaKeyRes.status, 200, alphaKeyRes.text);

    const betaKeysList = await apiJson(hostUrl, "/api/v1/auth/api-keys", { token: betaLogin.access_token });
    assert.equal(betaKeysList.status, 200);
    assert.equal(betaKeysList.json.some((k) => k.id === alphaKeyRes.json.key_id), false);

    const crossRevoke = await apiJson(
      hostUrl,
      `/api/v1/auth/api-keys/${encodeURIComponent(alphaKeyRes.json.key_id)}`,
      { method: "DELETE", token: betaLogin.access_token },
    );
    assert.equal(crossRevoke.status, 404);

    // Non-platform tenant admins cannot sign into Admin Portal.
    const deniedAdminLogin = await apiJson(adminUrl, "/admin/api/v1/auth/login", {
      method: "POST",
      body: { email: "alpha-admin@agistack.test", password: FIXTURE_PASSWORD, tenant_id: "tenant-alpha" },
    });
    assert.equal(deniedAdminLogin.status, 403);

    const cleanupKey = await apiJson(
      hostUrl,
      `/api/v1/auth/api-keys/${encodeURIComponent(alphaKeyRes.json.key_id)}`,
      { method: "DELETE", token: alphaLogin.access_token },
    );
    assert.equal(cleanupKey.status, 200);
  });

  it("2. enforces 0-second live revocation across HTTP, WS, SSE, assets, and superadmin demotion", async () => {
    const superHostLogin = await hostLogin(hostUrl, "superadmin@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");

    // 2a. Session revocation terminates alpha-admin HTTP, WS, SSE, and asset cookie immediately.
    const adminHostLogin = await hostLogin(hostUrl, "alpha-admin@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");
    const activeSessions = await apiJson(
      adminUrl,
      `/admin/api/v1/sessions?user_id=${encodeURIComponent(alphaAdminUserId)}`,
      { token: superadminToken },
    );
    assert.equal(activeSessions.status, 200);
    const latestSession = activeSessions.json.find((s) => s.active);
    assert.ok(latestSession, "expected active session row for alpha-admin");

    const ws1 = await mintWsAndConnect(hostUrl, adminHostLogin.access_token);
    const sse1 = await openSseAndReadConnected(hostUrl, adminHostLogin.access_token, "e2e.*");
    const assetCookie1 = await mintAssetCookie(hostUrl, adminHostLogin.access_token);

    const preCombo = await fetch(`${hostUrl}/api/v1/plugins/combo.mjs?entries=nonexistent@0`, {
      headers: { cookie: assetCookie1 },
    });
    assert.equal(preCombo.status, 404);

    const revokeRes = await apiJson(
      adminUrl,
      `/admin/api/v1/sessions/${encodeURIComponent(latestSession.session_id)}/revoke`,
      { method: "POST", token: superadminToken },
    );
    assert.equal(revokeRes.status, 200);

    assert.equal((await apiJson(hostUrl, "/api/v1/auth/me", { token: adminHostLogin.access_token })).status, 401);
    assert.equal(
      (await fetch(`${hostUrl}/api/v1/plugins/combo.mjs?entries=nonexistent@0`, { headers: { cookie: assetCookie1 } })).status,
      401,
    );
    const ws1Closed = await expectWsRejectedOnCommand(ws1, { type: "subscribe", session_id: "e2e-session-revoked" });
    assert.ok(ws1Closed.messages.join(" ").toLowerCase().includes("revok") || ws1Closed.code !== 1000);

    const pub1 = await apiJson(hostUrl, "/api/v1/events/publish", {
      method: "POST",
      token: superHostLogin.access_token,
      body: { topic: "e2e.revocation", payload: { secret: "must-not-deliver-session" } },
    });
    assert.equal(pub1.status, 200);
    await expectSseClosedWithoutLeaking(sse1, "must-not-deliver-session", 5000);

    // 2b. Disabling alpha-member revokes active HTTP, WS, and asset cookie immediately.
    const memberLogin = await hostLogin(hostUrl, "alpha-member@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");
    const wsMember = await mintWsAndConnect(hostUrl, memberLogin.access_token);
    const memberCookie = await mintAssetCookie(hostUrl, memberLogin.access_token);

    const disableRes = await apiJson(adminUrl, `/admin/api/v1/users/${encodeURIComponent(alphaMemberUserId)}`, {
      method: "PATCH",
      token: superadminToken,
      body: { is_active: false },
    });
    assert.equal(disableRes.status, 200);
    assert.equal(disableRes.json.is_active, false);

    assert.equal((await apiJson(hostUrl, "/api/v1/auth/me", { token: memberLogin.access_token })).status, 401);
    assert.equal(
      (await fetch(`${hostUrl}/api/v1/plugins/combo.mjs?entries=nonexistent@0`, { headers: { cookie: memberCookie } })).status,
      401,
    );
    await expectWsRejectedOnCommand(wsMember, { type: "subscribe", session_id: "e2e-user-disabled" });

    assert.equal(
      (await apiJson(adminUrl, `/admin/api/v1/users/${encodeURIComponent(alphaMemberUserId)}`, {
        method: "PATCH",
        token: superadminToken,
        body: { is_active: true },
      })).status,
      200,
    );

    // 2c. Double-confirmed tenant-alpha suspension blocks alpha HTTP/API-Key/WS/SSE/assets while tenant-beta stays healthy.
    const alphaLogin2 = await hostLogin(hostUrl, "alpha-admin@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");
    const betaLogin2 = await hostLogin(hostUrl, "beta-admin@agistack.test", FIXTURE_PASSWORD, "tenant-beta");
    const alphaSuspendKey = await apiJson(hostUrl, "/api/v1/auth/api-keys", {
      method: "POST",
      token: alphaLogin2.access_token,
      body: { label: "alpha-suspend-probe", role: "member" },
    });
    assert.equal(alphaSuspendKey.status, 200, alphaSuspendKey.text);
    const preKeyProbe = await apiJson(hostUrl, "/api/v1/auth/me", {
      headers: { "x-api-key": alphaSuspendKey.json.plaintext_key },
    });
    assert.equal(preKeyProbe.status, 200);

    const wsAlpha2 = await mintWsAndConnect(hostUrl, alphaLogin2.access_token);
    const sseAlpha2 = await openSseAndReadConnected(hostUrl, alphaLogin2.access_token, "e2e.*");
    const alphaCookie2 = await mintAssetCookie(hostUrl, alphaLogin2.access_token);

    const suspendChallenge = await issueChallenge(adminUrl, superadminToken, {
      action: "tenant.suspend",
      target_ref: "tenant-alpha",
      payload: { status: "suspended" },
    });
    const suspendRes = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha", {
      method: "PATCH",
      token: superadminToken,
      body: {
        status: "suspended",
        confirm_token: suspendChallenge.confirm_token,
        confirm_phrase: suspendChallenge.required_phrase,
        idempotency_key: `suspend-alpha-${Date.now()}`,
      },
    });
    assert.equal(suspendRes.status, 200);
    assert.equal(suspendRes.json.status, "suspended");

    try {
      // API key (not session-bound) hits tenant_suspended directly with 403.
      const postKeyProbe = await apiJson(hostUrl, "/api/v1/auth/me", {
        headers: { "x-api-key": alphaSuspendKey.json.plaintext_key },
      });
      assert.equal(postKeyProbe.status, 403, `Expected 403 tenant_suspended for API key, got ${postKeyProbe.status} ${postKeyProbe.text}`);

      // Session-bound JWT, asset cookie, new SSE, and fresh login are all rejected immediately (401/403).
      const alphaMeAfterSuspend = await apiJson(hostUrl, "/api/v1/auth/me", { token: alphaLogin2.access_token });
      assert.ok(alphaMeAfterSuspend.status === 401 || alphaMeAfterSuspend.status === 403);
      const alphaComboAfterSuspend = await fetch(`${hostUrl}/api/v1/plugins/combo.mjs?entries=nonexistent@0`, { headers: { cookie: alphaCookie2 } });
      assert.ok(alphaComboAfterSuspend.status === 401 || alphaComboAfterSuspend.status === 403);
      const alphaNewSseAfterSuspend = await fetch(`${hostUrl}/api/v1/events/stream?topics=e2e.*`, { headers: { authorization: `Bearer ${alphaLogin2.access_token}` } });
      assert.ok(alphaNewSseAfterSuspend.status === 401 || alphaNewSseAfterSuspend.status === 403);
      const freshAlphaLogin = await apiJson(hostUrl, "/api/v1/auth/login", {
        method: "POST",
        body: { email: "alpha-admin@agistack.test", password: FIXTURE_PASSWORD, tenant_id: "tenant-alpha" },
      });
      assert.ok(freshAlphaLogin.status === 401 || freshAlphaLogin.status === 403);

      await expectWsRejectedOnCommand(wsAlpha2, { type: "subscribe", session_id: "e2e-tenant-suspended" });
      await expectSseClosedWithoutLeaking(sseAlpha2, "should-never-appear", 22000);
      assert.equal((await apiJson(hostUrl, "/api/v1/auth/me", { token: betaLogin2.access_token })).status, 200);
    } finally {
      // PlatformSuperadmin retains Admin Portal login even when home tenant is suspended.
      superadminToken = (await adminLogin(adminUrl, "superadmin@agistack.test", FIXTURE_PASSWORD)).access_token;
      const reactivateRes = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha", {
        method: "PATCH",
        token: superadminToken,
        body: { status: "active" },
      });
      assert.equal(reactivateRes.status, 200);
      operatorToken = (await adminLogin(adminUrl, "operator@agistack.test", FIXTURE_PASSWORD)).access_token;
      auditorToken = (await adminLogin(adminUrl, "auditor@agistack.test", FIXTURE_PASSWORD)).access_token;
      // Clean up temporary probe API key via Admin API so Scenario 3 starts with 0 active keys.
      await apiJson(adminUrl, `/admin/api/v1/api-keys/${encodeURIComponent(alphaSuspendKey.json.key_id)}/revoke`, {
        method: "POST",
        token: superadminToken,
      });
    }

    // 2d. Promoting and revoking PlatformSuperadmin takes effect at 0s on existing Host JWT.
    assert.equal(
      (await apiJson(adminUrl, `/admin/api/v1/platform-roles/${encodeURIComponent(betaAdminUserId)}`, {
        method: "PUT",
        token: superadminToken,
        body: { role: "platform_superadmin", allowed_namespaces: [] },
      })).status,
      200,
    );
    const betaPromotedLogin = await hostLogin(hostUrl, "beta-admin@agistack.test", FIXTURE_PASSWORD, "tenant-beta");
    assert.equal(
      (await apiJson(hostUrl, "/api/v1/events/publish", {
        method: "POST",
        token: betaPromotedLogin.access_token,
        body: { topic: "e2e.promoted", payload: { ok: true } },
      })).status,
      200,
    );

    assert.equal(
      (await apiJson(adminUrl, `/admin/api/v1/platform-roles/${encodeURIComponent(betaAdminUserId)}`, {
        method: "DELETE",
        token: superadminToken,
      })).status,
      200,
    );
    assert.equal(
      (await apiJson(hostUrl, "/api/v1/events/publish", {
        method: "POST",
        token: betaPromotedLogin.access_token,
        body: { topic: "e2e.demoted", payload: { ok: false } },
      })).status,
      403,
    );
  });

  it("3. enforces tenant quotas on Host (429 QUOTA_EXCEEDED) and records usage ledger", async () => {
    const quotaBefore = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha/quota", { token: superadminToken });
    assert.equal(quotaBefore.status, 200);

    const tightenRes = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha/quota", {
      method: "PUT",
      token: superadminToken,
      body: {
        expected_revision: quotaBefore.json.revision,
        enforcement_mode: "enforce",
        limits: { ...quotaBefore.json.limits, max_api_keys: 1, max_monthly_model_tokens: 10000 },
      },
    });
    assert.equal(tightenRes.status, 200, tightenRes.text);

    let createdKeyId = "";
    try {
      const alphaLogin = await hostLogin(hostUrl, "alpha-admin@agistack.test", FIXTURE_PASSWORD, "tenant-alpha");
      const firstKey = await apiJson(hostUrl, "/api/v1/auth/api-keys", {
        method: "POST",
        token: alphaLogin.access_token,
        body: { label: "quota-key-1", role: "member" },
      });
      assert.equal(firstKey.status, 200, firstKey.text);
      createdKeyId = firstKey.json.key_id;

      const secondKey = await apiJson(hostUrl, "/api/v1/auth/api-keys", {
        method: "POST",
        token: alphaLogin.access_token,
        body: { label: "quota-key-2", role: "member" },
      });
      assert.equal(secondKey.status, 429, `Expected 429 QUOTA_EXCEEDED, got ${secondKey.status} ${secondKey.text}`);
      assert.match(secondKey.text, /quota/i);

      const usageRes = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha/usage", { token: superadminToken });
      assert.equal(usageRes.status, 200);
      const apiKeysDim = usageRes.json.items.find((d) => d.dimension === "api_keys");
      assert.ok(apiKeysDim && apiKeysDim.support === "authoritative" && apiKeysDim.limit === 1 && apiKeysDim.used >= 1);

      const reservationsRes = await apiJson(
        adminUrl,
        "/admin/api/v1/tenants/tenant-alpha/reservations?active_only=false",
        { token: superadminToken },
      );
      assert.equal(reservationsRes.status, 200);
      assert.ok(
        reservationsRes.json.some((r) => r.dimension === "api_keys" && r.state === "committed"),
        `expected committed api_keys reservation, got: ${reservationsRes.text}`,
      );

      const ledgerRes = await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha/ledger?limit=20", { token: superadminToken });
      assert.equal(ledgerRes.status, 200);
      assert.ok(Array.isArray(ledgerRes.json));
    } finally {
      if (createdKeyId) {
        await apiJson(adminUrl, `/admin/api/v1/api-keys/${encodeURIComponent(createdKeyId)}/revoke`, {
          method: "POST",
          token: superadminToken,
        });
      }
      await apiJson(adminUrl, "/admin/api/v1/tenants/tenant-alpha/quota", {
        method: "PUT",
        token: superadminToken,
        body: {
          expected_revision: tightenRes.json.revision,
          enforcement_mode: quotaBefore.json.enforcement_mode,
          limits: quotaBefore.json.limits,
        },
      });
    }
  });

  it("4. enforces double-confirmation anti-replay (409 Conflict)", async () => {
    const challenge = await issueChallenge(adminUrl, superadminToken, {
      action: "cluster.maintenance",
      target_ref: "agistack-alpha/cluster-alpha",
      payload: { paused: true, force_resume_token: null },
    });
    const body = {
      paused: true,
      force_resume_token: null,
      confirm: {
        confirm_token: challenge.confirm_token,
        confirm_phrase: challenge.required_phrase,
        idempotency_key: `maint-replay-test-${Date.now()}`,
      },
    };

    const first = await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/maintenance", {
      method: "POST",
      token: superadminToken,
      body,
    });
    assert.equal(first.status, 200, first.text);

    const replay = await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/maintenance", {
      method: "POST",
      token: superadminToken,
      body,
    });
    assert.equal(replay.status, 409, `Expected 409 anti-replay, got ${replay.status} ${replay.text}`);

    const resumeChallenge = await issueChallenge(adminUrl, superadminToken, {
      action: "cluster.maintenance",
      target_ref: "agistack-alpha/cluster-alpha",
      payload: { paused: false, force_resume_token: null },
    });
    const resumed = await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/maintenance", {
      method: "POST",
      token: superadminToken,
      body: {
        paused: false,
        force_resume_token: null,
        confirm: {
          confirm_token: resumeChallenge.confirm_token,
          confirm_phrase: resumeChallenge.required_phrase,
          idempotency_key: `maint-resume-${Date.now()}`,
        },
      },
    });
    assert.equal(resumed.status, 200, resumed.text);
  });

  it("5. enforces 3-tier RBAC, D-2 forwarding boundary, and redacted audit trail", async () => {
    assert.equal((await apiJson(adminUrl, "/admin/api/v1/overview", { token: auditorToken })).status, 200);
    assert.equal(
      (await apiJson(adminUrl, "/admin/api/v1/tenants", {
        method: "POST",
        token: auditorToken,
        body: { id: "tenant-auditor-blocked", name: "Blocked", tier: "standard" },
      })).status,
      403,
    );
    assert.equal(
      (await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/backups", {
        method: "POST",
        token: auditorToken,
        body: { idempotency_key: "auditor-denied" },
      })).status,
      403,
    );

    const regProvider = await apiJson(adminUrl, "/admin/api/v1/providers", {
      method: "POST",
      token: superadminToken,
      body: {
        provider_id: "cube-e2e-mock",
        kind: "cube_sandbox",
        display_name: "E2E Mock CubeSandbox",
        endpoint_url: cubeMock.url,
        domain: "e2e.cubesandbox.local",
        api_key: MOCK_CUBE_API_KEY,
        enabled: true,
      },
    });
    assert.equal(regProvider.status, 200, regProvider.text);
    assert.equal(regProvider.json.has_credentials, true);

    const opBackup = await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/backups", {
      method: "POST",
      token: operatorToken,
      body: { idempotency_key: `op-backup-${Date.now()}` },
    });
    assert.equal(opBackup.status, 200, opBackup.text);

    const opSync = await apiJson(adminUrl, "/admin/api/v1/providers/cube-e2e-mock/sync-templates", {
      method: "POST",
      token: operatorToken,
    });
    assert.equal(opSync.status, 200, opSync.text);
    assert.equal(opSync.json.length, 1);

    const opReconcile = await apiJson(adminUrl, "/admin/api/v1/providers/cube-e2e-mock/reconcile", {
      method: "POST",
      token: operatorToken,
    });
    assert.equal(opReconcile.status, 200, opReconcile.text);
    assert.equal(opReconcile.json.orphan_count, 1);

    assert.equal(
      (await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-beta/cluster-beta/backups", {
        method: "POST",
        token: operatorToken,
        body: { idempotency_key: "op-beta-denied" },
      })).status,
      403,
    );
    assert.equal(
      (await apiJson(adminUrl, `/admin/api/v1/platform-roles/${encodeURIComponent(alphaMemberUserId)}`, {
        method: "PUT",
        token: operatorToken,
        body: { role: "platform_auditor", allowed_namespaces: [] },
      })).status,
      403,
    );
    assert.equal(
      (await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward", {
        method: "POST",
        token: operatorToken,
        body: { method: "POST", path: "/api/v1/plugins/agistack.nonexistent/enable", body: {} },
      })).status,
      403,
    );

    const superForward = await apiJson(
      adminUrl,
      "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins/forward",
      {
        method: "POST",
        token: superadminToken,
        body: { method: "POST", path: "/api/v1/plugins/agistack.nonexistent/enable", body: {} },
      },
    );
    assert.equal(superForward.status, 200, superForward.text);
    assert.notEqual(superForward.json.upstream_status, 401);
    assert.notEqual(superForward.json.upstream_status, 403);

    assert.equal((await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/plugins", { token: auditorToken })).status, 200);
    assert.equal((await apiJson(adminUrl, "/admin/api/v1/clusters/agistack-alpha/cluster-alpha/workspaces", { token: auditorToken })).status, 200);

    const auditRes = await apiJson(adminUrl, "/admin/api/v1/audit?limit=100", { token: auditorToken });
    assert.equal(auditRes.status, 200);
    const actions = new Set(auditRes.json.events.map((ev) => ev.action));
    assert.ok(actions.has("admin.providers.register"));
    assert.ok(actions.has("admin.host.plugins.forward"));
    assert.ok(actions.has("cluster.backup"));
    assert.ok(actions.has("tenant.suspend"));
    assert.equal(auditRes.text.includes(MOCK_CUBE_API_KEY), false, "audit log must never leak provider API key");
    assert.equal(auditRes.text.includes(FIXTURE_PASSWORD), false, "audit log must never leak passwords");
  });

  it("6. serves Admin SPA on main port with strict security headers and isolates /metrics to :9091", async () => {
    const spaResp = await fetch(`${adminUrl}/`);
    assert.equal(spaResp.status, 200);
    const html = await spaResp.text();
    assert.match(html, /<!doctype html>/i);
    assert.match(html, /SaaS Admin Portal/);
    assert.equal(spaResp.headers.get("x-content-type-options"), "nosniff");
    assert.equal(spaResp.headers.get("x-frame-options"), "DENY");
    assert.equal(spaResp.headers.get("referrer-policy"), "no-referrer");
    assert.match(spaResp.headers.get("content-security-policy") || "", /default-src 'self'/);

    const fallbackResp = await fetch(`${adminUrl}/clusters`);
    assert.equal(fallbackResp.status, 200);
    assert.match(await fallbackResp.text(), /SaaS Admin Portal/);

    assert.equal((await fetch(`${adminUrl}/metrics`)).status, 404);
    assert.equal((await fetch(`${adminUrl}/metrics/`)).status, 404);
    assert.equal((await fetch(`${adminUrl}/metrics/extra`)).status, 404);

    const internalMetrics = await fetch(`${adminMetricsUrl}/metrics`);
    assert.equal(internalMetrics.status, 200);
    assert.match(await internalMetrics.text(), /agistack_admin_/);
    assert.equal((await fetch(`${adminMetricsUrl}/healthz`)).status, 200);
  });
});
