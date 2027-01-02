import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { MAX_BATCH_SIZE } from './ci-plugin-plan.mjs';
import { planCiImpact } from './ci-impact.mjs';

const workflow = name => readFileSync(new URL(`../.github/workflows/${name}.yml`, import.meta.url), 'utf8');

function job(contents, name) {
  const block = contents.split('\n  ' + name + ':\n')[1];
  assert.ok(block, 'Missing job ' + name);
  return block.split(/\n  [a-z-]+:\n/)[0];
}

test('the always-running CI planner starts native compilation beside the shared Host, once per PR', () => {
  const ci = workflow('ci');
  assert.doesNotMatch(ci.split('jobs:')[0], /paths:/);
  assert.match(ci, /BEFORE: \$\{\{ github\.event\.before \}\}/);
  assert.match(ci, /--event=push .*--commit-message=/);
  assert.match(ci, /node scripts\/ci-plugin-plan\.mjs/);
  const native = job(ci, 'plugin-programs');
  assert.match(native, /needs: plan\n/);
  assert.match(native, /run_native == 'true'/);
  assert.match(native, /native_ids: \$\{\{ needs\.plan\.outputs\.native_ids \}\}/);
  const fallback = job(ci, 'plugin-cli');
  assert.match(fallback, /run_plugins == 'true'/);
  assert.match(fallback, /CI_SHARE_PLUGIN_HOST == 'false' \|\| needs\.plan\.outputs\.run_plugin_host != 'true'/);
  assert.match(fallback, /uses: .*plugin-cli\.yml/);
  assert.doesNotMatch(fallback, /plugin-programs/);
  const market = workflow('plugin-market-index');
  assert.match(market, /programs:\n[\s\S]*?github\.event_name != 'pull_request'/);
  assert.match(market, /github\.event_name == 'pull_request' && needs\.programs\.result == 'skipped'/);
  assert.doesNotMatch(market, /changed_only:/);
});

test('only full automatic CI limits native compilation to four of the six platforms at once', () => {
  const programs = workflow('plugin-programs');
  assert.match(programs, /max_parallel:\s+type: number\s+default: 6/);
  const compile = job(programs, 'compile');
  assert.match(compile, /strategy:\s+max-parallel: \$\{\{ inputs\.max_parallel \}\}/);
  assert.deepEqual([...compile.matchAll(/platform: ([\w-]+) \}/g)].map(m => m[1]), [
    'macos-x86_64', 'windows-aarch64', 'windows-x86_64', 'macos-aarch64', 'linux-x86_64', 'linux-aarch64',
  ]);
  const ci = workflow('ci');
  assert.match(ci, /push:\s+branches: \[main\]/);
  assert.ok(job(ci, 'plugin-programs').includes(
    "max_parallel: ${{ needs.plan.outputs.mode == 'full' && (github.event_name == 'push' || github.event_name == 'pull_request') && 4 || 6 }}",
  ));
  for (const name of ['plugin-build', 'plugin-market-index', 'plugin-release']) {
    const caller = job(workflow(name), name === 'plugin-build' ? 'plugin-programs' : 'programs');
    assert.match(caller, /uses: .*plugin-programs\.yml/);
    assert.doesNotMatch(caller, /max_parallel/);
  }
});

test('portable builds need only the plan and host while native packs require successful compilation', () => {
  for (const name of ['ci', 'plugin-build']) {
    const wf = workflow(name);
    const portable = job(wf, 'plugin-portable');
    const native = job(wf, 'plugin-native');
    assert.doesNotMatch(portable, /plugin-programs|run_native|native_batches/);
    assert.match(portable, /portable_batches != '\[\]'/);
    assert.match(portable, /native: false/);
    assert.match(native, /needs: \[plan, [^\]]*plugin-programs\]/);
    assert.match(native, /native: true/);
    for (const block of [portable, native]) {
      assert.match(block, /uses: .*plugin-pack\.yml/);
      if (name === 'ci') {
        assert.match(block, /!cancelled\(\) && needs\.plan\.result == 'success'/);
        assert.match(block, /needs\.plugin-host\.result == 'success' \|\| needs\.plugin-cli\.result == 'success'/);
      }
    }
    if (name === 'ci') {
      assert.match(portable, /needs: \[plan, plugin-host, plugin-cli\]/);
      assert.match(native, /needs\.plugin-programs\.result == 'success'/);
    } else {
      assert.match(portable, /needs: \[plan, plugin-cli\]/);
      assert.match(job(wf, 'plugin-cli'), /uses: .*plugin-cli\.yml/);
    }
  }
});

test('CI bounds portable runner demand alongside signed tests without blocking on them', () => {
  const pack = workflow('plugin-pack');
  assert.match(pack, /max_parallel:\s+type: number\s+default: 4/);
  assert.match(pack, /max-parallel: \$\{\{ inputs\.max_parallel \}\}/);
  const ci = workflow('ci');
  const portable = job(ci, 'plugin-portable');
  assert.match(portable, /max_parallel: \$\{\{ needs\.plan\.outputs\.run_plugin_host == 'true' && 2 \|\| 4 \}\}/);
  assert.doesNotMatch(job(ci, 'plugin-native'), /max_parallel/);
  assert.doesNotMatch(workflow('plugin-build'), /max_parallel/);
});

