import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import test from 'node:test';
import { createSyntheticWorkspace } from './fixtures.mjs';
import { createInMemoryPrClient } from './mock-market.mjs';
import { orchestrateReleasePr } from './release-pr.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const lsp = 'agistack.lsp';
const single = { pluginId: bot };
const pair = { releaseGroup: 'pair' };

function repository(t, { grouped = true, botDepRange } = {}) {
  const ws = createSyntheticWorkspace(t, { includeCurated: false, botDepRange });
  const liveBaseline = ws.buildBaseline();
  const prClient = createInMemoryPrClient();
  const git = (...args) => execFileSync('git', args, { cwd: ws.root, encoding: 'utf8' }).trim();
  const commit = () => {
    git('add', '-A');
    git('commit', '-m', 'test(plugins): change inputs');
  };
  git('init', '--initial-branch=main');
  git('config', 'user.name', 'Test');
  git('config', 'user.email', 'test@example.com');
  ws.write('market/release-state.json', JSON.stringify(liveBaseline));
  ws.write('plugins/' + bot + '/backend/src/lib.rs', 'pub fn run_bot() -> u32 { 2 }');
  ws.write('plugins/' + agent + '/backend/src/lib.rs', 'pub fn run_agent() -> u32 { 2 }');
  ws.writeChangeset('mixed.json', {
    schema_version: 1, id: 'mixed', summary: 'Independent package and group',
    changes: [
      { plugin_id: bot, bump: 'patch' },
      { plugin_id: agent, bump: 'patch', ...(grouped && { release_group: 'pair' }) },
    ],
  });
  if (grouped) {
    ws.write('apps/lsp-mcp/src/main.rs', 'fn main() { println!("changed"); }');
    ws.writeChangeset('pair.json', {
      schema_version: 1, id: 'pair', summary: 'Group member', release_group: 'pair',
      changes: [{ plugin_id: lsp, bump: 'patch' }],
    });
  }
  commit();
  const run = opts => orchestrateReleasePr({ repoRoot: ws.root, liveBaseline, prClient, ...opts });
  const show = (branch, file) => JSON.parse(git('show', branch + ':' + file));
  return { ws, liveBaseline, prClient, git, commit, run, show };
}

for (const [options, scope, remaining] of [
  [single, { plugin_ids: [bot] }, [agent]],
  [pair, { release_group: 'pair', plugin_ids: [agent, lsp] }, [bot]],
]) {
  test('release PR applies only ' + JSON.stringify(scope) + ' and preserves mixed changesets', t => {
    const { run, git, show, prClient } = repository(t);
    const probed = [];
    const dry = run({ ...options, dryRun: true, payloadProbe: plugin => { probed.push(plugin.id); } });
    assert.equal(dry.action, 'DRY_RUN_CREATE_PR');
    assert.deepEqual(probed.sort(), scope.plugin_ids);
    assert.deepEqual(dry.plan.scope, scope);
    assert.equal(dry.plan.summary.publish, scope.plugin_ids.length);
    assert.deepEqual(dry.tx.planned_deletes, options.releaseGroup ? ['.changesets/pair.json'] : []);
    assert.equal(git('branch', '--list', 'release/plugins/*'), '');
    assert.equal(git('status', '--porcelain'), '');
    const created = run(options);
    assert.equal(created.action, 'CREATED_PR');
    assert.equal(created.plan.plan_sha256, dry.plan.plan_sha256);
    const saved = show(created.branch, 'market/release-plan.json');
    assert.deepEqual(saved.scope, scope);
    assert.equal(computePlanSha256(saved), created.pr.plan_sha256);
    assert.deepEqual(saved.items.filter(i => i.action === 'publish').map(i => i.plugin_id), scope.plugin_ids);
    const deferred = show(created.branch, '.changesets/mixed.json');
    assert.deepEqual(deferred.changes.map(c => c.plugin_id), remaining);
    assert.equal(show('main', '.changesets/mixed.json').changes.length, 2);
    const rerun = run(options);
    assert.equal(rerun.action, 'NOOP_EXISTING_PR');
    assert.equal(rerun.pr.number, created.pr.number);
    assert.equal(prClient.listAllPrs().length, 1);
    assert.equal(git('branch', '--show-current'), 'main');
  });
}

