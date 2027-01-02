import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import {
  checkDualIndexPublication,
  checkSigningKeys,
  checkVersions,
  loadCompatibilityPolicy,
  officialPlugins,
  verifyDualIndexPublication,
  verifyPreviewPublication,
  verifyPublication,
} from '../check-market-publication.mjs';
import { createPayloadProbe } from '../plugin-governance/payload-probe.mjs';
import { AUTOMATIONS, COMPONENTS, resolveAutomationInputs } from '../plugin-governance/automation-bundle.mjs';
import { buildProducts, planProducts, readProductFamilies } from '../plugin-governance/products.mjs';
import { marketProducts, publishProducts, stageMembers } from '../plugin-governance/market-products.mjs';
import { candidates } from '../../tests/e2e/lib/public_upgrade_catalog.mjs';

test('public upgrades cover published cloud plugins and retain all prior targets', () => {
  const { sources, targets, cloud } = candidates();
  const hasPublishedOpensky = sources.some(row => row.id === 'agistack.opensky');
  assert.equal(targets.length, hasPublishedOpensky ? 21 : 20);
  assert.equal(targets.some(row => row.id === 'agistack.opensky'), hasPublishedOpensky);
  const expected = ['agistack.cloud-edge', 'agistack.cloud-sandbox'];
  if (sources.some(row => row.id === 'agistack.evals')) expected.push('agistack.evals');
  assert.deepEqual(cloud.map(row => row.id).sort(), expected);
  assert.equal(sources.length, targets.length + cloud.length + 2);
});

test('main publishing needs both keys before any release and read-only checks need neither', () => {
  assert.doesNotThrow(() => checkSigningKeys({ PUBLISH: 'false' }));
  assert.throws(() => checkSigningKeys({}), /PUBLISH/);
  assert.throws(() => checkSigningKeys({ PUBLISH: 'true', HAS_INDEX_KEY: 'true' }), /PLUGIN_SIGNING_KEY_B64/);
  assert.throws(() => checkSigningKeys({ PUBLISH: 'true', HAS_PACKAGE_KEY: 'true' }), /MARKET_SIGNING_KEY_B64/);
  assert.doesNotThrow(() => checkSigningKeys({ PUBLISH: 'true', HAS_PACKAGE_KEY: 'true', HAS_INDEX_KEY: 'true' }));
});

test('all current official manifests require an unambiguous signed download at the current version', () => {
  const releases = officialPlugins(resolve('plugins'));
  assert.ok(releases.some(({ id }) => id === 'agistack.agent-runtime'));
  const packages = releases.map(({ id, version }) => ({
    id, version, versions: [{ version, signer_key_id: 'a'.repeat(32), sha256: 'b'.repeat(64),
      download_url: `https://example.org/${id}-${version}.agipkg` }],
  }));
  checkVersions({ packages }, releases);
  const [first, ...others] = packages;
  for (const broken of [[], [first, first], [{ ...first, version: '0.0.0' }],
    [{ ...first, versions: [] }], [{ ...first, versions: [{ ...first.versions[0], signer_key_id: '' }] }],
    [{ ...first, versions: [{ ...first.versions[0], download_url: 'https://example.org/old.agipkg' }] }]]) {
    assert.throws(() => checkVersions({ packages: [...others, ...broken] }, releases),
      err => err.message.includes(first.id));
  }
});

