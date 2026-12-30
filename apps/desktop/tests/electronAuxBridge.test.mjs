import test from 'node:test';
import assert from 'node:assert/strict';
import { once } from 'node:events';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { WebSocket } from 'ws';

const require = createRequire(import.meta.url);
const auxBridgeMod = require('../dist/electronAuxBridge.js');
const guards = require('../dist/securityGuards.js');

function createFakeElectron({ createdWindows = [], displays = [], sources = [] } = {}) {
  class FakeBrowserWindow {
    constructor(spec) {
      this.spec = spec;
      createdWindows.push(this);
    }
  }
  return {
    BrowserWindow: FakeBrowserWindow,
    desktopCapturer: {
      getSources: async () => sources,
    },
    screen: {
      getPrimaryDisplay: () =>
        displays[0] ?? {
          id: 1,
          label: 'Primary Display',
          bounds: { x: 0, y: 0, width: 1920, height: 1080 },
          workArea: { x: 0, y: 0, width: 1920, height: 1040 },
          scaleFactor: 1,
          rotation: 0,
        },
      getAllDisplays: () =>
        displays.length > 0
          ? displays
          : [
              {
                id: 1,
                label: 'Primary Display',
                bounds: { x: 0, y: 0, width: 1920, height: 1080 },
                workArea: { x: 0, y: 0, width: 1920, height: 1040 },
                scaleFactor: 1,
                rotation: 0,
              },
            ],
    },
    session: {
      fromPartition: () => ({
        setPermissionCheckHandler() {},
        setPermissionRequestHandler() {},
        setDevicePermissionHandler() {},
        setDisplayMediaRequestHandler() {},
        on() {},
        webRequest: { onBeforeRequest() {}, onHeadersReceived() {} },
        closeAllConnections: async () => {},
        clearCache: async () => {},
        clearStorageData: async () => {},
        clearData: async () => {},
      }),
    },
    systemPreferences: {
      getMediaAccessStatus: () => 'granted',
    },
  };
}

function createFakeMainWindow({ minimized = false } = {}) {
  let destroyed = false;
  let isMin = minimized;
  const events = [];
  const loadedUrls = [];
  const sentMenuCommands = [];
  return {
    events,
    loadedUrls,
    sentMenuCommands,
    markDestroyed() {
      destroyed = true;
    },
    isDestroyed: () => destroyed,
    isMinimized: () => isMin,
    restore() {
      isMin = false;
      events.push('restore');
    },
    show() {
      events.push('show');
    },
    focus() {
      events.push('focus');
    },
    loadURL(url) {
      loadedUrls.push(url);
      events.push(`loadURL:${url}`);
      return Promise.resolve();
    },
    webContents: {
      send(channel, ...args) {
        sentMenuCommands.push([channel, ...args]);
      },
    },
  };
}

async function connectRpcClient(runtime) {
  const ws = new WebSocket(`ws://127.0.0.1:${runtime.port}/api/v1/desktop-surface/ws`, {
    headers: { authorization: `Bearer ${runtime.token}` },
  });
  await once(ws, 'open');
  let nextId = 1;
  const call = async (method, params = {}, scope = undefined) => {
    const id = nextId++;
    const reply = once(ws, 'message');
    const payload = { jsonrpc: '2.0', id, method, params };
    if (scope !== undefined) payload.scope = scope;
    ws.send(JSON.stringify(payload));
    return JSON.parse((await reply)[0].toString());
  };
  return { ws, call };
}

test('closing_main_window_keeps_app_resident_on_win_linux_while_companion_alive', async (t) => {
  for (const platform of ['linux', 'win32']) {
    const mainWin = createFakeMainWindow();
    const mainWindowRef = { current: mainWin };
    let quitCount = 0;

    const runtime = await auxBridgeMod.startElectronAuxBridge({
      mainWindowRef,
      recreateMainWindow: () => mainWin,
      quitApp: () => {
        quitCount += 1;
      },
      electronMod: createFakeElectron(),
      platform,
    });
    t.after(() => runtime.close());

    assert.equal(runtime.hasActiveCompanion(), false);
    assert.equal(
      auxBridgeMod.shouldKeepResidentOnWindowClose(platform, runtime.hasActiveCompanion()),
      false,
      `${platform} must quit on window close when companion is not alive`,
    );

    const { ws, call } = await connectRpcClient(runtime);
    t.after(() => ws.terminate());

    // System lifecycle RPC is accepted with zero plugin lease tag.
    const aliveResp = await call('companion.lifecycle', { companion_alive: true });
    assert.deepEqual(aliveResp.result, { ok: true, companion_alive: true });
    assert.equal(runtime.hasActiveCompanion(), true);
    assert.equal(
      auxBridgeMod.shouldKeepResidentOnWindowClose(platform, runtime.hasActiveCompanion()),
      true,
      `${platform} must remain resident while companion is alive`,
    );

    // Simulating mainWindow close while companion is alive must NOT trigger quitApp.
    mainWin.markDestroyed();
    mainWindowRef.current = null;
    assert.equal(quitCount, 0);
  }

  // macOS stays resident regardless of companion liveness.
  assert.equal(auxBridgeMod.shouldKeepResidentOnWindowClose('darwin', false), true);
  assert.equal(auxBridgeMod.shouldKeepResidentOnWindowClose('darwin', true), true);
});

