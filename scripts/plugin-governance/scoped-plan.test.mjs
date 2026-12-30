import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { createSyntheticWorkspace } from './fixtures.mjs';
import { buildReleasePlan } from './version-planner.mjs';

const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const lsp = 'agistack.lsp';

function fixture(t) {
  const fx = createSyntheticWorkspace(t);
  const baseline = fx.buildBaseline();
  for (const pkg of Object.values(baseline.packages)) pkg.archive_sha256 = 'a'.repeat(64);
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
    return JSON.parse(cli('plan', '--only', only));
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

test('the automation package and both component IDs must be selected together', () => {
  const bundle = [AUTOMATIONS, ...COMPONENTS];
  const inventory = { byId: new Map(bundle.map(id => [id, {}])) };
  for (const excluded of bundle) {
    const only = bundle.filter(id => id !== excluded);
    assert.throws(() => buildReleasePlan({ inventory, only }), /both components together/);
  }
});