test('real CLI rejects unsigned, tampered and stale indexes before Pages upload', (t) => {
  const stage = mkdtempSync(join(tmpdir(), 'market-publication-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const host = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-plugin');
  const cli = (...args) => execFileSync(host, ['plugin', ...args], { cwd: stage, stdio: 'pipe' });
  const plugins = join(stage, 'plugins');
  const keys = join(stage, 'trusted.json');
  const index = join(stage, 'index.json');
  const options = { host, plugins, keys, index };
  mkdirSync(plugins);
  cli('init', 'plugins/agistack.probe', '--template', 'declarative');
  cli('keygen', '--out', 'publisher.key');
  writeFileSync(keys, JSON.stringify([readFileSync(join(stage, 'publisher.pub'), 'utf8').trim()]));
  cli('pack', 'plugins/agistack.probe', '--out-dir', 'dist');
  const [file] = readdirSync(join(stage, 'dist')).filter(name => name.endsWith('.agipkg'));
  const staged = JSON.parse(cli('payload-digest', join('dist', file)));
  cli('sign', join('dist', file), '--key', 'publisher.key');
  const published = JSON.parse(cli('payload-digest', join('dist', file), '--trusted-keys', keys));
  assert.equal(published.trusted, true);
  assert.equal(published.plugin_id, 'agistack.probe');
  assert.equal(published.checksums_sha256, staged.checksums_sha256);
  assert.notEqual(published.archive_sha256, staged.archive_sha256);
  writeFileSync(join(stage, 'sources.yaml'), 'trusted_keys: trusted.json\nsources:\n  - kind: directory\n    path: dist\n    base_url: https://example.org/releases\n');
  const generate = (...flags) => cli('index-gen', '--input', 'sources.yaml', '--output', index, ...flags);
  generate();
  assert.throws(() => verifyPublication(options), /signature|trusted/);
  generate('--sign-key', 'publisher.key');
  verifyPublication(options);
  const untrusted = join(stage, 'empty.json');
  writeFileSync(untrusted, '[]');
  assert.throws(() => verifyPublication({ ...options, keys: untrusted }), /trusted/);
  const valid = readFileSync(index);
  writeFileSync(index, valid + '\n');
  assert.throws(() => verifyPublication(options), /signature/);
  writeFileSync(index, valid);
  const manifest = join(plugins, 'agistack.probe', 'agistack-plugin.toml');
  writeFileSync(manifest, readFileSync(manifest, 'utf8').replace(/^version = .*$/m, 'version = "9.9.9"'));
  assert.throws(() => verifyPublication(options), /agistack.probe@9.9.9/);
});

test('policy-aware dual-index gate verifies capped Legacy v1, complete v2, atomic parity, and fails closed', (t) => {
  const stage = mkdtempSync(join(tmpdir(), 'market-dual-pub-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const host = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-plugin');
  const repoPolicyPath = resolve('market/host-compatibility.json');
  const cli = (...args) => execFileSync(host, ['plugin', ...args], { cwd: stage, stdio: 'pipe' });

  const plugins = join(stage, 'plugins');
  const dist = join(stage, 'dist');
  const keys = join(stage, 'trusted.json');
  const v1Index = join(stage, 'site/index.json');
  const v2Index = join(stage, 'site/v2/index.json');
  mkdirSync(plugins, { recursive: true });
  mkdirSync(dist, { recursive: true });

  cli('keygen', '--out', 'publisher.key');
  writeFileSync(keys, JSON.stringify([readFileSync(join(stage, 'publisher.pub'), 'utf8').trim()]));

  // Pack synthetic agistack.bot@0.3.5, 0.3.6, 0.3.7, 0.4.0 plus an uncapped official plugin.
  for (const ver of ['0.3.5', '0.3.6', '0.3.7', '0.4.0']) {
    const dir = join(stage, `src-bot-${ver}`);
    mkdirSync(join(dir, 'locale'), { recursive: true });
    writeFileSync(join(dir, 'agistack-plugin.toml'), [
      'schema_version = "2.1"',
      'id = "agistack.bot"',
      'name = "Bot"',
      `version = "${ver}"`,
      `description = "Manage Bot conversations (${ver})."`,
      'category = "automation"',
      '',
      '[compatibility]',
      'host_api = "^0.2.0"',
      'platforms = ["*"]',
      '',
      '[runtime]',
      'kind = "declarative"',
    ].join('\n'));
    writeFileSync(join(dir, 'locale/en.json'), JSON.stringify({
      meta: { title: 'Bot', description: `Manage Bot conversations (${ver}).` },
      ui: {},
    }));
    writeFileSync(join(dir, 'locale/zh-CN.json'), JSON.stringify({
      meta: { title: 'Bot 助手', description: `管理 Bot 对话（${ver}）。` },
      ui: {},
    }));
    cli('pack', dir, '--out-dir', dist);
    cli('sign', join(dist, `agistack.bot-${ver}.agipkg`), '--key', 'publisher.key');
  }

  // Workspace plugins dir holds latest versions: agistack.bot@0.4.0 and agistack.probe@0.1.0.
  mkdirSync(join(plugins, 'agistack.bot'), { recursive: true });
  writeFileSync(join(plugins, 'agistack.bot/agistack-plugin.toml'), readFileSync(join(stage, 'src-bot-0.4.0/agistack-plugin.toml')));
  cli('init', 'plugins/agistack.probe', '--template', 'declarative');
  cli('pack', 'plugins/agistack.probe', '--out-dir', dist);
  cli('sign', join(dist, 'agistack.probe-0.1.0.agipkg'), '--key', 'publisher.key');

  writeFileSync(
    join(stage, 'sources.yaml'),
    'trusted_keys: trusted.json\nsources:\n  - kind: directory\n    path: dist\n    base_url: https://example.org/releases\n',
  );

  // Checked-in repo policy pins official immutable 0.3.6/0.3.7 SHA-256s, so synthetic rebuilt archives MUST fail closed!
  assert.throws(
    () => cli('index-gen', '--input', 'sources.yaml', '--output', v1Index, '--v2-output', v2Index, '--compat-policy', repoPolicyPath),
    /sha256 mismatch/i,
  );

  // Stage synthetic policy pinning the synthetic packed 0.3.6/0.3.7 archive digests
  // and scoping legacy_v1_caps to the synthetic packages present in dist/.
  const sha256Of = (file) => createHash('sha256').update(readFileSync(file)).digest('hex');
  const stagePolicyObj = JSON.parse(readFileSync(repoPolicyPath, 'utf8'));
  const stagedIds = new Set(['agistack.bot', 'agistack.probe']);
  for (const field of ['legacy_v1_caps', 'legacy_v1_allowed_versions', 'legacy_v1_upgrade_notes']) {
    if (stagePolicyObj[field] && typeof stagePolicyObj[field] === 'object') {
      stagePolicyObj[field] = Object.fromEntries(
        Object.entries(stagePolicyObj[field]).filter(([id]) => stagedIds.has(id)),
      );
    }
  }
  if (Array.isArray(stagePolicyObj.legacy_v1_excluded)) {
    stagePolicyObj.legacy_v1_excluded = stagePolicyObj.legacy_v1_excluded.filter((id) => stagedIds.has(id));
  }
  stagePolicyObj.package_overrides['agistack.bot@0.3.6'].expected_sha256 = sha256Of(join(dist, 'agistack.bot-0.3.6.agipkg'));
  stagePolicyObj.package_overrides['agistack.bot@0.3.7'].expected_sha256 = sha256Of(join(dist, 'agistack.bot-0.3.7.agipkg'));
  const policyPath = join(stage, 'host-compatibility.json');
  writeFileSync(policyPath, JSON.stringify(stagePolicyObj, null, 2));
  const policy = loadCompatibilityPolicy(policyPath);

  // Unsigned preview generation passes verifyPreviewPublication but fails signed verifyDualIndexPublication.
  cli('index-gen', '--input', 'sources.yaml', '--output', v1Index, '--v2-output', v2Index, '--compat-policy', policyPath);
  const dualOpts = { host, index: v1Index, v2Index, policy: policyPath, keys, plugins };
  verifyPreviewPublication(dualOpts);
  assert.throws(() => verifyDualIndexPublication(dualOpts), /signature|trusted/);

  // Sign all projections with the same key. Deprecated versions remain discoverable.
  const v3Index = join(stage, 'site/v3/index.json');
  const marketPolicyPath = join(stage, 'market-policy.json');
  for (const version of ['0.3.6', '0.3.7']) {
    writeFileSync(marketPolicyPath, JSON.stringify({ schema_version: 1, releases: [{
      plugin_id: 'agistack.bot', version, state: 'withdrawn', reason: 'End of support',
      archive_sha256: sha256Of(join(dist, `agistack.bot-${version}.agipkg`)),
    }] }));
    cli('index-gen', '--input', 'sources.yaml', '--output', v1Index, '--v2-output', v2Index,
      '--v3-output', v3Index, '--policy', marketPolicyPath, '--compat-policy', policyPath, '--sign-key', 'publisher.key');
    verifyDualIndexPublication({ ...dualOpts, v3Index, marketPolicyPath });
    const bot = file => JSON.parse(readFileSync(file)).packages.find(p => p.id === 'agistack.bot');
    assert.deepEqual(bot(v1Index)?.versions.map(v => v.version), version === '0.3.7' ? undefined : ['0.3.7']);
    assert.equal(bot(v2Index).version, '0.4.0');
  }
  const entry = {
    plugin_id: 'agistack.probe', version: '0.1.0', state: 'deprecated', reason: 'Successor available',
    archive_sha256: sha256Of(join(dist, 'agistack.probe-0.1.0.agipkg')),
  };
  writeFileSync(marketPolicyPath, JSON.stringify({ schema_version: 1, releases: [entry] }));
  cli(
    'index-gen', '--input', 'sources.yaml',
    '--output', v1Index, '--v2-output', v2Index,
    '--v3-output', v3Index, '--policy', marketPolicyPath,
    '--compat-policy', policyPath, '--sign-key', 'publisher.key',
  );
  verifyDualIndexPublication({ ...dualOpts, v3Index, marketPolicyPath });
  verifyDualIndexPublication(dualOpts);
  verifyPublication(dualOpts);

  const v1 = JSON.parse(readFileSync(v1Index, 'utf8'));
  const v2 = JSON.parse(readFileSync(v2Index, 'utf8'));
  const releases = officialPlugins(plugins);
  const automation = {
    id: 'agistack.automations', version: '0.1.0',
    versions: [{
      version: '0.1.0', signer_key_id: 'a'.repeat(32), sha256: 'b'.repeat(64),
      download_url: 'https://example.org/agistack.automations-0.1.0.agipkg',
      contracts: {
        schema_version: '2.1',
        required_capabilities: ['package:automations-v1'],
        min_client_version: '0.4.5',
      },
    }],
  };
  const extended = { ...v2, packages: [...v2.packages, automation] };
  const withAutomation = { ...policy, legacy_v1_excluded: [...(policy.legacy_v1_excluded ?? []), automation.id] };
  assert.doesNotThrow(() => checkDualIndexPublication({ v1, v2: extended, policy: withAutomation, releases: [...releases, automation] }));
  const staleClient = structuredClone(extended);
  staleClient.packages.at(-1).versions[0].contracts.min_client_version = '0.4.4';
  assert.throws(() => checkDualIndexPublication({ v1, v2: staleClient, policy: withAutomation }), /min_client_version/);
  const leaked = { ...v1, packages: [...v1.packages, automation] };
  assert.throws(() => checkDualIndexPublication({ v1: leaked, v2: extended, policy: withAutomation }), /Legacy v1/);
  automation.versions[0].contracts.required_capabilities = [];
  assert.throws(() => checkDualIndexPublication({ v1, v2: extended, policy: withAutomation }), /required host capability/);
  assert.equal(v1.generated_at, v2.generated_at);
  assert.equal(v1.packages.find(p => p.id === 'agistack.bot').version, '0.3.7');
  assert.deepEqual(v1.packages.find(p => p.id === 'agistack.bot').versions.map(v => v.version), ['0.3.7', '0.3.6']);
  assert.equal(v2.packages.find(p => p.id === 'agistack.bot').version, '0.4.0');
  assert.deepEqual(v2.packages.find(p => p.id === 'agistack.bot').versions.map(v => v.version), ['0.4.0', '0.3.7', '0.3.6', '0.3.5']);

  // Negative 1: Legacy v1 leaking 0.4.0 in versions[] must fail closed.
  const v1Leak040 = structuredClone(v1);
  const botV2040 = v2.packages.find(p => p.id === 'agistack.bot').versions.find(v => v.version === '0.4.0');
  v1Leak040.packages.find(p => p.id === 'agistack.bot').versions.unshift(structuredClone(botV2040));
  assert.throws(() => checkDualIndexPublication({ v1: v1Leak040, v2, policy, releases }), /agistack\.bot/);

  // Negative 2: Legacy v1 leaking unverified 0.3.5 must fail closed.
  const v1Leak035 = structuredClone(v1);
  const botV2035 = v2.packages.find(p => p.id === 'agistack.bot').versions.find(v => v.version === '0.3.5');
  v1Leak035.packages.find(p => p.id === 'agistack.bot').versions.push(structuredClone(botV2035));
  assert.throws(() => checkDualIndexPublication({ v1: v1Leak035, v2, policy, releases }), /allowlist|agistack\.bot/i);

  // Negative 3: Legacy v1 missing upgrade note must fail closed.
  const v1NoNote = structuredClone(v1);
  v1NoNote.packages.find(p => p.id === 'agistack.bot').description = 'Plain description without note';
  assert.throws(() => checkDualIndexPublication({ v1: v1NoNote, v2, policy, releases }), /upgrade note/i);

  // Negative 4: v2 accidentally containing Legacy v1 upgrade note must fail closed.
  const v2Polluted = structuredClone(v2);
  v2Polluted.packages.find(p => p.id === 'agistack.bot').description += ` ${policy.legacy_v1_upgrade_notes['agistack.bot'].en}`;
  assert.throws(() => checkDualIndexPublication({ v1, v2: v2Polluted, policy, releases }), /legacy v1 upgrade note/i);

  // Negative 5: Atomic generated_at skew between v1 and v2 must fail closed.
  const v2Skew = structuredClone(v2);
  v2Skew.generated_at = '2099-01-01T00:00:00Z';
  assert.throws(() => checkDualIndexPublication({ v1, v2: v2Skew, policy, releases }), /generated_at/);

  // Negative 6: Smuggling an unreleased 0.5.0 client into v2.host_releases must fail closed.
  const v2FakeClient = structuredClone(v2);
  v2FakeClient.host_releases.push({ ...v2.host_releases[0], id: 'desktop-0.5.0', host_version: '0.5.0', client_version: '0.5.0' });
  assert.throws(() => checkDualIndexPublication({ v1, v2: v2FakeClient, policy, releases }), /host_releases/);

  // Negative 6b: Disguising a beta client version as channel="stable" in policy/v2 must fail closed.
  const betaPolicy = structuredClone(policy);
  betaPolicy.host_releases.push({
    ...policy.host_releases[0],
    id: 'desktop-0.3.0-beta.1',
    host_version: '0.3.0-beta.1',
    client_version: '0.3.0-beta.1',
    channel: 'stable',
  });
  const v2BetaAsStable = structuredClone(v2);
  v2BetaAsStable.host_releases = structuredClone(betaPolicy.host_releases);
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2BetaAsStable, policy: betaPolicy, releases }),
    /prerelease|stable/i,
  );

  // Negative 6c: Uncapped Legacy v1 package matching desktop-0.2.0 host_api (^0.2.0) while requiring
  // activation:on_tool (unsupported by desktop-0.2.0) must fail closed; explicit host_api >=9.0.0
  // preview packages (already rejected natively by 0.2.0 CompatibilityStore) remain allowed.
  const v1OnToolLeak = structuredClone(v1);
  const v2OnToolLeak = structuredClone(v2);
  const probeV1 = v1OnToolLeak.packages.find(p => p.id === 'agistack.probe');
  const probeV2 = v2OnToolLeak.packages.find(p => p.id === 'agistack.probe');
  probeV1.versions[0].contracts = { schema_version: '2.2', host_api: '^0.2.0', required_capabilities: ['activation:on_tool'] };
  probeV2.versions[0].contracts = { schema_version: '2.2', host_api: '^0.2.0', required_capabilities: ['activation:on_tool'] };
  assert.throws(
    () => checkDualIndexPublication({ v1: v1OnToolLeak, v2: v2OnToolLeak, policy, releases }),
    /activation:on_tool|desktop-0\.2\.0|Legacy v1/i,
  );
  probeV1.versions[0].contracts = { schema_version: '2.0', host_api: '>=9.0.0' };
  probeV2.versions[0].contracts = { schema_version: '2.0', host_api: '>=9.0.0' };
  assert.doesNotThrow(() => checkDualIndexPublication({ v1: v1OnToolLeak, v2: v2OnToolLeak, policy, releases }));

  // Negative 6d: legacy_v1_excluded omits a brand-new desktop-0.2.0-incompatible package from v1
  // while keeping it in v2, fails closed if leaked into v1, and rejects overlap with legacy_v1_caps.
  const excludedPolicy = structuredClone(policy);
  excludedPolicy.legacy_v1_excluded = ['agistack.probe'];
  const v1WithoutProbe = structuredClone(v1);
  v1WithoutProbe.packages = v1WithoutProbe.packages.filter((p) => p.id !== 'agistack.probe');
  assert.doesNotThrow(() => checkDualIndexPublication({ v1: v1WithoutProbe, v2: v2OnToolLeak, policy: excludedPolicy, releases }));
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2OnToolLeak, policy: excludedPolicy, releases }),
    /leaked excluded package agistack\.probe/i,
  );
  const conflictPolicy = structuredClone(policy);
  conflictPolicy.legacy_v1_excluded = ['agistack.bot'];
  assert.throws(
    () => checkDualIndexPublication({ v1: v1WithoutProbe, v2, policy: conflictPolicy, releases }),
    /cannot appear in both legacy_v1_caps and legacy_v1_excluded/i,
  );

  // Negative 7: Missing v2 contract metadata on agistack.bot@0.4.0 must fail closed.
  const v2NoContracts = structuredClone(v2);
  delete v2NoContracts.packages.find(p => p.id === 'agistack.bot').versions.find(v => v.version === '0.4.0').contracts;
  assert.throws(() => checkDualIndexPublication({ v1, v2: v2NoContracts, policy, releases }), /contracts/i);

  // Negative 7b: Newer v2 version silently dropping inherited service_contracts or min_client/host version must fail closed.
  const releases041 = releases.map(r => (r.id === 'agistack.bot' ? { ...r, version: '0.4.1' } : r));
  const v2DroppedSc = structuredClone(v2);
  const botPkgDropped = v2DroppedSc.packages.find(p => p.id === 'agistack.bot');
  const bot040Asset = botPkgDropped.versions.find(v => v.version === '0.4.0');
  const bot041Dropped = structuredClone(bot040Asset);
  bot041Dropped.version = '0.4.1';
  bot041Dropped.download_url = bot040Asset.download_url.replaceAll('0.4.0', '0.4.1');
  bot041Dropped.contracts = {
    schema_version: bot040Asset.contracts.schema_version,
    host_api: bot040Asset.contracts.host_api,
    service_fingerprints: bot040Asset.contracts.service_fingerprints,
    service_contracts: {},
  };
  botPkgDropped.version = '0.4.1';
  botPkgDropped.versions.unshift(bot041Dropped);
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2DroppedSc, policy, releases: releases041 }),
    /dropped.*service_contracts|continuity/i,
  );

  // Dropping explicit min versions on an unregistered future contract (^2.9.0) leaves min_host/min_client missing -> fail closed.
  const v2DroppedMin = structuredClone(v2);
  const botPkgDroppedMin = v2DroppedMin.packages.find(p => p.id === 'agistack.bot');
  const bot041DroppedMin = structuredClone(botPkgDroppedMin.versions.find(v => v.version === '0.4.0'));
  bot041DroppedMin.version = '0.4.1';
  bot041DroppedMin.download_url = bot041DroppedMin.download_url.replaceAll('0.4.0', '0.4.1');
  bot041DroppedMin.contracts.service_contracts = { bot: '^2.9.0' };
  delete bot041DroppedMin.contracts.min_host_version;
  delete bot041DroppedMin.contracts.min_client_version;
  botPkgDroppedMin.version = '0.4.1';
  botPkgDroppedMin.versions.unshift(bot041DroppedMin);
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2DroppedMin, policy, releases: releases041 }),
    /min_host_version|min_client_version|continuity/i,
  );

  // Lowering min_host_version/min_client_version below inherited 0.3.0 without a digest-pinned verified_baselines receipt -> fail closed.
  const v2LoweredMin = structuredClone(v2);
  const botPkgLoweredMin = v2LoweredMin.packages.find(p => p.id === 'agistack.bot');
  const bot041LoweredMin = structuredClone(botPkgLoweredMin.versions.find(v => v.version === '0.4.0'));
  bot041LoweredMin.version = '0.4.1';
  bot041LoweredMin.download_url = bot041LoweredMin.download_url.replaceAll('0.4.0', '0.4.1');
  bot041LoweredMin.contracts.min_host_version = '0.2.0';
  bot041LoweredMin.contracts.min_client_version = '0.2.0';
  botPkgLoweredMin.version = '0.4.1';
  botPkgLoweredMin.versions.unshift(bot041LoweredMin);
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2LoweredMin, policy, releases: releases041 }),
    /lowered.*min_host_version|min_client_version|continuity/i,
  );

  // Negative 7c: Tampered v2 verified_baselines (unapproved baseline or unpinned receipt) must fail closed.
  const v2ExtraBaseline = structuredClone(v2);
  v2ExtraBaseline.packages.find(p => p.id === 'agistack.probe').versions[0].contracts.verified_baselines = ['desktop-0.2.0'];
  assert.throws(
    () => checkDualIndexPublication({ v1, v2: v2ExtraBaseline, policy, releases }),
    /digest-pinned exact policy override/i,
  );

  // Negative 8: Tampering v2 signature must fail closed before Pages upload.
  const validV2 = readFileSync(v2Index);
  writeFileSync(v2Index, `${validV2}\n`);
  assert.throws(() => verifyDualIndexPublication(dualOpts), /signature/);
  writeFileSync(v2Index, validV2);

  // Negative 9: Mismatched signer key_id between v1.sig and v2.sig must fail closed.
  cli('keygen', '--out', 'other.key');
  const bothKeys = [
    readFileSync(join(stage, 'publisher.pub'), 'utf8').trim(),
    readFileSync(join(stage, 'other.pub'), 'utf8').trim(),
  ];
  writeFileSync(keys, JSON.stringify(bothKeys));
  const v2SigPath = `${v2Index}.sig`;
  const origV2Sig = readFileSync(v2SigPath, 'utf8');
  const v2Alt = join(stage, 'alt-v2/index.json');
  cli('index-gen', '--input', 'sources.yaml', '--output', join(stage, 'alt-v1/index.json'), '--v2-output', v2Alt, '--compat-policy', policyPath, '--sign-key', 'other.key');
  const altSig = JSON.parse(readFileSync(`${v2Alt}.sig`, 'utf8'));
  const validSigObj = JSON.parse(origV2Sig);
  assert.notEqual(altSig.key_id, validSigObj.key_id);
  writeFileSync(v2Index, readFileSync(v2Alt));
  writeFileSync(v2SigPath, readFileSync(`${v2Alt}.sig`));
  assert.throws(() => verifyDualIndexPublication(dualOpts), /Dual-index signer mismatch/);
});

