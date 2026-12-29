import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { planCiImpact } from './ci-impact.mjs';

const workflow = name => readFileSync(new URL(`../.github/workflows/${name}.yml`, import.meta.url), 'utf8');

test('the always-running CI planner starts native compilation beside the shared Host, once per PR', () => {
  const ci = workflow('ci');
  assert.doesNotMatch(ci.split('jobs:')[0], /paths:/);
  assert.match(ci, /BEFORE: \$\{\{ github\.event\.before \}\}/);
  assert.match(ci, /--event=push .*--commit-message=/);
  assert.match(ci, /node scripts\/ci-plugin-plan\.mjs/);
  const native = ci.split('\n  plugin-programs:\n')[1].split('\n  plugin-build:\n')[0];
  assert.match(native, /needs: plan\n/);
  assert.match(native, /run_native == 'true'/);
  assert.match(native, /native_ids: \$\{\{ needs\.plan\.outputs\.native_ids \}\}/);
  assert.match(ci, /needs: \[plan, plugin-host, plugin-programs\]/);
  assert.match(ci, /run_plugins == 'true'/);
  assert.match(ci, /needs\.plugin-programs\.result == 'success'/);
  assert.match(ci, /needs\.plugin-programs\.result == 'failure' && needs\.plan\.outputs\.portable_ids \|\|/);
  const market = workflow('plugin-market-index');
  assert.match(market, /programs:\n[\s\S]*?github\.event_name != 'pull_request'/);
  assert.match(market, /github\.event_name == 'pull_request' && needs\.programs\.result == 'skipped'/);
  assert.doesNotMatch(market, /changed_only:/);
});

test('manual and automatic builds use isolated per-plugin unsigned outputs without credentials', () => {
  const build = workflow('plugin-build');
  assert.match(build, /workflow_dispatch:/);
  assert.match(build, /workflow_call:/);
  assert.match(build, /--plugins="\$PLUGINS"/);
  assert.match(build, /permissions:\n  contents: read/);
  assert.doesNotMatch(build, /secrets\.|contents: write|plugin sign|gh release|\$\{\{\s*inputs\.plugins\s*\}\}.*--/);
  assert.match(build, /fail-fast: false/);
  assert.match(build, /plugin: \$\{\{ fromJSON\(inputs\.plugin_ids \|\| .*needs\.manual-plan\.outputs\.plugin_ids\)/);
  assert.match(build, /needs\.manual-programs\.result == 'failure' && needs\.manual-plan\.outputs\.portable_ids != '\[\]'/);
  assert.match(build, /name: plugin-host/);
  assert.match(build, /if: steps\.tools\.outputs\.js == 'true'[\s\S]*?pnpm install --frozen-lockfile/);
  assert.equal(build.match(/if: steps\.tools\.outputs\.wasm == 'true'/g)?.length, 2);
  assert.match(build, /--plugins "\$ONE_PLUGIN"/);
  assert.match(build, /plugin pack "plugins\/\$PLUGIN_ID" --out-dir/);
  assert.match(build, /name: unsigned-\$\{\{ matrix\.plugin \}\}/);
  assert.match(build, /if-no-files-found: error/);
});

test('plugin workflow changes exercise the workflow contract tests', () => {
  for (const name of ['build', 'market-index', 'programs']) {
    const changedFiles = ['.github/workflows/plugin-' + name + '.yml'];
    const plan = planCiImpact({ repoRoot: fileURLToPath(new URL('..', import.meta.url)), changedFiles });
    assert.equal(plan.run_script_tests, true, name);
  }
});

test('publication dispatch precedes selective assembly and rejects missing planned program inputs', () => {
  const market = workflow('plugin-market-index');
  const check = market.indexOf('Verify release plan and compute');
  const assembly = market.indexOf('node scripts/plugin-programs.mjs');
  const sign = market.indexOf('plugin sign');
  assert.ok(check > 0 && assembly > check && sign > assembly);
  assert.match(market, /--plugins "\$NATIVE_IDS"/);
  assert.match(market, /select\(\.is_mcp\).*\.plugin_id.*- \$selected/);
  assert.doesNotMatch(market, /for dir in plugins\/agistack\.browser/);
  assert.match(market, /--same-payload-as/);
  assert.match(market, /--require-v2-sig/);
});
