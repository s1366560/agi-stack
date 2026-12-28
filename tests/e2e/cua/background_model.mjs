// CPU-only local model for the opt-in background desktop test.
// Run node tests/e2e/cua/background_model.mjs --smoke on a supported runner.
import { execFile, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { createReadStream, createWriteStream } from 'node:fs';
import { lstat, mkdir, mkdtemp, readdir, rename, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { availableParallelism, tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { Readable } from 'node:stream';
import { pipeline } from 'node:stream/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { promisify } from 'node:util';

const model = {
  name: 'qwen2.5-3b-instruct-q4_k_m.gguf',
  base: 'https://huggingface.co/Qwen/Qwen2.5-3B-Instruct-GGUF/resolve/7dabda4d13d513e3e842b20f0d435c732f172cbe/',
  sha256: '626b4a6678b86442240e33df819e00132d3ba7dddfe1cdc4fbb18e0a9615c62d',
  bytes: 2104932768,
};
const releases = {
  'darwin-arm64': {
    name: 'llama-b6076-bin-macos-arm64.zip',
    sha256: 'a5638e8605a40b5bcd1c38ae8ac2d7c49ed7bdac19f0163c045c381f6a536f6e',
  },
  'win32-x64': {
    name: 'llama-b6076-bin-win-cpu-x64.zip',
    sha256: 'd2273310fd9deffcea053e4f65d4d00d3de5e06ef2af725f195e00fc31e47256',
  },
};
const releaseBase = 'https://github.com/ggml-org/llama.cpp/releases/download/b6076/';
const host = '127.0.0.1';
const windows = process.platform === 'win32';

function reason(error) {
  const code = String(error?.cause?.code ?? error?.code ?? error?.name ?? 'unknown');
  return /^[a-zA-Z0-9_-]{1,48}$/.test(code) ? code : 'unknown';
}

async function verify(path, asset) {
  const info = await lstat(path);
  if (!info.isFile() || (asset.bytes && info.size !== asset.bytes)) {
    throw new Error(asset.name + ' has an unexpected type or byte length (' + info.size + ')');
  }
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  if (hash.digest('hex') !== asset.sha256) throw new Error(asset.name + ' failed SHA-256 validation');
}

// Never forward authentication or expose signed redirect URLs on errors.
async function download(asset, path, signal) {
  let url = new URL(asset.name, asset.base ?? releaseBase);
  const origins = asset === model ? ['huggingface.co', 'hf.co'] : ['github.com', 'githubusercontent.com'];
  for (let i = 0; i < 6; i++) {
    const allowed = origins.some((suffix) => url.hostname === suffix || url.hostname.endsWith('.' + suffix));
    if (!allowed || url.protocol !== 'https:' || url.username || url.password || url.port) {
      throw Object.assign(new Error(), { code: 'UNTRUSTED_REDIRECT' });
    }
    const response = await fetch(url, { redirect: 'manual', credentials: 'omit', signal });
    if (response.status === 200 && response.body) {
      await pipeline(Readable.fromWeb(response.body), createWriteStream(path, { flags: 'wx' }), { signal });
      return;
    }
    await response.body?.cancel();
    const next = response.headers.get('location');
    if (response.status < 300 || response.status >= 400 || !next) {
      const error = new Error();
      error.code = 'HTTP_' + response.status;
      throw error;
    }
    url = new URL(next, url);
  }
  throw Object.assign(new Error(), { code: 'REDIRECT_LIMIT' });
}

async function materialize(t, cache, asset) {
  const path = join(cache, asset.name);
  const log = (message) => t.diagnostic(asset.name + ' ' + message);
  try {
    await lstat(path);
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
    const partial = path + '.' + randomUUID() + '.part';
    const timeout = AbortSignal.timeout(15 * 60_000);
    const signal = t.signal ? AbortSignal.any([timeout, t.signal]) : timeout;
    try {
      log('downloading');
      for (let attempt = 0; ; attempt++) {
        try {
          await download(asset, partial, signal);
          break;
        } catch (cause) {
          const code = reason(cause);
          const transient = /^(HTTP_(429|50[0234])|ECONNRESET|ETIMEDOUT|EAI_AGAIN|UND_ERR_SOCKET)$/.test(
            code,
          );
          if (!transient || signal.aborted || attempt > 0) {
            throw new Error(asset.name + ' download failed (' + code + ')');
          }
          log('retrying interrupted transfer (' + code + ')');
          await rm(partial, { force: true });
          await delay(2000, undefined, { signal });
        }
      }
      await verify(partial, asset);
      await rename(partial, path);
      log('verified');
      return path;
    } finally {
      await rm(partial, { force: true });
    }
  }
  await verify(path, asset);
  log('cache verified');
  return path;
}

async function extract(zip, dir, env) {
  const bin = windows ? 'C:\\Windows\\System32\\tar.exe' : '/usr/bin/unzip';
  const args = windows ? ['-xf', zip, '-C', dir] : ['-q', zip, '-d', dir];
  try {
    await promisify(execFile)(bin, args, { env, cwd: dir, windowsHide: true, timeout: 60_000 });
  } catch (error) {
    throw new Error('llama.cpp extraction failed (' + reason(error) + ')');
  }
  const paths = await readdir(dir, { recursive: true });
  const name = windows ? 'llama-server.exe' : 'llama-server';
  const matches = paths.filter((p) => p.split(/[\\/]/).at(-1) === name);
  if (matches.length !== 1) throw new Error('expected one llama-server executable in b6076 release');
  return join(dir, matches[0]);
}

async function freePort() {
  const socket = createServer();
  await new Promise((ok, fail) => socket.once('error', fail).listen(0, host, ok));
  const port = socket.address().port;
  await new Promise((ok, fail) => socket.close((error) => (error ? fail(error) : ok())));
  return port;
}

export async function startModel(t, root) {
  const platform = process.platform + '-' + process.arch;
  const archive = releases[platform];
  if (!archive) throw new Error('no pinned llama.cpp release for ' + platform);
  const dir = await mkdtemp(join(resolve(root), 'cua-model-'));
  const cache = process.env.AGISTACK_CUA_LLAMA_DIR ? resolve(process.env.AGISTACK_CUA_LLAMA_DIR) : dir;
  let stop;
  t.after(async () => {
    await stop?.();
    await rm(dir, { recursive: true, force: true, maxRetries: 4 });
  });
  await mkdir(cache, { recursive: true });
  const zip = await materialize(t, cache, archive);
  // Only pass the paths needed for DLL lookup, scratch space and system utilities.
  const env = windows
    ? { SystemRoot: 'C:\\Windows', PATH: 'C:\\Windows\\System32', TEMP: dir, TMP: dir, USERPROFILE: dir }
    : { PATH: '/usr/bin:/bin', TMPDIR: dir, HOME: dir };
  const unpacked = join(dir, 'bin');
  await mkdir(unpacked);
  const executable = await extract(zip, unpacked, env);
  const gguf = await materialize(t, cache, model);
  const port = await freePort();
  const origin = 'http://' + host + ':' + port;
  // Leave a vCPU for the helper and the app. Oversubscribing a VM stalls
  // llama.cpp at thread barriers even for the small command grammar.
  const threads = String(Math.min(4, Math.max(1, availableParallelism() - 1)));
  const args = [
    '--model',
    gguf,
    '--alias',
    'cua-local',
    '--host',
    host,
    '--port',
    String(port),
    '--ctx-size',
    '8192',
    '--parallel',
    '1',
    '--threads',
    threads,
    '--threads-batch',
    threads,
    '--n-gpu-layers',
    '0',
    '--jinja',
  ];
  t.diagnostic('Starting local llama.cpp b6076 CPU server with ' + threads + ' threads');
  const child = spawn(executable, args, {
    cwd: dirname(executable),
    env,
    windowsHide: true,
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  let exit;
  let hint = '';
  child.stderr.on('data', (data) => {
    const line = data.toString();
    if (/bind.*failed|address already in use/i.test(line)) hint = 'port unavailable';
    else if (/error loading model|failed to load model/i.test(line)) hint = 'model load failed';
    else if (/unknown argument|invalid argument/i.test(line)) hint = 'invalid server argument';
    else if (/alloc.*failed|out of memory/i.test(line)) hint = 'memory allocation failed';
  });
  const closed = new Promise((done) => {
    child.once('error', (err) => {
      exit = 'spawn ' + reason(err);
    });
    child.once('close', (code, signal) => {
      exit ??= 'exit ' + (code ?? signal);
      done();
    });
  });
  stop = async () => {
    if (child.exitCode === null && child.pid) child.kill('SIGTERM');
    await Promise.race([closed, delay(5000, null, { ref: false })]);
    if (child.exitCode === null && child.signalCode === null && child.pid) child.kill('SIGKILL');
    await closed;
  };
  const deadline = Date.now() + 120_000;
  let state = 'waiting';
  while (!exit && Date.now() < deadline) {
    t.signal?.throwIfAborted();
    try {
      const response = await fetch(origin + '/health', {
        signal: AbortSignal.timeout(2000),
        redirect: 'error',
        credentials: 'omit',
      });
      state = 'HTTP ' + response.status;
      const body = await response.json();
      if (response.ok && body.status === 'ok' && !exit) {
        t.diagnostic('Local model ready');
        return origin + '/v1/chat/completions';
      }
    } catch (error) {
      state = reason(error);
    }
    await delay(300);
  }
  throw new Error(
    'llama-server failed (' + [exit || 'timeout', state, hint].filter(Boolean).join(', ') + ')',
  );
}

async function smoke() {
  let cleanup;
  const t = {
    after(fn) {
      cleanup = fn;
    },
    diagnostic: console.log,
  };
  try {
    const endpoint = await startModel(t, tmpdir());
    const result = await fetch(endpoint, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      credentials: 'omit',
      redirect: 'error',
      signal: AbortSignal.timeout(60_000),
      body: JSON.stringify({
        model: 'cua-local',
        messages: [{ role: 'user', content: 'Reply OK' }],
        temperature: 0,
        max_tokens: 8,
        grammar: 'root ::= "OK"',
      }),
    });
    if (!result.ok) throw new Error('grammar smoke HTTP ' + result.status);
    const text = (await result.json()).choices?.[0]?.message?.content;
    if (text !== 'OK') throw new Error('grammar smoke did not return the expected response');
    console.log('llama.cpp CPU grammar smoke passed');
  } finally {
    await cleanup?.();
  }
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
  await smoke();
}
