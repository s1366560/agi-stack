// Exercise the same compiler, signer, trust check and install queue as a publisher.
// Keys live only in a new private temporary directory. Never replace a keyring.
import assert from 'node:assert/strict';
import {execFile, execFileSync} from 'node:child_process';
import {
  copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync,
  readdirSync, renameSync, rmSync, writeFileSync,
} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {promisify} from 'node:util';
import {assertBinaryExists, REPO_ROOT} from './env.mjs';
import {fixtureSource, stageCuaFixture} from './packaged_fixture.mjs';
import {installLocalPluginAndWait} from './scenario_helpers.mjs';

const execFileAsync = promisify(execFile);
const LOCK_POLL_MS = 150;
const DEFAULT_CLI_TIMEOUT_MS = 300_000;
const MAX_TIMER_MS = 2_147_483_647;

// Slow, shared Cargo targets can queue for longer than a single compile. A
// local override must not also hide hung keygen, signing or verification calls.
export function packTimeout(command, raw = process.env.AGISTACK_E2E_PACK_TIMEOUT_MS) {
  const timeout = Number(raw);
  return command === 'pack' && Number.isSafeInteger(timeout) && timeout > 0 && timeout <= MAX_TIMER_MS
    ? timeout : DEFAULT_CLI_TIMEOUT_MS;
}

export function releaseTimeout(baseMs, buildCount, raw = process.env.AGISTACK_E2E_PACK_TIMEOUT_MS) {
  const extra = Math.max(0, packTimeout('pack', raw) - DEFAULT_CLI_TIMEOUT_MS);
  return Math.min(MAX_TIMER_MS, baseMs + buildCount * extra);
}

function lockDeadline() {
  return Date.now() + Math.max(DEFAULT_CLI_TIMEOUT_MS, packTimeout('pack'));
}

const DEFAULT_PACK_CONCURRENCY = 2;

export function packageVersion(archive) {
  return JSON.parse(execFileSync('tar', ['-xzOf', archive, 'agistack-plugin.json'], {encoding:'utf8'})).version;
}

function hostCli() {
  const binary = assertBinaryExists('host');
  return (...args) => execFileSync(binary, ['plugin', ...args], {stdio: 'pipe', timeout: packTimeout(args[0])});
}

function hostCliAsync() {
  const binary = assertBinaryExists('host');
  return async (...args) => {
    const {stdout} = await execFileAsync(binary, ['plugin', ...args], {
      timeout: packTimeout(args[0]),
      maxBuffer: 32 * 1024 * 1024,
    });
    return stdout;
  };
}

function archiveName(dir) {
  const archives = readdirSync(dir).filter(x => x.endsWith('.agipkg'));
  assert.equal(archives.length, 1);
  return archives[0];
}

function isProcessAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error?.code === 'EPERM';
  }
}