test('companion_exit_while_main_window_closed_auto_quits_zero_orphan', async (t) => {
  for (const platform of ['linux', 'win32']) {
    const mainWin = createFakeMainWindow();
    const mainWindowRef = { current: mainWin };
    let quitCount = 0;

    const runtime = await auxBridgeMod.startElectronAuxBridge({
      mainWindowRef,
      recreateMainWindow: () => mainWin,
      quitApp: () => {
        quitCount += 1;
      },
      electronMod: createFakeElectron(),
      platform,
      orphanQuitGraceMs: 0,
    });
    t.after(() => runtime.close());

    const { ws, call } = await connectRpcClient(runtime);
    t.after(() => ws.terminate());

    // 1. Companion starts alive while mainWindow is open.
    await call('companion.lifecycle', { companion_alive: true });
    assert.equal(runtime.hasActiveCompanion(), true);

    // 2. If companion exits while mainWindow is STILL open, app must NOT quit.
    await call('companion.lifecycle', { companion_alive: false });
    assert.equal(runtime.hasActiveCompanion(), false);
    assert.equal(quitCount, 0);

    // 3. Companion comes back alive, then user closes mainWindow on Windows/Linux.
    await call('companion.lifecycle', { companion_alive: true });
    mainWin.markDestroyed();
    mainWindowRef.current = null;
    assert.equal(quitCount, 0);

    // 4. Companion exits while mainWindow === null -> auto-quit (zero orphan!).
    const deadResp = await call('companion.lifecycle', { companion_alive: false });
    assert.deepEqual(deadResp.result, { ok: true, companion_alive: false });
    assert.equal(runtime.hasActiveCompanion(), false);
    assert.equal(quitCount, 1, `${platform} must auto-quit when companion exits with mainWindow closed`);
  }

  // 5. Bridge WebSocket teardown while mainWindow is closed and companion was alive also auto-quits.
  {
    const mainWindowRef = { current: null };
    let quitCount = 0;
    const runtime = await auxBridgeMod.startElectronAuxBridge({
      mainWindowRef,
      recreateMainWindow: () => null,
      quitApp: () => {
        quitCount += 1;
      },
      electronMod: createFakeElectron(),
      platform: 'linux',
      orphanQuitGraceMs: 0,
    });
    t.after(() => runtime.close());

    const { ws, call } = await connectRpcClient(runtime);
    await call('companion.lifecycle', { companion_alive: true });
    assert.equal(runtime.hasActiveCompanion(), true);

    const closed = once(ws, 'close');
    ws.close();
    await closed;
    await new Promise((r) => setTimeout(r, 30));

    assert.equal(runtime.hasActiveCompanion(), false);
    assert.equal(quitCount, 1, 'unexpected bridge disconnect while headless must not leave an orphan');
  }

  // 6. macOS does NOT auto-quit when companion exits with mainWindow closed.
  {
    const mainWindowRef = { current: null };
    let quitCount = 0;
    const runtime = await auxBridgeMod.startElectronAuxBridge({
      mainWindowRef,
      recreateMainWindow: () => null,
      quitApp: () => {
        quitCount += 1;
      },
      electronMod: createFakeElectron(),
      platform: 'darwin',
      orphanQuitGraceMs: 0,
    });
    t.after(() => runtime.close());

    const { ws, call } = await connectRpcClient(runtime);
    t.after(() => ws.terminate());
    await call('companion.lifecycle', { companion_alive: true });
    await call('companion.lifecycle', { companion_alive: false });
    assert.equal(quitCount, 0);
  }
});

