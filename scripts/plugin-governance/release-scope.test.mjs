import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { archiveFixtureArgs, createSyntheticWorkspace } from './fixtures.mjs';
import { makeLiveV2, makeSigner } from './market-fixtures.mjs';
import { buildReleaseStateFromLiveIndex } from './release-state.mjs';
import { evaluatePublishDispatch } from './publish-dispatch.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const cli = fileURLToPath(new URL('./cli.mjs', import.meta.url));
const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const lsp = 'agistack.lsp';

function prepare(t, selected, options = {}) {
  const ws = createSyntheticWorkspace(t, { includeCurated: false, ...options });
  const state = ws.buildBaseline();
  for (const [id, entry] of Object.entries(state.packages)) {
    entry.archive_sha256 = '1'.repeat(64);
    entry.release_tag = `${id}@${entry.latest_stable_version}`;
  }
  ws.write('market/release-state.json', JSON.stringify(state));
  ws.writeChangeset('mixed.json', {
    schema_version: 1, id: 'mixed', summary: 'Two independent release units',
    changes: [{ plugin_id: bot, bump: 'patch' }, { plugin_id: agent, bump: 'patch', release_group: 'pair' }],
  });
  ws.writeChangeset('pair.json', {
    schema_version: 1, id: 'pair', summary: 'Second group member', release_group: 'pair',
    changes: [{ plugin_id: lsp, bump: 'patch' }],
  });
  ws.write(`plugins/${bot}/backend/src/lib.rs`, 'pub fn run_bot() -> u32 { 2 }');
  ws.write(`plugins/${agent}/backend/src/lib.rs`, 'pub fn run_agent() -> u32 { 2 }');
  ws.write('apps/lsp-mcp/src/main.rs', 'fn main() { println!("changed"); }');
  const archives = archiveFixtureArgs(ws, state, { missing: [bot, agent, lsp].filter(id => !selected.includes(id)) });
  const run = (cmd, ...args) => execFileSync(process.execPath, [cli, cmd, '--root', ws.root, ...args],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  const plan = (...args) => JSON.parse(run('plan', ...archives, ...args));
  const apply = (doc) => {
    ws.write('target/proposal.json', JSON.stringify(doc));
    run('apply-plan', '--plan', 'target/proposal.json', '--write');
    run('verify-plan');
    const liveV2Index = { version: 2, packages: Object.entries(state.packages).map(([id, p]) => ({
      id, version: p.latest_stable_version, versions: [{ version: p.latest_stable_version, sha256: p.archive_sha256, signer_key_id: p.signer_key_id }],
    })) };
    const dispatch = evaluatePublishDispatch({ repoRoot: ws.root, liveV2Index, requirePayload: true });
    assert.equal(dispatch.status, 'READY', JSON.stringify(dispatch.blockers));
    assert.deepEqual(dispatch.publish_targets.map(t => t.plugin_id), selected);
    return JSON.parse(readFileSync(path.join(ws.root, '.changesets/mixed.json'), 'utf8')).changes;
  };
  return { ws, plan, apply };
}

test('plan --plugin selects a single independent publication and preserves every unselected changeset item', t => {
  const { ws, plan, apply } = prepare(t, [bot]);
  const proposal = plan('--plugin', bot);
  assert.deepEqual(proposal.scope, { plugin_ids: [bot] });
  assert.equal(proposal.summary.publish, 1);
  assert.equal(proposal.summary.deferred_not_selected, 2);
  assert.notEqual(computePlanSha256({ ...proposal, scope: null }), proposal.plan_sha256);
  assert.deepEqual(apply(proposal), [{ plugin_id: agent, bump: 'patch', release_group: 'pair' }]);
  assert.ok(existsSync(path.join(ws.root, '.changesets/pair.json')));
});

test('plan --release-group includes all members across files and cannot split an atomic change', t => {
  const { ws, plan, apply } = prepare(t, [agent, lsp]);
  assert.throws(() => plan('--plugin', agent), /must be released with --release-group pair/);
  assert.throws(() => plan('--release-group', 'missing'), /Unknown or empty/);
  assert.throws(() => plan('--plugin', bot, '--release-group', 'pair'), /mutually exclusive/);
  const proposal = plan('--release-group', 'pair');
  assert.deepEqual(proposal.scope, { release_group: 'pair', plugin_ids: [agent, lsp] });
  assert.deepEqual(apply(proposal), [{ plugin_id: bot, bump: 'patch' }]);
  assert.ok(!existsSync(path.join(ws.root, '.changesets/pair.json')));
});

test('scope does not satisfy a required dependency using an unselected candidate', t => {
  const { plan } = prepare(t, [bot], { botDepRange: '>=4.0.0' });
  assert.throws(() => plan('--plugin', bot),
    err => JSON.parse(err.stdout).blockers.some(i => i.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
});

test('a single provider release must satisfy the retained consumer', t => {
  const { plan } = prepare(t, [agent, lsp], { botDepRange: '=0.3.13' });
  assert.throws(() => plan('--release-group', 'pair'),
    err => JSON.parse(err.stdout).blockers.some(i => i.plugin_id === bot && i.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
});

test('plan --plugin validates signed reverse dependencies through apply and live dispatch', t => {
  const ws = createSyntheticWorkspace(t, { includeCurated: false });
  const signer = makeSigner();
  ws.write('market/trusted-publishers.json', JSON.stringify({ [signer.keyId]: signer.pubB64 }));
  const live = makeLiveV2(ws, signer.keyId);
  const asset = live.packages.find(p => p.id === bot).versions[0];
  // The checkout already removed this dependency. Its published caller still has it.
  asset.dependencies = [{ target: agent, version_range: '<0.3.14', optional: false }];
  asset.provides = [];
  const signed = () => {
    const v2Bytes = Buffer.from(JSON.stringify(live));
    return { v2Bytes, v2SigBytes: signer.signBytes(v2Bytes) };
  };
  const refresh = () => {
    const state = buildReleaseStateFromLiveIndex({ repoRoot: ws.root, ...signed(), requireSignature: true });
    ws.write('market/release-state.json', JSON.stringify(state));
    return archiveFixtureArgs(ws, state, { missing: [lsp, bot] });
  };
  ws.writeChangeset('agent.json', {
    schema_version: 1, id: 'agent', summary: 'Provider patch', changes: [{ plugin_id: agent, bump: 'patch' }],
  });
  ws.write(`plugins/${agent}/backend/src/lib.rs`, 'pub fn run_agent() -> u32 { 2 }');
  const run = (...args) => execFileSync(process.execPath, [cli, ...args, '--root', ws.root],
    { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  const plan = () => JSON.parse(run('plan', '--plugin', agent, ...refresh()));
  const incompatible = i => i.plugin_id === bot && i.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE';
  assert.throws(plan, err => JSON.parse(err.stdout).blockers.some(incompatible));
  asset.dependencies[0].version_range = '^0.3.0';
  const proposal = plan();
  assert.equal(proposal.summary.publish, 1);
  ws.write('target/proposal.json', JSON.stringify(proposal));
  run('apply-plan', '--plan', 'target/proposal.json', '--write');
  const dispatch = () => evaluatePublishDispatch({ repoRoot: ws.root, ...signed(), requireV2Signature: true, requirePayload: true });
  assert.equal(dispatch().status, 'READY');
  asset.dependencies[0].version_range = '<0.3.14';
  assert.ok(dispatch().blockers.some(incompatible));
});
