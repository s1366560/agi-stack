// No legacy guest-service features. Install the same signed releases that
// the catalog distributes, in dependency order, in an empty Desktop profile.
import assert from 'node:assert/strict';
import test from 'node:test';
import {readdirSync} from 'node:fs';
import {REPO_ROOT} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {buildAutomationRelease} from './lib/automation_release.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {releaseTimeout,signedPackages} from './lib/signed_packages.mjs';

test('standalone Host runs the complete signed first-party catalog', {
  timeout: releaseTimeout(1800000,26),
}, async t => {
  const kit = signedPackages();
  let host;
  t.after(async () => {
    await host?.stop();
    kit.cleanup();
  });
  host = await startHost({ ...kit.options, skipDefaultPlugins: true });
  const pid = host.child.pid;

  const ids = [
    'dev-workspace', 'tools-workspace', 'llm-router', 'agent-runtime',
    'mcp', 'ptc-wasm', 'plugin-tools', 'skills-rules', 'memory-graph',
    'plan-todo', 'deliverables', 'subagent-team', 'orchestration', 'workflows',
    'bot-agent-bridge', 'bot-acp', 'bot', 'cloud-edge', 'cloud-sandbox',
    'cua', 'opensky', 'evals', 'observability', 'rightbar', 'browser', 'lsp',
  ];
  const expectedIds = ids.map(id => 'agistack.' + id);
  const catalog = readdirSync(REPO_ROOT + '/plugins', {withFileTypes:true})
    .filter(d => d.isDirectory() && d.name.startsWith('agistack.')).map(d => d.name);
  assert.deepEqual([...expectedIds, 'agistack.automations'].sort(), catalog.sort());
  await kit.install(host, ids);
  const components = ['orchestration', 'workflows'];
  const archives = new Map(components.map(id => ['agistack.' + id, kit.pack(id)]));
  const bundle = buildAutomationRelease(kit, archives, kit.stage);
  const adopted = await installLocalPluginAndWait(host, bundle, {acceptRisk:false});
  assert.equal(adopted.status, 'done', adopted.error);
  const programs = async () => (await host.json('GET', '/api/v1/plugins')).plugins;
  const checkStandalone = rows => {
    for (const id of expectedIds) {
      const plugin = rows.find(row => row.id === id);
      assert.equal(plugin?.state, 'active', `${id} must activate on standalone Host`);
      if (components.includes(id.slice('agistack.'.length))) {
        assert.equal(plugin.source, 'component:agistack.automations');
      }
      assert.equal(plugin.enabled, true, `${id} must stay enabled`);
    }
  };
  checkStandalone(await programs());

  // Cloud-only resources mount on Desktop for inspection, without accepting
  // a local device identity or loading control credentials.
  assert.equal((await host.request('GET', '/api/v1/p/agistack.evals/catalog')).status, 403);

  const {session_id} = await host.createSession({title:'Standalone signed plugins'});
  const okProbes = [
    '/api/v1/p/agistack.ptc-wasm/status',
    '/api/v1/p/agistack.memory-graph/memories',
    '/api/v1/p/agistack.subagent-team/status',
    '/api/v1/p/agistack.skills-rules/skills',
    '/api/v1/p/agistack.skills-rules/rules',
    '/api/v1/p/agistack.orchestration/schedules',
    '/api/v1/p/agistack.orchestration/goals/' + session_id,
    '/api/v1/p/agistack.dev-workspace/workspace',
    '/api/v1/p/agistack.tools-workspace/status',
    '/api/v1/p/agistack.mcp/servers',
    '/api/v1/p/agistack.cloud-edge/status',
    '/api/v1/p/agistack.cloud-sandbox/status',
    '/api/v1/p/agistack.opensky/status',
    '/api/v1/p/agistack.cua/access/system',
    '/api/v1/p/agistack.workflows/workflows',
  ];
  for (const route of okProbes) {
    const res = await host.request('GET', route);
    assert.equal(res.status, 200, `standalone route ${route} returned ${res.status}: ${res.text}`);
  }
  for (const [id, suffix] of [['plan-todo', 'plan'], ['deliverables', 'deliverables']]) {
    const route = '/api/v1/p/agistack.' + id + '/sessions/' + session_id + '/' + suffix;
    const result = await host.request('GET', route);
    assert.equal(result.status, 200, route + ' ' + result.text);
  }
  checkStandalone(await programs());
  assert.equal(host.child.pid, pid);
});