test('companion_replacement_grace_timer_prevents_spurious_headless_quit', async (t) => {
  const mainWindowRef = { current: null };
  let quitCount = 0;
  const runtime = await auxBridgeMod.startElectronAuxBridge({
    mainWindowRef,
    recreateMainWindow: () => null,
    quitApp: () => {
      quitCount += 1;
    },
    electronMod: createFakeElectron(),
    platform: 'linux',
    orphanQuitGraceMs: 120,
  });
  t.after(() => runtime.close());

  const { ws, call } = await connectRpcClient(runtime);
  t.after(() => ws.terminate());

  await call('companion.lifecycle', { companion_alive: true });
  // Replacement hint keeps Electron alive even if a transient false arrives.
  await call('companion.lifecycle', { companion_alive: true, companion_replacing: true });
  await call('companion.lifecycle', { companion_alive: false, companion_replacing: true });
  await new Promise((r) => setTimeout(r, 160));
  assert.equal(quitCount, 0, 'must not quit while companion_replacing is true');

  // Re-establish alive, then send transient false cancelled before grace expires.
  await call('companion.lifecycle', { companion_alive: true, companion_replacing: false });
  await call('companion.lifecycle', { companion_alive: false, companion_replacing: false });
  assert.equal(quitCount, 0, 'must wait for grace period before quitting');
  await new Promise((r) => setTimeout(r, 40));
  await call('companion.lifecycle', { companion_alive: true });
  await new Promise((r) => setTimeout(r, 140));
  assert.equal(quitCount, 0, 'returning companion_alive:true cancels grace timer');

  // Persistent companion_alive:false past grace triggers zero-orphan quit.
  await call('companion.lifecycle', { companion_alive: false });
  await new Promise((r) => setTimeout(r, 180));
  assert.equal(quitCount, 1, 'persistent exit past grace must still quit headless Electron');
});

test('startup_race_companion_false_or_disconnect_before_main_window_creation_does_not_abort_startup', async (t) => {
  for (const platform of ['linux', 'win32']) {
    const mainWindowRef = { current: null };
    let startupComplete = false;
    let quitCount = 0;

    const runtime = await auxBridgeMod.startElectronAuxBridge({
      mainWindowRef,
      recreateMainWindow: () => null,
      quitApp: () => {
        quitCount += 1;
      },
      canQuitHeadless: () => startupComplete,
      electronMod: createFakeElectron(),
      platform,
      orphanQuitGraceMs: 0,
    });
    t.after(() => runtime.close());

    // 1. Companion emits companion_alive: false during host bootstrap BEFORE mainWindow opens.
    const client1 = await connectRpcClient(runtime);
    const earlyFalse = await client1.call('companion.lifecycle', { companion_alive: false });
    assert.deepEqual(earlyFalse.result, { ok: true, companion_alive: false });
    assert.equal(
      quitCount,
      0,
      `${platform} must NOT abort startup when companion_alive:false arrives before mainWindow opens`,
    );

    // 2. Companion comes alive then WS disconnects BEFORE mainWindow opens (or during recovery retry).
    await client1.call('companion.lifecycle', { companion_alive: true });
    const closed = once(client1.ws, 'close');
    client1.ws.close();
    await closed;
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(
      quitCount,
      0,
      `${platform} must NOT abort startup on early bridge disconnect before mainWindow opens`,
    );

    // 3. Startup completes: mainWindow opens, then user closes mainWindow while companion is alive.
    const client2 = await connectRpcClient(runtime);
    t.after(() => client2.ws.terminate());
    await client2.call('companion.lifecycle', { companion_alive: true });
    const mainWin = createFakeMainWindow();
    mainWindowRef.current = mainWin;
    startupComplete = true;

    mainWin.markDestroyed();
    mainWindowRef.current = null;
    assert.equal(quitCount, 0);

    // 4. Companion exits after startup completed and mainWindow closed -> auto-quits cleanly (zero orphan).
    const laterFalse = await client2.call('companion.lifecycle', { companion_alive: false });
    assert.deepEqual(laterFalse.result, { ok: true, companion_alive: false });
    assert.equal(
      quitCount,
      1,
      `${platform} must auto-quit when companion exits after mainWindow opened and closed`,
    );
  }
});

