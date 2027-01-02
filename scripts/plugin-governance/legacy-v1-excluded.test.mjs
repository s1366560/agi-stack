// Regression tests for legacy_v1_excluded support in publisher-gate.
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';

import {
  UNIFIED_MANIFEST_NAMES,
  computeEd25519KeyId,
  extractRawPublicKeyFromPkcs8,
  signPayloadEd25519,
} from '../desktop-update-manifest.mjs';
import { DESKTOP_REQUIRED_PLATFORMS } from './client-readiness.mjs';
import { createSyntheticWorkspace, TRUSTED_KEY_ID } from './fixtures.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { evaluatePublisherGate } from './publisher-gate.mjs';
import { AUTOMATIONS, AUTOMATIONS_CAPABILITY, COMPONENTS } from './automation-bundle.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const DESKTOP_020_BASELINE = {
  id: 'desktop-0.2.0',
  host_version: '0.2.0',
  client_version: '0.2.0',
  host_api: '0.2.0',
  max_schema_version: '2.1',
  channel: 'stable',
  capabilities: ['execution:process'],
  service_contracts: {},
};

function makeSignedDesktopRelease({
  version = '0.4.1',
  channel = 'stable',
  prerelease = false,
  hostApi = '0.2.0',
  maxSchemaVersion = '2.2',
  capabilities = ['execution:process', 'activation:on_tool'],
  serviceContracts = { newonly: ['0.1.0'] },
} = {}) {
  const pkcs8Der = crypto.generateKeyPairSync('ed25519').privateKey.export({ format: 'der', type: 'pkcs8' });
  const rawPub = extractRawPublicKeyFromPkcs8(pkcs8Der);
  const keyId = computeEd25519KeyId(rawPub);
  const trustedKeys = {
    [keyId]: { public_key_ed25519: rawPub.toString('base64'), label: 'official-desktop' },
  };
  const filesByManifest = {
    'latest-mac.yml': [`AGI-Stack-${version}-mac-arm64.zip`, `AGI-Stack-${version}-mac-x64.zip`],
    'latest.yml': [`AGI-Stack-Setup-${version}-x64.exe`],
    'latest-arm64.yml': [`AGI-Stack-Setup-${version}-arm64.exe`],
    'latest-linux.yml': [`AGI-Stack-${version}-linux-x64.AppImage`],
    'latest-linux-arm64.yml': [`AGI-Stack-${version}-linux-arm64.AppImage`],
  };
  const assets = {};
  const assetNames = [];
  const sumLines = [];
  for (const name of UNIFIED_MANIFEST_NAMES) {
    const files = filesByManifest[name];
    const filesYaml = files.map((u) => `  - url: ${u}\n    sha512: abc123==`).join('\n');
    const yaml = `version: ${version}\nfiles:\n${filesYaml}\n`;
    assets[name] = yaml;
    assets[`${name}.sig`] = signPayloadEd25519(Buffer.from(yaml, 'utf8'), pkcs8Der, '2026-12-29T05:30:00Z');
    for (const installer of files) {
      assetNames.push(installer);
      sumLines.push(`${'a'.repeat(64)}  ${installer}`);
    }
  }
  assets['SHA256SUMS.txt'] = `${sumLines.join('\n')}\n`;
  const hostContractsRaw = JSON.stringify({
    host_version: version,
    client_version: version,
    channel,
    host_api: hostApi,
    max_schema_version: maxSchemaVersion,
    capabilities,
    service_contracts: Object.fromEntries(
      Object.entries(serviceContracts).map(([svc, versions]) => [
        svc,
        versions.map((v) => ({ service: svc, contract_version: v, parallel: true })),
      ]),
    ),
  });
  assets['host-contracts.json'] = hostContractsRaw;
  assets['host-contracts.json.sig'] = signPayloadEd25519(
    Buffer.from(hostContractsRaw, 'utf8'),
    pkcs8Der,
    '2026-12-29T05:30:00Z',
  );
  return {
    trustedKeys,
    release: {
      source: 'github_release',
      tag: `v${version}`,
      version,
      channel,
      prerelease,
      draft: false,
      platforms: [...DESKTOP_REQUIRED_PLATFORMS],
      asset_names: assetNames,
      assets,
    },
  };
}

