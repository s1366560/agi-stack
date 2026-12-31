// Explicit public-market test. Both releases must already be signed and published.
// Only the upstream Chat Completions gateway is simulated. Installs use signed
// index specs, with all compatibility, authorization and trust checks enabled.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readdirSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { createEphemeralDirs, randomSecret } from './lib/env.mjs';
import { startHost } from './lib/host_process.mjs';
import { installedLedger } from './lib/installed_versions.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { publicMarketArgs, onlineProfileEnv, verifiedIndex, verifiedPackage } from './lib/public_market.mjs';
import { startCloudWithSuperadmin } from './lib/scenario_helpers.mjs';
import { allowMarketWithLoopbackModel, exerciseRelease, publicHost } from './lib/public_upgrade_host.mjs';

const router = 'agistack.llm-router';
const agent = 'agistack.agent-runtime';
const tools = 'agistack.tools-workspace';
// Earlier routers cannot run against the current guest contract. Use a
// compatible patch pair with the same permissions for the live lease test.
const routerBase = '0.4.1';
const routerPatch = '0.4.2';
const agentPatch = '0.3.2';

async function releases(target) {
  const dir = await createEphemeralDirs('online-release-');
  try {
    const index = await verifiedIndex(dir.rootDir, { fullCatalog: true });
    const verify = async (id, version) => {
      const { signer, path } = await verifiedPackage(dir.rootDir, index, id, version);
      const pkg = { id, version, signer, spec: id + '@' + version };
      if (id === target) {
        const sums = execFileSync('tar', ['-xzOf', path, 'CHECKSUMS.sha256'], { encoding: 'utf8' });
        const client = sums.match(/^([a-f0-9]{64})  ui\/client\.mjs$/m);
        assert.ok(client, id + ' missing signed UI entry');
        pkg.client = client[1];
      }
      return pkg;
    };
    const one = await verify(target, target === agent ? '0.3.1' : routerBase);
    const two = await verify(target, target === agent ? agentPatch : routerPatch);
    assert.equal(one.signer, two.signer, target);
    assert.notEqual(one.client, two.client, 'the signed UI must change for ' + target);
    const other = target === router ? await verify(agent, agentPatch) : await verify(router, routerPatch);
    const rejected = target === router ? [await verify(router, '0.3.0'), await verify(router, '0.3.1')] : [];
    return { one, two, rejected, unchanged: [other, await verify(tools, '0.3.0')] };
  } finally {
    await dir.cleanup();
  }
}

async function run(t, profile, { one, two, rejected, unchanged }) {
  const dirs = await createEphemeralDirs('online-upgrade-' + profile + '-');
  const { rootDir, dataDir, workspaceDir } = dirs;
  const sockets = [], gates = [];
  let host, auth, mock;
  try {
    assert.deepEqual(readdirSync(dataDir), []);
    const options = {
      profile, dataDir, workspaceDir, skipDefaultPlugins: true,
      env: onlineProfileEnv(profile, rootDir), extraArgs: publicMarketArgs(profile),
    };
    if (profile === 'desktop') host = await startHost(options);
    else ({ host, adminAuth: auth } = await startCloudWithSuperadmin(t, {
      hostOpts: options, adminPassword: randomSecret() + '!Aa',
    }));
    mock = await startMockLlm();
    const api = publicHost({ t, host, auth, profile, dataDir });
    for (const obsolete of rejected) {
      assert.equal(obsolete.signer, one.signer);
      await assert.rejects(api.inspect(obsolete), /incompatible guest service contract: llm-router/);
    }
    const initial = new Map([one, ...unchanged].map(pkg => [pkg.id, pkg]));
    for (const id of [router, agent, tools]) {
      await api.install(initial.get(id));
      await api.installed(initial.get(id));
    }
    if (profile === 'cloud') await allowMarketWithLoopbackModel(host, auth);
    assert.ok((await host.configureMockLlm(mock, { auth })).ok);
    const ctx = { host, auth, mock, api, gates, sockets };
    await exerciseRelease(t, ctx, { original: one, updated: two }, undefined, true);
    assert.equal(mock.requests.filter(r => r.body?.messages).length, 3);
    for (const ws of sockets) assert.ok(!ws.jsonFrames.some(f => f.wire === 'error'));
    for (const pkg of unchanged) await api.installed(pkg);
  } finally {
    for (const gate of gates) gate.resolve();
    for (const ws of sockets) await ws.close();
    await host?.stop();
    await mock?.close();
    await dirs.cleanup();
  }
}

for (const target of [router, agent]) {
  test('live signed ' + target + ' upgrade keeps streams and UI leases across rollback', { timeout: 900000 }, async t => {
    const packages = await releases(target);
    for (const profile of ['desktop', 'cloud']) await t.test(profile, child => run(child, profile, packages));
  });
}

