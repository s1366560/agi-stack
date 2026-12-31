import test from 'node:test';
import assert from 'node:assert/strict';
import { selectReleaseScope } from './changesets.mjs';
import { evaluatePublisherGate } from './publisher-gate.mjs';
import { evaluatePluginsClientReadiness } from './client-readiness.mjs';
import { AUTOMATIONS, COMPONENTS, resolveAutomationInputs } from './automation-bundle.mjs';

const [a, b] = COMPONENTS.map((id) => ({
  plugin_id: id, tag: `${id}@1.2.0`, version: '1.2.0', pkg_file: `${id}-1.2.0.agipkg`,
}));
const dispatch = { publish_targets: [a], reuse_targets: [b] };
const sha256 = '2'.repeat(64);
const index = { packages: [{ id: b.plugin_id, versions: [{ version: '1.2.0', sha256 }] }] };

test('automations combines staged and exact previously published signed archives in service order', () => {
  assert.deepEqual(resolveAutomationInputs(dispatch, index), [
    { tag: a.tag, file: a.pkg_file, sha256: null },
    { tag: b.tag, file: b.pkg_file, sha256 },
  ]);
});

test('no implicit latest version or file fallback for incomplete, ambiguous or unverified inputs', () => {
  assert.throws(() => resolveAutomationInputs({ ...dispatch, reuse_targets: [] }, index));
  assert.throws(() => resolveAutomationInputs({ ...dispatch, reuse_targets: [a, b] }, index));
  assert.throws(() => resolveAutomationInputs({ ...dispatch, reuse_targets: [{ ...b, pkg_file: '../asset' }] }, index));
  assert.throws(() => resolveAutomationInputs(dispatch, { packages: [] }));
  assert.throws(() => resolveAutomationInputs(dispatch, { packages: [...index.packages, ...index.packages] }));
});

test('index repair hints cannot substitute for a unique signed automation component digest', () => {
  const candidate = { ...dispatch, index_repair_targets: [b.tag] };
  const pkg = index.packages[0];
  for (const packages of [
    [], [pkg, { id: b.plugin_id, versions: [] }],
    [{ ...pkg, versions: [...pkg.versions, ...pkg.versions] }],
    [{ ...pkg, versions: [{ version: '1.2.1', sha256 }] }],
    [{ ...pkg, versions: [{ version: b.version }] }],
    [{ ...pkg, versions: [{ version: b.version, sha256: 'invalid' }] }],
  ]) {
    assert.throws(() => resolveAutomationInputs(candidate, { packages }), /Repair the signed v2 index separately/);
  }
});

test('a named release group containing both components also selects the generated envelope', () => {
  const inventory = { byId: new Map([AUTOMATIONS, ...COMPONENTS].map(id => [id, {}])) };
  const changesets = { files: [{ changes: COMPONENTS.map(plugin_id => ({
    plugin_id, bump: 'patch', release_group: 'schedules',
  })) }] };
  assert.deepEqual(selectReleaseScope(inventory, changesets, undefined, 'schedules'), {
    release_group: 'schedules', plugin_ids: [AUTOMATIONS, ...COMPONENTS],
  });
  assert.throws(() => selectReleaseScope(inventory, changesets, COMPONENTS[0]), /--release-group/);
});

test('an envelope waits for both signed components to pass the client gate', () => {
  const items = [AUTOMATIONS, ...COMPONENTS].map((plugin_id) => ({
    plugin_id, action: 'publish', to_version: '1.2.0', from_version: '1.1.0',
    requires_client_first: plugin_id === COMPONENTS[0],
  }));
  const inventory = { byId: new Map(items.map((item) => [item.plugin_id, {}])) };
  const { deferredPluginIds } = evaluatePluginsClientReadiness({ items, inventory });
  assert.deepEqual(deferredPluginIds, new Set([AUTOMATIONS, COMPONENTS[0]]));
});

test('a v2-only envelope still needs the capability and a compatible signed client', () => {
  const id = AUTOMATIONS;
  const version = '0.1.0';
  const required = ['package:automations-v1'];
  const check = (required_capabilities, legacy_v1_excluded = [id]) => {
    const manifest = { id, version, schema_version: '2.1', runtime: { kind: 'declarative', parallel: true },
      compatibility: { host_api: '^0.2.0', required_capabilities } };
    const policy = {
      host_releases: [{ id: 'desktop-0.2.0', host_version: '0.2.0', client_version: '0.2.0',
        host_api: '0.2.0', max_schema_version: '2.2', channel: 'stable', capabilities: [] }],
      legacy_v1_excluded,
    };
    return evaluatePublisherGate({
      inventory: { officialPlugins: [{ id, version, manifest }] },
      v2Index: { packages: [] }, policy,
    }).blockers.map(b => b.code);
  };
  assert.ok(check([]).includes('BLOCK_AUTOMATIONS_CAPABILITY'));
  assert.ok(check(required, []).includes('BLOCK_LEGACY_V1_UNPROTECTED'));
  const blocked = check(required);
  assert.ok(blocked.some(code => code.startsWith('BLOCK_CLIENT_')), JSON.stringify(blocked));
  assert.ok(!blocked.includes('BLOCK_LEGACY_V1_UNPROTECTED'));
});
