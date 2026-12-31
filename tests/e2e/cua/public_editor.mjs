// Opt-in acceptance against the official, compatibility-aware public index.
// Independent verification downloads are kept outside the Host's empty data directory.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { REPO_ROOT } from '../lib/env.mjs';

const id = 'agistack.cua';
const defaults = [
  'agistack.llm-router',
  'agistack.agent-runtime',
  'agistack.tools-workspace',
  'agistack.cloud-edge',
  'agistack.rightbar',
  'agistack.dev-workspace',
  'agistack.skills-rules',
  'agistack.deliverables',
];
const indexUrl = 'https://s1366560.github.io/agi-stack/v2/index.json';
const releaseBase = 'https://github.com/s1366560/agi-stack/releases/download/';
const digest = /^[0-9a-f]{64}$/;
const sha256 = (bytes) => createHash('sha256').update(bytes).digest('hex');

export function publicHostVersion() {
  const { version } = JSON.parse(readFileSync(join(REPO_ROOT, 'apps/desktop/package.json'), 'utf8'));
  assert.match(version, /^\d+\.\d+\.\d+$/);
  return version;
}

export function verifyDesktopHost(health) {
  assert.equal(health.status, 'ok');
  assert.equal(health.profile, 'desktop');
  assert.equal(health.version, publicHostVersion());
}

export function verifyPublicSource(indexes) {
  const enabled = indexes.filter((i) => i.enabled);
  assert(!enabled.some((i) => i.kind === 'local_dir'), 'A local market must not be enabled');
  const sources = enabled.filter((i) => i.id === 'agistack-github');
  assert.equal(sources.length, 1, 'Must enable the official GitHub index');
  assert(sources[0].url === indexUrl, 'Official market must use the v2 endpoint');
}

export function publicEntries(index, version) {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  assert.equal(index.schema_version, 2);
  const entries = new Map();
  for (const plugin of [...defaults, id]) {
    const candidates = index.packages.filter((p) => p.id === plugin);
    assert.equal(candidates.length, 1, 'Expected exactly one ' + plugin + ' catalog entry');
    const [pkg] = candidates;
    if (plugin === id)
      assert.equal(pkg.version, version, 'The public index does not advertise the requested CUA version');
    const versions = pkg.versions.filter((v) => v.version === pkg.version);
    assert.equal(versions.length, 1, 'Missing or duplicate ' + plugin + ' release');
    const [release] = versions;
    assert.match(release.signer_key_id, /^[0-9a-f]{32}$/);
    assert.match(release.sha256, digest);
    entries.set(plugin, release);
  }
  const expected =
    releaseBase + encodeURIComponent(id + '@' + version) + '/' + id + '-' + version + '.agipkg';
  assert(entries.get(id).download_url === expected, 'CUA must originate at the canonical public release');
  return entries;
}

async function download(url, signal, release = false) {
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      const options = {
        credentials: 'omit',
        signal: AbortSignal.any([signal, AbortSignal.timeout(90000)]),
        redirect: 'error',
      };
      let response = await fetch(url, { ...options, redirect: release ? 'manual' : 'error' });
      if (release && response.status === 302) {
        const target = new URL(response.headers.get('location'));
        await response.body?.cancel();
        assert.equal(target.origin, 'https://release-assets.githubusercontent.com');
        assert(!target.username && !target.password);
        response = await fetch(target, options);
      }
      if (response.status !== 200) {
        await response.body?.cancel();
        throw Error('Download unavailable');
      }
      return Buffer.from(await response.arrayBuffer());
    } catch {
      // Release redirects contain short-lived credentials. Do not include errors or URLs in logs.
      if (attempt === 2 || signal.aborted)
        throw Error('Official ' + (release ? 'CUA package' : 'market index') + ' unavailable');
      await sleep(1000 * (attempt + 1), undefined, { signal });
    }
  }
}

