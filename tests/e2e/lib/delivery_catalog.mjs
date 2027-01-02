// Both target profiles publish to separate private markets, including the
// nested archives. Only unsigned compiler outputs may be shared within a job.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {accessSync, constants, mkdirSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
import {basename, dirname, join} from 'node:path';
import {assertBinaryExists, REPO_ROOT} from './env.mjs';
import {packTimeout, signedPackages} from './signed_packages.mjs';
import {buildAutomationRelease} from './automation_release.mjs';
import {descriptor, packRelease, patchVersion, probeKey} from './delivery_patch.mjs';
import {projectsInputs, probeInputs, publicGrant} from './delivery_inputs.mjs';
import {publicProbeEnv} from './public_upgrade_probes.mjs';
import {policyEnv,verifyPolicy} from './delivery_policy.mjs';
import {verifyDeliveryPublication} from './delivery_publication.mjs';
import {verifyRecordedOpensky} from './delivery_opensky.mjs';

export const envelope = 'automations';
export const children = ['orchestration', 'workflows'];
export const api = '/api/v1/plugins';
export const prefix = name => 'agistack.' + name;
export const control = name => api + '/' + prefix(name);
export const digest = file => createHash('sha256').update(readFileSync(file)).digest('hex');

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

export function publishCatalog(t, profile) {
  // Only the consumer may execute the Host. Exercise the standalone publisher
  // for the entire delivery chain, including both nested component archives.
  const binary = assertBinaryExists('host');
  const frozen = digest(binary);
  const publisher = process.env.AGISTACK_E2E_PUBLISHER_BIN ?? join(dirname(binary), 'agistack-plugin' + (process.platform === 'win32' ? '.exe' : ''));
  accessSync(publisher, constants.X_OK);
  const kit = signedPackages({
    cli: (...args) => execFileSync(publisher, args, {stdio: 'pipe', timeout:packTimeout(args[0])}),
  });
  Object.assign(kit.options.env,policyEnv(),publicProbeEnv(kit.options.workspaceDir));
  // Host cleanup must run before removing the signed source and data dirs.
  const cleanups = [];
  t.after(async () => {
    try {
      for (const cleanup of cleanups.reverse()) await cleanup();
    } finally {
      kit.cleanup();
    }
  });
  const lifecycle = {after:cleanup=>cleanups.push(cleanup)};
  const {dir, publish, verifyIndex} = market(kit);
  const args = ['export-contracts', '--require-plugin-host'];
  const image = process.env.AGISTACK_DELIVERY_IMAGE;
  if (process.env.AGISTACK_DELIVERY_BUILD==='release' && profile==='cloud') assert.ok(image);
  const contract = JSON.parse(image ? execFileSync('docker',['run','--rm',image,...args]) : execFileSync(binary,args));
  if (process.env.AGISTACK_DELIVERY_BUILD==='migration') {
    assert.ok(Object.keys(contract.service_contracts).length>0,'missing migration adapters');
  } else {
    assert.deepEqual(contract.service_contracts, {}, 'shipping binaries must omit migration adapters');
  }
  const ids = readdirSync(join(REPO_ROOT,'plugins'), {withFileTypes:true})
    .filter(d => d.isDirectory() && d.name.startsWith('agistack.'))
    .map(d => d.name.slice('agistack.'.length)).filter(id => {
      const platforms = descriptor(id).compatibility?.platforms ?? ['*'];
      return platforms.includes('*') || platforms.includes(profile);
    }).sort();
  const modules = ids.filter(id => id !== envelope);
  // Install service providers first, then consumers. Discover the rest from
  // the checkout, so a newly added package cannot silently escape this test.
  const first = ['dev-workspace','tools-workspace','llm-router','agent-runtime','mcp',
    'ptc-wasm','plugin-tools','skills-rules','memory-graph','plan-todo','deliverables',
    'subagent-team','orchestration','workflows','bot-agent-bridge','bot-acp','bot',
    'cloud-edge','cloud-sandbox','cua','opensky'];
  const order = [...first.filter(id => modules.includes(id)), ...modules.filter(id => !first.includes(id))];
  assert.deepEqual([...order, envelope].sort(), ids);
  const current = new Map();
  const next = new Map();
  for (const id of order) {
    current.set(prefix(id), publish(packRelease(kit, id, false)));
    next.set(prefix(id), publish(packRelease(kit, id, true)));
    const {runtime} = descriptor(id);
    if (id === 'opensky' && process.env.AGISTACK_DELIVERY_BUILD === 'standalone') {
      verifyRecordedOpensky(current.get(prefix(id)), next.get(prefix(id)));
    }
    if (runtime.kind === 'wasm_module') {
      const wasm = archive => createHash('sha256').update(execFileSync('tar',
        ['-xzOf',archive,runtime.entry],{maxBuffer:64*1024*1024})).digest('hex');
      assert.notEqual(wasm(current.get(prefix(id))),wasm(next.get(prefix(id))),id + ' guest must change');
    }
    console.log(profile,'signed and published',id);
  }
  const old = publish(buildAutomationRelease(kit, current, kit.stage));
  const updated = new Map(current);
  updated.set(prefix('workflows'), next.get(prefix('workflows')));
  const patch = publish(buildAutomationRelease(kit, updated, kit.stage,
    patchVersion(descriptor(envelope).version)));
  const changed = new Map(current);
  changed.set(prefix('orchestration'), next.get(prefix('orchestration')));
  const siblingPatch = publish(buildAutomationRelease(kit, changed, kit.stage,
    patchVersion(patchVersion(descriptor(envelope).version))));
  const broken = publish(packRelease(kit,'workflows','negative'));
  const brokenMembers = new Map(current);
  brokenMembers.set(prefix('workflows'),broken);
  const brokenEnvelope = publish(buildAutomationRelease(kit,brokenMembers,kit.stage,
    patchVersion(patchVersion(patchVersion(descriptor(envelope).version)))));
  const regressions = new Map(['cua','rightbar'].map(id=>[id,publish(packRelease(kit,id,'negative'))]));
  verifyIndex([...current.values(), ...next.values(), old, patch, siblingPatch, broken, brokenEnvelope, ...regressions.values()]);
  verifyDeliveryPublication({kit,publisher,current,next,old,patch,siblingPatch});
  return {kit, lifecycle, binary, frozen, ids, order, dir, current, next, old, patch, siblingPatch, broken, brokenEnvelope, regressions};
}

