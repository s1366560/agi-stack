// Test-only signed native UI companion harness for agistack.opensky E2E tests.
// Exercises the real OsCompanionSpawner (env_clear + stdin BootstrapConfig),
// real authenticated local IPC socket + u32be JSON framing, real 400ms consent
// settle guard, Drain-Then-Swap V1->V2 cutover, Rollback, and Standby mode
// without adding any production backdoor to agistack-host or agistack-opensky-ui.
import { randomBytes, timingSafeEqual } from 'node:crypto';
import { once } from 'node:events';
import { cpSync, existsSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { REPO_ROOT } from './env.mjs';

function hostProgramTarget() {
  const os = { darwin: 'macos', win32: 'windows' }[process.platform] ?? process.platform;
  const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch] ?? process.arch;
  return `${os}-${arch}`;
}

function tokenMatches(actual, expected) {
  const a = Buffer.from(String(actual || ''), 'utf8');
  const b = Buffer.from(String(expected || ''), 'utf8');
  return a.length === b.length && timingSafeEqual(a, b);
}

/**
 * Loopback HTTP control plane allowing test-signed mock companion executables
 * spawned under `env_clear()` to report every received `HostToUiMessage` frame
 * and wait for test-controlled consent verdicts.
 */
export async function startMockCompanionControl() {
  const token = randomBytes(24).toString('hex');
  const sessions = new Map();
  const events = [];
  const pendingConsents = new Map();

  function getOrCreateSession(instanceId, tag, pid, bootstrap = null) {
    let session = sessions.get(instanceId);
    if (!session) {
      session = {
        instanceId,
        tag,
        pid,
        bootstrap,
        welcome: null,
        frames: [],
        shutdownReason: null,
        exited: false,
      };
      sessions.set(instanceId, session);
    } else if (bootstrap && !session.bootstrap) {
      session.bootstrap = bootstrap;
    }
    return session;
  }

  function readBody(req) {
    return new Promise((resolveBody, rejectBody) => {
      const chunks = [];
      req.on('data', (chunk) => chunks.push(chunk));
      req.on('end', () => {
        try {
          resolveBody(JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}'));
        } catch (err) {
          rejectBody(err);
        }
      });
      req.on('error', rejectBody);
    });
  }

  const server = createServer(async (req, res) => {
    if (!tokenMatches(req.headers['x-mock-token'], token)) {
      res.writeHead(401, { 'Content-Type': 'application/json' });
      res.end('{"error":"unauthorized"}');
      return;
    }

    if (req.method === 'POST' && req.url === '/event') {
      try {
        const body = await readBody(req);
        const session = getOrCreateSession(body.instanceId, body.tag, body.pid, body.bootstrap);
        const record = {
          instanceId: body.instanceId,
          tag: body.tag,
          pid: body.pid,
          kind: body.kind,
          msg: body.msg ?? null,
          at: Date.now(),
        };
        events.push(record);
        if (body.kind === 'welcome') {
          session.welcome = body.msg;
          session.frames.push(body.msg);
        } else if (body.kind === 'frame') {
          session.frames.push(body.msg);
        } else if (body.kind === 'shutdown') {
          session.frames.push(body.msg);
          session.shutdownReason = body.msg?.reason ?? 'unknown';
          session.exited = true;
        } else if (body.kind === 'exit') {
          session.exited = true;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end('{"ok":true}');
      } catch (err) {
        res.writeHead(400, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ error: String(err?.message || err) }));
      }
      return;
    }

    if (req.method === 'POST' && req.url === '/consent-wait') {
      try {
        const body = await readBody(req);
        const requestId = body.request_id;
        const deferred = Promise.withResolvers();
        pendingConsents.set(requestId, {
          instanceId: body.instanceId,
          tag: body.tag,
          msg: body.msg,
          openedAt: Date.now(),
          resolve: (verdict) => deferred.resolve(verdict),
        });
        req.on('close', () => {
          const entry = pendingConsents.get(requestId);
          if (entry) {
            pendingConsents.delete(requestId);
            entry.resolve({ approved: false, reason: 'client_disconnected' });
          }
        });
        const verdict = await deferred.promise;
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(verdict));
      } catch (err) {
        res.writeHead(400, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify({ error: String(err?.message || err) }));
      }
      return;
    }

    res.writeHead(404, { 'Content-Type': 'application/json' });
    res.end('{"error":"not_found"}');
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();

  return {
    port,
    token,
    events,
    sessions,
    sessionsByTag(tag) {
      return [...sessions.values()].filter((s) => s.tag === tag);
    },
    pendingConsent(requestId) {
      return pendingConsents.get(requestId) ?? null;
    },
    approveConsent(requestId, { approved = true, reason = null, minSettleMs = 450 } = {}) {
      const entry = pendingConsents.get(requestId);
      if (!entry) throw new Error(`No pending mock companion consent for request_id=${requestId}`);
      pendingConsents.delete(requestId);
      entry.resolve({ approved, reason, min_settle_ms: minSettleMs });
    },
    async close() {
      for (const [id, entry] of pendingConsents) {
        pendingConsents.delete(id);
        entry.resolve({ approved: false, reason: 'test_cleanup', min_settle_ms: 0 });
      }
      server.closeAllConnections?.();
      server.close();
    },
  };
}

