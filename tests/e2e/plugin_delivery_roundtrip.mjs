// Build and sign two distinct releases of every first-party plugin. Use the
// real local market and installation queue, and keep one host running through
// all switches. No checkout versions or persistent publisher keys are changed.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {accessSync, constants, mkdirSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
import {basename, dirname, join} from 'node:path';
import test from 'node:test';
import {assertBinaryExists, REPO_ROOT} from './lib/env.mjs';
import {startMockBrowserBridgeServer} from './lib/mcp_stdio.mjs';
import {startHost} from './lib/host_process.mjs';
import {packTimeout, signedPackages, releaseTimeout} from './lib/signed_packages.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {buildAutomationRelease} from './lib/automation_release.mjs';
import {descriptor, packRelease, patchVersion, probeKey} from './lib/delivery_patch.mjs';

const envelope = 'automations';
const children = ['orchestration', 'workflows'];
const api = '/api/v1/plugins';
const prefix = name => 'agistack.' + name;
const control = name => api + '/' + prefix(name);
const digest = file => createHash('sha256').update(readFileSync(file)).digest('hex');

function market(kit) {
  const dir = join(kit.stage, 'published');
  const key = join(kit.stage, 'publisher.key');
  const trusted = join(kit.stage, 'trusted.json');
  mkdirSync(dir);
  const sources = join(kit.stage, 'sources.yaml');
  writeFileSync(sources, 'trusted_keys: trusted.json\nsources:\n  - kind: directory\n' +
    '    path: published\n    base_url: https://example.invalid/packages\n');
  function publish(file) {
    const target = join(dir, basename(file));
    kit.cli('publish', file, '--target', 'dir://' + dir, '--key', key);
    assert.equal(digest(target), digest(file));
    kit.cli('verify', target, '--trusted-keys', trusted);
    return target;
  }
  function verifyIndex(files) {
    const index = join(kit.stage, 'v3/index.json');
    kit.cli('index-gen', '--input', sources, '--output', join(kit.stage,'index.json'),
      '--v2-output', join(kit.stage,'v2/index.json'), '--v3-output', index, '--sign-key', key);
    kit.cli('index-verify', index, '--trusted-keys', trusted);
    const packages = JSON.parse(readFileSync(index)).packages;
    const actual = packages.flatMap(p => p.versions.map(v => v.sha256)).sort();
    assert.deepEqual(actual, files.map(digest).sort());
  }
  return {dir, publish, verifyIndex};
}

function peerSnapshot(host, except) {
  // Some profiles store Agent and Plan members inside component groups.
  const ledger = JSON.parse(readFileSync(join(host.dataDir, 'profiles/desktop/installed-versions.json')));
  const records = {};
  for (const row of Object.values(ledger.packages)) {
    for (const pkg of row.components ? Object.values(row.components) : [row]) {
      const id = pkg.plugin_id;
      assert.ok(id);
      if (except.includes(id)) continue;
      const slot = pkg.parallel ?? ledger.parallel?.[id];
      records[id] = [pkg.version, pkg.sha256, slot?.revision, slot?.previous?.sha256];
    }
  }
  assert.ok(Object.keys(records).length > 1);
  return records;
}

