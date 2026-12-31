// Keep the second source outside the checkout. The guest compiler reads the
// version from its own manifest, so editing an already packaged archive cannot
// accidentally make this a signature-only test.
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { waitUntil } from './env.mjs';
import { fixtureSource, legacyServiceManifest, writeFixtureManifest } from './packaged_fixture.mjs';
import { startHost } from './host_process.mjs';
import { startMockLlm } from './mock_llm.mjs';
import { findEventsByType, findToolResults, installLocalPluginAndWait } from './scenario_helpers.mjs';

const plugin = 'agistack.agent-runtime';
const api = '/api/v1/p/' + plugin;

export function agentRevision(kit, version, { broken = false, parallel = false } = {}) {
  const {dir:copy, manifest, read} = fixtureSource(kit.stage, 'agent-runtime', 'agent-' + version);
  let toml = read(manifest)
    .replace(/^version = ".*"$/m, 'version = "' + version + '"')
    .replace(/^parallel = true$/m, 'parallel = ' + parallel);
  if (!parallel) {
    // Only the previous service ABI supports serial checkpoint replacement.
    toml = legacyServiceManifest(toml, 'agent-runtime', '2.2');
    const guest = join(copy, 'backend/src/guest.rs');
    const source = readFileSync(guest, 'utf8');
    const boundary = source.indexOf('    async fn handle_event(');
    assert.ok(boundary > 0);
    writeFileSync(guest, source.slice(0, boundary) + `
    fn service(&self, operation: &str) -> Option<&'static str> {
        let permissions = Self::build_manifest().permissions;
        permissions.required.iter().chain(&permissions.optional)
            .any(|grant| grant == operation).then_some("agent-runtime")
    }
}

#[unsafe(export_name = "__agistack_service_v1_agent-runtime")]
pub extern "C" fn service_marker() {}
`);
  }
  if (broken) {
    // Preserve the real service ABI and manifest. Inject only an activation fault.
    const guest = join(copy, 'backend/src/guest.rs');
    const original = readFileSync(guest, 'utf8');
    const failing = original.replace('Ok(())', 'Err(PluginError::new("activation_failed", "injected activation fault"))');
    assert.notEqual(original, failing);
    writeFileSync(guest, failing);
  }
  writeFixtureManifest(copy, toml);
  return kit.pack(plugin, copy);
}

// Serial packages need durable checkpoints. Parallel packages retain their
// leased generation until the request finishes, including after UI replacement.
export function serialReleases(kit) {
  const first = agentRevision(kit, '0.2.7-local.1');
  const serial = {
    ...kit,
    async install(host, ids, auth) {
      kit.trust(host.dataDir, host.profile);
      for (const id of ids) {
        if (id !== 'agent-runtime') await kit.install(host, [id], auth);
        else {
          const task = await installLocalPluginAndWait(host, first, { auth, acceptRisk: false });
          assert.equal(task.status, 'done', task.error);
        }
      }
    },
  };
  return { serial, second: agentRevision(kit, '0.2.7-local.2'),
    incompatible: agentRevision(kit, '0.2.7-local.3', { broken: true }) };
}

export async function verifyAgentReplacement(kit, next, incompatible) {
  const mock = await startMockLlm();
  const block = Promise.withResolvers();
  const late = Promise.withResolvers();
  const host = await startHost(kit.options);
  try {
    await kit.install(host, ['llm-router', 'agent-runtime']);
    assert.equal((await host.configureMockLlm(mock)).ok, true);
    const { session_id: sid } = await host.createSession({ title: 'Upgrade checkpoint' });
    const path = api + '/sessions/' + sid;
    let started = false;
    mock.enqueueTurn({
      toolCalls: [{ id: 'before-upgrade', name: 'missing_test_tool', arguments: {} }],
      beforeChunk: async () => { started = true; await block.promise; },
    });
    mock.enqueueTurn({ text: 'after-replacement' });
    const pending = host.json('POST', path + '/messages', {
      json: { message: 'single-input' }, timeoutMs: 60000,
    });
    await waitUntil(() => started, { timeoutMs: 10000 });
    const task = await host.json('POST', '/api/v1/plugins/install', {
      json: { spec: next, allow_incompatible: false, accept_risk: false },
    });
    await waitUntil(async () => {
      const status = await host.json('GET', '/api/v1/plugins/tasks/' + task.id);
      return status.stage === 'waiting_for_checkpoint';
    }, { timeoutMs: 15000, label: 'old generation pinned while streaming' });
    block.resolve();
    const result = await host.pollPluginTask(task.id);
    assert.equal(result.status, 'done', result.error);
    assert.match((await pending).final_text, /after-replacement/);
    const history = await host.json('GET', path + '/events');
    assert.equal(findEventsByType(history, 'user_message').length, 1);
    assert.equal(findToolResults(history, 'before-upgrade').length, 1);
    // Rollback loads both the failing guest and the last valid package.
    const failure = await installLocalPluginAndWait(host, incompatible, {
      acceptRisk: false, timeoutMs: 120000,
    });
    assert.equal(failure.status, 'failed');
    assert.match(failure.error, /rolled back cleanly/);
    mock.enqueueTurn({ text: 'rollback-confirmed' });
    const answer = await host.json('POST', path + '/messages', { json: { message: 'after-rollback' } });
    assert.match(answer.final_text, /rollback-confirmed/);

    // Revocation cannot wait behind a model or an installer. Release the
    // simulated provider after restoring grants to probe stale callbacks.
    const row = (await host.json('GET', '/api/v1/plugins')).plugins.find(p => p.id === plugin);
    const grants = row.permissions_granted;
    const service = 'event:request:host.service.agent-runtime';
    assert.ok(grants.includes(service));
    started = false;
    mock.enqueueTurn({
      text: 'stale-generation-answer',
      beforeChunk: async () => { started = true; await late.promise; },
    });
    const old = host.request('POST', path + '/messages', {
      json: { message: 'revoke-during-replacement' }, timeoutMs: 60000,
    });
    await waitUntil(() => started, { timeoutMs: 10000 });
    const reinstall = await host.json('POST', '/api/v1/plugins/install', {
      json: { spec: next, allow_incompatible: false, accept_risk: false },
    });
    await waitUntil(async () => {
      const item = await host.json('GET', '/api/v1/plugins/tasks/' + reinstall.id);
      return item.stage === 'waiting_for_checkpoint';
    }, { timeoutMs: 15000 });
    const permissions = '/api/v1/plugins/' + plugin + '/permissions';
    await host.request('PUT', permissions, {
      json: { granted_permissions: grants.filter(cap => cap !== service) }, timeoutMs: 8000,
    });
    assert.ok(!(await host.request('GET', api + '/sessions')).ok);
    assert.equal((await host.pollPluginTask(reinstall.id)).status, 'failed');
    await host.json('PUT', permissions, { json: { granted_permissions: grants } });
    late.resolve();
    await old;
    assert.doesNotMatch(JSON.stringify(await host.json('GET', path + '/events')), /stale-generation-answer/);
  } finally {
    block.resolve();
    late.resolve();
    await host.stop({ keepDirs: true });
    await mock.close();
  }
}
