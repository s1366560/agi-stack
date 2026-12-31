// Standalone dual-slot Wasm integration test for agistack.workflows:
// 1) Cross-tenant superadmin global definition registration (`shared_catalog:self`)
//    -> duplicate 409, non-superadmin 403, tenant member `GET /workflows` & `POST /workflows/{id}/run`,
//    and cross-tenant run isolation (404/409).
// 2) Background `?background=1` step-chained execution via `host.task.spawn`,
//    `GET /runs?session_id=...`, and `POST /runs/{id}/cancel`.
// 3) Uniform SQLite `[runtime.policy_retention]` `policy_in_use` enforcement blocking
//    a 3rd slot install while a V1 run is active, and unblocking once cancelled.
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { waitUntil } from './lib/env.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { allowLoopbackNetworkPolicy } from './lib/phase_mocks.mjs';
import {
  installLocalPluginAndWait,
  provisionTenantActors,
  startCloudWithSuperadmin,
} from './lib/scenario_helpers.mjs';
import { signedPackages } from './lib/signed_packages.mjs';
import { release } from './lib/stream_upgrade.mjs';

const WF = '/api/v1/p/agistack.workflows';

function buildPackages(kit) {
  const [first, second] = release(
    kit,
    'workflows',
    [['backend/src/policy.rs', 'const AGENT_PREFIX: &str = "";', 'const AGENT_PREFIX: &str = "v2: ";']],
    false,
  );
  const source = join(kit.stage, 'release-workflows');
  const manifest = join(source, 'agistack-plugin.toml');
  const next = readFileSync(manifest, 'utf8').replace(
    /^(version = "\d+\.\d+\.)(\d+)"/m,
    (_, base, n) => `${base}${Number(n) + 1}"`,
  );
  writeFileSync(manifest, next);
  const third = kit.pack('workflows', source, { cacheKey: 'workflows-standalone-third' });
  return { first, second, third };
}

test('standalone workflows enforce cross-tenant shared_catalog, background host.task, cancel, and policy_in_use', {
  timeout: 360000,
}, async t => {
  const kit = signedPackages();
  const mock = await startMockLlm();
  const { dataDir, workspaceDir, env } = kit.options;
  const hostOpts = { dataDir, workspaceDir, env, skipDefaultPlugins: true };
  t.after(async () => {
    await mock.close();
    kit.cleanup();
  });

  const { first, second, third } = buildPackages(kit);
  const { host, adminAuth } = await startCloudWithSuperadmin(t, { hostOpts });
  await allowLoopbackNetworkPolicy(host, adminAuth);
  await kit.install(host, ['llm-router', 'agent-runtime'], adminAuth);
  const v1Job = await installLocalPluginAndWait(host, first, { auth: adminAuth, acceptRisk: false });
  assert.equal(v1Job.status, 'done', v1Job.error);

  mock.setDefaultTurn({ text: 'Done' });
  assert.equal((await host.configureMockLlm(mock, { auth: adminAuth })).ok, true);

  const alpha = await provisionTenantActors(host, adminAuth, { tenantId: 'alpha', tenantName: 'Alpha' });
  const beta = await provisionTenantActors(host, adminAuth, { tenantId: 'beta', tenantName: 'Beta' });

  // 1) Cross-tenant global workflow registration via shared_catalog.
  const def = {
    id: 'global-shared',
    name: 'Global Shared Flow',
    steps: [
      { kind: 'agent_prompt', id: 'prep', prompt: 'Prepare {{input.item}}' },
      { kind: 'approval_gate', id: 'gate', prompt: 'Approve {{input.item}}?' },
    ],
  };

  // Non-superadmin tenant member cannot create global workflows.
  const memberCreate = await host.request('POST', `${WF}/workflows`, {
    auth: alpha.member.auth,
    json: def,
  });
  assert.equal(memberCreate.status, 403);

  // Superadmin registers global workflow; duplicate create returns 409.
  const created = await host.json('POST', `${WF}/workflows`, {
    auth: adminAuth,
    json: def,
  });
  assert.equal(created.id, 'global-shared');
  const dup = await host.request('POST', `${WF}/workflows`, {
    auth: adminAuth,
    json: def,
  });
  assert.equal(dup.status, 409);

  // Tenant alpha member sees the global workflow and runs it in their own session.
  const visible = await host.json('GET', `${WF}/workflows`, { auth: alpha.member.auth });
  assert.ok(visible.some(w => w.id === 'global-shared'), 'alpha member must see global workflow');

  const alphaSess = await host.createSession({ title: 'Alpha Member Run' }, alpha.member.auth);
  const run = await host.json('POST', `${WF}/workflows/global-shared/run`, {
    auth: alpha.member.auth,
    json: { session_id: alphaSess.session_id, input: { item: 'widget' } },
  });
  assert.equal(run.status, 'awaiting_approval');
  assert.equal(run.steps[0].status, 'completed');
  assert.equal(JSON.parse(run.steps[1].output).prompt, 'Approve widget?');

  // Cross-tenant isolation: beta member cannot inspect or cancel alpha's run.
  const betaSess = await host.createSession({ title: 'Beta Session' }, beta.member.auth);
  const crossGet = await host.request(
    'GET',
    `${WF}/workflows?session_id=${encodeURIComponent(alphaSess.session_id)}&run_id=${encodeURIComponent(run.run_id)}`,
    { auth: beta.member.auth },
  );
  assert.ok([403, 404].includes(crossGet.status), `expected 403/404, got ${crossGet.status}`);
  const crossCancel = await host.request('POST', `${WF}/runs/${encodeURIComponent(run.run_id)}/cancel`, {
    auth: beta.member.auth,
  });
  assert.equal(crossCancel.status, 404);

  // 2) Background `?background=1` via host.task.spawn + GET /runs + POST /runs/{id}/cancel.
  const bgRun = await host.json(
    'POST',
    `${WF}/workflows/global-shared/run?background=1`,
    {
      auth: beta.member.auth,
      json: { session_id: betaSess.session_id, input: { item: 'bg-job' } },
    },
  );
  assert.ok(bgRun.run_id, 'expected background run_id');
  assert.ok(['running', 'awaiting_approval'].includes(bgRun.status), `unexpected bg status ${bgRun.status}`);

  let settled = bgRun;
  await waitUntil(async () => {
    const list = await host.json(
      'GET',
      `${WF}/runs?session_id=${encodeURIComponent(betaSess.session_id)}`,
      { auth: beta.member.auth },
    );
    const found = list.find(r => r.run_id === bgRun.run_id);
    if (found && found.status === 'awaiting_approval') {
      settled = found;
      return true;
    }
    return false;
  }, { timeoutMs: 20000, label: 'background workflow run reaches awaiting_approval' });
  assert.equal(settled.steps.length, 2);
  assert.equal(settled.steps[0].status, 'completed');

  const cancelledBg = await host.json(
    'POST',
    `${WF}/runs/${encodeURIComponent(bgRun.run_id)}/cancel`,
    { auth: beta.member.auth },
  );
  assert.equal(cancelledBg.status, 'cancelled');

  // 3) Policy retention (`policy_in_use`): upgrade to V2 while alpha's V1 run is still awaiting_approval,
  //    then V3 must fail with `parallel_slots_busy`, and succeed once alpha cancels the V1 run.
  const v2Job = await installLocalPluginAndWait(host, second, { auth: adminAuth, acceptRisk: false });
  assert.equal(v2Job.status, 'done', v2Job.error);

  const busyJob = await installLocalPluginAndWait(host, third, { auth: adminAuth, acceptRisk: false });
  assert.equal(busyJob.status, 'failed');
  assert.match(busyJob.error, /parallel_slots_busy/);

  const cancelledAlpha = await host.json(
    'POST',
    `${WF}/runs/${encodeURIComponent(run.run_id)}/cancel`,
    { auth: alpha.member.auth },
  );
  assert.equal(cancelledAlpha.status, 'cancelled');

  const v3Job = await installLocalPluginAndWait(host, third, { auth: adminAuth, acceptRisk: false });
  assert.equal(v3Job.status, 'done', v3Job.error);
});
