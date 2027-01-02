// Synthetic signed indexes and desktop policy. Archive comparisons use the
// same deterministic payload probe fixture as release-scope.test.mjs.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { appendFileSync, readFileSync, unlinkSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { checkDualIndexPublication } from '../check-market-publication.mjs';
import { createSyntheticWorkspace, archiveFixtureArgs } from './fixtures.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { makeSigner, makeLiveV2 } from './market-fixtures.mjs';
import { marketProducts } from './market-products.mjs';
import { evaluatePublishDispatch } from './publish-dispatch.mjs';
import { evaluatePublisherGate } from './publisher-gate.mjs';
import { buildReleaseStateFromLiveIndex } from './release-state.mjs';
import { applyReleasePlanTransaction } from './tx-sync.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const cli = fileURLToPath(new URL('./cli.mjs', import.meta.url));
const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const lsp = 'agistack.lsp';
const policy = {
  schema_version: 1, legacy_v1_caps: {}, legacy_v1_excluded: [],
  legacy_v1_allowed_versions: {}, legacy_v1_upgrade_notes: {}, package_overrides: {},
  host_releases: [{ id: 'desktop-0.2.0', host_version: '0.2.0', client_version: '0.2.0',
    host_api: '0.2.0', max_schema_version: '2.2', channel: 'stable',
    capabilities: ['execution:process'], service_contracts: {} }],
};

function fixture(t, {
  range = '=0.3.13', previous = false, selected = [bot], snapshot = true, sourceProof = false, includeCurated = false,
} = {}) {
  const ws = createSyntheticWorkspace(t, { includeCurated, botDepRange: range });
  const kp = makeSigner();
  const signed = index => {
    const v2Bytes = Buffer.from(JSON.stringify(index));
    return { v2Bytes, v2SigBytes: kp.signBytes(v2Bytes) };
  };
  ws.write('market/trusted-publishers.json', JSON.stringify({ [kp.keyId]: kp.pubB64 }));
  const old = makeLiveV2(ws, kp.keyId, previous ? { [agent]: { versions: ['0.3.13', '0.3.12'] } } : {});
  old.host_releases = policy.host_releases;
  const inventory = () => loadWorkspaceInventory(ws.root);
  const plugins = inventory().byId;
  if (snapshot) for (const pkg of old.packages) {
    for (const asset of pkg.versions) {
      asset.provides = [];
      asset.dependencies = plugins.get(pkg.id).dependencies;
    }
  }
  const receipts = buildReleaseStateFromLiveIndex({ repoRoot: ws.root, ...signed(old), requireSignature: true,
    includeWorkspaceDigests: sourceProof, verifySourceShaMatchesHead: false });
  const marketPolicy = { schema_version: 1, releases: [{
    plugin_id: agent, version: '0.3.13', archive_sha256: receipts.packages[agent].archive_sha256,
    state: 'revoked', reason: 'withdraw test provider',
  }] };
  const live = { ...structuredClone(old), version: 3, schema_version: 3, release_policy: marketPolicy };
  const provider = live.packages.find(p => p.id === agent);
  provider.versions.shift();
  if (previous) provider.version = '0.3.12';
  else live.packages = live.packages.filter(p => p.id !== agent);
  const ledger = buildReleaseStateFromLiveIndex({
    repoRoot: ws.root, ...signed(live), requireSignature: true, prevState: receipts,
  });
  const setPolicy = revoked => {
    ws.write('plugins/market-policy.json', JSON.stringify(revoked ? marketPolicy : { schema_version: 1, releases: [] }));
    ws.write('market/release-state.json', JSON.stringify(revoked ? ledger : receipts));
  };
  setPolicy(false);
  ws.writeChangeset('patch.json', { schema_version: 1, id: 'patch', summary: 'patch',
    changes: selected.map(plugin_id => ({ plugin_id, bump: 'patch' })) });
  for (const id of selected) ws.write(`plugins/${id}/backend/src/lib.rs`, 'pub fn updated() {}');
  const githubReleases = old.packages.flatMap(p => p.versions.map(v => ({
    tag_name: p.id + '@' + v.version,
    assets: [{ name: p.id + '-' + v.version + '.agipkg', state: 'uploaded' }],
  })));
  const archives = archiveFixtureArgs(ws, ledger, { missing: [...plugins.keys()].filter(id => !selected.includes(id)) });
  const selector = selected.length === 1 ? ['--plugin', selected[0]] : ['--only', selected.join(',')];
  const plan = () => JSON.parse(execFileSync(process.execPath, [cli, 'plan', '--root', ws.root, ...selector, ...archives],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }));
  const apply = proposal => applyReleasePlanTransaction({ repoRoot: ws.root, plan: proposal, inventory: inventory() });
  const gate = proposal => evaluatePublisherGate({ inventory: inventory(), v2Index: live,
    releaseState: ledger, releasePlan: proposal, policy, clientReleases: [], trustedClientKeys: {} });
  const dispatch = (index = live) => evaluatePublishDispatch({ repoRoot: ws.root, githubReleases, ...signed(index),
    requireV2Signature: true, requirePayload: true, hostCompatibilityPolicy: policy });
  function requireProvider(id, target) {
    appendFileSync(join(ws.root, 'plugins', id, 'agistack-plugin.toml'),
      '\n[[dependencies]]\ntarget = "' + target + '"\noptional = false\n');
  }
  return { ws, old, live, setPolicy, plan, apply, gate, dispatch, ledger, marketPolicy, kp, requireProvider };
}

