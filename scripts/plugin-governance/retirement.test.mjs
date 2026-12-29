import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { loadCompatibilityPolicy, publishedOfficialPlugins } from '../check-market-publication.mjs';
import { evaluatePrGovernanceGate } from './pr-gate.mjs';
import { validateReleaseStateIntegrity } from './release-state.mjs';

const SIGNER = '59bd41e38fbcfd96a988853575e5a3e8';
const SHA_A = 'a'.repeat(64);
const SHA_B = 'b'.repeat(64);
const INDEX_SHA = 'c'.repeat(64);

function writeFixtureRepo(includeRetiredDir) {
  const root = mkdtempSync(path.join(tmpdir(), 'agistack-retire-'));
  mkdirSync(path.join(root, 'market'), { recursive: true });
  mkdirSync(path.join(root, 'plugins/agistack.agent-runtime'), { recursive: true });
  writeFileSync(
    path.join(root, 'plugins/agistack.agent-runtime/agistack-plugin.toml'),
    'schema_version = "2.1"\nid = "agistack.agent-runtime"\nname = "Agent Runtime"\nversion = "0.4.0"\n',
  );
  if (includeRetiredDir) {
    mkdirSync(path.join(root, 'plugins/agistack.plugin-tools'), { recursive: true });
    writeFileSync(
      path.join(root, 'plugins/agistack.plugin-tools/agistack-plugin.toml'),
      'schema_version = "2.2"\nid = "agistack.plugin-tools"\nname = "Plugin Tools"\nversion = "0.3.0"\n',
    );
  }
  writeFileSync(
    path.join(root, 'market/trusted-publishers.json'),
    JSON.stringify({ [SIGNER]: 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=' }, null, 2),
  );
  writeFileSync(
    path.join(root, 'market/host-compatibility.json'),
    JSON.stringify(
      {
        schema_version: 1,
        host_releases: [],
        retired_packages: {
          'agistack.plugin-tools': {
            replaced_by: 'agistack.agent-runtime',
            retired_in_host: '0.5.0',
            reason: 'Merged into agent-runtime',
          },
        },
      },
      null,
      2,
    ),
  );
  return root;
}

test('publishedOfficialPlugins allows retired packages absent from workspace while enforcing frozen versions', () => {
  const root = writeFixtureRepo(false);
  try {
    const statePath = path.join(root, 'market/release-state.json');
    const policyPath = path.join(root, 'market/host-compatibility.json');
    writeFileSync(
      statePath,
      JSON.stringify({
        schema_version: 1,
        packages: {
          'agistack.agent-runtime': {
            kind: 'official',
            latest_stable_version: '0.4.0',
            latest_prerelease_version: null,
          },
          'agistack.plugin-tools': {
            kind: 'official',
            status: 'retired',
            replaced_by: 'agistack.agent-runtime',
            latest_stable_version: '0.3.0',
            latest_prerelease_version: null,
          },
        },
      }),
    );

    const policy = loadCompatibilityPolicy(policyPath);
    assert.equal(policy.retired_packages['agistack.plugin-tools'].replaced_by, 'agistack.agent-runtime');

    const published = publishedOfficialPlugins(path.join(root, 'plugins'), statePath, null, policyPath);
    assert.deepEqual(published, [
      { id: 'agistack.agent-runtime', version: '0.4.0' },
      { id: 'agistack.plugin-tools', version: '0.3.0' },
    ]);

    // Unretired missing package is still rejected fail-closed.
    writeFileSync(
      statePath,
      JSON.stringify({
        schema_version: 1,
        packages: {
          'agistack.agent-runtime': { kind: 'official', latest_stable_version: '0.4.0' },
          'agistack.missing-active': { kind: 'official', latest_stable_version: '0.1.0' },
        },
      }),
    );
    assert.throws(
      () => publishedOfficialPlugins(path.join(root, 'plugins'), statePath, null, policyPath),
      /missing from/,
    );
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test('validateReleaseStateIntegrity rejects malformed status or self-referencing replaced_by', () => {
  const inventory = { trustedPublisherKeyIds: [SIGNER] };
  const bad = validateReleaseStateIntegrity({
    inventory,
    releaseState: {
      schema_version: 1,
      packages: {
        'agistack.plugin-tools': {
          kind: 'official',
          status: 'deleted',
          replaced_by: 'agistack.plugin-tools',
          latest_stable_version: '0.3.0',
          signer_key_id: SIGNER,
          archive_sha256: SHA_A,
        },
      },
    },
  });
  assert.equal(bad.filter((i) => i.code === 'BLOCK_INVALID_RELEASE_STATE').length, 2);
});

test('ledger refresh PR accepts retiring a previously published package declared in retired_packages while forbidding digest tamper', () => {
  const root = writeFixtureRepo(false);
  try {
    const baseState = {
      schema_version: 1,
      generated_from_index_at: '2026-12-25T00:00:00Z',
      live_index_sha256: INDEX_SHA,
      packages: {
        'agistack.agent-runtime': {
          kind: 'official',
          latest_stable_version: '0.4.0',
          latest_prerelease_version: null,
          exported_versions: ['0.4.0'],
          published_at: '2026-12-25T00:00:00Z',
          archive_sha256: SHA_A,
          signer_key_id: SIGNER,
          release_tag: 'agistack.agent-runtime@0.4.0',
          source_sha: null,
          input_digest: null,
          content_digest: null,
        },
        'agistack.plugin-tools': {
          kind: 'official',
          latest_stable_version: '0.3.0',
          latest_prerelease_version: null,
          exported_versions: ['0.3.0'],
          published_at: '2026-12-25T00:00:00Z',
          archive_sha256: SHA_B,
          signer_key_id: SIGNER,
          release_tag: 'agistack.plugin-tools@0.3.0',
          source_sha: null,
          input_digest: null,
          content_digest: null,
        },
      },
    };
    const nextState = structuredClone(baseState);
    nextState.packages['agistack.plugin-tools'].status = 'retired';
    nextState.packages['agistack.plugin-tools'].replaced_by = 'agistack.agent-runtime';
    writeFileSync(path.join(root, 'market/release-state.json'), JSON.stringify(nextState, null, 2));

    const ok = evaluatePrGovernanceGate({
      repoRoot: root,
      changedFiles: ['market/release-state.json'],
      baseReleaseState: baseState,
      baseReleasePlan: null,
    });
    assert.equal(ok.status, 'LEDGER_REFRESH_PR_OK', JSON.stringify(ok.blockers));

    // Tampering with the retired package's immutable archive_sha256 is still blocked.
    nextState.packages['agistack.plugin-tools'].archive_sha256 = 'f'.repeat(64);
    writeFileSync(path.join(root, 'market/release-state.json'), JSON.stringify(nextState, null, 2));
    const tampered = evaluatePrGovernanceGate({
      repoRoot: root,
      changedFiles: ['market/release-state.json'],
      baseReleaseState: baseState,
      baseReleasePlan: null,
    });
    assert.equal(tampered.status, 'BLOCKED');
    assert.ok(tampered.blockers.some((b) => b.code === 'BLOCK_INVALID_LEDGER_REFRESH'));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
