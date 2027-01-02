import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { makeLiveV2, makeSigner } from './market-fixtures.mjs';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { AUTOMATIONS, COMPONENTS, resolveAutomationInputs } from './automation-bundle.mjs';
import { makeSignedDesktopRelease } from './desktop-release-fixture.mjs';
import { archiveFixtureArgs, createSyntheticWorkspace } from './fixtures.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { DISPATCH_MODE, evaluatePublishDispatch } from './publish-dispatch.mjs';
import { buildReleaseStateFromLiveIndex } from './release-state.mjs';
import { evaluatePublisherGate } from './publisher-gate.mjs';
import { applyReleasePlanTransaction } from './tx-sync.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const REPO_ROOT = path.resolve(fileURLToPath(new URL('../..', import.meta.url)));
const CLI_PATH = path.join(REPO_ROOT, 'scripts/plugin-governance/cli.mjs');

function runCliJson(args) {
  const out = execFileSync('node', [CLI_PATH, ...args], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  return JSON.parse(out);
}

for (const [flag, single] of [[null, null], ...COMPONENTS.flatMap(id => [['--only', id], ['--plugin', id]])]) {
  test(`automation release (${flag ? flag + ' ' + single : 'unified'}) derives the envelope and requires a signed sibling`, (t) => {
    const fx = createSyntheticWorkspace(t, { automations: true });
    const kp = makeSigner();
    const changed = single ?? COMPONENTS[0];
    const reused = COMPONENTS.find(id => id !== changed);
    fx.write('market/trusted-publishers.json', JSON.stringify({ [kp.keyId]: kp.pubB64 }));
    for (const id of [AUTOMATIONS, ...COMPONENTS]) {
      fx.write(`plugins/${id}/agistack-plugin.toml`, [
        'schema_version = "2.1"', `id = "${id}"`, `name = "${id}"`, 'version = "1.0.0"',
        '[compatibility]', 'host_api = "^0.2.0"', '[runtime]', 'kind = "declarative"', 'parallel = true',
      ].join('\n'));
    }
    const original = makeLiveV2(fx, kp.keyId);
    const signed = (index) => {
      const v2Bytes = Buffer.from(JSON.stringify(index));
      return { v2Bytes, v2SigBytes: kp.signBytes(v2Bytes) };
    };
    const state = buildReleaseStateFromLiveIndex({ repoRoot: fx.root, ...signed(original), requireSignature: true });
    fx.write('market/release-state.json', JSON.stringify(state));
    const githubReleases = original.packages.flatMap(({ id, versions }) => versions.map(({ version }) => ({
      tag_name: `${id}@${version}`, assets: [{ name: `${id}-${version}.agipkg`, state: 'uploaded',
        digest: 'sha256:' + state.packages[id].archive_sha256 }],
    })));
    const dispatch = (index) => evaluatePublishDispatch({
      repoRoot: fx.root, ...signed(index), requireV2Signature: true, requirePayload: true, githubReleases,
    });
    const missing = { ...original, packages: original.packages.filter((pkg) => pkg.id !== reused) };
    const repair = dispatch(missing);
    assert.equal(repair.mode, DISPATCH_MODE.INDEX_ONLY_REUSE_PUBLISHED);
    assert.deepEqual(repair.index_repair_targets, [`${reused}@1.0.0`]);
    assert.deepEqual(repair.publish_targets, []);

    const changedFile = `plugins/${changed}/ui/src/index.tsx`;
    fx.write(changedFile, 'export const App = () => "changed";\n');
    fx.writeChangeset('schedule.json', {
      schema_version: 1, id: 'schedule', summary: 'Patch schedules', changes: [{ plugin_id: changed, bump: 'patch' }],
    });
    if (single) {
      fx.write(`plugins/${reused}/ui/src/index.tsx`, 'export const App = () => "future";\n');
      fx.writeChangeset('later.json', {
        schema_version: 1, id: 'later', summary: 'Not selected', changes: [{ plugin_id: reused, bump: 'minor' }],
      });
    }
    const archives = archiveFixtureArgs(fx, state, { missing: single ? [reused, AUTOMATIONS] : [] });
    const selector = single ? [flag, single] : ['--changed-files', `${changedFile},.changesets/schedule.json`];
    const plan = runCliJson(['plan', ...archives, '--root', fx.root, '--format', 'json', ...selector]);
    assert.equal(plan.status, 'READY', JSON.stringify(plan.blockers));
    const missingMember = githubReleases.filter(r => r.tag_name !== reused + '@1.0.0');
    fx.write('remote.json', JSON.stringify(missingMember));
    assert.throws(() => runCliJson(['plan', ...archives, '--root', fx.root,
      ...selector, '--github-releases', 'remote.json']),
      e => JSON.parse(e.stdout).blockers.some(b => b.code === 'BLOCK_MISSING_PUBLISHED_RELEASE' && b.plugin_id === reused));
    const inventory = loadWorkspaceInventory(fx.root);
    const apply = releases => applyReleasePlanTransaction({ repoRoot: fx.root, plan, inventory, githubReleases: releases });
    const wrong = structuredClone(githubReleases);
    wrong.find(r => r.tag_name === reused + '@1.0.0').assets[0].digest = 'sha256:' + 'e'.repeat(64);
    for (const releases of [null, missingMember, wrong]) {
      assert.throws(() => apply(releases), /Missing or mismatched GitHub release asset/);
      assert.equal(JSON.parse(readFileSync(path.join(fx.root, '.changesets/schedule.json'))).id, 'schedule');
    }
    apply(githubReleases);
    if (single) {
      assert.equal(plan.items.find(i => i.plugin_id === reused).action, 'deferred_not_selected');
      assert.equal(plan.items.find(i => i.plugin_id === AUTOMATIONS).to_version, '1.0.1');
      assert.equal(JSON.parse(readFileSync(path.join(fx.root, '.changesets/later.json'))).id, 'later');
    }

    const mismatch = evaluatePublishDispatch({
      repoRoot: fx.root, ...signed(original), requireV2Signature: true, requirePayload: true, githubReleases: wrong,
    });
    assert.ok(mismatch.blockers.some(b => b.code === 'BLOCK_MISSING_PUBLISHED_RELEASE' && b.plugin_id === reused));
    const blocked = dispatch(missing);
    assert.equal(blocked.status, 'BLOCKED', JSON.stringify(blocked));
    assert.deepEqual(blocked.publish_targets, []);
    assert.ok(blocked.blockers.some((b) => b.code === 'PUBLISHED_VERSION_DRIFT_REPLAN_REQUIRED' && b.plugin_id === reused));
    assert.ok(blocked.blockers.some((b) => b.plugin_id === reused && b.message.includes('Repair the signed v2 index separately')));
    const tampered = evaluatePublishDispatch({
      repoRoot: fx.root, ...signed(missing), v2Bytes: signed(original).v2Bytes, requireV2Signature: true, githubReleases,
    });
    assert.ok(tampered.blockers.some((b) => b.code === 'BLOCK_INVALID_INDEX_SIGNATURE'));
    const conflict = structuredClone(original);
    conflict.packages.find((p) => p.id === reused).versions[0].sha256 = 'f'.repeat(64);
    assert.ok(dispatch(conflict).blockers.some((b) => b.code === 'BLOCK_RELEASE_STATE_LIVE_DIGEST_MISMATCH'));
    delete conflict.packages.find((p) => p.id === reused).versions[0].sha256;
    assert.ok(dispatch(conflict).blockers.some((b) => b.code === 'BLOCK_MISSING_PUBLISHED_RELEASE'));
    const fixed = dispatch(original);
    assert.equal(fixed.status, 'READY', JSON.stringify(fixed.blockers));
    assert.deepEqual(fixed.publish_targets.map((p) => p.plugin_id), [AUTOMATIONS, changed]);
    const inputs = resolveAutomationInputs(fixed, original);
    assert.equal(inputs[COMPONENTS.indexOf(reused)].sha256, state.packages[reused].archive_sha256);
    assert.equal(inputs[COMPONENTS.indexOf(changed)].sha256, null);
    const pending = structuredClone(plan);
    delete pending.items.find(i => i.plugin_id === changed).payload_comparison;
    pending.plan_sha256 = computePlanSha256(pending);
    fx.write('market/release-plan.json', JSON.stringify(pending));
    assert.ok(dispatch(original).blockers.some(b => b.code === 'BLOCK_INVALID_PAYLOAD_COMPARISON'));
  });
}

test('client deferral of the envelope preserves the component until the published desktop supports both', (t) => {
  const fx = createSyntheticWorkspace(t, { includeCurated: false, automations: true });
  const [reused, changed] = COMPONENTS;
  const kp = makeSigner();
  const policy = {
    schema_version: 1, legacy_v1_caps: {}, legacy_v1_excluded: [AUTOMATIONS, ...COMPONENTS],
    legacy_v1_allowed_versions: {}, legacy_v1_upgrade_notes: {}, package_overrides: {},
    host_releases: [{ id: 'desktop-0.2.0', host_version: '0.2.0', client_version: '0.2.0',
      host_api: '0.2.0', max_schema_version: '2.2', channel: 'stable',
      capabilities: ['execution:process'], service_contracts: {} }],
  };
  const required = id => id === AUTOMATIONS ? 'package:automations-v1' : 'host_port:task';
  fx.write('market/trusted-publishers.json', JSON.stringify({ [kp.keyId]: kp.pubB64 }));
  fx.write('market/host-compatibility.json', JSON.stringify(policy));
  for (const id of [AUTOMATIONS, ...COMPONENTS]) {
    fx.write(`plugins/${id}/agistack-plugin.toml`, [
      'schema_version = "2.1"', `id = "${id}"`, `name = "${id}"`, 'version = "1.0.0"',
      '[compatibility]', 'host_api = "^0.2.0"', `required_capabilities = ["${required(id)}"]`,
      '[runtime]', id === AUTOMATIONS ? 'kind = "declarative"' : 'kind = "wasm_module"', 'parallel = true',
      id === AUTOMATIONS ? '' : 'entry = "backend/plugin.wasm"',
    ].join('\n'));
  }
  const live = makeLiveV2(fx, kp.keyId);
  live.host_releases = policy.host_releases;
  for (const pkg of live.packages.filter(p => [AUTOMATIONS, ...COMPONENTS].includes(p.id))) {
    pkg.versions[0].contracts.required_capabilities = [required(pkg.id)];
  }
  const v2Bytes = Buffer.from(JSON.stringify(live));
  const signed = { v2Bytes, v2SigBytes: kp.signBytes(v2Bytes) };
  const state = buildReleaseStateFromLiveIndex({ repoRoot: fx.root, ...signed, requireSignature: true });
  fx.write('market/release-state.json', JSON.stringify(state));
  fx.writeChangeset('wf.json', { schema_version: 1, id: 'wf', summary: 'patch',
    changes: [{ plugin_id: changed, bump: 'patch' }] });
  fx.write(`plugins/${changed}/ui/src/index.tsx`, 'export const App = () => "changed";');
  const archives = archiveFixtureArgs(fx, state, { missing: [reused, AUTOMATIONS] });
  function planFor(capabilities) {
    const { trustedKeys, release } = makeSignedDesktopRelease({ capabilities });
    fx.write('clients.json', JSON.stringify([release]));
    fx.write('apps/desktop/update-trusted-keys.json', JSON.stringify(trustedKeys));
    return runCliJson(['plan', '--root', fx.root, '--plugin', changed, '--client-releases', 'clients.json',
      '--trusted-client-keys', 'apps/desktop/update-trusted-keys.json', ...archives]);
  }
  const caps = ['execution:process', required(changed)];
  const waiting = planFor(caps);
  assert.equal(waiting.status, 'DEFERRED_WAITING_FOR_CLIENT');
  assert.equal(waiting.items.find(i => i.plugin_id === changed).blocked_by_dependency, AUTOMATIONS);
  assert.equal(waiting.items.find(i => i.plugin_id === reused).action, 'deferred_not_selected');
  assert.deepEqual(waiting.consumed_changesets, []);
  assert.equal(waiting.deferred_changesets[0].id, 'wf');
  const plan = planFor([...caps, required(AUTOMATIONS)]);
  assert.equal(plan.status, 'READY');
  const inventory = loadWorkspaceInventory(fx.root);
  const manifest = path.join(fx.root, 'plugins', changed, 'agistack-plugin.toml');
  const before = readFileSync(manifest, 'utf8');
  const rejected = issue => issue.code === 'BLOCK_MISSING_PUBLISHED_RELEASE' && issue.plugin_id === reused;
  for (const withdrawal of ['revoked', 'withdrawn', 'retired']) {
    const marketPolicy = { schema_version: 1, releases: [{ plugin_id: reused, version: '1.0.0',
      archive_sha256: state.packages[reused].archive_sha256, state: withdrawal, reason: 'component unavailable' }] };
    fx.write('plugins/market-policy.json', JSON.stringify(marketPolicy));
    assert.throws(() => planFor([...caps, required(AUTOMATIONS)]),
      error => JSON.parse(error.stdout).blockers.some(rejected));
    assert.throws(() => applyReleasePlanTransaction({ repoRoot: fx.root, plan, inventory }),
      /Cannot bundle/);
    assert.equal(readFileSync(manifest, 'utf8'), before);
    assert.equal(JSON.parse(readFileSync(path.join(fx.root, '.changesets/wf.json'))).id, 'wf');
    fx.write('plugins/market-policy.json', JSON.stringify({ schema_version: 1, releases: [] }));
    const index = { ...live, version: 3, schema_version: 3, release_policy: marketPolicy,
      packages: live.packages.filter(pkg => pkg.id !== reused) };
    const gate = evaluatePublisherGate({ inventory, v2Index: index, releaseState: state, releasePlan: plan,
      policy, clientReleases: [], trustedClientKeys: {} });
    assert.ok(gate.blockers.some(rejected), JSON.stringify(gate.blockers));
  }
  const archive = 'target/published/' + reused + '-1.0.0.agipkg';
  const prior = readFileSync(path.join(fx.root, archive), 'utf8');
  fx.write(archive, JSON.stringify({ ...JSON.parse(prior), trusted: false }));
  assert.throws(() => planFor([...caps, required(AUTOMATIONS)]),
    error => JSON.parse(error.stdout).blockers.some(rejected));
  assert.equal(readFileSync(manifest, 'utf8'), before);
  fx.write(archive, prior);
  const partial = structuredClone(plan);
  partial.items.find(item => item.plugin_id === AUTOMATIONS).action = 'deferred_waiting_for_client';
  partial.plan_sha256 = computePlanSha256(partial);
  assert.throws(() => applyReleasePlanTransaction({
    repoRoot: fx.root, plan: partial, inventory: loadWorkspaceInventory(fx.root),
  }), /must regenerate/);
  const githubReleases = live.packages.map(({ id, version }) => ({
    tag_name: `${id}@${version}`, assets: [{ name: `${id}-${version}.agipkg`, state: 'uploaded',
        digest: 'sha256:' + state.packages[id].archive_sha256 }],
  }));
  applyReleasePlanTransaction({ repoRoot: fx.root, plan, inventory, githubReleases });
  const dispatch = evaluatePublishDispatch({ repoRoot: fx.root, githubReleases, ...signed,
    requireV2Signature: true, requirePayload: true, hostCompatibilityPolicy: policy });
  assert.deepEqual(dispatch.publish_targets.map(t => t.plugin_id), [AUTOMATIONS, changed]);
});
