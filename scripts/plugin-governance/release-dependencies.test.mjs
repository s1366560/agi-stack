import assert from 'node:assert/strict';
import test from 'node:test';
import { checkCatalogReleases, checkReleaseDependencies, unavailableCatalogConsumers } from './release-dependencies.mjs';
import { evaluatePluginsClientReadiness } from './client-readiness.mjs';

function fixture() {
  const plugins = [
    { id: 'provider', manifest: { provides: ['capability:tools'], events: { handles: [{ topic: 'search' }] } }, dependencies: [] },
    { id: 'consumer', dependencies: [{ target: 'capability:tools', version_range: '^2.0.0' }] },
    { id: 'event-client', dependencies: [{ target: 'event:search' }] },
    { id: 'optional', dependencies: [{ target: 'capability:tools', optional: true, version_range: '^2.0.0' }] },
  ];
  const inventory = { allPlugins: plugins, officialPlugins: plugins, byId: new Map(plugins.map((p) => [p.id, p])) };
  const versions = new Map(plugins.map((p) => [p.id, '1.0.0']));
  const items = plugins.map((p) => ({
    plugin_id: p.id, action: 'publish', requires_client_first: p.id === 'provider',
    from_version: '1.0.0', to_version: '2.0.0',
  }));
  return { inventory, versions, items };
}

test('required capabilities and event handlers are resolved at shipping versions, optional constraints degrade', () => {
  const { inventory, versions, items } = fixture();
  const check = () => checkReleaseDependencies(inventory, versions, new Set()).map((i) => i.plugin_id);
  assert.deepEqual(check(), ['consumer']);
  versions.set('provider', '2.0.0');
  assert.deepEqual(check(), []);
  versions.delete('provider');
  assert.deepEqual(check(), ['consumer', 'event-client']);
  const { deferredPluginIds } = evaluatePluginsClientReadiness({ inventory, items, clientReleases: [] });
  assert.deepEqual([...deferredPluginIds], ['provider', 'consumer']);
});

test('explicit release groups cross file boundaries without coupling unrelated entries', () => {
  const { inventory, items } = fixture();
  const noop = items.find(item => item.plugin_id === 'event-client');
  Object.assign(noop, { action: 'reuse', verdict: 'REUSE_NOOP_DIFF', to_version: noop.from_version });
  const changesets = { files: [
    { changes: [{ plugin_id: 'provider', release_group: 'runtime' }, { plugin_id: 'optional' }] },
    { changes: [{ plugin_id: 'event-client', release_group: 'runtime' }] },
  ] };
  const { deferredPluginIds } = evaluatePluginsClientReadiness({ inventory, items, changesets, clientReleases: [] });
  assert.deepEqual([...deferredPluginIds], ['provider', 'consumer', 'event-client']);
});

test('retained capability providers and event topics come from their actual published version', () => {
  const { inventory, versions } = fixture();
  versions.set('provider', '2.0.0');
  const provider = { dependency_metadata: {
    '1.0.0': { dependencies: [], provides: ['capability:tools', 'event:search'] },
    '2.0.0': { dependencies: [], provides: [] },
  } };
  const check = () => checkReleaseDependencies(inventory, versions, new Set(['provider']), { packages: { provider } });
  assert.deepEqual(check().map(i => i.code), ['BLOCK_MISSING_DEPENDENCY', 'BLOCK_MISSING_DEPENDENCY']);
  inventory.byId.get('provider').manifest = {};
  provider.dependency_metadata['2.0.0'].provides = ['capability:tools', 'event:search'];
  assert.deepEqual(check(), []);
});

