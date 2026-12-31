// Run with a Host built without the distribution's native adapters (`--no-default-features`).
import assert from 'node:assert/strict';
import fsp from 'node:fs/promises';
import path from 'node:path';
import test from 'node:test';
import { createEphemeralDirs } from './lib/env.mjs';
import { startHost } from './lib/host_process.mjs';
import { installLocalPluginAndWait } from './lib/scenario_helpers.mjs';
import { signedPackages } from './lib/signed_packages.mjs';

async function installStandaloneAgentRuntimeStub(host, kit) {
  const dirs = await createEphemeralDirs('agistack-agent-stub-');
  try {
    const root = dirs.workspaceDir;
    await fsp.mkdir(path.join(root, 'backend'), { recursive: true });
    await fsp.writeFile(
      path.join(root, 'agistack-plugin.json'),
      JSON.stringify({
        schema_version: '2.1',
        id: 'agistack.agent-runtime',
        name: 'Standalone Agent Runtime Fixture',
        version: '1.0.0',
        provides: ['capability:agent-runtime'],
        runtime: { kind: 'wasm_js', entry: 'backend/entry.mjs' },
        permissions: {
          required: ['event:handle:agent.command.authorize'],
        },
        events: {
          handles: [{ topic: 'agent.command.authorize' }],
        },
      }),
    );
    await fsp.writeFile(
      path.join(root, 'backend/entry.mjs'),
      `function handleEvent(env) {
        if (env.topic === 'agent.command.authorize') {
          const sid = env.payload?.session_id || 'standalone-s1';
          const tenant = env.principal?.tenant_id || 'default';
          const user = env.principal?.user_id || 'local';
          return {
            authorized: true,
            access: 'owner',
            session_id: sid,
            tenant_id: tenant,
            user_id: user,
            session_identity: tenant + ':' + user + ':' + sid,
            session_generation: 1,
            workspace_root: null,
          };
        }
        return {};
      }`,
    );
    const pkg = kit.pack('agent-runtime-stub', root, { prebuilt: true });
    const job = await installLocalPluginAndWait(host, pkg, { acceptRisk: false });
    assert.equal(job.status, 'done', job.error);
  } finally {
    await dirs.cleanup();
  }
}

test('standalone Host runs all 8 standalone Wasm plugins + plugin-tools and rejects missing adapter ports', {
  timeout: 420000,
}, async t => {
  const kit = signedPackages();
  let host;
  t.after(async () => {
    await host?.stop();
    kit.cleanup();
  });
  host = await startHost({ ...kit.options, skipDefaultPlugins: true });
  const pid = host.child.pid;

  kit.trust(host.dataDir, host.profile);
  await installStandaloneAgentRuntimeStub(host, kit);
  await kit.install(host, [
    'plugin-tools',
    'ptc-wasm',
    'memory-graph',
    'plan-todo',
    'deliverables',
    'subagent-team',
    'skills-rules',
    'orchestration',
    'workflows',
  ]);

  const expectedIds = [
    'agistack.plugin-tools',
    'agistack.ptc-wasm',
    'agistack.memory-graph',
    'agistack.plan-todo',
    'agistack.deliverables',
    'agistack.subagent-team',
    'agistack.skills-rules',
    'agistack.orchestration',
    'agistack.workflows',
  ];
  const programs = async () => (await host.json('GET', '/api/v1/plugins')).plugins;
  const checkStandalone = rows => {
    for (const id of expectedIds) {
      const plugin = rows.find(row => row.id === id);
      assert.equal(plugin?.state, 'active', `${id} must activate on zero-adapter Host`);
      assert.equal(plugin.enabled, true, `${id} must stay enabled`);
    }
  };
  checkStandalone(await programs());

  // Probe live routes across every standalone plugin without any native Host adapter.
  const okProbes = [
    '/api/v1/p/agistack.ptc-wasm/status',
    '/api/v1/p/agistack.memory-graph/memories',
    '/api/v1/p/agistack.subagent-team/status',
    '/api/v1/p/agistack.skills-rules/skills',
    '/api/v1/p/agistack.skills-rules/rules',
    '/api/v1/p/agistack.orchestration/schedules',
    '/api/v1/p/agistack.orchestration/goals/standalone-s1',
    '/api/v1/p/agistack.workflows/workflows',
  ];
  for (const route of okProbes) {
    const res = await host.request('GET', route);
    assert.equal(res.status, 200, `standalone route ${route} returned ${res.status}: ${res.text}`);
  }
  // Session-document-backed plugins fail closed with 404 on a nonexistent session via host.session.document.
  const planRes = await host.request('GET', '/api/v1/p/agistack.plan-todo/sessions/standalone-s1/plan');
  assert.equal(planRes.status, 404, `plan-todo route returned ${planRes.status}: ${planRes.text}`);
  assert.equal(planRes.json.error, 'session not found');
  const delivRes = await host.request('GET', '/api/v1/p/agistack.deliverables/sessions/standalone-s1/deliverables');
  assert.ok(
    delivRes.status === 200 || (delivRes.status === 404 && delivRes.json.error === 'session not found'),
    `deliverables route returned ${delivRes.status}: ${delivRes.text}`,
  );

  // Adapter-bound plugins must still fail closed on a zero-adapter Host without publishing routes.
  const job = await installLocalPluginAndWait(host, kit.pack('tools-workspace'), { acceptRisk: false });
  assert.equal(job.status, 'failed');
  assert.match(job.error, /unavailable guest service: tools-workspace/);
  const active = await programs();
  assert.ok(!active.some(row => row.id === 'agistack.tools-workspace'));
  const missing = await host.request('GET', '/api/v1/p/agistack.tools-workspace/status');
  assert.equal(missing.status, 503);
  assert.equal(missing.json.error, 'plugin_disabled');
  checkStandalone(active);
  assert.equal(host.child.pid, pid);
});