test('open_main_and_quit_app_rpc_from_companion_recreate_or_quit_cleanly', async (t) => {
  const existingWin = createFakeMainWindow({ minimized: true });
  const mainWindowRef = { current: existingWin };
  const recreatedViews = [];
  const openedViews = [];
  let quitCount = 0;

  const runtime = await auxBridgeMod.startElectronAuxBridge({
    mainWindowRef,
    recreateMainWindow: (view) => {
      recreatedViews.push(view ?? null);
      const next = createFakeMainWindow();
      mainWindowRef.current = next;
      return next;
    },
    onOpenView: (view) => {
      openedViews.push(view);
    },
    quitApp: () => {
      quitCount += 1;
    },
    getBaseUrl: () => 'http://127.0.0.1:41234',
    electronMod: createFakeElectron(),
    platform: 'linux',
  });
  t.after(() => runtime.close());

  const { ws, call } = await connectRpcClient(runtime);
  t.after(() => ws.terminate());

  // 1. window.focus_main restores/shows/focuses existing minimized mainWindow without recreating.
  const focusExisting = await call('window.focus_main', {});
  assert.deepEqual(focusExisting.result, { ok: true, recreated: false });
  assert.deepEqual(existingWin.events, ['restore', 'show', 'focus']);
  assert.equal(recreatedViews.length, 0);

  // 2. window.open_view navigates existing mainWindow to workbench and settings.
  const openWorkbench = await call('window.open_view', {
    target: 'workbench',
    plugin_id: 'agistack.opensky',
  });
  assert.equal(openWorkbench.result.ok, true);
  assert.equal(openWorkbench.result.recreated, false);
  assert.equal(openWorkbench.result.hash, '#/environment/agistack.opensky');
  assert.equal(openedViews.at(-1)?.hash, '#/environment/agistack.opensky');

  const openSettings = await call('window.open_view', {
    target: 'settings',
    plugin_id: 'agistack.opensky',
  });
  assert.equal(openSettings.result.ok, true);
  assert.equal(openSettings.result.hash, '#/settings/section%3Aagistack.opensky');
  assert.equal(openedViews.at(-1)?.hash, '#/settings/section%3Aagistack.opensky');

  const openGeneralSettings = await call('window.open_view', {
    target: 'settings',
  });
  assert.equal(openGeneralSettings.result.ok, true);
  assert.equal(openGeneralSettings.result.hash, '#/settings/general');
  assert.equal(openedViews.at(-1)?.hash, '#/settings/general');

  // 3. Invalid targets or traversal plugin IDs fail closed.
  const badTarget = await call('window.open_view', { target: 'devtools' });
  assert.ok(badTarget.error);
  const badPlugin = await call('window.open_view', { target: 'workbench', plugin_id: '../etc' });
  assert.ok(badPlugin.error);
  const badLifecycle = await call('companion.lifecycle', { companion_alive: 'yes' });
  assert.ok(badLifecycle.error);

  // 4. Closing mainWindow then calling window.focus_main and window.open_view recreates it.
  existingWin.markDestroyed();
  mainWindowRef.current = null;
  const focusRecreated = await call('window.focus_main', {});
  assert.deepEqual(focusRecreated.result, { ok: true, recreated: true });
  assert.equal(recreatedViews.length, 1);
  assert.equal(recreatedViews[0], null);

  mainWindowRef.current.markDestroyed();
  mainWindowRef.current = null;
  const openRecreated = await call('window.open_view', {
    target: 'workbench',
    plugin_id: 'agistack.opensky',
  });
  assert.equal(openRecreated.result.recreated, true);
  assert.equal(recreatedViews.length, 2);
  assert.equal(recreatedViews[1]?.target, 'workbench');
  assert.equal(recreatedViews[1]?.hash, '#/environment/agistack.opensky');

  // 5. app.quit cleanly triggers quitApp with zero plugin lease tag.
  const quitResp = await call('app.quit', { plugin_id: 'agistack.opensky' });
  assert.deepEqual(quitResp.result, { ok: true });
  assert.equal(quitCount, 1);
});