test('a revoked sole provider cannot satisfy a new release at plan, apply, gate or live dispatch', t => {
  const fx = fixture(t);
  const proposal = fx.plan();
  const missing = issue => issue.plugin_id === bot && issue.code === 'BLOCK_MISSING_DEPENDENCY';
  assert.equal(proposal.status, 'READY');
  fx.setPolicy(true);
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(missing));
  assert.throws(() => fx.apply(proposal), /missing provider/);
  fx.setPolicy(false);
  fx.apply(proposal);
  assert.equal(fx.dispatch(fx.old).status, 'READY');
  // Signed policy drift alone suffices even if this checkout still allows the version.
  assert.ok(fx.gate(proposal).blockers.some(missing));
  fx.setPolicy(true);
  const blocked = fx.dispatch();
  assert.ok(blocked.blockers.some(missing), JSON.stringify(blocked.blockers));
  assert.deepEqual(blocked.publish_targets, []);
});

test('index regeneration remains possible after withdrawal but new broken downloads are rejected', t => {
  const { live: v3, ledger, marketPolicy, kp } = fixture(t);
  const check = () => {
    const v2 = { ...v3, version: 2, schema_version: 2 };
    delete v2.release_policy;
    const v1 = { ...v2, version: 1 };
    delete v1.schema_version;
    checkDualIndexPublication({ v1, v2, v3, policy, releases: v3.packages, marketPolicy, releaseState: ledger });
  };
  check();
  const pkg = v3.packages.find(p => p.id === bot);
  pkg.version = '0.3.7';
  pkg.versions.unshift({ ...pkg.versions[0], version: pkg.version, sha256: 'd'.repeat(64),
    download_url: pkg.versions[0].download_url.replaceAll('0.3.6', pkg.version) });
  assert.throws(check, /requires unavailable provider/);
  const { products } = marketProducts({ index: v3, releases: v3.packages, families: [],
    repository: 's1366560/agi-stack', trusted: new Set([kp.keyId]), releaseState: ledger });
  assert.deepEqual(products.map(p => p.id), [lsp]);
});

for (const [name, options] of [
  ['an older compatible visible archive', { range: '^0.3.0', previous: true }],
  ['a replacement provider staged in the same plan', { range: '^0.3.0', selected: [agent, bot] }],
  ['an unrelated independent release', { selected: [lsp] }],
]) {
  test('withdrawal permits ' + name, t => {
    const fx = fixture(t, options);
    fx.setPolicy(true);
    const plan = fx.plan();
    assert.equal(plan.status, 'READY');
    fx.apply(plan);
    const result = fx.dispatch();
    assert.equal(result.status, 'READY', JSON.stringify(result.blockers));
    assert.deepEqual(result.publish_targets.map(p => p.plugin_id), options.selected ?? [bot]);
    const reused = result.reuse_targets.filter(p => p.plugin_id === agent);
    assert.deepEqual(reused.map(p => p.version), options.previous ? ['0.3.12'] : []);
    if (options.selected?.includes(agent)) assert.equal(result.publish_targets[0].version, '0.3.14');
  });
}


