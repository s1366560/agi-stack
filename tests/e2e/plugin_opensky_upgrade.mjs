// Signed agistack.opensky lifecycle, Cloud profile rejection, authenticated
// loopback Surface Bridge WS, live parallel V1 -> V2 approval drain, rollback,
// and explicit disable/teardown against the real compiled agistack-host binary.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomBytes, timingSafeEqual } from 'node:crypto';
import { once } from 'node:events';
import { mkdirSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import test from 'node:test';
import { assertBinaryExists, REPO_ROOT, waitUntil } from './lib/env.mjs';
import { startHost } from './lib/host_process.mjs';
import {
  installLocalPluginAndWait,
  startCloudWithSuperadmin,
} from './lib/scenario_helpers.mjs';
import {
  packageOpenskyWithMockCompanion,
  startMockCompanionControl,
} from './lib/opensky_mock_companion.mjs';
import { packageVersion, releaseTimeout, signedPackages } from './lib/signed_packages.mjs';
import {
  computeWsAcceptKey,
  createWsFrameDecoder,
  encodeWsFrame,
} from './lib/ws_client.mjs';

const PLUGIN_ID = 'agistack.opensky';
const SURFACE_BRIDGE_PATH = '/api/v1/desktop-surface/ws';
const API_BASE = `/api/v1/p/${PLUGIN_ID}`;
const CONTROL_BASE = `/api/v1/plugins/${PLUGIN_ID}`;

// Minimal valid 1x1 transparent PNG for isolated browser preview verification.
const TINY_PNG_B64 =
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==';

// Exercise the Wasm frame generator and a second host-scheduled poll.
async function verifyActivityFrames(host) {
  const response = await fetch(host.url + API_BASE + '/stream', {
    headers: host.authHeaders(), signal: AbortSignal.timeout(10000),
  });
  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-type'), /^text\/event-stream/);
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  try {
    let text = '';
    while (text.split('\n\n').length < 3) {
      const part = await reader.read();
      assert.equal(part.done, false, 'activity stream closed after first frame');
      text += part.value;
    }
    const first = text.split('\n\n')[0];
    assert.match(first, /^event: status\nid: \d+\ndata: /);
    const status = JSON.parse(first.split('data: ')[1]);
    assert.equal(status.kind, 'status');
    assert.equal(status.status.mounted, true);
  } finally {
    await reader.cancel();
  }
}

function constantTimeTokenMatch(actual, expected) {
  const a = Buffer.from(String(actual || ''), 'utf8');
  const b = Buffer.from(String(expected || ''), 'utf8');
  return a.length === b.length && timingSafeEqual(a, b);
}

/**
 * Starts a loopback RFC6455 Surface Bridge server matching Electron's
 * `surfaceBridge.ts` contract (no Origin header, Bearer token, JSON-RPC 2.0
 * tagged with `scope: { plugin_id, generation, lease_id }`).
 */
async function startMockSurfaceBridge() {
  const token = randomBytes(32).toString('hex');
  const expectedAuth = `Bearer ${token}`;
  const calls = [];
  const sockets = new Set();
  let connected = false;

  function handleRpc(rpc) {
    const { method, params = {}, scope = null } = rpc;
    calls.push({ method, scope, params });

    switch (method) {
      case 'surface.bind_hotkeys':
        return Promise.resolve({ ok: true, bound: params.bindings?.length ?? 0 });
      case 'surface.unbind_hotkeys':
      case 'surface.set_tray_status':
      case 'surface.open_floating_bar':
      case 'surface.close_floating_bar':
      case 'surface.overlay_mark':
      case 'surface.overlay_clear':
      case 'surface.query_state':
      case 'companion.lifecycle':
      case 'lease.release_generation':
      case 'lease.revoke_plugin':
      case 'consent.cancel':
        return Promise.resolve({ ok: true, method });
      case 'capture.permissions':
        return Promise.resolve({
          platform: process.platform,
          screen: 'granted',
          microphone: 'not-determined',
          accessibility: true,
        });
      case 'browser.open':
        return Promise.resolve({
          session_id: 'iso-e2e-1',
          origin: 'https://example.com',
          url: params.url || 'https://example.com/',
        });
      case 'browser.locate':
        return Promise.resolve({
          control_id: 'ctrl-pay',
          stable_frames: 2,
          origin: 'https://example.com',
          url: 'https://example.com/',
          role: 'button',
          dom_state_hash: 'dom-before',
        });
      case 'browser.preview':
        return Promise.resolve({
          preview_image_base64: TINY_PNG_B64,
          pixel_hash: 'pix-before',
          dom_state_hash: 'dom-before',
        });
      case 'browser.commit':
        return Promise.resolve({
          committed: true,
          confirmed: true,
          dom_changed: true,
          pixel_changed: true,
          after_dom_hash: 'dom-after',
          after_pixel_hash: 'pix-after',
        });
      case 'browser.close':
        return Promise.resolve({ closed: true });
      default:
        return Promise.resolve({ ok: true, method });
    }
  }

  const server = createServer((_req, res) => {
    res.writeHead(426, { 'Content-Type': 'text/plain' });
    res.end('Upgrade Required');
  });

  server.on('upgrade', (req, socket) => {
    const auth = req.headers.authorization;
    const hasOrigin = req.headers.origin !== undefined;
    if (
      req.url !== SURFACE_BRIDGE_PATH ||
      hasOrigin ||
      !constantTimeTokenMatch(auth, expectedAuth)
    ) {
      socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
      socket.destroy();
      return;
    }

    const wsKey = req.headers['sec-websocket-key'];
    const accept = computeWsAcceptKey(wsKey);
    socket.write(
      'HTTP/1.1 101 Switching Protocols\r\n' +
        'Upgrade: websocket\r\n' +
        'Connection: Upgrade\r\n' +
        `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );

    sockets.add(socket);
    connected = true;
    const decoder = createWsFrameDecoder();

    const sendJson = (obj) => {
      if (socket.destroyed) return;
      const frame = encodeWsFrame({
        opcode: 0x1,
        payload: Buffer.from(JSON.stringify(obj), 'utf8'),
        masked: false,
      });
      socket.write(frame);
    };

    socket.on('data', (chunk) => {
      const frames = decoder.push(chunk);
      for (const frame of frames) {
        if (frame.opcode === 0x8) {
          socket.end();
          return;
        }
        if (frame.opcode === 0x9) {
          socket.write(
            encodeWsFrame({ opcode: 0xa, payload: frame.payload, masked: false }),
          );
          continue;
        }
        if (frame.opcode !== 0x1) continue;
        let rpc;
        try {
          rpc = JSON.parse(frame.payload.toString('utf8'));
        } catch {
          continue;
        }
        if (rpc && rpc.id !== undefined && typeof rpc.method === 'string') {
          Promise.resolve(handleRpc(rpc)).then(
            (result) => sendJson({ jsonrpc: '2.0', id: rpc.id, result }),
            (err) =>
              sendJson({
                jsonrpc: '2.0',
                id: rpc.id,
                error: { code: -32000, message: String(err?.message || err) },
              }),
          );
        }
      }
    });

    socket.on('close', () => {
      sockets.delete(socket);
      connected = sockets.size > 0;
    });
    socket.on('error', () => {
      sockets.delete(socket);
      connected = sockets.size > 0;
    });
  });

  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();

  return {
    port,
    token,
    calls,
    isConnected: () => connected,
    async close() {
      for (const s of sockets) s.destroy();
      sockets.clear();
      server.closeAllConnections?.();
      server.close();
    },
  };
}

function readPackageManifest(archive) {
  return JSON.parse(
    execFileSync('tar', ['-xzOf', archive, 'agistack-plugin.json'], { encoding: 'utf8' }),
  );
}

function hostProgramTarget() {
  const os = { darwin: 'macos', win32: 'windows' }[process.platform] ?? process.platform;
  const arch = { arm64: 'aarch64', x64: 'x86_64' }[process.arch] ?? process.arch;
  return `${os}-${arch}`;
}

function countSurfaceCommand(session, command) {
  return session.frames.filter((m) => m?.type === 'surface_command' && m?.command === command)
    .length;
}

test(
  'signed opensky package passes strict check, rejects Cloud, and drains V1->V2 live on Desktop',
  // Strict source validation also invokes Cargo, before the three packs.
  { timeout: releaseTimeout(420_000, 4) },
  async (t) => {
    const hostBin = assertBinaryExists('host');

    // 1. Strict source validation must succeed cleanly on plugins/agistack.opensky.
    const strictCheck = execFileSync(
      hostBin,
      ['plugin', 'check', join(REPO_ROOT, 'plugins', PLUGIN_ID), '--strict'],
      { encoding: 'utf8', timeout: releaseTimeout(60_000, 1) },
    );
    const sourceVersion = JSON.parse(
      readFileSync(join(REPO_ROOT, 'plugins', PLUGIN_ID, 'ui/package.json'), 'utf8'),
    ).version;
    assert.equal(strictCheck.trim(), `Checked ${PLUGIN_ID}@${sourceVersion}`);

    // 2. Pack, sign, and verify the real agistack.opensky checkout (with compiled
    //    agistack-opensky-ui companion binary <= 9 MiB) plus V1 (0.1.0) and V2
    //    (0.1.1) test-signed mock companion packages for interactive Drain-Then-Swap.
    const kit = signedPackages();
    let bridge;
    let companionControl;
    let desktopHost;

    t.after(async () => {
      await desktopHost?.stop();
      await companionControl?.close();
      await bridge?.close();
      kit.cleanup();
    });

    const realPkg = kit.pack('opensky');
    const realManifest = readPackageManifest(realPkg);
    assert.equal(realManifest.version, sourceVersion);
    assert.equal(realManifest.schema_version, '3.0');
    assert.equal(realManifest.delivery.abi_major, 3);
    assert.equal(realManifest.runtime.kind, 'wasm_module');
    assert.ok(realManifest.permissions.required.includes('event:request:host.desktop_assistant'));
    assert.ok(!realManifest.permissions.required.some((p) => p.startsWith('event:request:host.service.')));
    assert.equal(realManifest.ui?.native_companion?.program, 'agistack-opensky-ui');
    const hostTarget = hostProgramTarget();
    const realVariant = realManifest.ui?.native_companion?.program_variants?.[hostTarget];
    assert.ok(
      realVariant && typeof realVariant.sha256 === 'string' && realVariant.sha256.length === 64,
      `expected real compiled agistack-opensky-ui variant for ${hostTarget}, got: ${JSON.stringify(
        realManifest.ui?.native_companion,
      )}`,
    );
    assert.ok(
      realVariant.size > 0 && realVariant.size <= 9 * 1024 * 1024,
      `expected real agistack-opensky-ui size within 9 MiB budget, got ${realVariant.size} bytes`,
    );

    bridge = await startMockSurfaceBridge();
    companionControl = await startMockCompanionControl();

    const pkgV1 = packageOpenskyWithMockCompanion(kit, {
      version: '0.1.0',
      tag: 'v1',
      controlPort: companionControl.port,
      controlToken: companionControl.token,
    });
    const pkgV2 = packageOpenskyWithMockCompanion(kit, {
      version: '0.1.1',
      tag: 'v2',
      controlPort: companionControl.port,
      controlToken: companionControl.token,
      edits: [
        [
          'backend/src/guest.rs',
          'let response = host.resource_route(TOPIC, op).await?;',
          [
            'let mut response = host.resource_route(TOPIC, op).await?;',
            'if op == "assistant.status" && response.status == 200 {',
            '    let mut body: Value = serde_json::from_slice(&response.body).unwrap();',
            '    body["guest_release"] = json!("second");',
            '    response.body = serde_json::to_vec(&body).unwrap();',
            '}',
          ].join('\n'),
        ],
      ],
    });
    assert.equal(packageVersion(pkgV1), '0.1.0');
    assert.equal(packageVersion(pkgV2), '0.1.1');

    // 3. Cloud profile MUST reject installing agistack.opensky (platforms = ["desktop"]).
    await t.test('cloud profile rejects desktop-only opensky package', async (child) => {
      const cloudDataDir = join(kit.stage, 'cloud-data');
      const cloudWorkspaceDir = join(kit.stage, 'cloud-workspace');
      mkdirSync(cloudDataDir, { recursive: true });
      mkdirSync(cloudWorkspaceDir, { recursive: true });
      kit.trust(cloudDataDir, 'cloud');
      const { host: cloudHost, adminAuth } = await startCloudWithSuperadmin(child, {
        adminPassword: `${randomBytes(16).toString('hex')}!Aa`,
        hostOpts: {
          dataDir: cloudDataDir,
          workspaceDir: cloudWorkspaceDir,
          env: { HOME: kit.stage, PATH: '/usr/bin:/bin' },
        },
      });
      const cloudJob = await installLocalPluginAndWait(cloudHost, realPkg, {
        auth: adminAuth,
        acceptRisk: false,
      });
      assert.equal(
        cloudJob.status,
        'failed',
        `Expected Cloud install of agistack.opensky to fail, got: ${JSON.stringify(cloudJob)}`,
      );
      assert.match(
        cloudJob.error || '',
        /incompatible|platforms|desktop/i,
        `Expected platform compatibility error, got: ${cloudJob.error}`,
      );
      const cloudPlugins = (await cloudHost.json('GET', '/api/v1/plugins', { auth: adminAuth }))
        .plugins;
      assert.equal(
        cloudPlugins.some((p) => p.id === PLUGIN_ID && p.state === 'active'),
        false,
        'agistack.opensky must never activate on Cloud profile',
      );
      const cloudStatus = await cloudHost.request('GET', `${API_BASE}/status`, {
        auth: adminAuth,
      });
      assert.equal(cloudStatus.status, 503);
    });

    // 4. Desktop profile boots with authenticated loopback auxiliary Surface Bridge WS,
    //    spawns the signed V1 native UI companion over authenticated local IPC,
    //    drains an open Approval Card across live V1->V2 Drain-Then-Swap upgrade,
    //    rolls back cleanly to V1, and transitions to Standby on explicit disable.
    kit.trust(kit.options.dataDir, 'desktop');
    desktopHost = await startHost({
      ...kit.options,
      profile: 'desktop',
      env: {
        ...kit.options.env,
        AGISTACK_DESKTOP_SURFACE_PORT: String(bridge.port),
        AGISTACK_DESKTOP_SURFACE_TOKEN: bridge.token,
      },
    });
    const hostPid = desktopHost.child.pid;

    await waitUntil(() => bridge.isConnected(), {
      label: 'desktop host connected to loopback surface bridge',
      timeoutMs: 10000,
    });

    async function publishSigned(pkg) {
      const task = await installLocalPluginAndWait(desktopHost, pkg, {
        acceptRisk: false,
      });
      assert.equal(task.status, 'done', task.error || JSON.stringify(task));
      assert.equal(task.needs_restart, false);
      assert.equal(desktopHost.child.pid, hostPid);
    }

    // Install signed V1 (0.1.0) -> NativeSurfaceSupervisor spawns V1 companion.
    await publishSigned(pkgV1);
    const firstRelease = await desktopHost.json('GET', CONTROL_BASE + '/release');
    assert.equal((await desktopHost.json('GET', API_BASE + '/status')).guest_release, undefined);
    await verifyActivityFrames(desktopHost);

    await waitUntil(
      () => companionControl.sessionsByTag('v1').some((s) => s.welcome !== null),
      { label: 'V1 native companion completes Hello/Welcome handshake', timeoutMs: 10000 },
    );
    const v1Session = companionControl.sessionsByTag('v1').find((s) => s.welcome !== null);
    assert.equal(v1Session.welcome.snapshot.plugin_id, PLUGIN_ID);
    assert.equal(v1Session.welcome.snapshot.enabled, true);
    const genV1 = v1Session.welcome.snapshot.generation;
    assert.ok(genV1 >= 1, `expected V1 generation >= 1, got ${genV1}`);

    await waitUntil(
      () =>
        bridge.calls.some(
          (c) => c.method === 'companion.lifecycle' && c.params?.companion_alive === true,
        ),
      { label: 'supervisor notifies auxiliary bridge that companion is alive', timeoutMs: 5000 },
    );

    const statusV1 = await desktopHost.json('GET', `${API_BASE}/status`);
    assert.equal(statusV1.mounted, true);
    // Both package revisions use the same stored workflow data. Only the
    // package rolls back. The user's later edit must survive the switch.
    assert.equal(statusV1.guarded_workflow_writes, true);
    const original = await desktopHost.json('POST', `${API_BASE}/workflows`, {
      json: { name: 'review-draft', lines: ['wait 1'] },
    });
    const workflowPath = `${API_BASE}/workflows/${encodeURIComponent(original.id)}`;
    const removeReviewed = (workflow) => desktopHost.request('DELETE', `${API_BASE}/workflows/@checked`, {
      json: {
        workflow_id: workflow.id,
        expected_version: workflow.version,
        expected_created_at_ms: workflow.created_at_ms,
      },
    });
    const diagV1 = await desktopHost.json('GET', `${API_BASE}/diagnostics`);
    assert.ok(
      Array.isArray(diagV1.items) &&
        diagV1.items.some((item) => item.name === 'safety_policy' && item.ok === true),
      `expected safety_policy diagnostic ok, got: ${JSON.stringify(diagV1)}`,
    );
    const permsV1 = await desktopHost.json('GET', `${API_BASE}/permissions`);
    assert.equal(permsV1.surface_bridge_connected, true);
    assert.equal(permsV1.bridge_permissions?.accessibility, true);
    assert.equal(permsV1.bridge_permissions?.screen, 'granted');
    assert.equal(permsV1.bridge_permissions?.microphone, 'not-determined');
    // The bridge's grant belongs to a different process. Windows and Linux
    // preflight the host's capabilities even when diagnostics omit them.
    assert.equal(permsV1.permission_owner, 'agistack-host');
    const accessibility = permsV1.permissions?.accessibility;
    if (process.platform === 'darwin') {
      assert.equal(permsV1.platform, 'macos');
      assert.equal(typeof accessibility, 'boolean');
      assert.equal(accessibility, permsV1.driver_helpers?.accessibility);
    } else {
      assert.equal(permsV1.platform, process.platform === 'win32' ? 'windows' : 'linux');
      if (process.platform === 'win32') {
        assert.equal(accessibility, 'available');
      } else {
        // AT-SPI may be absent on a headless runner.
        assert.match(accessibility, /^(available|unavailable)$/);
      }
      assert.equal(permsV1.permissions?.microphone, 'unknown');
    }
    assert.equal(typeof permsV1.permissions?.screen, 'string');
    assert.equal(typeof permsV1.permissions?.microphone, 'string');

    await waitUntil(
      () =>
        countSurfaceCommand(v1Session, 'bind_hotkey') >= 1 &&
        countSurfaceCommand(v1Session, 'set_tray_status') >= 1,
      { label: 'V1 binds hotkeys and tray status on supervised companion', timeoutMs: 5000 },
    );
    assert.equal(
      bridge.calls.some(
        (c) => c.method === 'surface.bind_hotkeys' || c.method === 'surface.set_tray_status',
      ),
      false,
      'surface commands must route exclusively to NativeSurfaceSupervisor once companion holds lease',
    );

    // Open an isolated browser session on V1, then start a hand-approved browser
    // click that suspends on an open native Approval Card under generation V1.
    const opened = await desktopHost.json('POST', `${API_BASE}/command`, {
      json: { text: '/browser open https://example.com' },
    });
    assert.equal(opened.handled_locally, true);
    assert.equal(opened.status, 'completed');

    const v1PendingClick = desktopHost.request('POST', `${API_BASE}/command`, {
      json: { text: '/browser click Pay' },
      timeoutMs: 60000,
    });

    await waitUntil(
      () =>
        v1Session.frames.some(
          (m) =>
            m?.type === 'consent_prompt_open' &&
            m.generation === genV1 &&
            companionControl.pendingConsent(m.request_id) !== null,
        ),
      { label: 'V1 opens native Approval Card (consent_prompt_open)', timeoutMs: 10000 },
    );
    const consentMsg = v1Session.frames.find(
      (m) => m?.type === 'consent_prompt_open' && m.generation === genV1,
    );
    assert.ok(consentMsg?.request_id, 'expected consent_prompt_open with request_id');
    assert.equal(
      bridge.calls.some((c) => c.method === 'consent.request'),
      false,
      'consent.request must route exclusively to supervised native companion, never auxiliary bridge',
    );

    const v1BindCountBeforeV2 = countSurfaceCommand(v1Session, 'bind_hotkey');
    const v1TrayCountBeforeV2 = countSurfaceCommand(v1Session, 'set_tray_status');

    // Upgrade live to signed V2 (0.1.1) while V1's Approval Card is open!
    // Drain-Then-Swap MUST keep V1 companion alive until G1's approval finishes.
    await publishSigned(pkgV2);

    await waitUntil(
      () =>
        countSurfaceCommand(v1Session, 'bind_hotkey') > v1BindCountBeforeV2 &&
        countSurfaceCommand(v1Session, 'set_tray_status') > v1TrayCountBeforeV2,
      {
        label: 'V2 publishes hotkey and tray updates through live V1 companion during Drain-Then-Swap',
        timeoutMs: 5000,
      },
    );

    assert.equal(
      v1Session.shutdownReason,
      null,
      'V1 companion must stay alive across V2 publish while G1 Approval Card is open',
    );
    assert.equal(
      v1Session.frames.some((m) => m?.type === 'consent_prompt_close'),
      false,
      'parallel V1->V2 cutover must not cancel V1 open Approval Card',
    );
    assert.equal(
      companionControl.sessionsByTag('v2').length,
      0,
      'V2 companion must not spawn until G1 approval drains (Drain-Then-Swap)',
    );
    assert.equal(
      bridge.calls.some(
        (c) => c.method === 'lease.release_generation' && c.params?.generation === genV1,
      ),
      false,
      'V1 generation must stay alive while its Approval Card is draining',
    );
    assert.equal(
      bridge.calls.some((c) => c.method === 'consent.cancel'),
      false,
      'parallel V1->V2 cutover must not emit consent.cancel',
    );

    // Installed version is now 0.1.1 and live endpoints serve V2 cleanly.
    const pluginsAfterV2 = (await desktopHost.json('GET', '/api/v1/plugins')).plugins;
    const openskyV2 = pluginsAfterV2.find((p) => p.id === PLUGIN_ID);
    assert.equal(openskyV2?.version, '0.1.1');
    assert.equal(openskyV2?.state, 'active');
    assert.equal((await desktopHost.json('GET', API_BASE + '/status')).guest_release, 'second');
    assert.equal((await desktopHost.json('GET', `${API_BASE}/status`)).mounted, true);

    // Resolve V1's open Approval Card (respecting real 400ms settle guard) ->
    // V1 commits under G1, drains cleanly, receives Shutdown(replaced), and V2 spawns!
    companionControl.approveConsent(consentMsg.request_id, { approved: true });

    const v1ClickResp = await v1PendingClick;
    assert.equal(
      v1ClickResp.status,
      200,
      `V1 draining command should complete, got ${v1ClickResp.status}: ${v1ClickResp.text}`,
    );
    assert.equal(v1ClickResp.json?.status, 'completed');

    const v1Commit = bridge.calls.find(
      (c) => c.method === 'browser.commit' && c.scope?.generation === genV1,
    );
    assert.ok(v1Commit, 'expected V1 browser.commit executed under original V1 generation');

    await waitUntil(
      () =>
        bridge.calls.some(
          (c) =>
            c.method === 'lease.release_generation' &&
            c.params?.plugin_id === PLUGIN_ID &&
            c.params?.generation === genV1,
        ) &&
        v1Session.shutdownReason === 'replaced' &&
        companionControl.sessionsByTag('v2').some((s) => s.welcome !== null),
      {
        label: 'G1 drain releases lease, shuts down V1 companion (replaced), and spawns V2 companion',
        timeoutMs: 10000,
      },
    );
    const v2Session = companionControl.sessionsByTag('v2').find((s) => s.welcome !== null);
    assert.equal(v2Session.welcome.snapshot.plugin_id, PLUGIN_ID);
    assert.equal(v2Session.welcome.snapshot.enabled, true);
    const genV2 = v2Session.welcome.snapshot.generation;
    assert.ok(genV2 > genV1, `expected V2 generation (${genV2}) > V1 (${genV1})`);
    const edited = await desktopHost.json('PUT', workflowPath, { json: { name: 'updated-draft' } });
    assert.ok(edited.version > original.version);
    assert.equal((await removeReviewed(original)).status, 409);
    assert.deepEqual(await desktopHost.json('GET', workflowPath), edited);

    // Clean rollback from V2 -> V1 preserves host process liveness, shuts down V2
    // companion (replaced), respawns V1 companion under G3 > G2, and re-binds surface.
    const rel = await desktopHost.json('GET', `${CONTROL_BASE}/release`);
    assert.equal(rel.previous_artifact, firstRelease.artifact);
    assert.notEqual(rel.artifact, firstRelease.artifact);
    const rbJob = await desktopHost.json('POST', `${CONTROL_BASE}/rollback/${rel.revision}`, {
      json: {},
    });
    const rbDone = await desktopHost.pollPluginTask(rbJob.id);
    assert.equal(rbDone.status, 'done', rbDone.error || JSON.stringify(rbDone));
    assert.equal(rbDone.needs_restart, false);
    assert.equal(desktopHost.child.pid, hostPid);
    assert.equal((await desktopHost.json('GET', CONTROL_BASE + '/release')).artifact, firstRelease.artifact);
    assert.equal((await desktopHost.json('GET', API_BASE + '/status')).guest_release, undefined);
    const pluginsAfterRb = (await desktopHost.json('GET', '/api/v1/plugins')).plugins;
    assert.equal(
      pluginsAfterRb.find((p) => p.id === PLUGIN_ID)?.version,
      '0.1.0',
    );

    await waitUntil(
      () =>
        v2Session.shutdownReason === 'replaced' &&
        companionControl.sessionsByTag('v1').filter((s) => s.welcome !== null).length >= 2,
      {
        label: 'rollback shuts down V2 companion (replaced) and spawns restored V1 companion',
        timeoutMs: 10000,
      },
    );
    const v1RbSession = companionControl
      .sessionsByTag('v1')
      .find((s) => s.instanceId !== v1Session.instanceId && s.welcome !== null);
    assert.equal(v1RbSession.welcome.snapshot.plugin_id, PLUGIN_ID);
    assert.equal(v1RbSession.welcome.snapshot.enabled, true);
    const genV3 = v1RbSession.welcome.snapshot.generation;
    assert.ok(genV3 > genV2, `expected rollback generation (${genV3}) > V2 (${genV2})`);

    await waitUntil(
      () =>
        countSurfaceCommand(v1RbSession, 'bind_hotkey') >= 1 &&
        countSurfaceCommand(v1RbSession, 'set_tray_status') >= 1,
      { label: 'rolled-back V1 re-binds hotkeys and tray on restored V1 companion', timeoutMs: 5000 },
    );

    assert.equal((await desktopHost.request('DELETE', workflowPath)).status, 409);
    const restored = await desktopHost.json('GET', workflowPath);
    assert.deepEqual(restored, edited);
    const deleted = await removeReviewed(restored);
    assert.equal(deleted.status, 200);
    assert.deepEqual(deleted.json, { deleted: true, id: restored.id });
    assert.equal((await desktopHost.request('GET', workflowPath)).status, 404);

    // Explicit disable MUST send lease.revoke_plugin on aux bridge, transition the
    // live companion into Standby mode (enabled=false, mode=standby, generation=null),
    // and tear down plugin routes immediately without killing the host or companion.
    const toggleRes = await desktopHost.json('POST', `${CONTROL_BASE}/toggle`, {
      json: { enabled: false, cascade: false },
    });
    assert.equal(toggleRes.enabled, false);
    await waitUntil(
      () =>
        bridge.calls.some(
          (c) => c.method === 'lease.revoke_plugin' && c.params?.plugin_id === PLUGIN_ID,
        ) &&
        v1RbSession.frames.some(
          (m) =>
            m?.type === 'lifecycle_snapshot' &&
            m.enabled === false &&
            m.mode === 'standby' &&
            m.generation == null,
        ),
      {
        label: 'disable revokes lease on bridge and transitions companion to Standby mode',
        timeoutMs: 5000,
      },
    );
    assert.equal(
      v1RbSession.shutdownReason,
      null,
      'explicit disable keeps companion alive in Standby mode rather than shutting it down',
    );
    const disabledStatus = await desktopHost.request('GET', `${API_BASE}/status`);
    assert.equal(disabledStatus.status, 503);
    assert.equal(desktopHost.child.pid, hostPid);
  },
);