export function livePeers(rows, except) {
  return Object.fromEntries(rows.filter(r => !except.includes(r.id)).map(r =>
    [r.id,[r.state,r.enabled,r.version,[...r.permissions_granted].sort()]]));
}

export async function probeRelease(host, auth, row, id, patched, grants, sessionId, overrideVersion) {
  const manifest = descriptor(id);
  const v = overrideVersion ?? (patched ? patchVersion(manifest.version) : manifest.version);
  assert.equal(row?.state, 'active', id);
  assert.equal(row.version, v, id);
  assert.equal(row.enabled, true, id);
  const expected = [...grants.get(manifest.id)];
  if (patched && projectsInputs(id)) expected.push(publicGrant);
  assert.deepEqual([...row.permissions_granted].sort(),expected.sort(),id);
  await verifyPolicy(host,id,patched,auth);
  if (projectsInputs(id)) return probeInputs(host,auth,manifest,v,patched);
  if (manifest.runtime.kind === 'mcp') {
    assert.equal(row.name, patched ? manifest.name + ' ' + v : manifest.name, id);
    const status = await host.json('GET','/api/v1/p/' + manifest.id + '/status',{auth});
    assert.equal(status.servers.length, 1, id);
    assert.equal(status.servers[0].connected, true, id + ' ' + status.servers[0].error);
    assert.match(status.servers[0].program_sha256, /^[0-9a-f]{64}$/, id);
    return status.servers[0].program_sha256;
  }
  if (!manifest.routes?.length) return;
  // /changes reads the local Desktop mount. On Cloud, use the actual
  // session on both replicas and inspect its persisted deliverables.
  const route = id === 'deliverables' && auth
    ? manifest.routes.find(r => r.method === 'GET' && r.path === '/sessions/{id}/deliverables')
    : manifest.routes.find(r => r.method === 'GET' && !r.path.includes('{'))
      ?? manifest.routes.find(r => r.method === 'GET');
  assert.ok(route, id);
  const url = '/api/v1/p/' + manifest.id + route.path.replace('{id}', sessionId);
  const reply = await host.request('GET',url,{auth,query:{[probeKey]:1,...(id==='rightbar'?{width:768}:{})}});
  assert.equal(reply.status,200,id + " GET " + route.path);
  assert.equal(reply.text === manifest.id + '@' + (overrideVersion ?? patchVersion(manifest.version)), patched,
    id + ' guest probe returned HTTP ' + reply.status);
  return reply.status;
}
