// Real signed archives exercising the final publication check and the same
// host-side dependency decision. Publish only to a disposable directory.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import test from 'node:test';
import { verifyPreviewGraph, generateStagedCatalog } from '../../../scripts/plugin-governance/candidate-index.mjs';
import { checkDualIndexPublication, verifyDualIndexPublication } from '../../../scripts/check-market-publication.mjs';
import { createPayloadProbe } from '../../../scripts/plugin-governance/payload-probe.mjs';
import { checkReleaseDependencies, pinPublishedEdges, unavailableCatalogConsumers } from '../../../scripts/plugin-governance/release-dependencies.mjs';
import { assertBinaryExists } from './env.mjs';
import { startHost } from './host_process.mjs';
import { installLocalPluginAndWait } from './scenario_helpers.mjs';
import { packTimeout, signedPackages } from './signed_packages.mjs';
import { publish } from './delivery_declarative.mjs';
import { transitions, verifyDesktopTransition } from './delivery_transitions.mjs';

for (const name of transitions) {
  test('signed market and Desktop reject ' + name, t => verifyDesktopTransition(t, name, false));
  test('signed market and Desktop allow ' + name + ' control and rollback', t => verifyDesktopTransition(t, name, true));
}

for (const scenario of ['mandatory cycle', 'optional cycle', 'removed alias', 'alternative alias']) {
  test('signed market and fixed Desktop both reject an update with ' + scenario, t => verifyTransition(t, scenario));
}