export async function publicDesktop(t, root, env, version) {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  assert.equal(env.LOCAL_MARKET, '0');
  const data = join(root, 'public-data');
  mkdirSync(data, { mode: 0o700 });
  const host = join(
    env.CARGO_TARGET_DIR,
    'debug',
    'agistack-host' + (process.platform === 'win32' ? '.exe' : ''),
  );
  const launch = { ...env, AGISTACK_HOST_BIN: host, AGISTACK_DATA_DIR: data };
  const keys = join(REPO_ROOT, 'market/trusted-publishers.json');
  const dir = mkdtempSync(join(root, 'verify-'));
  const verify = (command, path) => {
    try {
      return execFileSync(host, ['plugin', command, path, '--trusted-keys', keys], {
        env,
        encoding: 'utf8',
        timeout: 30000,
        windowsHide: true,
        stdio: ['ignore', 'pipe', 'ignore'],
      }).trim();
    } catch {
      throw Error('Official ' + command + ' failed');
    }
  };
  try {
    const path = join(dir, 'index.json');
    const index = await download(indexUrl, t.signal);
    writeFileSync(path, index, { flag: 'wx' });
    writeFileSync(path + '.sig', await download(indexUrl + '.sig', t.signal), { flag: 'wx' });
    assert.match(verify('index-verify', path), /trusted publisher=[0-9a-f]{32}$/);
    const entries = publicEntries(JSON.parse(index.toString('utf8')), version);
    const release = entries.get(id);
    const bytes = await download(release.download_url, t.signal, true);
    assert.equal(sha256(bytes), release.sha256);
    const archive = join(dir, id + '-' + version + '.agipkg');
    writeFileSync(archive, bytes, { flag: 'wx' });
    assert.equal(
      verify('verify', archive),
      'Verified ' +
        id +
        '@' +
        version +
        ' trusted publisher=' +
        release.signer_key_id +
        ' sha256=' +
        release.sha256,
    );
    t.diagnostic(
      'Verified public market ' +
        JSON.stringify({
          index: indexUrl,
          indexSha256: sha256(index),
          version,
          archiveSha256: release.sha256,
          signer: release.signer_key_id,
        }),
    );
    assert.deepEqual(readdirSync(data), []);
    return { launch, defaults, profile: join(data, 'profiles', 'desktop'), entries };
  } finally {
    rmSync(dir, { recursive: true, force: true, maxRetries: 4 });
  }
}

export function verifyPublicInspection(release, report) {
  assert.equal(report.id, id);
  assert.equal(report.version, release.version);
  assert.equal(report.signer_key_id, release.signer_key_id);
  assert.equal(report.trusted, true);
  assert.equal(report.installed, false);
  assert.equal(report.entries_valid, true);
  assert.equal(report.compatibility.state, 'compatible');
  assert.match(report.package_sha256, digest);
  return report.package_sha256;
}

export function verifyPublicRequest(release, inspection, request) {
  assert([id, id + '@' + release.version].includes(request.spec));
  assert.equal(request.local_spec, undefined);
  assert.equal(request.expected_sha256, inspection);
  assert.equal(request.allow_incompatible, false);
  assert.equal(request.accept_risk, false);
}

export function verifyPublicPackages(entries, packages, plugins) {
  assert.deepEqual(Object.keys(packages).sort(), [...entries.keys()].sort());
  for (const [plugin, release] of entries) {
    const record = packages[plugin];
    assert.equal(record.version, release.version, plugin);
    assert.equal(record.source, 'market:agistack-github', plugin);
    assert.equal(record.package_trust?.trusted, true, plugin);
    assert.equal(record.package_trust?.risk_accepted, false, plugin);
    assert.equal(record.package_trust?.signer_key_id, release.signer_key_id, plugin);
    assert.match(record.sha256, digest);
    const active = plugins.find((p) => p.id === plugin);
    assert.equal(active?.version, release.version, plugin);
    assert.equal(active.state, 'active', plugin);
  }
}

export async function inspectPublicEditor(page, release) {
  // Explicit search also handles catalogs whose first page no longer includes CUA.
  const search = page.locator('form.market-search');
  const input = search.getByRole('searchbox');
  await input.fill(id);
  await search.locator('button[type=submit]').click();
  const card = page.getByTestId('market-card-' + id);
  await card.getByText('agistack-github', { exact: true }).waitFor({ timeout: 90000 });
  await card
    .getByText('v' + release.version, { exact: true })
    .first()
    .waitFor();
  assert.equal(await page.getByTestId('market-source-local').count(), 0, 'Unexpected local market');
  const [response] = await Promise.all([
    page.waitForResponse(
      (r) => new URL(r.url()).pathname === '/api/v1/plugins/inspect' && r.request().method() === 'POST',
      { timeout: 120000 },
    ),
    card.getByTestId('market-install-' + id).click(),
  ]);
  assert.ok(response.ok(), 'Official plugin inspection HTTP ' + response.status());
  return verifyPublicInspection(release, await response.json());
}