function sleepSync(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function sleepAsync(ms) {
  return new Promise(resolveTimer => setTimeout(resolveTimer, ms));
}

function tryAcquireLock(cache, id) {
  const lockFile = join(cache, `.lock-${id}`);
  try {
    writeFileSync(lockFile, String(process.pid), {flag: 'wx'});
    return {acquired: true, lockFile};
  } catch (error) {
    if (error?.code !== 'EEXIST') throw error;
    let ownerText = '';
    try {
      ownerText = readFileSync(lockFile, 'utf8').trim();
    } catch (readError) {
      if (readError?.code === 'ENOENT') return {acquired: false, retryNow: true};
      throw readError;
    }
    const owner = Number.parseInt(ownerText, 10);
    if (owner === process.pid) {
      return {acquired: false, reentrant: true};
    }
    if (ownerText && !isProcessAlive(owner)) {
      rmSync(lockFile, {force: true});
      return {acquired: false, retryNow: true};
    }
    return {acquired: false, retryNow: false};
  }
}

function acquireLockSync(cache, id, ready) {
  const deadline = lockDeadline();
  while (Date.now() < deadline) {
    if (existsSync(ready)) return null;
    const attempt = tryAcquireLock(cache, id);
    if (attempt.acquired) return attempt.lockFile;
    if (attempt.reentrant) return 'reentrant';
    if (!attempt.retryNow) sleepSync(LOCK_POLL_MS);
  }
  return 'reentrant';
}

async function acquireLockAsync(cache, id, ready) {
  const deadline = lockDeadline();
  while (Date.now() < deadline) {
    if (existsSync(ready)) return null;
    const attempt = tryAcquireLock(cache, id);
    if (attempt.acquired) return attempt.lockFile;
    if (attempt.reentrant) return 'reentrant';
    if (!attempt.retryNow) await sleepAsync(LOCK_POLL_MS);
  }
  return 'reentrant';
}

function releaseLock(lock) {
  if (lock && lock !== 'reentrant') rmSync(lock, {force: true});
}

// One empty directory per CI job. A cross-process lock avoids duplicate cold
// builds across concurrent workers while keeping publication atomic.
function copyUnsigned(cache, id, out, build) {
  const ready = join(cache, id);
  if (!existsSync(ready)) {
    const lock = acquireLockSync(cache, id, ready);
    try {
      if (!existsSync(ready)) {
        const pending = mkdtempSync(join(cache, '.build-'));
        try {
          build(pending);
          archiveName(pending);
          try {
            renameSync(pending, ready);
          } catch (error) {
            if (!['EEXIST', 'ENOTEMPTY'].includes(error.code)) throw error;
          }
        } finally {
          rmSync(pending, {recursive:true, force:true});
        }
      }
    } finally {
      releaseLock(lock);
    }
  }
  const name = archiveName(ready);
  copyFileSync(join(ready, name), join(out, name));
}

async function copyUnsignedAsync(cache, id, out, buildAsync) {
  const ready = join(cache, id);
  if (!existsSync(ready)) {
    const lock = await acquireLockAsync(cache, id, ready);
    try {
      if (!existsSync(ready)) {
        const pending = mkdtempSync(join(cache, '.build-'));
        try {
          await buildAsync(pending);
          archiveName(pending);
          try {
            renameSync(pending, ready);
          } catch (error) {
            if (!['EEXIST', 'ENOTEMPTY'].includes(error.code)) throw error;
          }
        } finally {
          rmSync(pending, {recursive:true, force:true});
        }
      }
    } finally {
      releaseLock(lock);
    }
  }
  const name = archiveName(ready);
  copyFileSync(join(ready, name), join(out, name));
}

export function signedPackages({
  cli: customCli,
  cliAsync: customCliAsync,
  unsignedCache = process.env.AGISTACK_E2E_UNSIGNED_CACHE,
} = {}) {
  const cli = customCli ?? hostCli();
  const cliAsync = customCliAsync ?? (customCli ? async (...args) => customCli(...args) : hostCliAsync());
  const stage = mkdtempSync(join(tmpdir(), 'agistack-package-'));
  // Upgrade fixtures compile outside the checkout. Let rustup find the same
  // pinned compiler and wasm target when Cargo runs in the staged backend.
  copyFileSync(join(REPO_ROOT, 'rust-toolchain.toml'), join(stage, 'rust-toolchain.toml'));
  const key = join(stage, 'publisher.key');
  const options = {
    profile: 'desktop', workspaceDir: join(stage,'workspace'), dataDir: join(stage,'data'),
    env: {HOME: stage, PATH: '/usr/bin:/bin', LLM_PROVIDER: 'local', LLM_MODEL: 'echo'},
  };
  for (const dir of [options.workspaceDir, options.dataDir]) mkdirSync(dir);
  cli('keygen', '--out', key);
  const publicKey = readFileSync(join(stage,'publisher.pub'),'utf8').trim();
  const publicKeys = JSON.stringify([publicKey]);
  const trusted = join(stage, 'trusted.json');
  writeFileSync(trusted, publicKeys, {flag:'wx'});
  const packs = new Map();
  const pendingPacks = new Map();

  function trust(dataDir, profile) {
    const dir = join(dataDir,'profiles',profile);
    mkdirSync(dir,{recursive:true});
    const file = join(dir,'trusted_publishers.json');
    if (existsSync(file)) {
      const content = readFileSync(file, 'utf8');
      // The Cloud API persists unlabeled publishers as a key ID -> public key map.
      if (profile === 'cloud' && content.trimStart().startsWith('{')) {
        assert.deepEqual(Object.values(JSON.parse(content)), [publicKey]);
      } else {
        assert.equal(content, publicKeys);
      }
    } else writeFileSync(file, publicKeys, {flag:'wx'});
    return file;
  }

  // Never populate the shared checkout cache with a per-test binary.
  function sourceForFixture(id, source, argCount) {
    if (argCount !== 1 || id !== 'cua' || !options.env.AGISTACK_CUA_HELPER_BIN) return source;
    // release() owns release-cua and may edit its manifest after install.
    const {dir} = fixtureSource(stage, id, 'installed-' + id);
    stageCuaFixture(dir, options.env.AGISTACK_CUA_HELPER_BIN);
    return dir;
  }

  function isCacheableCheckout(id, source, argCount) {
    return Boolean(
      unsignedCache
      && argCount === 1
      && /^[a-z0-9]+(-[a-z0-9]+)*$/.test(id)
      && source === join(REPO_ROOT, 'plugins', 'agistack.' + id)
      && existsSync(join(source, 'agistack-plugin.toml')),
    );
  }

  function pack(id, source = resolve('plugins', 'agistack.' + id), {
    prebuilt = false, cacheKey = prebuilt ? 'prebuilt:' + source : source,
  } = {}) {
    if (packs.has(cacheKey)) return packs.get(cacheKey);
    source = sourceForFixture(id, source, arguments.length);
    const out = mkdtempSync(join(stage,'build-'));
    // Source packing already performs strict validation. Only pack(id)
    // uses the immutable checkout. Upgrade fixtures pass a path or options.
    const build = dir => cli('pack',source,...(prebuilt ? ['--prebuilt'] : []),'--out-dir',dir);
    if (isCacheableCheckout(id, source, arguments.length)) {
      copyUnsigned(unsignedCache, id, out, build);
    } else {
      build(out);
    }
    const pkg = join(out, archiveName(out));
    cli('sign',pkg,'--key',key);
    cli('verify',pkg,'--trusted-keys',trusted);
    packs.set(cacheKey,pkg);
    return pkg;
  }

  async function packAsync(id, source = resolve('plugins', 'agistack.' + id), {
    prebuilt = false, cacheKey = prebuilt ? 'prebuilt:' + source : source,
  } = {}) {
    if (packs.has(cacheKey)) return packs.get(cacheKey);
    if (pendingPacks.has(cacheKey)) return pendingPacks.get(cacheKey);
    source = sourceForFixture(id, source, arguments.length);
    const cacheable = isCacheableCheckout(id, source, arguments.length);
    const promise = (async () => {
      const out = mkdtempSync(join(stage, 'build-'));
      const buildAsync = dir => cliAsync('pack', source, ...(prebuilt ? ['--prebuilt'] : []), '--out-dir', dir);
      if (cacheable) {
        await copyUnsignedAsync(unsignedCache, id, out, buildAsync);
      } else {
        await buildAsync(out);
      }
      const pkg = join(out, archiveName(out));
      await cliAsync('sign', pkg, '--key', key);
      await cliAsync('verify', pkg, '--trusted-keys', trusted);
      packs.set(cacheKey, pkg);
      return pkg;
    })();
    pendingPacks.set(cacheKey, promise);
    try {
      return await promise;
    } finally {
      pendingPacks.delete(cacheKey);
    }
  }

  async function packAll(ids, {concurrency = DEFAULT_PACK_CONCURRENCY} = {}) {
    const results = new Array(ids.length);
    let next = 0;
    const workers = Math.max(1, Math.min(concurrency, ids.length));
    await Promise.all(Array.from({length: workers}, async () => {
      while (next < ids.length) {
        const index = next;
        next += 1;
        results[index] = await packAsync(ids[index]);
      }
    }));
    return results;
  }

  async function install(host, ids, auth, {notifications = []} = {}) {
    if (host.profile === 'cloud') {
      // A cluster refreshes profile trust from PostgreSQL before verifying each archive.
      const path = '/api/v1/plugins/publishers';
      const publishers = await host.json('GET', path, {auth});
      if (!publishers.some(p => p.public_key_ed25519 === publicKey)) {
        const added = await host.json('POST', path, {auth, json: {public_key_ed25519: publicKey}});
        assert.equal(added.public_key_ed25519, publicKey);
      }
    } else {
      trust(host.dataDir,host.profile);
    }
    if (ids.length > 1) await packAll(ids);
    for (const id of ids) {
      const spec = pack(id);
      const approval = notifications.includes(id)
        ? await host.json('POST','/api/v1/plugins/inspect',{auth,json:{spec}})
        : undefined;
      if (approval) {
        assert.equal(approval.id,'agistack.' + id);
        assert.match(approval.package_sha256,/^[a-f0-9]{64}$/);
      }
      const task = await installLocalPluginAndWait(host,spec,{auth,acceptRisk:false,
        notificationApproval:approval?.package_sha256});
      assert.equal(task.status,'done',id + ' ' + (task.error || task.status));
    }
  }
  return {
    stage, options, cli, pack, packAsync, packAll, trust, install,
    cleanup: () => rmSync(stage,{recursive:true,force:true}),
  };
}
