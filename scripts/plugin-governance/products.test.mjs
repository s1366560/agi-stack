import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { resolve } from 'node:path';
import { publishedOfficialPlugins } from '../check-market-publication.mjs';
import { marketProducts, productPage } from './market-products.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { planProducts, readProductFamilies, selectSeedProducts } from './products.mjs';

const root = resolve(import.meta.dirname, '../..');

test('each official module belongs to one product while retaining its own audit identity', () => {
  const inv = loadWorkspaceInventory(root);
  assert.equal(inv.products.length, 22);
  assert.equal(inv.officialPlugins.length, 27);
  assert.deepEqual(inv.products.find(p => p.id === 'agistack.evals').modules, ['agistack.evals']);
  assert.deepEqual(inv.products.flatMap(p => p.modules).sort(), inv.officialPlugins.map(p => p.id).sort());
  assert.deepEqual(inv.products.filter(p => p.format === 'agibundle').map(p => p.modules), [
    ['agistack.agent-runtime', 'agistack.deliverables', 'agistack.bot-agent-bridge'],
    ['agistack.plan-todo', 'agistack.subagent-team'],
  ]);
  const automation = inv.products.find(p => p.id === 'agistack.automations');
  assert.equal(automation.format, 'agipkg');
  assert.deepEqual(automation.modules, ['agistack.automations', 'agistack.orchestration', 'agistack.workflows']);
  for (const p of inv.products) {
    for (const module of p.modules) {
      assert.equal(inv.byId.get(module).productId, p.id);
      assert.equal(inv.byId.get(module).role, p.id === module ? 'product' : 'component');
    }
  }
  assert.equal(inv.products.find(p => p.id === 'agistack.bot').archive,
    `agistack.bot-${inv.byId.get('agistack.bot').version}.agipkg`);
  assert.equal(inv.products.find(p => p.id === 'agistack.agent-runtime').archive,
    'agistack.agent-runtime.agibundle');
});

test('one selected component expands to a complete product, without unrelated activations', () => {
  const { products } = loadWorkspaceInventory(root);
  const seed = selectSeedProducts(products, ['agistack.deliverables', 'agistack.agent-runtime']);
  assert.equal(seed.length, 1);
  assert.deepEqual(seed[0].modules, ['agistack.agent-runtime', 'agistack.deliverables', 'agistack.bot-agent-bridge']);
  assert.throws(() => selectSeedProducts(products, ['agistack.unknown']), /unknown/i);
});

test('a distribution rejects duplicate owners, missing components and incomplete families', () => {
  const modules = ['agistack.one', 'agistack.two', 'agistack.three'].map(id => ({ id, version: '1.0.1' }));
  const family = ['agistack.one', 'agistack.two'];
  assert.throws(() => planProducts(modules, [family, ['agistack.three', 'agistack.two']]), /duplicate/i);
  assert.throws(() => planProducts(modules, [['agistack.one']]), /family/i);
  assert.throws(() => planProducts(modules, [['agistack.one', 'agistack.four']]), /missing/i);
  assert.throws(() => planProducts(modules.slice(1), [family]), /missing/i);
  assert.throws(() => planProducts([...modules, modules[0]], []), /duplicate/i);
  assert.throws(() => readProductFamilies(resolve(root, 'plugins')), /ENOENT/);
});

test('market releases omit unpublished modules until the release plan allocates them', () => {
  const releases = publishedOfficialPlugins(resolve(root, 'plugins'),
    resolve(root, 'market/release-state.json'), resolve(root, 'market/release-plan.json'));
  const families = readProductFamilies(root);
  const published = planProducts(releases, families);
  assert.equal(published.length, releases.length - 5);
  assert.equal(published.some(p => p.id === 'agistack.opensky'), releases.some(p => p.id === 'agistack.opensky'));
  assert.deepEqual(published.filter(p => p.format === 'agibundle').map(p => p.id),
    ['agistack.agent-runtime', 'agistack.plan-todo']);
});

test('market products retain stable versions and reject changes to approved downloads', () => {
  const id = 'agistack.example';
  const repository = 'example/repo';
  const signer = '1'.repeat(32);
  const sha256 = '2'.repeat(64);
  const asset = version => ({
    version, signer_key_id: signer, sha256,
    download_url: `https://github.com/${repository}/releases/download/${id}%40${version}/${id}-${version}.agipkg`,
  });
  const version = '1.0.0';
  const next = '1.1.0-beta.1';
  const pkg = { id, name: '<Test & Co>', version, versions: [asset(next), asset(version)] };
  const options = {
    index: { version: 3, schema_version: 3, release_policy: { schema_version: 1, releases: [] }, packages: [pkg] },
    releases: [{ id, version: next }], families: [], repository, trusted: new Set([signer]),
    releaseState: { packages: { [id]: { latest_stable_version: version, version_digests: { [version]: sha256 } } } },
  };
  const html = productPage(marketProducts(options));
  assert.throws(() => marketProducts({ ...options, index: { version: 2, schema_version: 2 } }), /v3/);
  const child = 'agistack.optional';
  const family = {
    ...options, families: [[id, child]], releases: [...options.releases, { id: child, version }],
  };
  assert.throws(() => marketProducts(family), /missing/i);
  // Suppress the whole product if a selected child has been withdrawn.
  options.index.release_policy.releases.push({
    plugin_id: child, version, state: 'withdrawn', reason: 'Sunset', archive_sha256: sha256,
  });
  const hidden = marketProducts(family);
  assert.deepEqual(hidden.products, []);
  assert.deepEqual(hidden.members, []);
  assert.equal(marketProducts(options).products.length, 1);
  assert(html.includes('&lt;Test &amp; Co&gt;'));
  assert(html.includes(asset(version).download_url));
  assert(!html.includes(next));
  assert.throws(() => marketProducts({ ...options, trusted: new Set() }), /publisher/);
  assert.throws(() => marketProducts({ ...options, repository: 'wrong/repo' }), /source/);
  assert.throws(() => marketProducts({ ...options, releaseState: null }), /active version/);
  pkg.versions[1].sha256 = '3'.repeat(64);
  assert.throws(() => marketProducts(options), /Changed published bytes/);
});

test('only an authorized Pages publisher stages and signs products after dual-index verification', () => {
  const workflow = readFileSync(resolve(root, '.github/workflows/plugin-market-index.yml'), 'utf8');
  const stage = workflow.indexOf('- name: Stage signed modules for product downloads');
  const sign = workflow.indexOf('- name: Sign and verify complete products');
  const upload = workflow.indexOf('- name: Upload GitHub Pages artifact');
  assert(stage > 0 && stage < sign && sign < upload);
  assert.match(workflow.slice(0, stage), /node scripts\/check-market-publication\.mjs verify\n/);
  const downloadStep = workflow.slice(stage, sign);
  const signingStep = workflow.slice(sign, upload);
  for (const step of [downloadStep, signingStep]) assert.match(step, /if: env\.PUBLISH == 'true'/);
  assert.match(downloadStep, /market-products\.mjs stage/);
  assert.doesNotMatch(downloadStep, /SIGNING_KEY/);
  assert.match(signingStep, /market-products\.mjs publish/);
  assert.doesNotMatch(signingStep, /GH_TOKEN|MARKET_SIGNING_KEY/);
});