async function verifyTransition(t, scenario) {
  const cycle = scenario.endsWith('cycle');
  const optional = scenario === 'optional cycle';
  const alternative = scenario === 'alternative alias';
  const alias = 'capability:probe';
  const binary = assertBinaryExists('host');
  const publisher = process.env.AGISTACK_E2E_PUBLISHER_BIN ?? join(dirname(binary), process.platform === 'win32' ? 'agistack-plugin.exe' : 'agistack-plugin');
  const cli = (...args) => execFileSync(publisher, args, { stdio: 'pipe', timeout: packTimeout(args[0]) });
  const kit = signedPackages({ cli });
  let host;
  t.after(async () => {
    try { await host?.stop(); } finally { kit.cleanup(); }
  });
  const path = name => join(kit.stage, name);
  const key = path('publisher.key');
  const trusted = path('trusted.json');
  const market = path('published');
  mkdirSync(market);
  writeFileSync(path('sources.yaml'), 'trusted_keys: trusted.json\nsources:\n  - kind: directory\n' +
    '    path: published\n    base_url: https://example.invalid/packages\n');

  const provider = 'agistack.fixture.provider';
  const consumer = 'agistack.fixture.consumer';
  const provides = cycle ? [] : [alias];
  const original = publish(kit, provider, '0.1.0', { provides });
  const dependent = publish(kit, consumer, '0.1.0', {
    dependencies: [{ target: cycle ? provider : alias, optional: false }],
  });
  const patch = publish(kit, provider, '0.1.1', { dependencies: cycle ? [{ target: consumer, optional }] : [] });
  const other = alternative && publish(kit, 'agistack.fixture.second', '0.1.0', { provides });
  const inputs = ['index.json', 'v2/index.json', 'v3/index.json'].map(path);
  cli('index-gen', '--input', path('sources.yaml'), '--output', inputs[0], '--v2-output', inputs[1],
    '--v3-output', inputs[2], '--sign-key', key);
  cli('index-verify', inputs[2], '--trusted-keys', trusted);
  const [v1, v2, v3] = inputs.map(input => JSON.parse(readFileSync(input, 'utf8')));
  // Legacy catalogs did not snapshot edges. Simulate a checkout where the
  // retained consumer's new, unpublished source has dropped the old edge.
  mkdirSync(path('market'));
  copyFileSync(trusted, path('market/trusted-publishers.json'));
  const probe = createPayloadProbe({ root: kit.stage, publishedDir: market, candidateDir: market, cli: publisher });
  const packages = {};
  const byId = new Map();
  const versions = new Map();
  const items = [];
  for (const { id, version, versions: assets } of v3.packages) {
    const previous = assets.find(v => v.version === '0.1.0');
    packages[id] = { latest_stable_version: previous.version, archive_sha256: previous.sha256, trusted: true };
    // The checkout no longer declares the caller's original constraint.
    byId.set(id, { id, manifest: assets[0], dependencies: id === consumer ? [] : assets[0].dependencies });
    versions.set(id, version);
    items.push({ plugin_id: id, action: id === provider ? 'publish' : 'deferred_not_selected' });
  }
  const inventory = { byId, officialPlugins: [...byId.values()] };
  pinPublishedEdges(inventory, versions, { packages }, items, probe.published);
  const pinned = items.find(i => i.plugin_id === consumer).retained_archive;
  assert.equal(pinned.dependency_metadata.dependencies[0].target, cycle ? provider : alias);
  const blockedGraph = issues => assert.ok(issues.some(issue => cycle
    ? issue.plugin_id === provider && issue.code === 'BLOCK_MISSING_DEPENDENCY'
    : issue.plugin_id === consumer && ['BLOCK_PROVIDER_TRANSITION','BLOCK_MISSING_DEPENDENCY'].includes(issue.code)),
    JSON.stringify(issues));
  blockedGraph(checkReleaseDependencies(inventory, versions, null, { packages }, items));
  for (const item of items) {
    const id = item.plugin_id;
    packages[id].dependency_metadata = { '0.1.0': probe.published(id, '0.1.0', packages[id]).dependency_metadata };
    delete item.previous_archive;
    delete item.retained_archive;
  }
  blockedGraph(checkReleaseDependencies(inventory, versions, null, { packages }, items));

  const policy = { schema_version: 1, legacy_v1_caps: {}, legacy_v1_excluded: [],
    legacy_v1_allowed_versions: {}, legacy_v1_upgrade_notes: {}, package_overrides: {}, host_releases: v2.host_releases };
  const releaseState = { schema_version: 1, packages: Object.fromEntries([...byId.keys()].map(id =>
    [id, { kind: 'official', latest_stable_version: '0.1.0', exported_versions: ['0.1.0'] }])) };
  assert.equal(unavailableCatalogConsumers(v3, [{ id: provider, version: '0.1.0' }]).size, 0);
  const rejected = cycle ? /agistack\.fixture\.provider@0\.1\.1 requires unavailable provider agistack\.fixture\.consumer/
    : /agistack\.fixture\.consumer@0\.1\.0 requires unavailable provider capability:probe/;
  assert.throws(() => checkDualIndexPublication({ v1, v2, v3, policy, releases: v3.packages, releaseState }), rejected);

  // PR preview and main must reject before creating any GitHub asset.
  // Supply a local read-only prior market and only the patch as a new input.
  const prior = path('prior');
  mkdirSync(prior);
  for (const file of [original, dependent, other].filter(Boolean)) copyFileSync(file, join(prior, basename(file)));
  writeFileSync(path('market/sources.yaml'), 'trusted_keys: ./trusted-publishers.json\nsources:\n' +
    '  - kind: directory\n    path: ' + JSON.stringify(prior) + '\n    base_url: https://prior.invalid/packages\n');
  writeFileSync(path('market/host-compatibility.json'), JSON.stringify(policy));
  writeFileSync(path('market/release-state.json'), JSON.stringify(releaseState));
  for (const [id, version] of versions) {
    mkdirSync(path('plugins/' + id), { recursive: true });
    writeFileSync(path('plugins/' + id + '/agistack-plugin.toml'), `id = "${id}"\nversion = "${version}"\n`);
  }
  writeFileSync(path('plugins/market-policy.json'), '{"schema_version":1,"releases":[]}');
  const plan = { schema_version: 1, items: [
    { plugin_id: provider, action: 'publish', origin: 'official', to_version: '0.1.1' },
  ] };
  const staged = pending => generateStagedCatalog({ root: kit.stage, pending, cli: publisher,
    scratch: path(pending.length ? 'new-catalog' : 'old-catalog') });
  const existing = staged([]);
  verifyDualIndexPublication(existing);
  const dispatch = { status: 'READY', publish_targets: [
    { plugin_id: provider, version: '0.1.1', pkg_file: basename(patch) },
  ] };
  // The release PR runs without a package signing key.
  cli('pack', path(provider + '0.1.1'), '--prebuilt', '--out-dir', path('preview'));
  writeFileSync(path('dispatch.json'), JSON.stringify(dispatch));
  assert.throws(() => verifyPreviewGraph({
    dispatch: path('dispatch.json'), index: existing.v3Index, state: path('market/release-state.json'),
    cli: publisher, dist: path('preview'),
  }), rejected);
  writeFileSync(path('market/release-plan.json'), JSON.stringify(plan));
  const merged = staged([{ file: patch, pkg_file: basename(patch) }]);
  assert.throws(() => verifyDualIndexPublication(merged), rejected);

  kit.trust(kit.options.dataDir, 'desktop');
  host = await startHost({ ...kit.options, skipDefaultPlugins: true });
  const pid = host.child.pid;
  const install = file => installLocalPluginAndWait(host, file, { acceptRisk: false });
  for (const file of [original, dependent]) {
    const result = await install(file);
    assert.equal(result.status, 'done', result.error);
  }
  if (other) {
    const attempt = await install(other);
    assert.equal(attempt.status, 'failed');
    assert.match(attempt.error, /conflicting provider/);
  }
  const blocked = await install(patch);
  assert.equal(blocked.status, 'failed');
  assert.match(blocked.error, cycle ? /circular dependency/ : /requires compatible provider/);
  assert.equal(host.child.pid, pid);
  const { plugins } = await host.json('GET', '/api/v1/plugins');
  for (const id of [provider, consumer]) {
    const row = plugins.find(plugin => plugin.id === id);
    assert.equal(row.state, 'active');
    assert.equal(row.version, '0.1.0');
  }
}