test('capability protocol major is independent from package SemVer and cannot be borrowed from a deferred build', () => {
  const { inventory, items, versions } = fixture();
  inventory.byId.get('provider').manifest.delivery = { provides: { 'capability:tools': 2 } };
  inventory.byId.get('consumer').manifest = { delivery: { requires: { 'capability:tools': 1 } } };
  inventory.byId.get('consumer').dependencies[0].version_range = '>=1.0.0';
  assert.deepEqual(checkReleaseDependencies(inventory, versions, new Set()).map(i => i.plugin_id), ['consumer']);
  inventory.byId.get('consumer').manifest.delivery.requires['capability:tools'] = 2;
  assert.deepEqual(checkReleaseDependencies(inventory, versions, new Set()), []);
  const evaluate = baseline => [...evaluatePluginsClientReadiness({
    inventory, items: structuredClone(items), baseline, clientReleases: [],
  }).deferredPluginIds];
  assert.deepEqual(evaluate(null), ['provider', 'consumer']);
  const provider = { release_tag: 'provider@1.0.0', delivery: { provides: { 'capability:tools': 2 } } };
  assert.deepEqual(evaluate({ packages: { provider } }), ['provider']);
});


test('request handlers are exclusive inside a dependency chain but subscribers may share a topic', () => {
  const provider = id => ({ id, dependencies: [], manifest: {
    events: { handles: [{ topic: 'notes.read' }], subscribes: [{ topic: 'notes.change' }] },
  } });
  const alpha = provider('test.alpha');
  const beta = provider('test.beta');
  beta.dependencies.push({ target: alpha.id });
  const plugins = [alpha, beta];
  const inventory = { allPlugins: plugins, officialPlugins: plugins, byId: new Map(plugins.map(p => [p.id, p])) };
  const versions = new Map(plugins.map(p => [p.id, '1.0.0']));
  const check = () => checkReleaseDependencies(inventory, versions, new Set()).map(issue => issue.plugin_id);
  assert.deepEqual(check(), [beta.id]);
  beta.manifest.events.handles = [];
  assert.deepEqual(check(), []);
});

test('only dependency chains with an acyclic installation order can serve new consumers', () => {
  const { inventory, versions } = fixture();
  versions.set('provider', '2.0.0');
  const provider = inventory.byId.get('provider');
  provider.dependencies.push({ target: 'consumer' });
  const check = () => checkReleaseDependencies(inventory, versions, new Set()).map(i => i.plugin_id).sort();
  assert.deepEqual(check(), ['consumer', 'event-client', 'provider']);
  provider.dependencies[0].optional = true;
  assert.deepEqual(check(), ['consumer', 'event-client', 'provider']);
  provider.dependencies[0].optional = false;
  const other = { id: 'other', manifest: { provides: ['capability:tools'] }, dependencies: [] };
  inventory.byId.set('other', other);
  versions.set('other', '2.0.1');
  // The consumer can run with the alternative alone. The original provider
  // cannot install that alternative alongside itself to break its own cycle.
  assert.deepEqual(check(), ['event-client', 'provider']);
  versions.set('other', '1.0.0');
  assert.deepEqual(check(), ['consumer', 'event-client', 'provider']);
});

test('the signed index rejects self cycles, multi-hop cycles and mandatory downstreams, leaving optional consumers usable', () => {
  const asset = (id, target, optional = false) => ({ id, version: '1.0.0', versions: [{
    version: '1.0.0', dependencies: [{ target, optional }], provides: ['capability:' + id],
  }] });
  const index = { packages: [asset('a', 'capability:b'), asset('b', 'c'), asset('c', 'a'),
    asset('direct', 'direct'), asset('downstream', 'a'), asset('optional', 'a', true)] };
  assert.deepEqual([...unavailableCatalogConsumers(index).keys()].sort(), ['a', 'b', 'c', 'direct', 'downstream']);
});

test('an already exported prefix of a batch still binds its original pre-upgrade archive', () => {
  const { inventory, versions } = fixture();
  const pkg = { trusted: true, latest_stable_version: '2.0.0', exported_versions: ['1.0.0','2.0.0'],
    version_digests: { '1.0.0': 'a'.repeat(64), '2.0.0': 'b'.repeat(64) } };
  const items = [...versions.keys()].map(plugin_id => ({ plugin_id, action: 'publish' }));
  items[0].previous_archive = { version: '1.0.0', archive_sha256: 'a'.repeat(64),
    dependency_metadata: { dependencies: [], provides: ['capability:tools'] } };
  versions.set('provider', '2.0.0');
  const check = () => checkReleaseDependencies(inventory, versions, null, { packages: { provider: pkg } }, items);
  assert.deepEqual(check(), []);
  pkg.version_digests['1.0.0'] = 'f'.repeat(64);
  assert.ok(check().some(issue => issue.code === 'BLOCK_UNVERIFIED_DEPENDENCY'));
});

