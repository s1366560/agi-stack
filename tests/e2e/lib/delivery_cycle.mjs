// Real signed archives exercising the final publication check and the same
// host-side dependency decision. Publish only to a disposable directory.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { checkDualIndexPublication } from '../../../scripts/check-market-publication.mjs';
import { createPayloadProbe } from '../../../scripts/plugin-governance/payload-probe.mjs';
import { checkReleaseDependencies, pinPublishedEdges, unavailableCatalogConsumers } from '../../../scripts/plugin-governance/release-dependencies.mjs';
import { assertBinaryExists } from './env.mjs';
import { startHost } from './host_process.mjs';
import { installLocalPluginAndWait } from './scenario_helpers.mjs';
import { packTimeout, signedPackages } from './signed_packages.mjs';

function packageSource(dir, id, version, target) {
  mkdirSync(join(dir, 'locale'), { recursive: true });
  mkdirSync(join(dir, 'docs'));
  writeFileSync(join(dir, 'docs/DETAIL.md'), '# Dependency cycle fixture\n');
  for (const lang of ['en', 'zh-CN']) {
    writeFileSync(join(dir, 'locale', lang + '.json'), JSON.stringify({
      meta: { title: id, description: 'Dependency cycle fixture', detail: 'docs/DETAIL.md' }, ui: {},
    }));
  }
  writeFileSync(join(dir, 'agistack-plugin.json'), JSON.stringify({
    schema_version: '2.1', id, name: id, version, compatibility: { host_api: '^0.2.0' },
    runtime: { kind: 'declarative', parallel: true },
    ui: { slots: [{ slot: 'settings.section', id: 'welcome', title: 'Welcome',
      description: 'This plugin is active.', renderer: 'declarative' }] },
    permissions: { required: ['ui:slot:settings.section'] },
    dependencies: target ? [{ target, optional: false }] : [],
  }));
}

test('signed market and fixed Desktop both reject an update that closes a mandatory cycle', async t => {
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

  function publish(id, version, dependency) {
    const dir = path(id + version);
    packageSource(dir, id, version, dependency);
    const out = join(dir, 'dist');
    const name = id + '-' + version + '.agipkg';
    cli('pack', dir, '--prebuilt', '--out-dir', out);
    cli('sign', join(out, name), '--key', key);
    cli('publish', join(out, name), '--target', 'dir://' + market, '--key', key);
    cli('verify', join(market, name), '--trusted-keys', trusted);
    return join(market, name);
  }

  const provider = 'fixture.provider';
  const consumer = 'fixture.consumer';
  const original = publish(provider, '0.1.0');
  const dependent = publish(consumer, '0.1.0', provider);
  const patch = publish(provider, '0.1.1', consumer);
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
  const asset = v3.packages.find(pkg => pkg.id === consumer).versions[0];
  const packages = { [consumer]: { latest_stable_version: asset.version, archive_sha256: asset.sha256, trusted: true } };
  const byId = new Map([
    [provider, { id: provider, dependencies: [{ target: consumer, optional: false }] }],
    [consumer, { id: consumer, dependencies: [] }],
  ]);
  const inventory = { byId, officialPlugins: [...byId.values()] };
  const versions = new Map([[provider, '0.1.1'], [consumer, asset.version]]);
  const items = [{ plugin_id: provider, action: 'publish' }, { plugin_id: consumer, action: 'deferred_not_selected' }];
  assert.deepEqual(checkReleaseDependencies(inventory, versions, null, { packages }, items), []);
  pinPublishedEdges(inventory, versions, { packages }, items, probe.published);
  assert.equal(items[1].retained_archive?.dependency_metadata.dependencies[0]?.target, provider);
  assert.ok(checkReleaseDependencies(inventory, versions, null, { packages }, items)
    .some(issue => issue.plugin_id === provider && issue.code === 'BLOCK_MISSING_DEPENDENCY'));

  const policy = { schema_version: 1, legacy_v1_caps: {}, legacy_v1_excluded: [],
    legacy_v1_allowed_versions: {}, legacy_v1_upgrade_notes: {}, package_overrides: {}, host_releases: v2.host_releases };
  const releaseState = { packages: Object.fromEntries([provider, consumer].map(id => [id, { exported_versions: ['0.1.0'] }])) };
  assert.equal(unavailableCatalogConsumers(v3, [{ id: provider, version: '0.1.0' }]).size, 0);
  assert.throws(() => checkDualIndexPublication({ v1, v2, v3, policy, releases: v3.packages, releaseState }),
    /fixture\.provider@0\.1\.1 requires unavailable provider fixture\.consumer/);

  kit.trust(kit.options.dataDir, 'desktop');
  host = await startHost({ ...kit.options, skipDefaultPlugins: true });
  const pid = host.child.pid;
  const install = file => installLocalPluginAndWait(host, file, { acceptRisk: false });
  for (const file of [original, dependent]) {
    const result = await install(file);
    assert.equal(result.status, 'done', result.error);
  }
  const blocked = await install(patch);
  assert.equal(blocked.status, 'failed');
  assert.match(blocked.error, /circular dependency/);
  assert.equal(host.child.pid, pid);
  const { plugins } = await host.json('GET', '/api/v1/plugins');
  for (const id of [provider, consumer]) {
    const row = plugins.find(plugin => plugin.id === id);
    assert.equal(row.state, 'active');
    assert.equal(row.version, '0.1.0');
  }
});