test('publisher-gate accepts brand-new Legacy-v1-incompatible plugin via legacy_v1_excluded and blocks conflicts/existing plugins', (t) => {
  const ws = createSyntheticWorkspace(t, { includeCurated: false });
  const newDir = path.join(ws.root, 'plugins/agistack.newonly');
  fs.mkdirSync(path.join(newDir, 'backend/src'), { recursive: true });
  fs.writeFileSync(
    path.join(newDir, 'agistack-plugin.toml'),
    [
      'schema_version = "2.2"',
      'id = "agistack.newonly"',
      'name = "New Only"',
      'version = "0.1.0"',
      'description = "Requires desktop 0.4.1"',
      'author = "AGI Stack Official"',
      '',
      '[runtime]',
      'kind = "wasm_module"',
      'entry = "backend/plugin.wasm"',
      'activation = "on_tool"',
      '',
      '[compatibility]',
      'host_api = "^0.2.0"',
      'required_capabilities = ["activation:on_tool"]',
      'min_host_version = "0.4.1"',
      'min_client_version = "0.4.1"',
      '',
      '[compatibility.service_contracts]',
      'newonly = "^0.1.0"',
    ].join('\n'),
  );
  fs.writeFileSync(
    path.join(newDir, 'backend/Cargo.toml'),
    '[package]\nname = "agistack-newonly"\nversion = "0.1.0"\nedition = "2021"\n',
  );
  fs.writeFileSync(path.join(newDir, 'backend/src/lib.rs'), 'pub fn init() {}\n');

  const inv = loadWorkspaceInventory(ws.root);
  const v2Index = {
    schema_version: 2,
    packages: inv.officialPlugins
      .filter((p) => p.id !== 'agistack.newonly')
      .map((p) => ({
        id: p.id,
        version: p.version,
        versions: [{
          version: p.version,
          signer_key_id: TRUSTED_KEY_ID,
          sha256: 'a'.repeat(64),
          download_url: `https://example.test/${p.id}-${p.version}.agipkg`,
          contracts: {
            schema_version: p.schemaVersion,
            host_api: p.hostApiRange,
            required_capabilities: p.requiredCapabilities,
            service_contracts: p.serviceContracts,
          },
        }],
      })),
  };

  const client041 = makeSignedDesktopRelease({
    version: '0.4.1',
    channel: 'stable',
    prerelease: false,
    capabilities: ['execution:process', 'activation:on_tool'],
    serviceContracts: { newonly: ['0.1.0'] },
  });

  const basePolicy = {
    schema_version: 1,
    host_releases: [
      DESKTOP_020_BASELINE,
      {
        id: 'desktop-0.4.1',
        host_version: '0.4.1',
        client_version: '0.4.1',
        host_api: '0.2.0',
        max_schema_version: '2.2',
        channel: 'stable',
        capabilities: ['execution:process', 'activation:on_tool'],
        service_contracts: { newonly: ['0.1.0'] },
      },
    ],
    legacy_v1_caps: {},
    legacy_v1_excluded: [],
    legacy_v1_allowed_versions: {},
    legacy_v1_upgrade_notes: {},
    package_overrides: {},
  };

  // 1) Without legacy_v1_excluded -> BLOCK_LEGACY_V1_UNPROTECTED
  const blocked = evaluatePublisherGate({
    inventory: inv,
    v2Index,
    policy: basePolicy,
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(blocked.status, 'BLOCKED');
  assert.ok(blocked.blockers.some((b) => b.code === 'BLOCK_LEGACY_V1_UNPROTECTED' && b.plugin_id === 'agistack.newonly'));

  // 2) With legacy_v1_excluded: ['agistack.newonly'] -> READY
  const ready = evaluatePublisherGate({
    inventory: inv,
    v2Index,
    policy: { ...basePolicy, legacy_v1_excluded: ['agistack.newonly'] },
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(ready.status, 'READY', JSON.stringify(ready.blockers));

  // 3) Overlap between legacy_v1_caps and legacy_v1_excluded -> BLOCK_LEGACY_V1_POLICY_CONFLICT
  const conflict = evaluatePublisherGate({
    inventory: inv,
    v2Index,
    policy: {
      ...basePolicy,
      legacy_v1_caps: { 'agistack.newonly': '0.1.0' },
      legacy_v1_excluded: ['agistack.newonly'],
    },
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(conflict.status, 'BLOCKED');
  assert.ok(conflict.blockers.some((b) => b.code === 'BLOCK_LEGACY_V1_POLICY_CONFLICT'));

  // 4) Excluding an already-published desktop-0.2.0-compatible plugin -> BLOCK_LEGACY_V1_EXCLUDED_EXISTING
  const existingBlocked = evaluatePublisherGate({
    inventory: inv,
    v2Index,
    policy: { ...basePolicy, legacy_v1_excluded: ['agistack.newonly', 'agistack.agent-runtime'] },
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(existingBlocked.status, 'BLOCKED');
  assert.ok(existingBlocked.blockers.some((b) => b.code === 'BLOCK_LEGACY_V1_EXCLUDED_EXISTING' && b.plugin_id === 'agistack.agent-runtime'));
});

test('publisher-gate keeps legacy_v1_excluded valid after publishing a service-bound plugin (opensky shape) unless verified on desktop-0.2.0', (t) => {
  const ws = createSyntheticWorkspace(t, { includeCurated: false });
  const openskyDir = path.join(ws.root, 'plugins/agistack.opensky');
  fs.mkdirSync(path.join(openskyDir, 'backend/src'), { recursive: true });
  fs.writeFileSync(
    path.join(openskyDir, 'agistack-plugin.toml'),
    [
      'schema_version = "2.1"',
      'id = "agistack.opensky"',
      'name = "Opensky"',
      'version = "0.1.0"',
      'description = "Desktop assistant requiring host.service.opensky"',
      'author = "AGI Stack Official"',
      '',
      '[compatibility]',
      'host_api = "^0.2.0"',
      '',
      '[runtime]',
      'kind = "wasm_module"',
      'entry = "backend/plugin.wasm"',
      '',
      '[permissions]',
      'required = ["event:request:host.service.opensky"]',
    ].join('\n'),
  );
  fs.writeFileSync(
    path.join(openskyDir, 'backend/Cargo.toml'),
    '[package]\nname = "agistack-opensky"\nversion = "0.1.0"\nedition = "2021"\n',
  );
  fs.writeFileSync(path.join(openskyDir, 'backend/src/lib.rs'), 'pub fn init() {}\n');

  const inv = loadWorkspaceInventory(ws.root);
  const openskyPlugin = inv.byId.get('agistack.opensky');
  const openskyFp = openskyPlugin.serviceFingerprints.opensky;
  assert.ok(openskyFp, 'opensky plugin must produce an opensky service fingerprint');

  const openskySha = 'b'.repeat(64);
  const v2IndexAfterPublish = {
    schema_version: 2,
    packages: inv.officialPlugins.map((p) => ({
      id: p.id,
      version: p.version,
      versions: [{
        version: p.version,
        signer_key_id: TRUSTED_KEY_ID,
        sha256: p.id === 'agistack.opensky' ? openskySha : 'a'.repeat(64),
        download_url: `https://example.test/${p.id}-${p.version}.agipkg`,
        contracts: {
          schema_version: p.schemaVersion,
          host_api: p.hostApiRange,
          required_capabilities: p.requiredCapabilities,
          service_contracts: p.serviceContracts,
          ...(Object.keys(p.serviceFingerprints ?? {}).length > 0
            ? { service_fingerprints: p.serviceFingerprints }
            : {}),
        },
      }],
    })),
  };

  const client041 = makeSignedDesktopRelease({
    version: '0.4.1',
    channel: 'stable',
    prerelease: false,
    capabilities: ['execution:process', 'activation:on_tool'],
    serviceContracts: { opensky: ['0.1.0'] },
  });

  const policy = {
    schema_version: 1,
    host_releases: [
      DESKTOP_020_BASELINE,
      {
        id: 'desktop-0.4.1',
        host_version: '0.4.1',
        client_version: '0.4.1',
        host_api: '0.2.0',
        max_schema_version: '2.2',
        channel: 'stable',
        capabilities: ['execution:process', 'activation:on_tool'],
        service_contracts: { opensky: ['0.1.0'] },
      },
    ],
    legacy_v1_caps: {},
    legacy_v1_excluded: ['agistack.opensky'],
    legacy_v1_allowed_versions: {},
    legacy_v1_upgrade_notes: {},
    package_overrides: {},
  };

  // Post-publish: agistack.opensky@0.1.0 is now in v2/index.json with schema 2.1, host_api ^0.2.0,
  // empty service_contracts, and service_fingerprints.opensky -> NOT desktop-0.2.0 compatible, so READY!
  const afterPublish = evaluatePublisherGate({
    inventory: inv,
    v2Index: v2IndexAfterPublish,
    policy,
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(afterPublish.status, 'READY', JSON.stringify(afterPublish.blockers));

  // If a sha-pinned verified_baselines receipt proves desktop-0.2.0 compatibility, exclusion must block.
  const verifiedOnLegacy = evaluatePublisherGate({
    inventory: inv,
    v2Index: v2IndexAfterPublish,
    policy: {
      ...policy,
      package_overrides: {
        'agistack.opensky@0.1.0': {
          expected_sha256: openskySha,
          verified_baselines: ['desktop-0.2.0'],
        },
      },
    },
    clientReleases: [client041.release],
    trustedClientKeys: client041.trustedKeys,
  });
  assert.equal(verifiedOnLegacy.status, 'BLOCKED');
  assert.ok(
    verifiedOnLegacy.blockers.some((b) => b.code === 'BLOCK_LEGACY_V1_EXCLUDED_EXISTING' && b.plugin_id === 'agistack.opensky'),
    JSON.stringify(verifiedOnLegacy.blockers),
  );
});


test('automations can land before a compatible signed desktop ships, but cannot publish', () => {
  const root = path.resolve(import.meta.dirname, '../..');
  const workspace = loadWorkspaceInventory(root);
  const envelope = workspace.byId.get(AUTOMATIONS);
  // This fixture's entire market is the envelope and its two previously
  // published components. The dependency check also visits curated packages
  // through byId, so don't leak the rest of the checkout into that market.
  const allPlugins = [envelope, ...COMPONENTS.map(id => workspace.byId.get(id))];
  const inventory = {
    ...workspace, officialPlugins: allPlugins, curatedPlugins: [], allPlugins,
    byId: new Map(allPlugins.map(plugin => [plugin.id, plugin])),
  };
  const read = file => JSON.parse(fs.readFileSync(path.join(root, 'market', file), 'utf8'));
  const previous = read('release-state.json');
  const policy = read('host-compatibility.json');
  assert.ok(policy.legacy_v1_excluded.includes(AUTOMATIONS));
  const releaseState = { ...previous, packages: Object.fromEntries(COMPONENTS.map(id => [id, previous.packages[id]])) };
  const components = COMPONENTS.map(id => {
    const { latest_stable_version: version, archive_sha256: sha256, signer_key_id } = previous.packages[id];
    return { id, version, versions: [{ version, sha256, signer_key_id, dependencies: [], provides: [] }] };
  });
  const check = (client, plan = false, packages = components) => {
    const releasePlan = { schema_version: 1, items: [
      { action: 'publish', plugin_id: AUTOMATIONS, to_version: envelope.version },
      ...components.map(({ id, version }) => ({ action: 'reuse', plugin_id: id, to_version: version })),
    ] };
    releasePlan.plan_sha256 = computePlanSha256(releasePlan);
    return evaluatePublisherGate({
      inventory, releaseState, releasePlan: plan ? releasePlan : null,
      v2Index: { version: 2, packages },
      policy: { host_releases: [DESKTOP_020_BASELINE], legacy_v1_excluded: policy.legacy_v1_excluded },
      clientReleases: [client.release], trustedClientKeys: client.trustedKeys,
    });
  };
  const older = makeSignedDesktopRelease();
  const unplanned = check(older);
  assert.equal(unplanned.status, 'READY', JSON.stringify(unplanned.blockers));
  assert.deepEqual(unplanned.deferred_initial_plugins, [AUTOMATIONS + '@' + envelope.version]);
  assert.deepEqual(unplanned.new_releases, []);
  assert.ok(check(older, true).blockers.some(b => b.code === 'BLOCK_CLIENT_CONTRACT_UNSATISFIED'));
  const current = makeSignedDesktopRelease({ capabilities: [AUTOMATIONS_CAPABILITY] });
  assert.ok(check(current, true, []).blockers.some(b => b.code === 'BLOCK_MISSING_PUBLISHED_RELEASE'));
  const planned = check(current, true);
  assert.equal(planned.status, 'READY', JSON.stringify(planned.blockers));
  assert.deepEqual(planned.new_releases, [AUTOMATIONS + '@' + envelope.version]);
});
