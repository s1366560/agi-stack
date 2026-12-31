// Standalone process-v2 Wasm integration test for agistack.orchestration:
// 1) Owner-scoped schedules (same-tenant owner vs member isolation + cross-tenant 403).
// 2) KV goals (`goal:v2:{sid}` validated against `session_identity`, `prompt.assemble`
//    `runtime_reminder` delivery, and hiding stale goals after delete + recreate).
// 3) PluginPrivate session hiding across goals and schedules.
// 4) Cross-user `agent.session.deleted` triggering `timer_cancel_by_session`.
import assert from 'node:assert/strict';
import fsp from 'node:fs/promises';
import { DatabaseSync } from 'node:sqlite';
import path from 'node:path';
import test from 'node:test';
import { createEphemeralDirs, waitUntil } from './lib/env.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { allowLoopbackNetworkPolicy } from './lib/phase_mocks.mjs';
import {
  installLocalPluginAndWait,
  provisionTenantActors,
  startCloudWithSuperadmin,
} from './lib/scenario_helpers.mjs';
import { signedPackages } from './lib/signed_packages.mjs';

const AGENT = '/api/v1/p/agistack.agent-runtime';
const ORCH = '/api/v1/p/agistack.orchestration';

async function installPrivateSessionOpener(host, auth, kit) {
  const id = 'e2e.private-opener';
  const dirs = await createEphemeralDirs('agistack-private-opener-');
  try {
    const root = dirs.workspaceDir;
    await fsp.mkdir(path.join(root, 'backend'), { recursive: true });
    await fsp.writeFile(
      path.join(root, 'agistack-plugin.json'),
      JSON.stringify({
        schema_version: '2.1',
        id,
        name: 'Private Session Fixture',
        version: '1.0.0',
        runtime: { kind: 'wasm_js', entry: 'backend/entry.mjs' },
        permissions: {
          required: ['route:register:/open', 'event:request:agent.command.open_private'],
          declares: [{ id: `${id}:open`, description: 'Open private session', default_roles: ['owner', 'member'] }],
        },
        routes: [{ method: 'POST', path: '/open', auth: 'required', permission: `${id}:open` }],
      }),
    );
    await fsp.writeFile(
      path.join(root, 'backend/entry.mjs'),
      `async function handleRoute(request) {
        const res = await host.events.request('agent.command.open_private', {
          session_id: request.body.session_id,
        });
        return { status: 200, body: res };
      }`,
    );
    const pkg = kit.pack('private-opener', root, { prebuilt: true });
    const task = await installLocalPluginAndWait(host, pkg, { auth, acceptRisk: false });
    assert.equal(task.status, 'done', task.error);
  } finally {
    await dirs.cleanup();
  }
}

function readActiveTimers(db, sessionId) {
  const rows = db
    .prepare('SELECT body FROM plugin_journal_state WHERE plugin_id = ?')
    .all('host.timer:agistack.orchestration');
  const matching = [];
  for (const row of rows) {
    const book = JSON.parse(row.body);
    for (const rec of Object.values(book.timers || {})) {
      if (rec.session_id === sessionId) {
        matching.push(rec);
      }
    }
  }
  return matching;
}