test('electron_aux_bridge_registers_zero_capture_handlers_after_phase4', async (t) => {
  const createdWindows = [];
  const mainWindowRef = { current: createFakeMainWindow() };
  const runtime = await auxBridgeMod.startElectronAuxBridge({
    mainWindowRef,
    recreateMainWindow: () => null,
    quitApp: () => {},
    electronMod: createFakeElectron({ createdWindows }),
    platform: 'linux',
  });
  t.after(() => runtime.close());

  // Zero Electron windows created at startup.
  assert.equal(createdWindows.length, 0);

  // Only lifecycle coordination and isolated browser methods remain on the thin bridge.
  const expectedMethods = [
    'companion.lifecycle',
    'window.focus_main',
    'window.open_view',
    'app.quit',
    'browser.open',
    'browser.locate',
    'browser.preview',
    'browser.commit',
    'browser.close',
    'browser.release',
  ];
  for (const method of expectedMethods) {
    assert.equal(runtime.bridge.hasMethod(method), true, `expected aux method '${method}'`);
  }

  // Zero capture.*, surface.*, or consent.* handlers may be registered after Phase 4.
  const removedMethods = [
    'capture.displays',
    'capture.windows',
    'capture.frame',
    'capture.permissions',
    'capture.record_start',
    'capture.record_stop',
    'capture.audio_start',
    'capture.audio_stop',
    'capture.audio_play_start',
    'capture.audio_play_chunk',
    'capture.audio_play_stop',
    'surface.open_floating_bar',
    'surface.close_floating_bar',
    'surface.resize_floating_bar',
    'surface.park_floating_bar',
    'surface.overlay_mark',
    'surface.overlay_clear',
    'surface.bind_hotkeys',
    'surface.unbind_hotkeys',
    'surface.set_tray_status',
    'surface.set_login_item',
    'surface.query_state',
    'consent.request',
    'consent.cancel',
    'consent.approve',
  ];
  for (const method of removedMethods) {
    assert.equal(runtime.bridge.hasMethod(method), false, `removed method '${method}' must not exist`);
  }

  const { ws, call } = await connectRpcClient(runtime);
  t.after(() => ws.terminate());

  // Calling any capture.* or surface.* method over WS returns JSON-RPC -32601.
  const scope = { plugin_id: 'agistack.opensky', generation: 1, lease_id: 'lease-1' };
  for (const method of [
    'capture.displays',
    'capture.windows',
    'capture.frame',
    'capture.permissions',
    'capture.record_start',
    'surface.open_floating_bar',
  ]) {
    const resp = await call(method, {}, scope);
    assert.equal(resp.error?.code, -32601, `expected -32601 for removed method '${method}'`);
  }
  assert.equal(createdWindows.length, 0);

  // Origin-bearing upgrades are still rejected even for system methods.
  const badWs = new WebSocket(`ws://127.0.0.1:${runtime.port}/api/v1/desktop-surface/ws`, {
    origin: 'http://127.0.0.1:41234',
    headers: { authorization: `Bearer ${runtime.token}` },
  });
  await once(badWs, 'error');
});

test('validatePluginDataFilePath restricts reveal strictly to regular files inside <data_dir>/plugins/<plugin_id>', (t) => {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agistack-plugin-reveal-'));
  const outsideDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agistack-outside-'));
  t.after(() => {
    fs.rmSync(dataDir, { recursive: true, force: true });
    fs.rmSync(outsideDir, { recursive: true, force: true });
  });

  const recDir = path.join(dataDir, 'plugins', 'agistack.opensky', 'recordings');
  const otherPluginDir = path.join(dataDir, 'plugins', 'other.plugin', 'recordings');
  fs.mkdirSync(recDir, { recursive: true });
  fs.mkdirSync(otherPluginDir, { recursive: true });

  const ownMp4 = path.join(recDir, '1700000000000-rec-1.mp4');
  const otherFile = path.join(otherPluginDir, 'secret.mp4');
  const vaultFile = path.join(dataDir, 'vault.db');
  const outsideFile = path.join(outsideDir, 'escape.mp4');
  fs.writeFileSync(ownMp4, 'mp4-bytes');
  fs.writeFileSync(otherFile, 'other-bytes');
  fs.writeFileSync(vaultFile, 'vault-bytes');
  fs.writeFileSync(outsideFile, 'outside-bytes');

  const escapeSymlink = path.join(recDir, 'escape-link.mp4');
  fs.symlinkSync(outsideFile, escapeSymlink);

  assert.equal(
    guards.validatePluginDataFilePath('agistack.opensky', ownMp4, dataDir),
    fs.realpathSync(ownMp4),
  );
  // Rejects other plugin dir, dataDir root files, directories, symlinks escaping root, and bad plugin IDs.
  assert.equal(guards.validatePluginDataFilePath('agistack.opensky', otherFile, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('agistack.opensky', vaultFile, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('agistack.opensky', recDir, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('agistack.opensky', escapeSymlink, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('agistack.opensky', `${recDir}/../../vault.db`, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('../outside', ownMp4, dataDir), null);
  assert.equal(guards.validatePluginDataFilePath('', ownMp4, dataDir), null);
});
