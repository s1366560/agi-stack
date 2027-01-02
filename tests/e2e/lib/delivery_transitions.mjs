// The same signed packages drive the release checks and the live update
// queue. Mirror the platform mismatch on Cloud so the consumer can run.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, linkSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { checkDualIndexPublication } from '../../../scripts/check-market-publication.mjs';
import { normalizeBaselineDocument } from '../../../scripts/plugin-governance/baseline.mjs';
import { createPayloadProbe } from '../../../scripts/plugin-governance/payload-probe.mjs';
import { checkReleaseDependencies, pinPublishedEdges } from '../../../scripts/plugin-governance/release-dependencies.mjs';
import { publish } from './delivery_declarative.mjs';
import { publicationFixture } from './delivery_publication.mjs';
import { assertBinaryExists } from './env.mjs';
import { startHost } from './host_process.mjs';
import { packTimeout, signedPackages } from './signed_packages.mjs';

const api = '/api/v1/plugins';
const original = '0.1.0', patch = '0.1.1';
const x = 'capability:x', y = 'capability:y';
const pkg = (provides = [], required = [], optional = []) => ({ provides, dependencies: [
  ...required.map(target => ({ target, optional: false })),
  ...optional.map(target => ({ target, optional: true })),
] });

export const transitions = ['platforms', 'alternatives', 'swap', 'takeover'];
function transition(name, profile, allowed) {
  const opposite = profile === 'cloud' ? 'desktop' : 'cloud';
  const consumer = platforms => ({ ...pkg([], [x]), platforms });
  return {
    platforms: {
      base: { a: { ...pkg([x]), platforms: [allowed ? 'web' : opposite] }, b: { ...pkg(), platforms: [profile] } },
      next: { b: consumer([profile]) }, installed: allowed ? ['a', 'b'] : ['b'],
      error: /required dependency unavailable/, issue: /capability:x/,
    },
    alternatives: {
      base: { a: pkg([y]), b: pkg([x], [y]), c: pkg([x]), d: pkg([y]) },
      // Break B -> A before adding A -> B. Replacing A first is unsafe.
      next: { ...(allowed ? { b: pkg([x]) } : {}), a: pkg([y], [], [x]) }, installed: ['a', 'b'],
      error: /circular dependency/, issue: /circular dependency/,
    },
    swap: {
      base: { a: pkg([x]), b: pkg([y]) },
      next: { a: pkg(allowed ? [] : [y]), b: pkg([x]) }, installed: ['a', 'b'],
      error: /conflicting provider/, issue: /conflicting provider/,
    },
    takeover: {
      base: { a: pkg(), b: pkg([x]), c: pkg([], [x]) },
      next: { a: pkg([allowed ? y : x]) }, installed: ['a', 'b', 'c'],
      error: /conflicting provider/, issue: /conflicting provider/,
    },
  }[name];
}

function publisherBinary() {
  return process.env.AGISTACK_E2E_PUBLISHER_BIN ?? join(dirname(assertBinaryExists('host')),
    process.platform === 'win32' ? 'agistack-plugin.exe' : 'agistack-plugin');
}

function checkPublication(kit, current, next, issue) {
  const publisher = publisherBinary();
  const root = mkdtempSync(join(kit.stage, 'signed-'));
  const market = join(root, 'market');
  mkdirSync(market);
  const keys = join(market, 'trusted-publishers.json');
  copyFileSync(join(kit.stage, 'trusted.json'), keys);
  const publishedDir = join(root, 'packages');
  mkdirSync(publishedDir);
  const sources = join(market, 'sources.yaml');
  writeFileSync(sources, 'trusted_keys: trusted-publishers.json\nsources:\n  - kind: directory\n' +
    '    path: ' + JSON.stringify(publishedDir) + '\n    base_url: https://example.invalid/packages\n');
  function index(files, name) {
    for (const file of files.values()) linkSync(file, join(publishedDir, basename(file)));
    const paths = ['index.json', 'v2/index.json', 'v3/index.json'].map(file => join(root, name, file));
    kit.cli('index-gen', '--input', sources, '--output', paths[0], '--v2-output', paths[1],
      '--v3-output', paths[2], '--sign-key', join(kit.stage, 'publisher.key'));
    for (const path of paths) kit.cli('index-verify', path, '--trusted-keys', keys);
    return paths.map(file => JSON.parse(readFileSync(file)));
  }
  const prior = index(current, 'prior')[2];
  const [v1, v2, v3] = index(next, 'new');
  const trustedKeyIds = [prior.packages[0].versions[0].signer_key_id];
  const state = normalizeBaselineDocument(prior, { trustedKeyIds });
  const probe = createPayloadProbe({ root, publishedDir, candidateDir: publishedDir, cli: publisher });
  const byId = new Map(v3.packages.map(({ id, versions: [manifest] }) => [id, {
    id, manifest, dependencies: manifest.dependencies,
  }]));
  const versions = new Map(v3.packages.map(pkg => [pkg.id, pkg.version]));
  for (const legacy of [false, true]) {
    const baseline = structuredClone(state);
    if (legacy) for (const pkg of Object.values(baseline.packages)) delete pkg.dependency_metadata;
    const items = [...versions.keys()].map(plugin_id => ({
      plugin_id, action: next.has(plugin_id) ? 'publish' : 'deferred_not_selected',
    }));
    const inventory = { byId, officialPlugins: [...byId.values()] };
    pinPublishedEdges(inventory, versions, baseline, items, probe.published);
    const blockers = checkReleaseDependencies(inventory, versions, null, baseline, items, true);
    if (issue) assert.match(blockers.map(b => b.message).join(' '), issue);
    else assert.deepEqual(blockers, []);
  }
  const policy = { schema_version: 1, legacy_v1_caps: {}, legacy_v1_excluded: [],
    legacy_v1_allowed_versions: {}, legacy_v1_upgrade_notes: {}, package_overrides: {}, host_releases: v2.host_releases };
  const check = fn => issue ? assert.throws(fn, issue) : fn();
  check(() => checkDualIndexPublication({ v1, v2, v3, policy, releases: v3.packages, releaseState: state }));
  const staged = publicationFixture({ kit, publisher, current });
  const dist = join(root, 'unsigned');
  for (const id of next.keys()) kit.cli('pack', join(kit.stage, id + patch), '--prebuilt', '--out-dir', dist);
  check(() => staged.preview(next, dist));
  check(() => staged.verify(next));
}