test('every signed plugin upgrades and rolls back independently on one standalone host', {
  timeout: releaseTimeout(7200000, 52),
}, async t => {
  const clangd = process.env.AGISTACK_TEST_CLANGD || '/usr/bin/clangd';
  accessSync(clangd, constants.X_OK);
  // Only the consumer may execute the Host. Exercise the standalone publisher
  // for the entire delivery chain, including both nested component archives.
  const binary = assertBinaryExists('host');
  const frozen = digest(binary);
  const publisher = join(dirname(binary), 'agistack-plugin' + (process.platform === 'win32' ? '.exe' : ''));
  accessSync(publisher, constants.X_OK);
  const kit = signedPackages({
    cli: (...args) => execFileSync(publisher, args, {stdio: 'pipe', timeout:packTimeout(args[0])}),
  });
  let host, bridge;
  t.after(async () => {
    await host?.stop();
    await bridge?.close();
    kit.cleanup();
  });
  const {dir, publish, verifyIndex} = market(kit);
  const contract = JSON.parse(execFileSync(binary, ['export-contracts', '--require-plugin-host']));
  assert.deepEqual(contract.service_contracts, {}, 'standalone distribution must omit legacy services');
  const ids = readdirSync(join(REPO_ROOT,'plugins'), {withFileTypes:true})
    .filter(d => d.isDirectory() && d.name.startsWith('agistack.'))
    .map(d => d.name.slice('agistack.'.length)).sort();
  const modules = ids.filter(id => id !== envelope);
  // Install service providers first, then consumers. Discover the rest from
  // the checkout, so a newly added package cannot silently escape this test.
  const first = ['dev-workspace','tools-workspace','llm-router','agent-runtime','mcp',
    'ptc-wasm','plugin-tools','skills-rules','memory-graph','plan-todo','deliverables',
    'subagent-team','orchestration','workflows','bot-agent-bridge','bot-acp','bot',
    'cloud-edge','cloud-sandbox','cua','opensky'];
  const order = [...first, ...modules.filter(id => !first.includes(id))];
  assert.deepEqual([...order, envelope].sort(), ids);
  const current = new Map();
  const next = new Map();
  for (const id of order) {
    current.set(prefix(id), publish(packRelease(kit, id, false)));
    next.set(prefix(id), publish(packRelease(kit, id, true)));
    t.diagnostic('signed and published ' + id);
  }
  const old = publish(buildAutomationRelease(kit, current, kit.stage));
  const updated = new Map(current);
  updated.set(prefix('workflows'), next.get(prefix('workflows')));
  const patch = publish(buildAutomationRelease(kit, updated, kit.stage,
    patchVersion(descriptor(envelope).version)));
  verifyIndex([...current.values(), ...next.values(), old, patch]);
  kit.trust(kit.options.dataDir, 'desktop');
  // A live replacement must acquire its actual MCP transport before commit.
  // Supply an isolated Bridge and workspace. Never contact a user's browser.
  bridge = await startMockBrowserBridgeServer();
  Object.assign(kit.options.env, {
    AGISTACK_BROWSER_BRIDGE_URL: bridge.wsUrl, AGISTACK_BROWSER_BRIDGE_TOKEN: undefined,
    AGISTACK_LSP_LANGUAGE: 'c', AGISTACK_LSP_COMMAND: clangd, AGISTACK_LSP_ARGS: undefined,
  });
  writeFileSync(join(kit.options.workspaceDir, 'main.c'), 'int main(void) { return 0; }\n');
  writeFileSync(join(kit.options.dataDir, 'profiles/desktop/profile.patch.yaml'), JSON.stringify({
    version: 2, revision: 0, rows: {'agistack.browser': {config: {bridge_url: bridge.wsUrl}}},
  }), {flag: 'wx'});
  const options = {...kit.options, skipDefaultPlugins:true, extraArgs:['--local-market-dir', dir]};
  host = await startHost(options);
  const pid = host.child.pid;
  const get = path => host.json('GET', path);
  const post = (path, json) => host.json('POST', path, {json});
  const view = id => get(control(id) + '/release');
  const programs = async () => (await get(api)).plugins;
  function applied(task, id) {
    assert.equal(task.status, 'done', id + ' ' + task.error);
    assert.equal(task.needs_restart, false, id);
    assert.equal(host.child.pid, pid);
  }
  async function install(file) {
    applied(await installLocalPluginAndWait(host, file, {acceptRisk:false, timeoutMs:120000}), basename(file));
  }
  for (const id of order) await install(current.get(prefix(id)));
  const grants = new Map((await programs()).map(p => [p.id, [...p.permissions_granted].sort()]));
  const {session_id} = await host.createSession({title:'Delivery continuity'});
  const refresh = await post(api + '/market/indexes/refresh', {index_id:'agistack-local'});
  assert.ok(refresh.some(r => r.id === 'agistack-local' && r.ok));
  const {items} = await get(api + '/market/search?index_id=agistack-local&page_size=100');
  assert.equal(items.length, ids.length);

  async function probe(id, patched) {
    const manifest = descriptor(id);
    const v = patched ? patchVersion(manifest.version) : manifest.version;
    const row = (await programs()).find(p => p.id === manifest.id);
    assert.equal(row?.state, 'active', id);
    assert.equal(row.version, v, id);
    assert.equal(row.enabled, true, id);
    assert.deepEqual([...row.permissions_granted].sort(), grants.get(manifest.id), id);
    if (manifest.runtime.kind === 'mcp') {
      assert.equal(row.name, patched ? manifest.name + ' ' + v : manifest.name, id);
      const status = await get('/api/v1/p/' + manifest.id + '/status');
      assert.equal(status.servers.length, 1, id);
      assert.equal(status.servers[0].connected, true, id + ' ' + status.servers[0].error);
      assert.match(status.servers[0].program_sha256, /^[0-9a-f]{64}$/, id);
      return;
    }
    if (!manifest.routes?.length) return;
    const route = manifest.routes.find(r => r.method === 'GET' && !r.path.includes('{'))
      ?? manifest.routes.find(r => r.method === 'GET');
    assert.ok(route, id);
    const url = '/api/v1/p/' + manifest.id + route.path.replace('{id}', session_id);
    const reply = await host.request('GET',url,{query:{[probeKey]:1}});
    assert.equal(reply.text === manifest.id + '@' + patchVersion(manifest.version), patched,
      id + ' guest probe returned HTTP ' + reply.status);
    return reply.status;
  }

  async function roundTrip(id) {
    const bundle = id === envelope;
    const subject = bundle ? 'workflows' : id;
    const changing = (bundle ? [envelope, ...children] : [id]).map(prefix);
    const fixed = peerSnapshot(host, changing);
    const before = await view(id);
    const sibling = bundle && await view('orchestration');
    const originalStatus = await probe(subject, false);
    const item = items.find(it => it.id === prefix(id));
    const target = patchVersion(descriptor(id).version);
    const spec = item?.versions.find(it => it.version === target)?.install_spec;
    assert.ok(spec, 'missing market candidate for ' + id);
    const preview = await post(api + '/inspect', {spec});
    assert.equal(preview.trusted, true);
    const packagePath = bundle ? patch : next.get(prefix(id));
    // Local specs pin archive bytes. Approval binds extracted files and trust.
    assert.equal(spec.split('#').at(-1), digest(packagePath));
    assert.ok(preview.package_sha256);
    const update = await post(control(id) + '/update', {
      local_spec:spec, target_version:target, expected_sha256:preview.package_sha256,
      approved_review:preview.update_review,
    });
    applied(await host.pollPluginTask(update.id,{timeoutMs:120000}), id);
    const live = await view(id);
    assert.equal(live.previous_artifact, before.artifact, id);
    assert.notEqual(live.artifact, before.artifact, id);
    assert.ok(BigInt(live.revision) > BigInt(before.revision), id);
    await probe(subject, true);
    assert.deepEqual(peerSnapshot(host, changing), fixed);
    if (bundle) assert.deepEqual(await view('orchestration'), sibling);

    const job = await post(control(id) + '/rollback/' + live.revision);
    applied(await host.pollPluginTask(job.id,{timeoutMs:120000}), id);
    const back = await view(id);
    assert.equal(back.artifact, before.artifact, id);
    assert.equal(back.previous_artifact, live.artifact, id);
    assert.ok(BigInt(back.revision) > BigInt(live.revision), id);
    assert.equal(await probe(subject, false), originalStatus, id);
    assert.deepEqual(peerSnapshot(host, changing), fixed);
    if (bundle) assert.deepEqual(await view('orchestration'), sibling);
    t.diagnostic('updated and restored ' + id);
  }
  for (const id of order) await roundTrip(id);
  await install(old);
  await roundTrip(envelope);
  assert.equal(host.child.pid, pid);
  const restored = peerSnapshot(host, []);
  await host.stop({keepDirs:true});
  host = await startHost(options);
  assert.deepEqual(peerSnapshot(host, []), restored);
  for (const id of order) await probe(id, false);
  await get('/api/v1/p/agistack.agent-runtime/sessions/' + session_id + '/events');
  assert.equal(digest(binary), frozen);
});