/**
 * Generates an executable Node mock companion (`#!${process.execPath}`) that
 * speaks the real `desktop-surface-protocol` (`BootstrapConfig` stdin JSON +
 * authenticated local IPC socket + `u32be` length-prefixed JSON frames).
 */
export function buildMockCompanionScript({ controlPort, controlToken, tag }) {
  return `#!${process.execPath}
'use strict';
const crypto = require('node:crypto');
const http = require('node:http');
const net = require('node:net');

const CONTROL_PORT = ${JSON.stringify(controlPort)};
const CONTROL_TOKEN = ${JSON.stringify(controlToken)};
const TAG = ${JSON.stringify(tag)};
const INSTANCE_ID = TAG + '-' + process.pid + '-' + crypto.randomBytes(4).toString('hex');

function postJson(path, payload) {
  return new Promise((resolve, reject) => {
    const body = Buffer.from(JSON.stringify(payload), 'utf8');
    const req = http.request({
      host: '127.0.0.1',
      port: CONTROL_PORT,
      path,
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        'content-length': body.length,
        'x-mock-token': CONTROL_TOKEN,
      },
    }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => {
        try { resolve(JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')); }
        catch { resolve({}); }
      });
    });
    req.on('error', reject);
    req.end(body);
  });
}

function sendFrame(socket, obj) {
  if (socket.destroyed) return;
  const payload = Buffer.from(JSON.stringify(obj), 'utf8');
  const header = Buffer.allocUnsafe(4);
  header.writeUInt32BE(payload.length, 0);
  socket.write(Buffer.concat([header, payload]));
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function readBootstrap() {
  process.stdin.setEncoding('utf8');
  let raw = '';
  for await (const chunk of process.stdin) raw += chunk;
  return JSON.parse(raw.trim());
}

(async () => {
  const bootstrap = await readBootstrap();
  const sock = net.createConnection(bootstrap.endpoint);
  await new Promise((resolve, reject) => {
    sock.once('connect', resolve);
    sock.once('error', reject);
  });

  sendFrame(sock, {
    type: 'hello',
    protocol_version: bootstrap.protocol_version,
    nonce: bootstrap.nonce,
    pid: process.pid,
    platform: process.platform,
    capabilities: {
      pill: true,
      overlay: true,
      approval: true,
      tray: true,
      global_hotkeys: true,
      inline_ime: true,
      capture_exclusion: 'native_verified',
    },
  });

  let buf = Buffer.alloc(0);
  let shuttingDown = false;

  async function handleMessage(msg) {
    if (msg.type === 'welcome') {
      await postJson('/event', { instanceId: INSTANCE_ID, tag: TAG, pid: process.pid, kind: 'welcome', bootstrap, msg }).catch(() => {});
      return;
    }
    if (msg.type === 'shutdown') {
      shuttingDown = true;
      await postJson('/event', { instanceId: INSTANCE_ID, tag: TAG, pid: process.pid, kind: 'shutdown', msg }).catch(() => {});
      sock.end();
      process.exit(0);
    }
    await postJson('/event', { instanceId: INSTANCE_ID, tag: TAG, pid: process.pid, kind: 'frame', msg }).catch(() => {});

    if (msg.type === 'hud_clear_for_recording_request') {
      sendFrame(sock, { type: 'hud_clear_for_recording_ack', seq: msg.seq });
      return;
    }
    if (msg.type === 'consent_prompt_open') {
      const openedAt = Date.now();
      postJson('/consent-wait', {
        instanceId: INSTANCE_ID,
        tag: TAG,
        request_id: msg.request_id,
        msg,
      }).then(async (verdict) => {
        if (shuttingDown || sock.destroyed) return;
        const minSettle = Number(verdict.min_settle_ms ?? 450);
        const elapsed = Date.now() - openedAt;
        if (verdict.approved && minSettle > elapsed) {
          await sleep(minSettle - elapsed);
        }
        if (shuttingDown || sock.destroyed) return;
        const finalElapsed = Math.max(minSettle, Date.now() - openedAt);
        const payload = {
          type: 'consent_verdict',
          request_id: msg.request_id,
          approved: Boolean(verdict.approved),
          elapsed_ms: finalElapsed,
          scroll_reached_bottom: true,
          input_provenance: 'physical_click',
        };
        if (verdict.reason) payload.reason = String(verdict.reason);
        sendFrame(sock, payload);
      }).catch(() => {});
    }
  }

  sock.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 4) {
      const len = buf.readUInt32BE(0);
      if (buf.length < 4 + len) break;
      const body = buf.subarray(4, 4 + len).toString('utf8');
      buf = buf.subarray(4 + len);
      try {
        const msg = JSON.parse(body);
        handleMessage(msg).catch(() => {});
      } catch {
        // ignore malformed frames
      }
    }
  });

  sock.on('close', async () => {
    if (!shuttingDown) {
      await postJson('/event', { instanceId: INSTANCE_ID, tag: TAG, pid: process.pid, kind: 'exit' }).catch(() => {});
    }
    process.exit(0);
  });
  sock.on('error', () => process.exit(1));
})().catch(() => process.exit(1));
`;
}