test('standalone CLI compares actual same-version payloads and signs isolated v3 and all-withdrawn indexes', t => {
  const root = mkdtempSync(join(tmpdir(), 'market-v3-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const cli = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-plugin');
  const run = (...args) => execFileSync(cli, args, { cwd: root, stdio: 'pipe', encoding: 'utf8' });
  const id = 'agistack.demo';
  const version = '0.1.0';
  const file = `published/${id}-${version}.agipkg`;
  const plugin = { id, version, mcpPrograms: [] };
  const dir = `plugins/${id}`;
  mkdirSync(join(root, 'plugins'));
  mkdirSync(join(root, 'market'));
  run('init', dir, '--template', 'declarative');
  const manifest = join(root, dir, 'agistack-plugin.toml');
  const source = readFileSync(manifest, 'utf8')
    .replace(/^schema_version = .*$/m, 'schema_version = "3.0"')
    .replace('[runtime]', '[runtime]\nparallel = true')
    + '\n[delivery]\nabi_major = 3\ndata_read_min = 1\ndata_read_max = 1\ndata_write = 1\n';
  writeFileSync(manifest, source);
  run('keygen', '--out', 'publisher.key');
  const keys = join(root, 'market/trusted-publishers.json');
  writeFileSync(keys, JSON.stringify([readFileSync(join(root, 'publisher.pub'), 'utf8').trim()]));
  run('pack', dir, '--out-dir', 'published');
  run('pack', dir, '--out-dir', 'candidate');
  run('sign', file, '--key', 'publisher.key');
  const receipt = JSON.parse(run('payload-digest', file, '--trusted-keys', keys));
  const base = { ...receipt, latest_stable_version: version };
  const compare = candidateDir => createPayloadProbe({ root, cli, publishedDir: 'published', candidateDir })(
    plugin, { targetVariants: ['portable'] }, base,
  );
  assert.deepEqual(compare('candidate').changedVariants, []);
  writeFileSync(manifest, source.replace('name = "agistack.demo"', 'name = "Changed name"'));
  run('pack', dir, '--out-dir', 'changed');
  assert.deepEqual(compare('changed').changedVariants, ['package']);

  writeFileSync(join(root, 'sources.yaml'), 'trusted_keys: market/trusted-publishers.json\nsources:\n  - kind: directory\n    path: published\n    base_url: https://example.org/releases\n');
  const index = join(root, 'site/index.json');
  const v2Index = join(root, 'site/v2/index.json');
  const v3Index = join(root, 'site/v3/index.json');
  const policy = join(root, 'market/host-compatibility.json');
  const marketPolicyPath = join(root, 'plugins/market-policy.json');
  writeFileSync(policy, JSON.stringify({ schema_version: 1, host_releases: [] }));
  const generate = releases => {
    writeFileSync(marketPolicyPath, JSON.stringify({ schema_version: 1, releases }));
    run('index-gen', '--input', 'sources.yaml', '--output', index, '--v2-output', v2Index,
      '--v3-output', v3Index, '--policy', marketPolicyPath, '--compat-policy', policy, '--sign-key', 'publisher.key');
    verifyPublication({ host: cli, index, v2Index, v3Index, policy, marketPolicyPath, plugins: join(root, 'plugins'), keys });
    return [index, v2Index, v3Index].map(p => JSON.parse(readFileSync(p, 'utf8')).packages.length);
  };
  assert.deepEqual(generate([]), [0, 0, 1]);
  const release = { plugin_id: id, version, state: 'withdrawn', reason: 'End of support', archive_sha256: receipt.archive_sha256 };
  assert.deepEqual(generate([release]), [0, 0, 0]);
  assert.throws(() => generate([{ ...release, archive_sha256: 'b'.repeat(64) }]), /digest mismatch/);
});

function automationPatch(t) {
  const stage = mkdtempSync(join(tmpdir(), 'automation-patch-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const host = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-plugin');
  const cli = (...args) => execFileSync(host, ['plugin', ...args], { cwd: stage, stdio: 'pipe' });
  cli('keygen', '--out', 'publisher.key');
  writeFileSync(join(stage, 'trusted.json'), JSON.stringify([readFileSync(join(stage, 'publisher.pub'), 'utf8').trim()]));
  const [reused, changed] = COMPONENTS.map((id, index) => {
    const version = index ? '1.0.1' : '1.0.0';
    const dir = join(stage, id);
    mkdirSync(join(dir, 'backend'), { recursive: true });
    writeFileSync(join(dir, 'backend/plugin.wasm'), Buffer.from('0061736d01000000', 'hex'));
    writeFileSync(join(dir, 'agistack-plugin.json'), JSON.stringify({
      schema_version: '2.1', id, name: id, version,
      runtime: { kind: 'wasm_module', parallel: true, entry: 'backend/plugin.wasm' },
    }));
    cli('pack', dir, '--prebuilt', '--out-dir', stage);
    const pkg_file = `${id}-${version}.agipkg`;
    cli('sign', pkg_file, '--key', 'publisher.key');
    return { plugin_id: id, version, pkg_file, tag: `${id}@${version}` };
  });
  const original = readFileSync(join(stage, reused.pkg_file));
  const sha256 = createHash('sha256').update(original).digest('hex');
  const [a, b] = resolveAutomationInputs({ publish_targets: [changed], reuse_targets: [reused] },
    { packages: [{ id: reused.plugin_id, versions: [{ version: reused.version, sha256 }] }] });
  assert.equal(a.sha256, sha256);
  assert.equal(b.sha256, null);
  return { stage, cli, a, b, reused, changed, original };
}

test('one staged workflow and one retained signed archive produce a verifiable automation update', t => {
  const { stage, cli, a, b, reused, changed, original } = automationPatch(t);
  cli('bundle-automations', '--version', '1.0.1', '--out-dir', stage, '--orchestration', a.file, '--workflows', b.file);
  const envelope = join(stage, AUTOMATIONS + '-1.0.1.agipkg');
  cli('sign', envelope, '--key', 'publisher.key');
  cli('verify', envelope, '--trusted-keys', 'trusted.json');
  const embedded = id => execFileSync('tar', ['-xzOf', envelope, `backend/${id}.agipkg`]);
  assert.deepEqual(embedded(reused.plugin_id), original);
  assert.deepEqual(embedded(changed.plugin_id), readFileSync(join(stage, changed.pkg_file)));
});

test('the publisher signs updated envelope presentation and rejects new execution privileges', t => {
  const { stage, cli, a, b } = automationPatch(t);
  const source = join(stage, 'source');
  mkdirSync(source);
  const file = join(source, 'agistack-plugin.toml');
  const template = readFileSync(join('plugins', AUTOMATIONS, 'agistack-plugin.toml'), 'utf8');
  const publish = version => {
    cli('bundle-automations', '--source', source, '--version', version, '--out-dir', stage,
      '--orchestration', a.file, '--workflows', b.file);
    const envelope = join(stage, AUTOMATIONS + '-' + version + '.agipkg');
    cli('sign', envelope, '--key', 'publisher.key');
    cli('verify', envelope, '--trusted-keys', 'trusted.json');
    return JSON.parse(execFileSync('tar', ['-xzOf', envelope, 'agistack-plugin.json']));
  };
  writeFileSync(file, template);
  const before = publish('1.0.1');
  const updated = template.replace(/^name = .*$/m, 'name = "Daily planning"')
    .replace(/^description = .*$/m, 'description = "Recurring work."')
    .replace(/^category = .*$/m, 'category = "productivity"');
  writeFileSync(file, updated);
  assert.deepEqual(publish('1.0.2'), { ...before, version: '1.0.2',
    name: 'Daily planning', description: 'Recurring work.', category: 'productivity' });
  writeFileSync(file, updated.replace('package:automations-v1', 'execution:process'));
  assert.throws(() => publish('1.0.3'), /invalid automations source envelope/);
});

test('real signer builds 22 products and reuses the five signed module releases for Pages', (t) => {
  const stage = mkdtempSync(join(tmpdir(), 'official-products-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const host = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-plugin');
  const cli = (...args) => execFileSync(host, ['plugin', ...args], { cwd: stage, stdio: 'pipe' });
  const key = join(stage, 'publisher.key');
  const trustedKeys = join(stage, 'trusted.json');
  cli('keygen', '--out', key);
  const pub = readFileSync(join(stage, 'publisher.pub'), 'utf8').trim();
  writeFileSync(trustedKeys, JSON.stringify([pub]));
  const signer = createHash('sha256').update(Buffer.from(pub, 'base64')).digest('hex').slice(0, 32);
  const input = join(stage, 'modules');
  const output = join(stage, 'products');
  // Small declarative fixtures exercise real signatures and archives without
  // requiring native programs. The full guest suites cover the actual code.
  const releases = officialPlugins(resolve('plugins')).map(({ id }) => ({ id, version: '0.1.0' }));
  const families = readProductFamilies(process.cwd());
  const repository = 'example/stack';
  const automation = 'agistack.automations';
  const children = families.find(ids => ids[0] === automation).slice(1);
  // Sign the envelope after both of its signed inputs, exactly as in release.
  const order = [...releases.filter(p => p.id !== automation), releases.find(p => p.id === automation)];
  const packages = order.map(({ id, version }) => {
    const dir = join(stage, id);
    if (id === automation) {
      const [orchestration, workflows] = children.map(name => join(input, name + '-' + version + '.agipkg'));
      cli('bundle-automations', '--version', version, '--out-dir', input,
        '--orchestration', orchestration, '--workflows', workflows);
    } else {
      mkdirSync(dir);
      const runtime = { kind: 'declarative' };
      if (children.includes(id)) {
        Object.assign(runtime, { kind: 'wasm_module', parallel: true, entry: 'backend/plugin.wasm' });
        mkdirSync(join(dir, 'backend'));
        writeFileSync(join(dir, runtime.entry), Buffer.from('0061736d01000000', 'hex'));
      }
      writeFileSync(join(dir, 'agistack-plugin.json'), JSON.stringify({
        schema_version: '2.1', id, version, name: id, runtime,
      }));
      cli('pack', dir, '--prebuilt', '--out-dir', input);
    }
    const filename = `${id}-${version}.agipkg`;
    const path = join(input, filename);
    cli('sign', path, '--key', key);
    const sha256 = createHash('sha256').update(readFileSync(path)).digest('hex');
    const download_url = `https://github.com/${repository}/releases/download/${id}%40${version}/${filename}`;
    return { id, version, versions: [{ version, signer_key_id: signer, download_url, sha256 }] };
  });
  const products = planProducts(releases, families);
  buildProducts({ products, input, output, key, trustedKeys, cli });
  assert.equal(readdirSync(output).length, 22);
  for (const p of products.filter(p => p.format === 'agipkg')) {
    assert.deepEqual(readFileSync(join(output, p.archive)), readFileSync(join(input, p.archive)));
  }

  const plan = marketProducts({
    index: { version: 3, schema_version: 3, release_policy: { schema_version: 1, releases: [] }, packages }, releases, families, repository, trusted: new Set([signer]),
  });
  const staged = join(stage, 'staged');
  const site = join(stage, 'site');
  stageMembers(plan, staged, ({ filename }, dir) => {
    writeFileSync(join(dir, filename), readFileSync(join(input, filename)));
  });
  assert.equal(readdirSync(staged).length, 5);
  const publish = () => publishProducts(plan, { input: staged, output: site, key, trustedKeys, cli });
  const first = join(staged, plan.members[0].filename);
  writeFileSync(first, 'damaged');
  assert.throws(publish, /mismatched/);
  writeFileSync(first, readFileSync(join(input, plan.members[0].filename)));
  publish();
  assert.equal(readdirSync(site).filter(name => name.endsWith('.agibundle')).length, 2);
  const page = readFileSync(join(site, 'index.html'), 'utf8');
  assert.equal(page.match(/<a href=/g).length, 22);
  for (const group of families) {
    const link = group[0] === automation ? plan.assets.get(automation).download_url : group[0] + '.agibundle';
    assert(page.includes('href="' + link + '"'));
    for (const id of group.slice(1)) assert(!page.includes(id));
  }
});