test('a scoped rerun cannot open a competing release or close a waiting PR from another scope', t => {
  const { run, git, prClient, ws, commit } = repository(t);
  const waiting = run(single);
  for (const options of [{ ...pair, dryRun: true }, pair, {}]) {
    const result = run(options);
    assert.equal(result.action, 'BLOCKED');
    assert.deepEqual(result.blocking_prs, [waiting.pr.number]);
    assert.deepEqual(result.closed_prs, []);
  }
  assert.deepEqual(prClient.listOpenReleasePrs(), [waiting.pr]);
  assert.equal(git('branch', '--list', 'release/plugins/*'), waiting.branch);
  ws.write('plugins/' + bot + '/backend/src/lib.rs', 'pub fn run_bot() -> u32 { 3 }');
  commit();
  const replacement = run(single);
  assert.equal(replacement.action, 'CREATED_PR');
  assert.deepEqual(replacement.closed_prs, [waiting.pr.number]);
  assert.match(replacement.branch, /-2$/);
});

test('merging the waiting scope does not let another release overwrite its unpublished plan', t => {
  const { run, git, prClient, liveBaseline } = repository(t);
  const first = run(single);
  git('merge', '--ff-only', first.branch);
  prClient.closePr(first.pr.number);
  const next = run(pair);
  assert.equal(next.action, 'BLOCKED');
  assert.equal(next.reason, 'BLOCK_RELEASE_PLAN_PENDING');
  assert.equal(prClient.listAllPrs().length, 1);
  assert.equal(git('branch', '--list', 'release/plugins/*'), first.branch);
  const target = first.plan.items.find(i => i.plugin_id === bot);
  liveBaseline.packages[bot].latest_stable_version = target.to_version;
  assert.equal(run(pair).action, 'CREATED_PR');
});

test('a scoped refresh leaves a waiting unified PR intact, even when the selected plugin is unchanged', t => {
  const { run, prClient } = repository(t, { grouped: false });
  const waiting = run({});
  assert.equal(run(single).action, 'BLOCKED');
  const empty = run({ pluginId: lsp });
  assert.equal(empty.action, 'NO_CHANGES');
  assert.deepEqual(empty.closed_prs, []);
  assert.deepEqual(prClient.listOpenReleasePrs(), [waiting.pr]);
});

test('an unverifiable branch or mismatched plan digest cannot be superseded', t => {
  const { run, git, prClient } = repository(t);
  const waiting = run(single);
  waiting.pr.plan_sha256 = 'f'.repeat(64);
  assert.equal(run(single).action, 'BLOCKED');
  waiting.pr.branch = 'release/plugins/missing-8';
  assert.equal(run(single).action, 'BLOCKED');
  assert.equal(prClient.getPr(waiting.pr.number).state, 'open');
  assert.equal(git('status', '--porcelain'), '');
});

test('release PR rejects invalid selectors and checks selected dependencies against the live baseline', t => {
  const { run, prClient } = repository(t, { botDepRange: '>=4.0.0' });
  assert.throws(() => run({ ...single, ...pair }), /mutually exclusive/);
  assert.throws(() => run({ pluginId: agent }), /must be released with --release-group pair/);
  assert.throws(() => run({ releaseGroup: 'unknown' }), /Unknown or empty/);
  const blocked = run(single);
  assert.equal(blocked.action, 'BLOCKED');
  assert.ok(blocked.plan.blockers.some(b => b.code === 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE'));
  assert.deepEqual(prClient.listAllPrs(), []);
});

test('scoped release requires verified payloads when the live package carries archive provenance', t => {
  const { run, liveBaseline } = repository(t);
  liveBaseline.packages[bot].archive_sha256 = 'a'.repeat(64);
  const blocked = run(single);
  assert.equal(blocked.action, 'BLOCKED');
  assert.ok(blocked.plan.blockers.some(b => b.code === 'PENDING_MATRIX_VERIFY' && b.plugin_id === bot));
});