/**
 * Stages a temporary copy of `plugins/agistack.opensky` with a test-signed mock
 * companion executable in `programs/<host-target>/agistack-opensky-ui`, packs
 * it with `agistack-host plugin pack`, signs it, and verifies the archive.
 */
export function packageOpenskyWithMockCompanion(
  kit,
  { version, tag, controlPort, controlToken, edits = [] },
) {
  const source = join(REPO_ROOT, 'plugins', 'agistack.opensky');
  const dir = join(kit.stage, `opensky-mock-${tag}-${version}`);
  const backend = join(dir, 'backend');
  for (const part of ['locale', 'ui/src', 'backend/src']) {
    if (!existsSync(join(source, part))) continue;
    mkdirSync(join(dir, part), { recursive: true });
    cpSync(join(source, part), join(dir, part), { recursive: true });
  }
  if (existsSync(join(source, 'ui/package.json'))) {
    const uiPkg = readFileSync(join(source, 'ui/package.json'), 'utf8').replace(
      /"version"\s*:\s*"[^"]+"/,
      `"version": "${version}"`,
    );
    writeFileSync(join(dir, 'ui/package.json'), uiPkg);
  }
  if (existsSync(join(source, 'ui/tsconfig.json'))) {
    cpSync(join(source, 'ui/tsconfig.json'), join(dir, 'ui/tsconfig.json'));
  }
  if (existsSync(join(source, 'ui/node_modules'))) {
    symlinkSync(join(source, 'ui/node_modules'), join(dir, 'ui/node_modules'), 'dir');
  }

  const read = (file) => readFileSync(join(source, file), 'utf8');
  const cargo = read('backend/Cargo.toml')
    .replace(/^version = ".*"$/m, `version = "${version}"`)
    .replace(
      /path\s*=\s*"(\.\.[^"]+)"/g,
      (_, relPath) => `path = ${JSON.stringify(resolve(source, 'backend', relPath))}`,
    );
  writeFileSync(join(backend, 'Cargo.toml'), `${cargo}\n[workspace]\n`);
  cpSync(join(REPO_ROOT, 'Cargo.lock'), join(backend, 'Cargo.lock'));

  const manifest = read('agistack-plugin.toml').replace(
    /^version = ".*"$/m,
    `version = "${version}"`,
  );
  writeFileSync(join(dir, 'agistack-plugin.toml'), manifest);

  for (const [file, before, after] of edits) {
    const updated = read(file).replace(before, after);
    if (updated === read(file)) {
      throw new Error(`Missing test variant anchor in ${file}`);
    }
    writeFileSync(join(dir, file), updated);
  }

  const target = hostProgramTarget();
  const ext = target.startsWith('windows-') ? '.exe' : '';
  const programDir = join(dir, 'programs', target);
  mkdirSync(programDir, { recursive: true });
  writeFileSync(
    join(programDir, `agistack-opensky-ui${ext}`),
    buildMockCompanionScript({ controlPort, controlToken, tag }),
    { mode: 0o700 },
  );

  return kit.pack('opensky', dir, { cacheKey: `opensky-mock-${tag}-${version}` });
}