for (const snapshot of [true, false]) {
  test('a withdrawn transitive provider blocks dependent releases with signed snapshots = ' + snapshot, t => {
    const fx = fixture(t, { selected: [lsp], snapshot });
    fx.requireProvider(lsp, bot);
    const proposal = fx.plan();
    assert.equal(proposal.status, 'READY');
    const blocked = issue => issue.plugin_id === lsp && issue.code === 'BLOCK_MISSING_DEPENDENCY';
    fx.setPolicy(true);
    assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(blocked));
    assert.throws(() => fx.apply(proposal), /missing provider/);
    fx.setPolicy(false);
    fx.apply(proposal);
    assert.equal(fx.dispatch(fx.old).status, 'READY');
    assert.ok(fx.gate(proposal).blockers.some(blocked));
    fx.setPolicy(true);
    assert.ok(fx.dispatch().blockers.some(blocked));
  });
}

test('a scoped provider update cannot introduce a mandatory cycle through a retained consumer', t => {
  const fx = fixture(t, { selected: [agent], range: '^0.3.0' });
  fx.requireProvider(agent, bot);
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(issue =>
    issue.plugin_id === agent && issue.code === 'BLOCK_MISSING_DEPENDENCY'));
});

test('a new signed release cannot rely on a provider with missing dependency metadata', t => {
  const { live: v3, ledger, marketPolicy } = fixture(t, { snapshot: false });
  const pkg = v3.packages.find(p => p.id === lsp);
  pkg.version = '0.3.12';
  const base = pkg.versions[0];
  pkg.versions.unshift({ ...base, version: pkg.version, sha256: 'd'.repeat(64),
    dependencies: [{ target: bot }], provides: [],
    download_url: base.download_url.replaceAll(base.version, pkg.version) });
  const v2 = { ...v3, version: 2, schema_version: 2 };
  delete v2.release_policy;
  const v1 = { ...v2, version: 1 };
  delete v1.schema_version;
  assert.throws(() => checkDualIndexPublication({ v1, v2, v3, policy,
    releases: v3.packages, marketPolicy, releaseState: ledger }), /requires unavailable provider/);
});

test('a pending checkout cannot erase a withdrawn transitive edge of a legacy signed archive', t => {
  const fx = fixture(t, { selected: [lsp], snapshot: false });
  fx.requireProvider(lsp, bot);
  fx.setPolicy(true);
  const rel = 'plugins/' + bot + '/agistack-plugin.toml';
  const original = readFileSync(join(fx.ws.root, rel), 'utf8');
  assert.match(original, /optional = false/);
  fx.ws.write(rel, original.replace('optional = false', 'optional = true'));
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(issue =>
    issue.plugin_id === lsp && issue.code === 'BLOCK_MISSING_DEPENDENCY'));
  fx.setPolicy(false);
  const proposal = fx.plan();
  assert.equal(proposal.status, 'READY');
  const blocked = issue => issue.plugin_id === lsp && issue.code === 'BLOCK_MISSING_DEPENDENCY';
  fx.setPolicy(true);
  assert.throws(() => fx.apply(proposal), /missing provider/);
  fx.setPolicy(false);
  const prior = 'target/published/' + bot + '-0.3.6.agipkg';
  const receipt = JSON.parse(readFileSync(join(fx.ws.root, prior), 'utf8'));
  fx.ws.write(prior, JSON.stringify({ ...receipt, archive_sha256: 'b'.repeat(64) }));
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(blocked));
  fx.ws.write(prior, JSON.stringify(receipt));
  fx.apply(proposal);
  assert.equal(fx.dispatch(fx.old).status, 'READY');
  assert.ok(fx.gate(proposal).blockers.some(blocked));
  fx.setPolicy(true);
  assert.ok(fx.dispatch().blockers.some(blocked));
});