test('optional self bindings close cycles only when the version matches', () => {
  const dep = { target: 'capability:loop', optional: true };
  const index = { packages: [{ id: 'self', version: '1.0.0', versions: [
    { version: '1.0.0', provides: [dep.target], dependencies: [dep] },
  ] }] };
  assert.equal(unavailableCatalogConsumers(index).get('self'), dep.target);
  dep.version_range = '^2.0.0';
  assert.equal(unavailableCatalogConsumers(index).size, 0);
});

test('one install cannot claim two incompatible providers and retries a viable alternative', () => {
  const asset = (id, provides, targets = []) => ({ id, version: '1.0.0', versions: [
    { version: '1.0.0', provides, dependencies: targets.map(target => ({ target })) },
  ] });
  const index = { packages: [
    asset('a', ['capability:x', 'capability:y']), asset('b', ['capability:y']),
    asset('pair', [], ['capability:x', 'b']),
  ] };
  assert.deepEqual([...unavailableCatalogConsumers(index).keys()], ['pair']);
  index.packages.push(asset('c', ['capability:x']));
  assert.equal(unavailableCatalogConsumers(index).size, 0);
});

test('a compatible end state still needs a sequential update and reverse rollback order', () => {
  const previous = '1.0.0';
  const version = '2.0.0';
  const consumer = (v, range) => ({ version: v, provides: [], dependencies: [{ target: 'provider', version_range: range }] });
  const index = { packages: [
    { id: 'provider', version, versions: [version, previous].map(v => ({ version: v, provides: [], dependencies: [] })) },
    { id: 'consumer', version, versions: [consumer(version, '^2.0.0'), consumer(previous, '^1.0.0')] },
  ] };
  const state = { packages: Object.fromEntries(index.packages.map(p => [p.id, {
    latest_stable_version: previous, exported_versions: [previous], dependency_metadata: { [previous]: p.versions[1] },
  }])) };
  const published = index.packages.map(({ id }) => ({ id, version }));
  const items = published.map(({ id }) => ({ plugin_id: id, action: 'publish' }));
  const check = () => {
    const plugins = index.packages.map(p => ({ id: p.id, manifest: p.versions[0], dependencies: p.versions[0].dependencies }));
    const inventory = { officialPlugins: plugins, byId: new Map(plugins.map(p => [p.id, p])) };
    const versions = new Map(plugins.map(p => [p.id, version]));
    return checkReleaseDependencies(inventory, versions, null, state, items);
  };
  assert.equal(check()[0].code, 'BLOCK_PROVIDER_TRANSITION');
  assert.throws(() => checkCatalogReleases(index, published, state), /simultaneous/);
  for (const first of [0, 1]) {
    const edge = index.packages[1].versions[first].dependencies[0];
    const range = edge.version_range;
    edge.version_range = '>=1.0.0';
    assert.deepEqual(check(), []);
    checkCatalogReleases(index, published, state);
    edge.version_range = range;
  }
});

test('a provider on another platform cannot hide a required client-first deferral', () => {
  const { inventory, items } = fixture();
  inventory.byId.get('consumer').manifest = { compatibility: { platforms: ['desktop'] } };
  const fallback = { id: 'other', manifest: { provides: ['capability:tools'], platforms: ['cloud'] }, dependencies: [] };
  inventory.byId.set(fallback.id, fallback);
  inventory.officialPlugins.push(fallback);
  items.push({ plugin_id: fallback.id, action: 'publish', from_version: '1.0.0', to_version: '2.0.0' });
  const evaluate = () => evaluatePluginsClientReadiness({
    inventory, items: structuredClone(items), clientReleases: [],
  }).deferredPluginIds;
  assert.ok(evaluate().has('consumer'));
  fallback.manifest.platforms = ['web'];
  assert.ok(!evaluate().has('consumer'));
});