// The first public bundle needs the v2 catalog. Pin both sides of this migration
// so that future releases cannot silently turn the upgrade into a reinstall.
test('live automation bundle adopts independent releases and resumes their pending approval', { timeout: 600000 }, async t => {
  const dirs = await createEphemeralDirs('online-automation-');
  const { rootDir, dataDir, workspaceDir } = dirs;
  const options = {
    profile: 'desktop', dataDir, workspaceDir, skipDefaultPlugins: true,
    env: onlineProfileEnv('desktop', rootDir), bootTimeoutMs: 90000,
  };
  let host;
  try {
    const catalog = await verifiedIndex(rootDir, { fullCatalog: true });
    const scheduler = 'agistack.orchestration';
    const workflows = 'agistack.workflows';
    const bundle = 'agistack.automations';
    const control = '/api/v1/plugins';
    const session_id = 'public-automation-upgrade';
    const schedules = '/api/v1/p/' + scheduler + '/schedules';
    const flows = '/api/v1/p/' + workflows + '/workflows';
    const runs = '/api/v1/p/' + workflows + '/runs?session_id=' + session_id;
    const config = control + '/' + scheduler + '/config';
    const get = path => host.json('GET', path);
    const post = (path, json) => host.json('POST', path, { json });
    const toggle = enabled => post(control + '/' + scheduler + '/toggle', { enabled, cascade: false });
    const history = async () => ({
      schedules: await get(schedules + '?scope=' + session_id),
      definitions: await get(flows + '?session_id=' + session_id),
      runs: await get(runs),
    });
    const ledger = () => installedLedger(join(dataDir, 'profiles', 'desktop', 'installed-versions.json'));
    const rows = async () => new Map((await get(control)).plugins.map(row => [row.id, row]));
    const release = (id, version) => {
      const entry = catalog.find(pkg => pkg.id === id)?.versions.find(v => v.version === version);
      assert.ok(entry?.signer_key_id, id + '@' + version);
      return { id, version, spec: id + '@' + version, signer: entry.signer_key_id };
    };

    host = await startHost(options);
    const api = publicHost({ t, host, profile: 'desktop', dataDir });
    for (const pkg of [
      release(router, '0.4.2'), release(agent, '0.5.0'), release('agistack.ptc-wasm', '0.3.9'),
      release(scheduler, '0.4.2'), release(workflows, '0.5.1'),
    ]) {
      await api.install(pkg, { allowNotifications: pkg.id === workflows });
      await api.installed(pkg);
    }
    await host.createSession({ session_id, title: 'Automation upgrade' });
    await post(flows, { id: 'result', name: 'Result', steps: [{ kind: 'ptc_script', id: 'calculate', source: 'return 42;' }] });
    const done = await post(flows + '/result/run', { session_id });
    assert.equal(done.status, 'completed');
    assert.equal(JSON.parse(done.steps[0].output), 42);
    await post(flows, { id: 'gate', name: 'Review', steps: [{ kind: 'approval_gate', id: 'review', prompt: 'Continue?' }] });
    const pending = await post(flows + '/gate/run', { session_id });
    assert.equal(pending.status, 'awaiting_approval');
    const scheduled = await post(schedules, {
      scope_id: session_id, title: 'Tomorrow', kind: 'after', after_seconds: 86400, prompt: 'Reminder',
    });
    await host.json('PUT', config, { json: { config: { poll_interval_secs: 17 } } });
    const original = await history();
    assert.equal(original.schedules[0].id, scheduled.id);
    assert.equal(original.runs.length, 2);
    await toggle(false);
    const before = await rows();
    const previous = ledger();
    assert.equal(before.get(scheduler).enabled, false);
    assert.equal(before.get(scheduler).permissions_granted.includes('ui:notify'), false);
    assert.equal(before.get(workflows).permissions_granted.includes('ui:notify'), true);

    const envelope = release(bundle, '0.1.0');
    await api.install(envelope);
    const check = async () => {
      const current = await rows();
      const { packages, parallel } = ledger();
      assert.equal(packages[bundle].source, 'market:agistack-github');
      assert.equal(packages[bundle].version, envelope.version);
      assert.deepEqual(current.get(bundle).permissions_granted, []);
      for (const [id, version] of [[scheduler, '0.5.0'], [workflows, '0.6.0']]) {
        const row = current.get(id);
        assert.equal(row.version, version);
        assert.equal(row.source, 'component:' + bundle);
        assert.equal(row.enabled, before.get(id).enabled);
        assert.deepEqual(row.permissions_granted.toSorted(), before.get(id).permissions_granted.toSorted());
        assert.equal(parallel[id].installation, previous.parallel[id].installation);
        assert.equal(parallel[id].revision, parallel[bundle].revision);
        assert.deepEqual(parallel[id].previous, previous.packages[id]);
      }
      for (const id of [bundle, scheduler, workflows]) {
        const trust = packages[id].package_trust;
        assert.ok(trust.trusted && !trust.risk_accepted);
        assert.equal(trust.signer_key_id, envelope.signer);
      }
      assert.deepEqual(await get(config), { poll_interval_secs: 17 });
      assert.deepEqual(await get(runs), original.runs);
    };
    await check();
    await host.stop({ keepDirs: true });
    host = await startHost(options);
    await check();
    await toggle(true);
    assert.deepEqual(await history(), original);
    const { approval_call_id } = JSON.parse(pending.steps[0].output);
    assert.ok(approval_call_id);
    const approved = await post(flows + '/gate/run', {
      session_id, decision: { run_id: pending.run_id, approval_call_id, approve: true },
    });
    assert.equal(approved.run_id, pending.run_id);
    assert.equal(approved.status, 'completed');
    const final = await history();
    assert.equal(final.runs.length, 2);
    assert.deepEqual(final.runs.find(r => r.run_id === done.run_id), done);
    assert.deepEqual(final.runs.find(r => r.run_id === pending.run_id), approved);
    assert.deepEqual(final.schedules, original.schedules);
  } finally {
    await host?.stop();
    await dirs.cleanup();
  }
});
