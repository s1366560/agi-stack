import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { readFileSync, symlinkSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';

import { planPluginBuild } from './ci-plugin-plan.mjs';
import { createSyntheticWorkspace } from './plugin-governance/fixtures.mjs';
import { loadWorkspaceInventory } from './plugin-governance/inventory.mjs';

const root = path.resolve(import.meta.dirname, '..');
const cli = path.join(import.meta.dirname, 'ci-plugin-plan.mjs');
const all = ['agistack.agent-runtime', 'agistack.bot', 'agistack.lsp'];

function workspace(t) {
  const fixture = createSyntheticWorkspace(t);
  const cwd = fixture.root;
  // Include the host-side LSP stub so a missing crate cannot force the lock fallback.
  const lock = readFileSync(path.join(cwd, 'Cargo.lock'), 'utf8');
  fixture.write('Cargo.lock', lock + '\n[[package]]\nname = "agistack-lsp-plugin"\nversion = "0.3.6"\n');
  const exec = (cmd, ...args) => execFileSync(cmd, args, {
    cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
  const git = (...args) => exec('git', ...args);
  const commit = () => {
    git('add', '-A');
    git('commit', '-m', 'fixture');
    return git('rev-parse', 'HEAD');
  };
  git('init', '--initial-branch=main');
  git('config', 'user.name', 'Test');
  git('config', 'user.email', 'test@example.invalid');
  const base = commit();
  return {
    ...fixture, git, base, commit,
    read: file => readFileSync(path.join(cwd, file), 'utf8'),
    run: (...args) => JSON.parse(exec(process.execPath, cli, ...args)),
    plan: (...changedFiles) => planPluginBuild({ repoRoot: cwd, changedFiles }),
  };
}

test('manual builds select only declared official plugins and never accept paths or curated IDs', t => {
  const fx = workspace(t);
  const out = fx.run('--plugins', 'agistack.lsp, agistack.bot,agistack.lsp',
    '--github-output', 'output', '--step-summary', 'summary');
  assert.deepEqual(out.plugin_ids, ['agistack.bot', 'agistack.lsp']);
  assert.deepEqual(out.native_ids, ['agistack.lsp']);
  assert.deepEqual(out.portable_ids, ['agistack.bot']);
  assert.equal(out.run_plugins, true);
  assert.equal(out.run_native, true);
  assert.ok(out.reasons.length);
  assert.match(fx.read('summary'), /agistack\.bot/);
  assert.deepEqual(Object.fromEntries(fx.read('output').trim().split('\n').map(line => line.split('='))), {
    plugin_ids: '["agistack.bot","agistack.lsp"]', native_ids: '["agistack.lsp"]',
    portable_ids: '["agistack.bot"]', run_plugins: 'true', run_native: 'true',
    portable_batches: '[{"batch":1,"plugins":["agistack.bot"]}]',
    native_batches: '[{"batch":1,"plugins":["agistack.lsp"]}]',
  });
  assert.deepEqual(fx.run('--plugins=all').plugin_ids, all);
  for (const plugins of ['', 'bot', 'all,agistack.bot', 'agistack.bot,', 'agistack-plugin-json-tools',
    'agistack.unknown', '../agistack.bot', 'agistack.bot\nrun_native=true', 'agistack.bot;echo']) {
    assert.throws(() => planPluginBuild({ repoRoot: fx.root, plugins }), /plugin/i, plugins);
  }
  symlinkSync('agistack.bot', path.join(fx.root, 'plugins/agistack.link'), 'dir');
  assert.throws(() => fx.run('--plugins=agistack.link'));
});

test('PR uses merge first parent, skips tests and changesets, and honors both full overrides', t => {
  const fx = workspace(t);
  fx.git('checkout', '-b', 'feature');
  fx.write('plugins/agistack.bot/backend/src/lib.rs', 'pub fn changed() {}');
  fx.write('plugins/agistack.agent-runtime/ui/src/App.test.tsx', '// tests');
  fx.writeChangeset('update.json', {
    schema_version: 1, id: 'update', summary: 'Update Bot', changes: [{ plugin_id: 'agistack.bot', bump: 'patch' }],
  });
  fx.commit();
  fx.git('checkout', 'main');
  fx.write('crates/lsp/src/client.rs', 'pub fn unrelated() {}');
  fx.commit();
  fx.git('merge', '--no-ff', 'feature', '-m', 'merge');
  const pr = (...args) => fx.run('--event', 'pull_request', ...args);
  const plan = pr();
  assert.deepEqual(plan.plugin_ids, ['agistack.bot']);
  assert.deepEqual(plan.native_ids, []);
  assert.equal(plan.run_native, false);
  assert.deepEqual(pr('--labels', 'docs,ci:full').plugin_ids, all);
  assert.deepEqual(pr('--commit-message', 'feat: enable [ci full]').plugin_ids, all);
});

test('push compares the full before and HEAD trees, including force pushes, renames and deletions', t => {
  const fx = workspace(t);
  fx.write('plugins/agistack.bot/README.md', 'package guide');
  const before = fx.commit();
  fx.git('checkout', '-b', 'replacement', fx.base);
  fx.write('plugins/agistack.agent-runtime/docs/demo.md', 'package guide');
  fx.commit();
  fx.write('docs/readme.md', 'latest commit');
  fx.commit();
  assert.deepEqual(fx.run('--event=push', '--before', before).plugin_ids, all.slice(0, 2));
  assert.deepEqual(fx.run('--event=push', '--before', before, '--commit-message=[ci full]').plugin_ids, all);
  const prior = fx.git('rev-parse', 'HEAD');
  fx.git('rm', '-r', 'plugins/agistack.bot');
  fx.commit();
  assert.deepEqual(fx.run('--event=push', '--before', prior).plugin_ids, [all[0], all[2]]);
});

test('a newly registered plugin and its additive workspace and lock entries stay independent', t => {
  const fx = workspace(t);
  const dir = 'plugins/agistack.new-plugin';
  fx.write(dir + '/agistack-plugin.toml', 'id = "agistack.new-plugin"\nversion = "0.1.0"\n[runtime]\nkind = "wasm_module"\n');
  fx.write(dir + '/backend/Cargo.toml', '[package]\nname = "new-plugin"\nversion = "0.1.0"\n');
  fx.write(dir + '/backend/src/lib.rs', 'pub fn new_plugin() {}\n');
  fx.write('Cargo.toml', fx.read('Cargo.toml').replace('members = [', 'members = [\n  "' + dir + '/backend",'));
  fx.write('Cargo.lock', fx.read('Cargo.lock') + '\n[[package]]\nname = "new-plugin"\nversion = "0.1.0"\n');
  fx.commit();
  assert.deepEqual(fx.run('--event=push', '--before', fx.base).plugin_ids, ['agistack.new-plugin']);
  fx.write('Cargo.toml', fx.read('Cargo.toml').replace('opt-level = "z"', 'opt-level = "s"'));
  fx.commit();
  assert.deepEqual(fx.run('--event=push', '--before', fx.base).plugin_ids, [...all, 'agistack.new-plugin']);
});

test('unrelated lock edits, host changes and metadata do not schedule packages', t => {
  const fx = workspace(t);
  fx.write('Cargo.lock', fx.read('Cargo.lock').replace('0.99.0', '0.99.1'));
  fx.write('docs/guide.md', 'update');
  fx.write('apps/operator/src/main.rs', 'fn main() {}');
  fx.writeChangeset('intent.json', {
    schema_version: 1, id: 'intent', summary: 'Update Bot', changes: [{ plugin_id: 'agistack.bot', bump: 'patch' }],
  });
  fx.commit();
  const plan = fx.run('--event=push', '--before', fx.base, '--github-output', 'out');
  assert.deepEqual(plan.plugin_ids, []);
  assert.deepEqual(plan.portable_batches, []);
  assert.deepEqual(plan.native_batches, []);
  assert.equal(plan.run_plugins, false);
  assert.equal(plan.run_native, false);
  assert.match(fx.read('out'), /^native_ids=\[\]$/m);
  assert.deepEqual(fx.plan('scripts/ci-timings.mjs', 'plugins/agistack.lsp/tests/slow.mjs').plugin_ids, []);
  assert.deepEqual(fx.plan('scripts/plugin-programs.mjs').plugin_ids, ['agistack.lsp']);
  assert.deepEqual(fx.plan('.github/workflows/plugin-market-index.yml').native_ids, ['agistack.lsp']);
  assert.deepEqual(fx.plan('crates/core/src/lib.rs').native_ids, ['agistack.lsp']);
});

test('Cargo.lock selects transitive consumers and conservatively handles unreadable dependency data', t => {
  const fx = workspace(t);
  const push = () => fx.run('--event=push', '--before', fx.base);
  fx.write('Cargo.lock', fx.read('Cargo.lock').replace('1.0.219', '1.0.220'));
  fx.commit();
  assert.deepEqual(push().plugin_ids, ['agistack.agent-runtime', 'agistack.bot']);
  fx.write('Cargo.lock', 'invalid lockfile');
  fx.commit();
  assert.deepEqual(push().plugin_ids, all);
});

test('missing diffs, unsafe changes, build inputs and packaging changes fail closed', t => {
  const fx = workspace(t);
  for (const before of [undefined, '0'.repeat(40), 'f'.repeat(40), '--stat', fx.base]) {
    assert.deepEqual(planPluginBuild({ repoRoot: fx.root, eventName: 'push', before }).plugin_ids, all);
  }
  assert.deepEqual(fx.run('--event=pull_request').plugin_ids, all);
  for (const f of ['rust-toolchain.toml', 'Cargo.toml', '.github/workflows/plugin-build.yml',
    'scripts/ci-plugin-plan.mjs', 'scripts/ci-plugin-pack.mjs', '.github/workflows/plugin-pack.yml',
    '.github/workflows/plugin-cli.yml', 'apps/plugin-cli/src/project/check.rs', 'apps/host/src/plugin_cli/project/check.rs', 'plugins/agistack.removed/agistack-plugin.toml',
    'unknown/build-system', 'new-toolchain.config']) {
    assert.deepEqual(fx.plan(f).plugin_ids, all, f);
  }
  fx.write('market/release-plan.json', '{}');
  fx.commit();
  assert.deepEqual(fx.run('--event=push', '--before', fx.base).plugin_ids, all);
});

test('batches isolate native dependencies and cover every selected ID once with bounded, balanced runners', () => {
  const select = plugins => planPluginBuild({ repoRoot: root, plugins });
  const full = select('all');
  assert.deepEqual(full.native_batches, [{ batch: 1, plugins: full.native_ids }]);
  assert.deepEqual(full.portable_batches.flatMap(b => b.plugins), full.portable_ids);
  for (const n of [1, 2, 6, 7, 12, 13, full.portable_ids.length]) {
    const ids = full.portable_ids.slice(0, n);
    const plan = select([...ids].reverse().join(','));
    assert.equal(plan.native_batches.length, 0);
    assert.equal(plan.portable_batches.length, Math.ceil(n / 6));
    assert.deepEqual(plan.portable_batches.flatMap(b => b.plugins), ids);
    const sizes = plan.portable_batches.map(b => b.plugins.length);
    assert.ok(Math.max(...sizes) <= 6 && Math.min(...sizes) >= 1);
    assert.ok(Math.max(...sizes) - Math.min(...sizes) <= 1);
    plan.portable_batches.forEach((b, i) => assert.equal(b.batch, i + 1));
  }
  const native = select('agistack.lsp');
  assert.deepEqual(native.portable_batches, []);
  assert.deepEqual(native.native_batches, [{ batch: 1, plugins: ['agistack.lsp'] }]);
});

test('real inventory maps native dependencies and distinguishes the CUA guest from its host sidecar', () => {
  const plan = (...changedFiles) => planPluginBuild({ repoRoot: root, changedFiles });
  const inventory = loadWorkspaceInventory(root);
  const manual = planPluginBuild({ repoRoot: root, plugins: 'all' });
  const envelope = 'agistack.automations';
  assert.deepEqual(manual.plugin_ids, inventory.officialPlugins.map(p => p.id).filter(id => id !== envelope).sort());
  const components = ['agistack.orchestration', 'agistack.workflows'];
  assert.deepEqual(planPluginBuild({ repoRoot: root, plugins: envelope }).plugin_ids, components);
  assert.deepEqual(plan('plugins/' + envelope + '/agistack-plugin.toml').plugin_ids, components);
  assert.deepEqual(manual.native_ids, ['agistack.browser', 'agistack.cua', 'agistack.lsp', 'agistack.opensky']);
  const cua = plan('plugins/agistack.cua/agistack-plugin.toml', 'apps/cua-mcp/src/main.rs');
  assert.deepEqual(cua.plugin_ids, ['agistack.cua']);
  assert.deepEqual(cua.native_ids, ['agistack.cua']);
  for (const file of ['macos/main.swift', 'windows/build.ps1', 'linux/src/main.rs']) {
    assert.deepEqual(plan('apps/cua-helper/' + file).native_ids, ['agistack.cua']);
  }
  assert.deepEqual(plan('crates/desktop-surface-protocol/src/lib.rs').plugin_ids, ['agistack.opensky']);
  assert.deepEqual(plan('crates/adapters-browser/assets/snapshot.js', 'apps/lsp-mcp/src/main.rs').native_ids,
    ['agistack.browser', 'agistack.lsp']);
  const sdk = plan('crates/plugin-sdk/src/lib.rs');
  assert.ok(sdk.plugin_ids.includes('agistack.agent-runtime'));
  assert.ok(sdk.plugin_ids.includes('agistack.bot'));
  assert.deepEqual(sdk.native_ids, ['agistack.cua', 'agistack.opensky']);
  assert.deepEqual(plan('packages/plugin-ui-sdk/src/sessionNames.ts').plugin_ids,
    ['agistack.agent-runtime', 'agistack.dev-workspace']);
});