test('a first scoped release must verify legacy providers even when it has no payload to compare', t => {
  const fx = fixture(t, { selected: [lsp], snapshot: false });
  fx.requireProvider(lsp, bot);
  const state = JSON.parse(readFileSync(join(fx.ws.root, 'market/release-state.json'), 'utf8'));
  delete state.packages[lsp];
  fx.ws.write('market/release-state.json', JSON.stringify(state));
  assert.throws(() => execFileSync(process.execPath, [cli, 'plan', '--root', fx.ws.root, '--plugin', lsp],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }),
    error => JSON.parse(error.stdout).blockers.some(issue =>
      issue.plugin_id === lsp && issue.code === 'BLOCK_MISSING_DEPENDENCY'));
  assert.equal(fx.plan().status, 'READY');
});

test('a locally available legacy consumer keeps its real reverse constraint after a checkout edit', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false });
  const rel = 'plugins/' + bot + '/agistack-plugin.toml';
  const source = readFileSync(join(fx.ws.root, rel), 'utf8');
  fx.ws.write(rel, source.replace('optional = false', 'optional = true'));
  const before = readFileSync(join(fx.ws.root, '.changesets/patch.json'), 'utf8');
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(issue =>
    issue.plugin_id === bot && issue.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
  assert.equal(readFileSync(join(fx.ws.root, '.changesets/patch.json'), 'utf8'), before);
});

test('a pending tighter reverse constraint and an unrelated invalid archive do not block a compatible patch', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false, range: '^0.3.0', sourceProof: true });
  const rel = 'plugins/' + bot + '/agistack-plugin.toml';
  const source = readFileSync(join(fx.ws.root, rel), 'utf8');
  assert.match(source, /\^0\.3\.0/);
  fx.ws.write(rel, source.replace('^0.3.0', '=0.3.13'));
  fx.ws.write('target/published/' + lsp + '-' + fx.ledger.packages[lsp].latest_stable_version + '.agipkg', 'invalid');
  const plan = fx.plan();
  assert.equal(plan.status, 'READY');
  assert.equal(plan.items.find(i => i.plugin_id === lsp).retained_archive, undefined);
  fx.apply(plan);
  assert.equal(fx.dispatch(fx.old).status, 'READY');
});

test('the signed index rejects a replacement that newly strands a retained consumer', t => {
  const fx = fixture(t, { selected: [agent] });
  const releaseState = JSON.parse(readFileSync(join(fx.ws.root, 'market/release-state.json'), 'utf8'));
  const marketPolicy = { schema_version: 1, releases: [] };
  const v3 = { ...fx.old, version: 3, schema_version: 3, release_policy: marketPolicy };
  const pkg = v3.packages.find(p => p.id === agent);
  pkg.version = '0.3.14';
  pkg.versions.unshift({ ...pkg.versions[0], version: pkg.version, sha256: 'd'.repeat(64),
    download_url: pkg.versions[0].download_url.replaceAll('0.3.13', pkg.version) });
  const v2 = { ...v3, version: 2, schema_version: 2 };
  delete v2.release_policy;
  const v1 = { ...v2, version: 1 };
  delete v1.schema_version;
  const check = () => checkDualIndexPublication({ v1, v2, v3, policy, releases: v3.packages, marketPolicy, releaseState });
  assert.throws(check, /agistack.bot.*requires unavailable provider agistack.agent-runtime/);
  const dep = v3.packages.find(p => p.id === bot).versions[0].dependencies[0];
  dep.version_range = '^0.3.0';
  check();
  // An already broken historical release should not veto an independent repair.
  dep.target = 'withdrawn';
  check();
});

