import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { readPublishedReleasesFromState } from '../check-market-drift.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { validateReleaseStateIntegrity } from './release-state.mjs';
import { compareSemver } from './semver.mjs';

const REPO_ROOT = path.resolve(fileURLToPath(new URL('../..', import.meta.url)));

test('Stage 4B S5: repository receipts preserve bootstrap history across signed releases', () => {
  const statePath = path.join(REPO_ROOT, 'market/release-state.json');
  assert.equal(existsSync(statePath), true);
  const state = JSON.parse(readFileSync(statePath, 'utf8'));
  assert.equal(state.schema_version, 1);
  const packages = Object.values(state.packages);
  const recorded = packages.filter((pkg) => pkg.content_digest !== null);
  if (recorded.length === 0) {
    assert.equal(state.baseline_mode, 'stage4b_bootstrap');
    assert.equal(state.last_release_source_sha, null);
  } else {
    assert.match(state.last_release_source_sha, /^[a-f0-9]{40}$/);
    if (recorded.length === packages.length) {
      assert.ok(['verified_plan_digests', 'verified_source_snapshot'].includes(state.baseline_mode));
    } else {
      assert.equal(state.baseline_mode, 'stage4b_hybrid');
    }
  }
  assert.match(state.live_index_sha256, /^[a-f0-9]{64}$/);
  for (const [id, pkg] of Object.entries(state.packages)) {
    if (pkg.content_digest === null) {
      assert.equal(pkg.source_sha, null, `${id} bootstrap source_sha must be null`);
      assert.equal(pkg.input_digest, null, `${id} bootstrap input_digest must be null`);
    } else {
      assert.match(pkg.source_sha, /^[a-f0-9]{40}$/, id);
      assert.match(pkg.content_digest, /^[a-f0-9]{64}$/, id);
      if (pkg.input_digest !== null) assert.match(pkg.input_digest, /^[a-f0-9]{64}$/, id);
    }
    assert.match(pkg.archive_sha256, /^[a-f0-9]{64}$/, `${id} missing real archive_sha256`);
    if (pkg.kind === 'curated') {
      assert.ok(pkg.version_digests && Object.keys(pkg.version_digests).length === pkg.exported_versions.length);
    }
  }
  const { officialReleases, curatedReleases } = readPublishedReleasesFromState(REPO_ROOT, statePath);
  // The bootstrap had 24 official packages. First releases add signed receipts
  // only after publication, even when the workspace already has the manifest.
  const recordedOfficial = Object.entries(state.packages)
    .filter(([, pkg]) => pkg.kind === 'official')
    .map(([id, pkg]) => ({ id, version: pkg.latest_stable_version ?? pkg.latest_prerelease_version }))
    .sort((a, b) => a.id.localeCompare(b.id));
  assert.ok(recordedOfficial.length >= 24, 'missing official bootstrap receipts');
  assert.deepEqual(officialReleases, recordedOfficial);
  assert.equal(curatedReleases.length, 4);
  assert.equal(curatedReleases.reduce((sum, c) => sum + c.exportedVersions.length, 0), 7);
  for (const [id, initial] of [['agistack.plugin-tools', '0.2.7'], ['agistack.bot', '0.4.0']]) {
    const pkg = state.packages[id];
    assert.ok(compareSemver(pkg.latest_stable_version, initial) >= 0, id);
    if (pkg.latest_stable_version !== initial) assert.notEqual(pkg.content_digest, null, id);
  }
  assert.deepEqual(validateReleaseStateIntegrity({ releaseState: state, inventory: loadWorkspaceInventory(REPO_ROOT) }), []);
});