test('standalone orchestration enforces owner schedules, KV goals, private session hiding, and cross-user delete timer cancellation', {
  timeout: 300000,
}, async t => {
  const kit = signedPackages();
  const mock = await startMockLlm();
  const { dataDir, workspaceDir, env } = kit.options;
  const hostOpts = { dataDir, workspaceDir, env, skipDefaultPlugins: true };
  let db;
  t.after(async () => {
    db?.close();
    await mock.close();
    kit.cleanup();
  });

  const { host, adminAuth } = await startCloudWithSuperadmin(t, { hostOpts });
  await allowLoopbackNetworkPolicy(host, adminAuth);
  await kit.install(host, ['llm-router', 'agent-runtime', 'orchestration'], adminAuth);
  await installPrivateSessionOpener(host, adminAuth, kit);

  const cfg = await host.configureMockLlm(mock, { auth: adminAuth });
  assert.equal(cfg.ok, true);

  const alpha = await provisionTenantActors(host, adminAuth, { tenantId: 'alpha', tenantName: 'Alpha' });
  const beta = await provisionTenantActors(host, adminAuth, { tenantId: 'beta', tenantName: 'Beta' });

  db = new DatabaseSync(path.join(dataDir, 'agistack.db'));
  db.exec('PRAGMA busy_timeout=5000');

  // 1) Owner-scoped schedules: owner vs member isolation in same tenant + cross-tenant 403.
  const sharedSid = 'alpha-shared-sched';
  await host.createSession({ session_id: sharedSid, title: 'Alpha Shared' }, alpha.owner.auth);
  const createdSched = await host.json('POST', `${ORCH}/schedules`, {
    auth: alpha.owner.auth,
    json: {
      scope_id: sharedSid,
      title: 'Owner private schedule',
      kind: 'after',
      after_seconds: 120,
      prompt: 'owner check',
    },
  });
  assert.ok(createdSched.id, 'expected schedule id');

  const ownerList = await host.json('GET', `${ORCH}/schedules?scope=${sharedSid}`, { auth: alpha.owner.auth });
  assert.equal(ownerList.length, 1);
  assert.equal(ownerList[0].id, createdSched.id);

  // Same-tenant member has their own empty owner journal -> does not see owner's schedule.
  const memberList = await host.json('GET', `${ORCH}/schedules?scope=${sharedSid}`, { auth: alpha.member.auth });
  assert.deepEqual(memberList, []);

  // Cross-tenant access to scope or tenant scope is rejected with 403.
  const crossScope = await host.request('GET', `${ORCH}/schedules?scope=${sharedSid}`, { auth: beta.owner.auth });
  assert.equal(crossScope.status, 403);
  const crossTenantScope = await host.request('GET', `${ORCH}/schedules?scope=tenant:alpha`, { auth: beta.owner.auth });
  assert.equal(crossTenantScope.status, 403);
  const crossCreate = await host.request('POST', `${ORCH}/schedules`, {
    auth: beta.owner.auth,
    json: { scope_id: sharedSid, title: 'Cross', kind: 'after', after_seconds: 60, prompt: 'nope' },
  });
  assert.equal(crossCreate.status, 403);

  // 2) KV goals (`goal:v2:{sid}`): tool set, prompt.assemble runtime_reminder, cross-tenant deny,
  //    and delete + recreate hides stale goal.
  const goalSid = 'alpha-goal-lifecycle';
  await host.createSession({ session_id: goalSid, title: 'Goal Lifecycle' }, alpha.owner.auth);
  mock.enqueueTurns([
    {
      toolCalls: [{
        id: 'goal-1',
        name: 'goal_set',
        arguments: {
          title: 'Ship standalone orchestration',
          acceptance_criteria: ['Zero host adapter', 'Durable timer parity'],
        },
      }],
    },
    { text: 'Goal recorded.' },
    { text: 'Reminder received.' },
  ]);

  const turn1 = await host.request('POST', `${AGENT}/sessions/${goalSid}/messages`, {
    auth: alpha.owner.auth,
    json: { message: 'Record our goal' },
  });
  assert.equal(turn1.status, 200, turn1.text);

  const savedGoal = await host.json('GET', `${ORCH}/goals/${goalSid}`, { auth: alpha.owner.auth });
  assert.equal(savedGoal?.title, 'Ship standalone orchestration');
  assert.deepEqual(savedGoal?.acceptance_criteria, ['Zero host adapter', 'Durable timer parity']);

  // Second turn must include the active goal via `prompt.assemble` (`runtime_reminder`).
  const beforeRequests = mock.requests.length;
  const turn2 = await host.request('POST', `${AGENT}/sessions/${goalSid}/messages`, {
    auth: alpha.owner.auth,
    json: { message: 'Check active goal' },
  });
  assert.equal(turn2.status, 200, turn2.text);
  const turn2Prompt = JSON.stringify(mock.requests.slice(beforeRequests));
  assert.ok(
    turn2Prompt.includes('Ship standalone orchestration'),
    'expected prompt.assemble runtime_reminder to inject active goal',
  );

  const crossGoal = await host.request('GET', `${ORCH}/goals/${goalSid}`, { auth: beta.owner.auth });
  assert.equal(crossGoal.status, 403);

  // Deleting and recreating the same session ID must not leak the previous goal.
  const delGoalRes = await host.json('DELETE', `${AGENT}/sessions/${goalSid}`, { auth: alpha.owner.auth });
  assert.equal(delGoalRes.deleted, true);
  await host.createSession({ session_id: goalSid, title: 'Recreated Goal Session' }, alpha.owner.auth);
  const recreatedGoal = await host.json('GET', `${ORCH}/goals/${goalSid}`, { auth: alpha.owner.auth });
  assert.equal(recreatedGoal, null);

  // 3) PluginPrivate session hiding: invisible to orchestration schedules and goals.
  const privateSid = 'alpha-plugin-private';
  const opened = await host.json('POST', '/api/v1/p/e2e.private-opener/open', {
    auth: alpha.owner.auth,
    json: { session_id: privateSid },
  });
  assert.equal(opened.opened, true);

  const privGoal = await host.request('GET', `${ORCH}/goals/${privateSid}`, { auth: alpha.owner.auth });
  assert.equal(privGoal.status, 404);
  const privSchedGet = await host.request('GET', `${ORCH}/schedules?scope=${privateSid}`, { auth: alpha.owner.auth });
  assert.equal(privSchedGet.status, 404);
  const privSchedPost = await host.request('POST', `${ORCH}/schedules`, {
    auth: alpha.owner.auth,
    json: { scope_id: privateSid, title: 'Private', kind: 'after', after_seconds: 60, prompt: 'hidden' },
  });
  assert.equal(privSchedPost.status, 404);

  // 4) Cross-user `agent.session.deleted` triggers `timer_cancel_by_session` for owner's timer.
  assert.equal(readActiveTimers(db, sharedSid).length, 1, 'expected 1 active durable timer for owner schedule');
  const memberDelete = await host.json('DELETE', `${AGENT}/sessions/${sharedSid}`, {
    auth: alpha.member.auth,
  });
  assert.equal(memberDelete.deleted, true);

  await waitUntil(
    () => readActiveTimers(db, sharedSid).length === 0,
    { timeoutMs: 15000, label: 'cross-user session deletion cancels durable timer' },
  );

  // Owner's schedule listing also hides the deleted session immediately.
  const ownerAfterDelete = await host.json('GET', `${ORCH}/schedules`, { auth: alpha.owner.auth });
  assert.equal(ownerAfterDelete.some(s => s.id === createdSched.id), false);
});
