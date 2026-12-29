import assert from 'node:assert/strict';
import { mkdtempSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import {
  debugAddress,
  desktopEnvironment,
  ownedProcess,
  startBackgroundDesktop,
  verifyInstallation,
} from './background_desktop.mjs';

function temporary(t) {
  const root = mkdtempSync(join(tmpdir(), 'cua desktop-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

test('temporary Desktop keeps toolchains but drops credentials, policy overrides and other launch switches', (t) => {
  const root = temporary(t);
  const env = desktopEnvironment(root, {
    PATH: 'toolchain',
    CARGO_PROFILE_DEV_DEBUG: '0',
    RUSTUP_HOME: 'rustup',
    HOME: '/real',
    APPDATA: '/real/app',
    USERPROFILE: '/real/profile',
    OS: 'Windows_NT',
    AGISTACK_WORKSPACE: '/real/workspace',
    AGISTACK_WEB_DEV_URL: 'http://example.invalid',
    AGISTACK_IPC_SECRET: 'sensitive',
    AGISTACK_CUA_GITHUB_TOKEN: 'sensitive',
    AGISTACK_CUA_INPUT_MODE: 'foreground',
    GITHUB_TOKEN: 'sensitive',
    GH_TOKEN: 'sensitive',
    NODE_OPTIONS: 'sensitive',
    MAKEFLAGS: 'sensitive',
    LOCAL_MARKET: '1',
    DEV_DESKTOP_ARGS: 'sensitive',
  });
  assert.equal(env.HOME, root);
  assert.equal(env.USERPROFILE, root);
  assert.equal(env.APPDATA, join(root, 'roaming'));
  assert.equal(env.PATH, 'toolchain');
  assert.equal(env.OS, 'Windows_NT');
  assert.equal(env.CARGO_PROFILE_DEV_DEBUG, '0');
  assert.equal(env.RUSTUP_HOME, 'rustup');
  assert.equal(env.CARGO_HOME, join(homedir(), '.cargo'));
  assert.equal(env.LOCAL_MARKET, '0');
  assert.equal(env.AGISTACK_WORKSPACE, join(root, 'workspace'));
  assert.equal(env.AGISTACK_ALLOWED_WORKSPACE_ROOTS, env.AGISTACK_WORKSPACE);
  assert.ok(!Object.values(env).includes('sensitive'));
  assert.ok(!('AGISTACK_CUA_INPUT_MODE' in env || 'AGISTACK_WEB_DEV_URL' in env));
  assert.equal(
    env.DEV_DESKTOP_ARGS,
    '--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --user-data-dir="' +
      join(root, 'electron') +
      '"',
  );
  for (const suffix of ['"', '$()', '%PATH%', '`', '\r', '\n']) {
    assert.throws(() => desktopEnvironment(root + suffix), /Unsupported character/);
  }
});

test('launcher refuses a used directory before invoking make or touching existing state', async (t) => {
  const root = temporary(t);
  writeFileSync(join(root, 'existing'), 'unrelated');
  await assert.rejects(startBackgroundDesktop(t, root), /must be empty/);
  assert.deepEqual(readdirSync(root), ['existing']);
});

test('only the test profile can identify a loopback DevTools endpoint', () => {
  const token = '/devtools/browser/7337031c-5949-4268-8d2f-b678da4b74c0';
  for (const separator of ['\n', '\r\n']) {
    assert.equal(debugAddress('54321' + separator + token + separator), 'ws://127.0.0.1:54321' + token);
  }
  for (const malformed of [
    '0\n' + token,
    '65536\n' + token,
    '123\nhttps://example.org',
    '123\n' + token + '?token=x',
    '123\n' + token + '\nextra',
    '1.1.1.1\n' + token,
  ]) {
    assert.throws(() => debugAddress(malformed), /Invalid private/);
  }
});

test('installation must use the exact trusted local archive alongside only the desktop defaults', () => {
  const digest = 'a'.repeat(64);
  const installed = {
    source: 'market:agistack-local',
    version: '2.3.4',
    sha256: 'c'.repeat(64),
    package_trust: { trusted: true, risk_accepted: false },
  };
  const valid = {
    defaults: ['runtime'],
    digest,
    spec: 'local-market:agistack.cua@2.3.4#' + digest,
    packages: { runtime: {}, 'agistack.cua': installed },
    status: { mounted: true, connected: true, system_input_blocked: true },
    policy: { blocked: true },
    system: { supports_system_input: false },
    applications: { grants: [], refusals: [] },
  };
  verifyInstallation(valid);
  for (const invalid of [
    { packages: { ...valid.packages, unexpected: {} } },
    { packages: { 'agistack.cua': installed } },
    { digest: 'b'.repeat(64) },
    { status: { mounted: true, connected: false } },
    { status: { ...valid.status, system_input_blocked: false } },
    { policy: { blocked: false } },
    { system: { supports_system_input: true } },
    { applications: { grants: [{}], refusals: [] } },
    { applications: { grants: [], refusals: [{}] } },
    ...[{ source: 'market:other' }, { package_trust: { trusted: false, risk_accepted: true } }].map(
      (fields) => ({ packages: { ...valid.packages, 'agistack.cua': { ...installed, ...fields } } }),
    ),
  ])
    assert.throws(() => verifyInstallation({ ...valid, ...invalid }));
});

test('cleanup stops the owned child and remains safe when repeated', { timeout: 15000 }, async (t) => {
  const processTree = ownedProcess(
    process.execPath,
    ['-e', 'setInterval(() => {}, 1000)'],
    desktopEnvironment(temporary(t)),
  );
  t.after(() => processTree.stop());
  await processTree.stop();
  assert.equal(processTree.finished, true);
  assert.notEqual(await processTree.exit, 0);
  await processTree.stop();
});

test('only the fixed cause of a failed startup is exposed', async () => {
  const { startupFailure } = await import('./background_desktop.mjs');
  assert.equal(startupFailure('sensitive HOST_READY_TIMEOUT 60000ms'), 'host readiness timeout');
  assert.equal(startupFailure('sensitive path is outside AGISTACK_ALLOWED_WORKSPACE_ROOTS'), 'workspace rejected');
  assert.equal(startupFailure('sensitive data'), 'host startup failed');
});