async function exercise({ kit, replicas, post, applied, rejected, desired, store }, profile, name, allowed) {
  const { base, next, installed, error, issue } = transition(name, profile, allowed);
  const id = role => 'agistack.fixture.' + name + (allowed ? '.valid.' : '.invalid.') + role;
  const build = (specs, version) => new Map(Object.entries(specs).map(([role, options]) =>
    [id(role), publish(kit, id(role), version, options)]));
  const current = build(base, original);
  const changes = build(next, patch);
  checkPublication(kit, current, changes, !allowed && issue);

  const [primary] = replicas;
  const expected = new Map();
  const revision = async () => (await primary.get(api)).cluster_sync?.desired_revision;
  async function serving() {
    for (const replica of replicas) {
      assert.equal(replica.host.child.pid, replica.pid);
      const { plugins } = await replica.get(api);
      for (const [key, version] of expected) {
        const plugin = plugins.find(p => p.id === key);
        assert.equal(plugin?.state, 'active', key);
        assert.equal(plugin.version, version, key);
      }
    }
  }
  const install = spec => post(api + '/install', { spec, accept_risk: false });
  for (const role of installed) {
    const key = id(role);
    await applied(await install(current.get(key)), key);
    expected.set(key, original);
  }
  await serving();
  const before = await revision();
  const rows = desired?.(store);
  if (!allowed && name === 'platforms') {
    await rejected(await install(current.get(id('a'))), /supports platforms|incompatib/i);
  }
  async function upgrade(key, spec) {
    // A fixed Desktop with no market configured replaces a signed local
    // package through install. Cloud requires a digest-bound review.
    if (profile === 'desktop') return install(spec);
    const review = await post(api + '/inspect', { spec });
    assert.equal(review.trusted, true);
    return post(api + '/' + key + '/update', {
      target_version: patch, local_spec: spec, expected_sha256: review.package_sha256, approved_review: review.update_review,
    });
  }
  for (const [key, spec] of changes) {
    const job = await upgrade(key, spec);
    if (allowed) {
      await applied(job, key);
      expected.set(key, patch);
    } else {
      await rejected(job, error);
      assert.equal(await revision(), before);
      assert.deepEqual(desired?.(store), rows);
    }
    await serving();
  }
  if (allowed) {
    for (const key of [...changes.keys()].reverse()) {
      const route = api + '/' + key;
      const { revision } = await primary.get(route + '/release');
      await applied(await post(route + '/rollback/' + revision), key);
      expected.set(key, original);
      await serving();
    }
  }
  if (profile === 'cloud') {
    for (const key of [...expected.keys()].reverse()) {
      await applied(await primary.host.json('DELETE', api + '/' + key, { auth: primary.auth }), key);
    }
  }
}

export async function verifyDesktopTransition(t, name, allowed) {
  const kit = signedPackages({
    cli: (...args) => execFileSync(publisherBinary(), args, { stdio: 'pipe', timeout: packTimeout(args[0]) }),
  });
  let host;
  t.after(async () => {
    try { await host?.stop(); } finally { kit.cleanup(); }
  });
  kit.trust(kit.options.dataDir, 'desktop');
  host = await startHost({ ...kit.options, skipDefaultPlugins: true });
  const replica = { host, pid: host.child.pid, get: path => host.json('GET', path) };
  const post = (path, json) => host.json('POST', path, { json });
  async function applied(job) {
    const result = await host.pollPluginTask(job.id);
    assert.equal(result.status, 'done', result.error);
  }
  async function rejected(job, reason) {
    const result = await host.pollPluginTask(job.id);
    assert.equal(result.status, 'failed');
    assert.match(result.error, reason);
  }
  await exercise({ kit, replicas: [replica], post, applied, rejected }, 'desktop', name, allowed);
}

export async function verifyCatalogTransitions(graph) {
  for (const name of transitions) {
    for (const allowed of [false, true]) await exercise(graph, 'cloud', name, allowed);
    console.log('Cloud checked signed', name, 'rejection, upgrade and reverse rollback');
  }
}
