import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import {
  publicHostVersion,
  verifyDesktopHost,
  publicEntries,
  verifyPublicPackages,
  verifyPublicInspection,
  verifyPublicRequest,
  verifyPublicSource,
} from './public_editor.mjs';

test('the public test uses the Desktop product version for both builds and checks the running Host', () => {
  const { version } = JSON.parse(readFileSync(new URL('../../../apps/desktop/package.json', import.meta.url)));
  assert.equal(publicHostVersion(), version);
  const ready = { status: 'ok', profile: 'desktop', version };
  verifyDesktopHost(ready);
  for (const change of [{ profile: 'cloud' }, { version: '0.0.0' }, { status: 'error' }]) {
    assert.throws(() => verifyDesktopHost({ ...ready, ...change }));
  }
});

const cua = 'agistack.cua';
const version = '0.4.0';
const signer = 'a'.repeat(32);
const archive = 'b'.repeat(64);
const inspection = 'c'.repeat(64);
const artifact = 'd'.repeat(64);
const ids = [
  cua,
  'agistack.agent-runtime',
  'agistack.llm-router',
  'agistack.tools-workspace',
  'agistack.cloud-edge',
  'agistack.rightbar',
  'agistack.dev-workspace',
  'agistack.skills-rules',
  'agistack.deliverables',
];
const document = {
  schema_version: 2,
  packages: ids.map((id) => ({
    id,
    version,
    versions: [
      {
        version,
        signer_key_id: signer,
        sha256: archive,
        download_url:
          'https://github.com/s1366560/agi-stack/releases/download/' +
          encodeURIComponent(id + '@' + version) +
          '/' +
          id +
          '-' +
          version +
          '.agipkg',
      },
    ],
  })),
};
const report = {
  id: cua,
  version,
  signer_key_id: signer,
  trusted: true,
  entries_valid: true,
  installed: false,
  compatibility: { state: 'compatible' },
  package_sha256: inspection,
};

test('public Desktop rejects a legacy or local market before installing', () => {
  const official = {
    enabled: true,
    id: 'agistack-github',
    url: 'https://s1366560.github.io/agi-stack/v2/index.json',
  };
  verifyPublicSource([official]);
  assert.throws(() => verifyPublicSource([{ ...official, url: official.url.replace('/v2/', '/') }]));
  assert.throws(() => verifyPublicSource([official, { enabled: true, kind: 'local_dir' }]));
  assert.throws(() => verifyPublicSource([{ ...official, enabled: false }]));
});

test('only signed v2 metadata for the requested public CUA release is eligible', () => {
  const entries = publicEntries(document, version);
  assert.equal(entries.get(cua).sha256, archive);
  assert.throws(() => publicEntries(document, '0.3.9'));
  assert.throws(() => publicEntries({ ...document, schema_version: 1 }, version));
  assert.throws(() =>
    publicEntries({ ...document, packages: [...document.packages, document.packages[0]] }, version),
  );
  for (const override of [
    { download_url: 'file:///tmp/cua' },
    { sha256: 'short' },
    { signer_key_id: null },
  ]) {
    const data = structuredClone(document);
    Object.assign(data.packages[0].versions[0], override);
    assert.throws(() => publicEntries(data, version));
  }
});

test('inspection, requested package, source and signer must all agree without overriding trust', () => {
  const entries = publicEntries(document, version);
  const release = entries.get(cua);
  const spec = cua + '@' + version;
  assert.equal(verifyPublicInspection(release, report), inspection);
  const request = { spec, expected_sha256: inspection, allow_incompatible: false, accept_risk: false };
  verifyPublicRequest(release, inspection, request);
  for (const bad of [
    { trusted: false },
    { installed: true },
    { version: '0.3.9' },
    { signer_key_id: 'f'.repeat(32) },
    { compatibility: { state: 'unknown' } },
  ]) {
    assert.throws(() => verifyPublicInspection(release, { ...report, ...bad }));
  }
  for (const bad of [
    { spec: 'local-market:' + spec },
    { expected_sha256: archive },
    { accept_risk: true },
    { allow_incompatible: true },
  ]) {
    assert.throws(() => verifyPublicRequest(release, inspection, { ...request, ...bad }));
  }
});

test('the empty public Desktop installs only the eight trusted defaults and then CUA', () => {
  const entries = publicEntries(document, version);
  const packages = Object.fromEntries(
    ids.map((id) => [
      id,
      {
        version,
        sha256: artifact,
        source: 'market:agistack-github',
        package_trust: { trusted: true, risk_accepted: false, signer_key_id: signer },
      },
    ]),
  );
  const plugins = ids.map((id) => ({ id, state: 'active', version }));
  const verify = (records, rows = plugins) => verifyPublicPackages(entries, records, rows);
  verify(packages);
  for (const bad of [
    { source: 'market:agistack-local' },
    { version: '0.3.9' },
    { package_trust: { trusted: false } },
    { sha256: '' },
  ]) {
    for (const id of [cua, 'agistack.llm-router'])
      assert.throws(() => verify({ ...packages, [id]: { ...packages[id], ...bad } }));
  }
  assert.throws(() => verify({ ...packages, unrelated: {} }));
  assert.throws(() => verify(packages, plugins.slice(1)));
});
