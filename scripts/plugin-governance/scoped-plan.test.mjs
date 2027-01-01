import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { createHash } from 'node:crypto';
import test from 'node:test';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { createSyntheticWorkspace } from './fixtures.mjs';
import { selectOnlyScope } from './changesets.mjs';
import { computePlanSha256 } from './version-planner.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';

const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const lsp = 'agistack.lsp';

function fixture(t, options) {
  const fx = createSyntheticWorkspace(t, options);
  const baseline = fx.buildBaseline();
  for (const { id, version, dependencies } of loadWorkspaceInventory(fx.root).officialPlugins) {
    const archive = fx.root + '/' + id + '-' + version + '.agipkg';
    fx.write('agistack-plugin.json', JSON.stringify({ id, version, dependencies }));
    execFileSync('tar', ['-czf', archive, '-C', fx.root, 'agistack-plugin.json']);
    baseline.packages[id].archive_sha256 = createHash('sha256').update(readFileSync(archive)).digest('hex');
  }
  fx.write('plugins/agistack.agent-runtime/backend/src/lib.rs', 'pub fn run() -> u32 { 42 }');
  fx.write('plugins/agistack.bot/backend/src/lib.rs', 'pub fn run() -> u32 { 2 }');
  fx.write('crates/lsp/src/client.rs', 'pub fn run() -> u32 { 3 }');
  for (const id of [agent, bot]) {
    fx.writeChangeset(id + '.json', {
      schema_version: 1, id, summary: id, changes: [{ plugin_id: id, bump: 'patch' }],
    });
  }
  const cli = (...args) => execFileSync(process.execPath, [
    import.meta.dirname + '/cli.mjs', ...args, '--root', fx.root,
  ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  const plan = (only) => {
    fx.write('market/release-state.json', JSON.stringify(baseline));
    return JSON.parse(cli('plan', '--only', only, '--published-dir', fx.root));
  };
  return { fx, plan, cli, baseline };
}

test('scoped releases pin the previous signed archives and preserve deferred changesets through apply and verify', (t) => {
  const { fx, plan, cli } = fixture(t);
  const read = (file) => readFileSync(fx.root + '/' + file, 'utf8');
  const original = read('.changesets/' + bot + '.json');
  const result = plan(agent);
  assert.deepEqual(result.items.filter(i => i.action === 'publish').map(i => i.plugin_id), [agent]);
  assert.deepEqual(result.deferred_changesets.map(c => c.id), [bot]);
  for (const id of [bot, lsp]) {
    const item = result.items.find(i => i.plugin_id === id);
    assert.equal(item.action, 'reuse');
    assert.equal(item.verdict, 'DEFERRED_OUT_OF_SCOPE');
    assert.equal(item.to_version, '0.3.6');
  }
  fx.write('planned.json', JSON.stringify(result));
  cli('apply-plan', '--plan', 'planned.json', '--write');
  assert.equal(read('.changesets/' + bot + '.json'), original);
  assert.equal(JSON.parse(cli('verify-plan')).valid, true);
  const applied = read('market/release-plan.json');
  const changed = JSON.parse(applied);
  changed.items.find(i => i.plugin_id === bot).retained_dependencies = [{ target: agent, version_range: '^0.1.0' }];
  changed.plan_sha256 = computePlanSha256(changed);
  changed.plan_id = 'plan-' + changed.plan_sha256.slice(0, 12);
  fx.write('market/release-plan.json', JSON.stringify(changed));
  assert.throws(() => cli('verify-plan'), e => JSON.parse(e.stdout).issues.some(i => i.code === 'STALE_RETAINED_DEPENDENCIES'));
  fx.write('market/release-plan.json', applied);
  fx.write('.changesets/' + bot + '.json', original + ' ');
  assert.throws(() => cli('verify-plan'));
});

test('scoped releases reject invalid selections, split changesets and missing or untrusted archives', (t) => {
  const { fx, plan, baseline } = fixture(t);
  assert.throws(() => plan('unknown'), /unknown plugin/i);
  assert.throws(() => plan(''), /empty|invalid|requires/i);
  assert.throws(() => plan(lsp), e => JSON.parse(e.stdout).blockers[0].code === 'PENDING_MATRIX_VERIFY');
  fx.writeChangeset('both.json', {
    schema_version: 1, id: 'both', summary: 'combined',
    changes: [agent, bot].map(plugin_id => ({ plugin_id, bump: 'patch' })),
  });
  assert.throws(() => plan(agent), /both.json/);
  delete baseline.packages[lsp].archive_sha256;
  assert.throws(() => plan([agent, bot].join(',')), /archive/i);
  baseline.packages[lsp].archive_sha256 = 'a'.repeat(64);
  baseline.packages[lsp].trusted = false;
  assert.throws(() => plan([agent, bot].join(',')), e => JSON.parse(e.stdout).blockers[0].code === 'BLOCK_SIGNER_MISMATCH');
});

test('--only regenerates the envelope without splitting explicit atomic groups', () => {
  const bundle = [AUTOMATIONS, ...COMPONENTS];
  const inventory = { byId: new Map(bundle.map(id => [id, {}])) };
  const changes = COMPONENTS.map(plugin_id => ({ plugin_id, release_group: 'atomic', bump: 'patch' }));
  const changesets = { files: [{ changes }] };
  for (const id of COMPONENTS) {
    assert.throws(() => selectOnlyScope(inventory, changesets, [id]), /partially select release group/);
    assert.deepEqual(selectOnlyScope(inventory, { files: [] }, [id]).plugin_ids, [id, AUTOMATIONS]);
  }
  assert.deepEqual(selectOnlyScope(inventory, changesets, COMPONENTS).plugin_ids, [...COMPONENTS, AUTOMATIONS]);
});

test('scoped release cannot substitute a pending dependency range for the published one', (t) => {
  const { fx, plan } = fixture(t, { botDepRange: '^0.3.0' });
  fx.writeChangeset('minor.json', {
    schema_version: 1, id: 'minor', summary: 'Agent minor',
    changes: [{ plugin_id: agent, bump: 'minor' }],
  });
  const manifest = 'plugins/' + bot + '/agistack-plugin.toml';
  const published = readFileSync(fx.root + '/' + manifest, 'utf8');
  fx.write(manifest, published.replace('^0.3.0', '^0.4.0'));
  assert.throws(() => plan(agent), /dependency metadata/);
  fx.write(manifest, published);
  assert.throws(() => plan(agent), e => JSON.parse(e.stdout).blockers.some(b => b.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
  fx.write(bot + '-0.3.6.agipkg', 'invalid archive');
  assert.throws(() => plan(agent), /digest mismatch/);
});
