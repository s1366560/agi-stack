// Boot the normal development shell with an isolated store and Electron profile.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync } from 'node:fs';
import { createRequire } from 'node:module';
import { homedir } from 'node:os';
import { basename, join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { prepareLocalMarket } from '../../../scripts/plugin-local.mjs';
import { REPO_ROOT, waitUntil } from '../lib/env.mjs';
import { installedVersions } from '../lib/installed_versions.mjs';
import {
  publicDesktop,
  publicHostVersion,
  verifyDesktopHost,
  inspectPublicEditor,
  verifyPublicPackages,
  verifyPublicRequest,
  verifyPublicSource,
} from './public_editor.mjs';

const id = 'agistack.cua';
const platform = process.platform;
const requireDesktop = createRequire(join(REPO_ROOT, 'apps/desktop/package.json'));

export function desktopEnvironment(root, source = process.env) {
  // DEV_DESKTOP_ARGS passes through both Make and a shell. Only the test's
  // fixed switches and a quoted, literal path may enter that recipe.
  if (/["$%!`\r\n]/.test(root)) throw new Error('Unsupported character in the temporary directory');
  const names = new Set([
    'PATH',
    'PATHEXT',
    'SYSTEMROOT',
    'WINDIR',
    'SYSTEMDRIVE',
    'COMSPEC',
    'PROGRAMFILES',
    'PROGRAMFILES(X86)',
    'COMMONPROGRAMFILES',
    'PROGRAMW6432',
    'OS',
    'PROCESSOR_ARCHITECTURE',
    'LANG',
    'LC_ALL',
    'USER',
    'USERNAME',
    'SHELL',
    'SDKROOT',
    'DEVELOPER_DIR',
    'MACOSX_DEPLOYMENT_TARGET',
    'DISPLAY',
    'WAYLAND_DISPLAY',
    'XDG_RUNTIME_DIR',
    'DBUS_SESSION_BUS_ADDRESS',
    'XAUTHORITY',
    'CARGO_BUILD_JOBS',
    'CARGO_NET_OFFLINE',
    'CARGO_PROFILE_DEV_DEBUG',
    'RUSTUP_TOOLCHAIN',
    'CHROME_DEVEL_SANDBOX',
    'PNPM_HOME',
    'COREPACK_HOME',
    'CARGO_INCREMENTAL',
  ]);
  if (platform === 'linux') names.add('FONTCONFIG_FILE');
  const inherited = Object.fromEntries(Object.entries(source).filter(([k]) => names.has(k.toUpperCase())));
  const workspace = join(root, 'workspace');
  const tmp = join(root, 'tmp');
  const profile = join(root, 'electron');
  const target = resolve(REPO_ROOT, source.CARGO_TARGET_DIR || 'target');
  return {
    ...inherited,
    HOME: root,
    USERPROFILE: root,
    ZDOTDIR: root,
    TMPDIR: tmp,
    TMP: tmp,
    TEMP: tmp,
    APPDATA: join(root, 'roaming'),
    LOCALAPPDATA: join(root, 'local'),
    XDG_CONFIG_HOME: join(root, 'config'),
    XDG_CACHE_HOME: join(root, 'cache'),
    XDG_DATA_HOME: join(root, 'data'),
    XDG_STATE_HOME: join(root, 'state'),
    CARGO_HOME: source.CARGO_HOME || join(homedir(), '.cargo'),
    RUSTUP_HOME: source.RUSTUP_HOME || join(homedir(), '.rustup'),
    CARGO_TARGET_DIR: target,
    AGISTACK_MODELS_DEV_OFFLINE: '1',
    AGISTACK_DISABLE_AUTO_UPDATE: '1',
    AGISTACK_DESKTOP_BROWSER_BRIDGE: '0',
    AGISTACK_WORKSPACE: workspace,
    AGISTACK_ALLOWED_WORKSPACE_ROOTS: workspace,
    AGISTACK_WEB_DIST: join(REPO_ROOT, 'apps/web/dist'),
    LOCAL_MARKET: '0',
    DEV_DESKTOP_ARGS:
      '--remote-debugging-address=127.0.0.1 --remote-debugging-port=0 --user-data-dir="' + profile + '"',
  };
}

export function debugAddress(contents) {
  const lines = /^([1-9]\d{0,4})\r?\n(\/devtools\/browser\/[a-f0-9-]{36})\r?\n?$/i.exec(contents);
  if (!lines || Number(lines[1]) > 65535) throw new Error('Invalid private Electron debugging endpoint');
  return 'ws://127.0.0.1:' + lines[1] + lines[2];
}

// Never print build output, the CDP URL, host diagnostics, or a renderer payload.
export function ownedProcess(command, args, env) {
  const child = spawn(command, args, {
    cwd: REPO_ROOT,
    env,
    detached: platform !== 'win32',
    windowsHide: true,
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  let reason = '';
  child.stderr.on('data', (chunk) => {
    if (
      /failed to move to new namespace|no usable sandbox|setuid sandbox|zygote_host_impl_linux/i.test(chunk)
    )
      reason = ' (Electron sandbox unavailable)';
    else if (/cannot find module|ERR_MODULE_NOT_FOUND|MODULE_NOT_FOUND/.test(chunk))
      reason = ' (missing Node dependency)';
    else if (/linker .*not found|failed to run custom build|could not compile/.test(chunk))
      reason = ' (Rust compilation failed)';
    else if (/cargo failed to compile the wasm32 plugin|target may not be installed/.test(chunk))
      reason = ' (Wasm compilation failed)';
    else if (/ui compilation failed|TS[1-9][0-9]{3}|failed to resolve import/i.test(chunk))
      reason = ' (plugin UI compilation failed)';
    else if (/failed to resolve|ENOENT|cannot find the path|os error [23]\b/i.test(chunk))
      reason = ' (missing file or directory)';
    else if (/permission denied|access is denied|EPERM/i.test(chunk)) reason = ' (access denied)';
    else if (/is not recognized|command not found|not found in PATH/i.test(chunk))
      reason = ' (executable not on PATH)';
    else if (/memory allocation|out of memory|paging file is too small/i.test(chunk))
      reason = ' (out of memory)';
  });
  let finished = false;
  const exit = new Promise((resolveExit) => {
    const done = (code) => {
      finished = true;
      resolveExit(code ?? -1);
    };
    child.once('error', () => done(-1));
    child.once('exit', done);
  });
  function terminate() {
    if (!child.pid || finished) return;
    if (platform === 'win32') {
      try {
        execFileSync(
          join(process.env.SystemRoot, 'System32', 'taskkill.exe'),
          ['/PID', String(child.pid), '/T', '/F'],
          { env, windowsHide: true, stdio: 'ignore', timeout: 10000 },
        );
      } catch (error) {
        // The child may already have exited while its exit event is queued.
        if (error.status !== 128) throw error;
      }
    } else {
      try {
        process.kill(-child.pid, 'SIGTERM');
      } catch (err) {
        if (err.code !== 'ESRCH') throw err;
      }
    }
  }
  async function stop() {
    terminate();
    if ((await Promise.race([exit, sleep(3000, null, { ref: false })])) === null) {
      if (platform !== 'win32' && !finished) process.kill(-child.pid, 'SIGKILL');
      await exit;
    }
  }
  return {
    exit,
    stop,
    terminate,
    get finished() {
      return finished;
    },
    get reason() {
      return reason;
    },
  };
}

async function publish(root, env, build) {
  // Defer the expensive compilation subprocesses so cancellation can stop
  // the entire build tree. The launcher's keygen must finish synchronously.
  const projects = [];
  function run(host, args, options) {
    if (args[1] === 'publish') projects.push({ host, args, name: basename(args[2]) });
    else {
      assert.equal(args[1], 'keygen');
      execFileSync(host, args, { ...options, stdio: 'ignore', windowsHide: true, timeout: 30000 });
    }
  }
  const opts = { root: REPO_ROOT, home: root, env, run };
  const { env: launch, archives } = prepareLocalMarket('desktop', [], opts);
  const defaults = projects.map((p) => p.name);
  assert.ok(defaults.includes('agistack.agent-runtime') && defaults.includes('agistack.llm-router'));
  assert.ok(!defaults.includes(id), 'CUA must be installed separately through the local market');
  prepareLocalMarket('publish', [], { ...opts, env: { ...env, PLUGIN: id } });
  for (const { host, args, name } of projects) await build(host, args, 'publish ' + name);
  const files = readdirSync(archives).filter((name) => name.startsWith(id + '-') && name.endsWith('.agipkg'));
  assert.equal(files.length, 1, 'expected one freshly signed CUA archive');
  const archive = join(archives, files[0]);
  const profile = join(launch.AGISTACK_DATA_DIR, 'profiles', 'desktop');
  await build(
    launch.AGISTACK_HOST_BIN,
    ['plugin', 'verify', archive, '--trusted-keys', join(profile, 'trusted_publishers.json')],
    'verify local CUA signature',
  );
  return {
    launch,
    defaults,
    profile,
    digest: createHash('sha256').update(readFileSync(archive)).digest('hex'),
  };
}

export function verifyInstallation({
  packages,
  defaults,
  digest,
  spec,
  status,
  policy,
  applications,
  system,
  entries,
  plugins,
}) {
  assert.deepEqual(
    Object.keys(packages).sort(),
    [...defaults, id].sort(),
    'unexpected installed package set',
  );
  const installed = packages[id];
  if (entries) {
    verifyPublicPackages(entries, packages, plugins);
  } else {
    assert.equal(installed.source, 'market:agistack-local');
    // The market spec names the archive. The ledger hashes extracted files
    // and expected_sha256 binds the inspection to the publisher trust decision.
    assert.equal(spec, 'local-market:' + id + '@' + installed.version + '#' + digest);
  }
  assert.equal(installed.package_trust?.trusted, true);
  assert.equal(installed.package_trust?.risk_accepted, false);
  assert.ok(status.mounted && status.connected, 'the native CUA provider must be connected');
  assert.equal(status.system_input_blocked, true);
  assert.equal(policy.blocked, true);
  assert.equal(system.supports_system_input, false);
  assert.equal(applications.grants?.length, 0, 'expected no application grants');
  assert.equal(applications.refusals?.length, 0, 'expected no application refusals');
}

async function install(page, market, t) {
  const { api } = await import('./live_desktop.mjs');
  const { defaults, digest, profile, entries } = market;
  const base = '/api/v1/p/' + id;
  page.setDefaultTimeout(30000);
  const navigation = page.getByTestId('nav-host:plugins');
  await navigation.waitFor({ timeout: 120000 });
  // The shell appears before the first-boot installer has drained its queue.
  // An immediate manual install can otherwise race the remaining defaults.
  const bootstrap = await waitUntil(
    async () => {
      const state = await api(page, '/api/v1/plugins/bootstrap');
      return ['completed', 'failed'].includes(state.status) && state;
    },
    { timeoutMs: entries ? 300000 : 180000, intervalMs: 500, label: 'private Desktop bootstrap' },
  );
  if (entries) {
    const health = await api(page, '/health');
    verifyDesktopHost(health);
    t.diagnostic('Verified Desktop Host ' + health.version);
    assert.deepEqual(Object.keys(bootstrap.failed_plugins), [], 'Official desktop defaults did not install');
    verifyPublicSource(await api(page, '/api/v1/plugins/market/indexes'));
  }
  assert.equal(bootstrap.completed, true);
  assert.deepEqual([...bootstrap.installed_plugins].sort(), [...defaults].sort());
  await navigation.click();
  assert.match(await page.title(), /AGI Stack/i);
  await page.getByRole('tab', { name: /^(Market|市场)$/ }).click();
  let inspection;
  if (entries) {
    t.diagnostic('Desktop online defaults ' + defaults.join(', '));
    inspection = await inspectPublicEditor(page, entries.get(id));
  } else {
    const card = page.getByTestId('market-card-' + id);
    await card.locator('code[title="' + digest + '"]').waitFor();
    assert.equal(await page.getByTestId('market-source-local').getAttribute('aria-pressed'), 'true');
    await page.getByTestId('market-install-' + id).click();
  }
  const [res] = await Promise.all([
    page.waitForResponse(
      (r) => new URL(r.url()).pathname === '/api/v1/plugins/install' && r.request().method() === 'POST',
    ),
    page.getByTestId('plugin-confirm-install').click(),
  ]);
  assert.ok(res.ok(), 'CUA installation HTTP ' + res.status());
  const request = res.request().postDataJSON();
  assert.match(request.expected_sha256, /^[a-f0-9]{64}$/);
  if (entries) verifyPublicRequest(entries.get(id), inspection, request);
  await page.getByTestId('nav-view-agistack.cua:computer-use').waitFor({ timeout: entries ? 150000 : 90000 });
  const { plugins } = await api(page, '/api/v1/plugins');
  assert.equal(plugins.find((p) => p.id === id)?.state, 'active');
  const packages = installedVersions(join(profile, 'installed-versions.json'));
  verifyInstallation({
    defaults,
    digest,
    spec: request.local_spec ?? request.spec,
    packages,
    plugins,
    entries,
    status: await api(page, base + '/status'),
    policy: await api(page, base + '/access/system-input'),
    applications: await api(page, base + '/access/applications'),
    system: await api(page, base + '/access/system'),
  });
  if (entries) {
    const { artifact } = await api(page, '/api/v1/plugins/' + id + '/release');
    const installed = packages[id];
    assert.equal(artifact, installed.sha256);
    t.diagnostic(
      'Desktop public installation ' +
        JSON.stringify({
          id,
          version: installed.version,
          source: installed.source,
          signer: installed.package_trust.signer_key_id,
          archiveSha256: entries.get(id).sha256,
          inspection,
          artifact,
          trusted: true,
          active: true,
        }),
    );
  }
}

// Startup recovery may be waiting in a native dialog before there is a
// renderer to attach to. Avoid emitting any of the host's log contents.
export function startupFailure(log) {
  if (log.includes('outside AGISTACK_ALLOWED_WORKSPACE_ROOTS')) return 'workspace rejected';
  if (log.includes('HOST_READY_TIMEOUT')) return 'host readiness timeout';
  if (log.includes('HOST_SPAWN_FAILED')) return 'host spawn failed';
  if (/os error 5|permission denied|access is denied/i.test(log)) return 'host access denied';
  if (/invalid (path|directory)|os error 123/i.test(log)) return 'invalid host path';
  if (/database|sqlite/i.test(log)) return 'host storage error';
  return 'host startup failed';
}

export async function startBackgroundDesktop(t, root) {
  assert.ok(lstatSync(root).isDirectory(), 'expected a fresh test directory');
  root = realpathSync(root);
  assert.equal(readdirSync(root).length, 0, 'desktop test root must be empty');
  const env = desktopEnvironment(root);
  for (const path of [
    env.AGISTACK_WORKSPACE,
    env.TMPDIR,
    env.APPDATA,
    env.LOCALAPPDATA,
    join(root, 'electron'),
  ]) {
    mkdirSync(path, { mode: 0o700 });
  }

  let current, browser;
  let closing;
  const close = () =>
    (closing ??= (async () => {
      try {
        if (browser) await Promise.race([browser.close().catch(() => {}), sleep(3000, null, { ref: false })]);
      } finally {
        await current?.stop();
      }
    })());
  const emergency = () => current?.terminate();
  const signals = ['exit', 'SIGINT', 'SIGTERM'];
  for (const signal of signals) process.once(signal, emergency);
  t.signal.addEventListener('abort', emergency, { once: true });
  t.after(async () => {
    try {
      await close();
    } finally {
      for (const signal of signals) process.off(signal, emergency);
      t.signal.removeEventListener('abort', emergency);
    }
  });
  const build = async (command, args, label) => {
    t.signal.throwIfAborted();
    t.diagnostic('Desktop setup · ' + label);
    current = ownedProcess(command, args, env);
    const status = await current.exit;
    if (status !== 0) throw new Error(label + ' exited with code ' + status + current.reason);
  };
  try {
    const version = process.env.AGISTACK_CUA_PUBLIC_VERSION || undefined;
    // Match the release workflow's compile-time Host product version, never a caller override.
    if (version !== undefined) env.AGISTACK_RELEASE_VERSION = publicHostVersion();
    await build('make', ['plugin-test-host'], 'make plugin-test-host');
    const market =
      version === undefined ? await publish(root, env, build) : await publicDesktop(t, root, env, version);
    t.signal.throwIfAborted();
    t.diagnostic('Desktop setup · make dev-desktop CUA=1');
    current = ownedProcess('make', ['dev-desktop', 'CUA=1'], market.launch);
    const endpoint = join(root, 'electron', 'DevToolsActivePort');
    const deadline = Date.now() + 180000;
    let address;
    while (!current.finished && Date.now() < deadline) {
      try {
        address = debugAddress(readFileSync(endpoint, 'utf8'));
        break;
      } catch {
        await sleep(100, undefined, { signal: t.signal });
      }
    }
    if (!address)
      throw new Error('make dev-desktop did not produce a private Electron endpoint' + current.reason);
    const { chromium } = requireDesktop('playwright-core');
    const connectUntil = Date.now() + 15000;
    while (!current.finished && Date.now() < connectUntil && !browser) {
      try {
        browser = await chromium.connectOverCDP(address, { timeout: 4000 });
      } catch {
        await sleep(200, undefined, { signal: t.signal });
      }
    }
    if (!browser) throw new Error('Cannot attach to the private Electron renderer' + current.reason);
    const reports = join(market.launch.AGISTACK_DATA_DIR, 'crash-reports');
    const readyDeadline = Date.now() + 90000;
    while (!current.finished && Date.now() < readyDeadline) {
      if (existsSync(reports)) {
        const report = readdirSync(reports).find((name) => /^crash-.*\.log$/.test(name));
        if (report) throw new Error(startupFailure(readFileSync(join(reports, report), 'utf8')));
      }
      const pages = browser
        .contexts()
        .flatMap((c) => c.pages())
        .filter((p) => /^http:\/\/127\.0\.0\.1:\d+\//.test(p.url()));
      if (pages.length === 1) {
        await install(pages[0], market, t);
        return pages[0];
      }
      await sleep(100, undefined, { signal: t.signal });
    }
    throw new Error('No unique loopback Desktop renderer' + current.reason);
  } catch (err) {
    await close();
    throw err;
  }
}