test('all signed suites restore staged upgrades and bound workers without sharing signing state', () => {
  const ci = workflow('ci');
  const catalog = job(ci, 'signed-catalog');
  assert.match(catalog, /steps: &signed-steps/);
  for (const name of ['signed-sessions', 'signed-automation', 'tools-e2e']) {
    assert.match(job(ci, name), /steps: \*signed-steps/);
  }
  assert.match(catalog, /if: vars\.CI_SHARE_PLUGIN_HOST != 'false'\s+id: staged-cargo-cache/);
  assert.match(catalog, /shared-key: signed-guests-staged[\s\S]+save-if: \$\{\{ github\.ref == 'refs\/heads\/main' && env\.SUITE == 'sessions' \}\}/);
  assert.match(catalog, /AGISTACK_E2E_UNSIGNED_CACHE=\$\(mktemp -d/);
  assert.match(catalog, /if \(\( \$\(nproc\) >= 4 \)\); then\s+export SIGNED_TEST_WORKERS=3\s+fi/);
  const makefile = readFileSync(new URL('../Makefile', import.meta.url), 'utf8');
  assert.match(makefile, /^SIGNED_TEST_WORKERS \?= 2$/m);
  for (const [suite, workers] of Object.entries({
    catalog: '$(SIGNED_TEST_WORKERS)', 'tools-e2e': '$(SIGNED_TEST_WORKERS)', sessions: 2, automation: 2,
  })) {
    const target = 'test-plugin-' + suite + ': plugin-test-host\n\t';
    const recipe = makefile.split(target)[1]?.split('\n\n')[0];
    assert.ok(recipe, suite);
    const lines = recipe.split('\n\t');
    if (suite === 'sessions') {
      assert.match(lines.shift(), /^AGISTACK_E2E_PG_BOOTSTRAP=.*randomBytes\(32\).*\\$/);
    }
    assert.ok(lines[0].startsWith('node --test --test-concurrency=' + workers + ' '), suite);
  }
});

test('lightweight aggregation jobs still fail closed on every upstream result', () => {
  const ci = workflow('ci');
  for (const [name, checks] of [
    ['rust-check', ['rust', 'rust-lint-wasm', 'bench']],
    ['tools-check', ['tools-rust', 'tools-e2e']],
  ]) {
    const gate = job(ci, name);
    assert.ok(gate.includes('needs: [plan, ' + checks.join(', ') + ']'));
    assert.match(gate, /if: always\(\)\s+runs-on: ubuntu-slim/);
    assert.ok(gate.includes('test "${{ needs.plan.result }}" = success'));
    for (const check of checks) {
      const flag = 'needs.plan.outputs.run_' + check.replaceAll('-', '_');
      for (const [expected, status] of [['true', 'success'], ['false', 'skipped']]) {
        assert.ok(gate.includes(flag + ' }}" = "' + expected + '" ]; then\n            test "${{ needs.' + check + '.result }}" = ' + status));
      }
    }
  }
});

test('one environment per batch, with distinct unsigned uploads even after a sibling failed', () => {
  const build = workflow('plugin-build');
  const pack = workflow('plugin-pack');
  assert.match(build, /workflow_dispatch:/);
  assert.match(build, /--plugins="\$PLUGINS"/);
  for (const wf of [build, pack, workflow('plugin-cli')]) {
    assert.match(wf, /permissions:\n  contents: read/);
    assert.doesNotMatch(wf, /secrets\.|contents: write|plugin sign|gh release/);
  }
  assert.match(pack, /workflow_call:/);
  assert.match(pack, /fail-fast: false/);
  assert.match(pack, /include: \$\{\{ fromJSON\(inputs.batches\) \}\}/);
  assert.match(pack, /name: plugin-host/);
  assert.match(pack, /if: steps\.tools\.outputs\.js == 'true'[\s\S]*?pnpm install --frozen-lockfile/);
  assert.equal(pack.match(/if: steps\.tools\.outputs\.wasm == 'true'/g)?.length, 2);
  assert.equal(pack.match(/node scripts\/ci-plugin-pack\.mjs --pack/g)?.length, 1);
  const slots = pack.split('uses: actions/upload-artifact@v7').slice(1);
  assert.equal(slots.length, MAX_BATCH_SIZE);
  slots.forEach((slot, i) => {
    const output = 'steps.pack.outputs.package_' + i;
    assert.ok(slot.includes("!cancelled() && " + output + " != ''"));
    assert.ok(slot.includes('name: unsigned-${{ ' + output + ' }}'));
    assert.ok(slot.includes('/unsigned/${{ ' + output + ' }}/*.agipkg'));
    assert.match(slot, /if-no-files-found: error/);
    assert.match(slot, /retention-days: 3/);
  });
});

test('plugin workflow changes exercise the workflow contract tests', () => {
  for (const name of ['build', 'cli', 'pack', 'market-index', 'programs']) {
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
  const key = market.indexOf('PLUGIN_SIGNING_KEY_B64:');
  const lastPack = market.lastIndexOf('plugin pack');
  assert.ok(check > 0 && assembly > check && lastPack > assembly && key > lastPack && sign > key);
  assert.ok(market.indexOf('node scripts/build-restricted-mcp.mjs "$dir" --install') > assembly);
  assert.ok(market.indexOf('node scripts/build-restricted-mcp.mjs') < lastPack);
  const independent = workflow('plugin-release');
  const build = independent.indexOf('node scripts/build-restricted-mcp.mjs "$PLUGIN_DIR" --install');
  assert.ok(build > 0 && build < independent.indexOf('plugin pack "$PLUGIN_DIR"'));
  assert.match(market.slice(lastPack, key), /- name: Publish official public plugins/);
  assert.match(market.slice(key, sign), /plugin bundle-automations/);
  assert.match(market, /--plugins "\$NATIVE_IDS"/);
  assert.match(market, /select\(\.is_mcp\).*\.plugin_id.*- \$selected/);
  assert.doesNotMatch(market, /for dir in plugins\/agistack\.browser/);
  assert.match(market, /--same-payload-as/);
  assert.match(market, /--require-v2-sig/);
});