for (const mode of ['absent', 'invalid']) {
  test('an ' + mode + ' legacy caller archive cannot hide its reverse constraint', t => {
    const fx = fixture(t, { selected: [agent], snapshot: false });
    const rel = 'plugins/' + bot + '/agistack-plugin.toml';
    const source = readFileSync(join(fx.ws.root, rel), 'utf8');
    fx.ws.write(rel, source.replace('optional = false', 'optional = true'));
    const original = readFileSync(join(fx.ws.root, '.changesets/patch.json'), 'utf8');
    const archive = 'target/published/' + bot + '-0.3.6.agipkg';
    if (mode === 'absent') unlinkSync(join(fx.ws.root, archive));
    else fx.ws.write(archive, 'invalid');
    assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(issue =>
      issue.plugin_id === bot && issue.code === 'BLOCK_UNVERIFIED_DEPENDENCY'));
    assert.equal(readFileSync(join(fx.ws.root, '.changesets/patch.json'), 'utf8'), original);
  });
}

test('an optional return edge also closes a cycle through an installed consumer', t => {
  const fx = fixture(t, { selected: [agent], range: '^0.3.0' });
  appendFileSync(join(fx.ws.root, 'plugins', agent, 'agistack-plugin.toml'),
    '\n[[dependencies]]\ntarget = "' + bot + '"\noptional = true\n');
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(issue =>
    issue.plugin_id === agent && issue.code === 'BLOCK_MISSING_DEPENDENCY'));
});

function removeBotDependency(ws) {
  const file = 'plugins/' + bot + '/agistack-plugin.toml';
  const source = readFileSync(join(ws.root, file), 'utf8');
  const edited = source.replace(/\n\[\[dependencies\]\]\ntarget = "agistack\.agent-runtime"\noptional = false\nversion_range = ".*"\n/, '\n');
  assert.notEqual(edited, source);
  ws.write(file, edited);
}

test('deleting the entire caller edge cannot make a missing legacy archive look unrelated', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false, sourceProof: true });
  removeBotDependency(fx.ws);
  const blocked = code => error => JSON.parse(error.stdout).blockers.some(b => b.plugin_id === bot && b.code === code);
  assert.throws(fx.plan, blocked('BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
  unlinkSync(join(fx.ws.root, 'target/published/' + bot + '-0.3.6.agipkg'));
  assert.throws(fx.plan, blocked('BLOCK_UNVERIFIED_DEPENDENCY'));
});

test('apply rejects an older plan that never pinned a changed retained manifest before any writes', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false, sourceProof: true, range: '^0.3.0' });
  removeBotDependency(fx.ws);
  const plan = fx.plan();
  const caller = plan.items.find(i => i.plugin_id === bot);
  assert.equal(caller.retained_archive.dependency_metadata.dependencies[0].target, agent);
  delete caller.retained_archive;
  plan.plan_sha256 = computePlanSha256(plan);
  plan.plan_id = 'plan-' + plan.plan_sha256.slice(0, 12);
  const snapshot = () => ['market/release-state.json', '.changesets/patch.json',
    'plugins/' + agent + '/agistack-plugin.toml'].map(file => readFileSync(join(fx.ws.root, file)));
  const before = snapshot();
  assert.throws(() => fx.apply(plan), /Missing or unverifiable dependency archive for agistack.bot/);
  assert.deepEqual(snapshot(), before);
});

test('an apparently unrelated archive with neither a snapshot nor content parity still requires evidence', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false, range: '^0.3.0' });
  const version = fx.ledger.packages[lsp].latest_stable_version;
  unlinkSync(join(fx.ws.root, 'target/published/' + lsp + '-' + version + '.agipkg'));
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(b =>
    b.plugin_id === lsp && b.code === 'BLOCK_UNVERIFIED_DEPENDENCY'));
});

test('a curated catalog entry without a parsed manifest still needs its historical edges', t => {
  const fx = fixture(t, { selected: [agent], snapshot: false, sourceProof: true, includeCurated: true, range: '^0.3.0' });
  const id = 'agistack-plugin-json-tools';
  const version = fx.ledger.packages[id].latest_stable_version;
  assert.equal(fx.plan().status, 'READY');
  unlinkSync(join(fx.ws.root, 'target/published/' + id + '-' + version + '.agipkg'));
  assert.throws(fx.plan, error => JSON.parse(error.stdout).blockers.some(b =>
    b.plugin_id === id && b.code === 'BLOCK_UNVERIFIED_DEPENDENCY'));
});
