import { applicationMenu } from './appMenu';
import { bindRestartReview } from './restartReview';
import {
  app,
  BrowserWindow,
  dialog,
  ipcMain,
  Menu,
  nativeTheme,
  Notification,
  powerMonitor,
  screen,
  session,
  shell,
} from 'electron';
import crypto from 'node:crypto';
import path from 'node:path';

import {
  DesktopHostProcessManager,
  type HostHandshake,
  installProcessSignalHandlers,
  isProcessAlive,
} from './hostProcess';
import {
  BoundedLogBuffer,
  DEFAULT_LOG_BUFFER_LINES,
  HostRecoveryController,
  SAFE_MODE_HOST_FLAG,
} from './hostRecovery';
import { bindRestoreReports, PageRecovery } from './pageRecovery';
import { bindRecoveryStores } from './recoveryStore';
import { readLoginShellEnvironment, resolveLoginShellConfig } from './loginShellEnv';
import {
  activeWorkspaceRoots,
  assertTrustedIpcSender,
  buildTrustedOrigins,
  isSafeExternalUrl,
  isSupportedOpenInAppTarget,
  isTrustedNavigationUrl,
  type MainWindowLike,
  parseAllowedWorkspaceRoots,
  shouldInjectIpcSecret,
  stripHeaderCaseInsensitive,
  validateOpenInAppPath,
  validatePluginDataFilePath,
  validateRevealPath,
} from './securityGuards';
import { resolvePackagedInitialWorkspace } from './updaterConfig';
import { bindDesktopUpdateIpc } from './updateIpc';
import { DesktopUpdateManager } from './updateManager';
import {
  AuxBridgeSlot,
  type AuxOpenViewTarget,
  shouldKeepResidentOnWindowClose,
  startElectronAuxBridge,
} from './electronAuxBridge';
import {
  buildStartupSplashDataUrl,
  loadPersistedThemeSource,
  loadWindowBounds,
  markResidentNoticeShown,
  MIN_WINDOW_HEIGHT,
  MIN_WINDOW_WIDTH,
  persistThemeSource,
  residentNoticeCopy,
  resolveWindowBackgroundColor,
  saveWindowBounds,
  shouldShowResidentNotice,
} from './windowBounds';

interface DesktopInfo {
  platform: NodeJS.Platform;
  appVersion: string;
  hostUrl: string;
  profile: string;
  safeMode: boolean;
}

let activeBridge: { token: string; close(): Promise<void> } | null = null;
let pendingBridgeClose: Promise<void> | null = null;
let activeBridgeToken = '';
const auxBridgeSlot = new AuxBridgeSlot();
let mainWindow: BrowserWindow | null = null;
const mainWindowRef = { get current(): BrowserWindow | null { return mainWindow; } };
let activeHandshake: HostHandshake | null = null;
let activeIpcSecret = '';
let activeTrustedOrigins = new Set<string>();
let activeSafeMode = false;
let cachedHostEnv: NodeJS.ProcessEnv | null = null;
let appQuitting = false;
let updateManager: DesktopUpdateManager | null = null;
let updateIpc: ReturnType<typeof bindDesktopUpdateIpc> | null = null;

const hostLogBuffer = new BoundedLogBuffer(DEFAULT_LOG_BUFFER_LINES);
const hostManager = new DesktopHostProcessManager({
  logBuffer: hostLogBuffer,
  isAppQuitting: () => appQuitting,
  onUnexpectedExit: (info) => {
    void auxBridgeSlot.close();
    const secretsToRedact = [...info.secretsToRedact];
    if (activeBridgeToken) secretsToRedact.push(activeBridgeToken);
    if (auxBridgeSlot.currentToken) secretsToRedact.push(auxBridgeSlot.currentToken);
    void getRecoveryController().handleFailure({
      phase: 'runtime',
      safeMode: info.safeMode,
      errorMessage: `agistack-host exited unexpectedly (code=${info.exitCode}, signal=${info.signal})`,
      exitCode: info.exitCode,
      signal: info.signal,
      recentLogs: info.recentLogs,
      secretsToRedact,
      appVersion: app.getVersion(),
    });
  },
});
const configuredRoots = process.env.AGISTACK_ALLOWED_WORKSPACE_ROOTS;
const envConfiguredWorkspaceRoots = configuredRoots
  ? new Set(parseAllowedWorkspaceRoots(configuredRoots))
  : null;

function resolveDataDir(): string {
  return process.env.AGISTACK_DATA_DIR || path.join(app.getPath('userData'), 'agistack');
}

function resolveInitialWorkspace(): string {
  return resolvePackagedInitialWorkspace({
    env: process.env, isPackaged: app.isPackaged, cwd: process.cwd(), homeDir: app.getPath('home'),
  });
}

// Each request is authorized by a fresh snapshot. Folder choices and previously
// mounted workspaces do not grant shell access after a switch or plugin unload.
async function readActiveWorkspaceRoots(): Promise<ReadonlySet<string>> {
  const handshake = activeHandshake;
  const secret = activeIpcSecret;
  const child = hostManager.child;
  if (!handshake || !secret || !child || !isProcessAlive(child) || hostManager.stopping) {
    return new Set();
  }
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 1_000);
  timer.unref();
  try {
    const resp = await fetch(
      `http://127.0.0.1:${handshake.port}/api/v1/p/agistack.dev-workspace/workspace`,
      {
        method: 'GET',
        headers: { 'X-AgiStack-IPC-Secret': secret },
        redirect: 'error',
        cache: 'no-store',
        signal: controller.signal,
      },
    );
    if (!resp.ok) return new Set();
    const payload: unknown = await resp.json();
    if (
      handshake !== activeHandshake ||
      child !== hostManager.child ||
      !isProcessAlive(child) ||
      hostManager.stopping
    ) {
      return new Set();
    }
    return activeWorkspaceRoots(payload, envConfiguredWorkspaceRoots);
  } catch {
    return new Set();
  } finally {
    clearTimeout(timer);
  }
}

function getMainWindowLike(): MainWindowLike | null {
  const win = mainWindow;
  if (!win) {
    return null;
  }
  const destroyed = win.isDestroyed();
  return {
    destroyed,
    webContentsId: destroyed ? -1 : win.webContents.id,
    mainFrame: destroyed ? null : win.webContents.mainFrame,
  };
}

function assertTrustedSender(event: Electron.IpcMainInvokeEvent): void {
  assertTrustedIpcSender(event, getMainWindowLike(), activeTrustedOrigins);
}

async function ensureHostEnv(): Promise<NodeJS.ProcessEnv> {
  if (cachedHostEnv) {
    return cachedHostEnv;
  }
  // Hydrate login-shell PATH BEFORE generating secrets so shell rc files never see them.
  const baseEnv: NodeJS.ProcessEnv = { ...process.env };
  delete baseEnv.AGISTACK_IPC_SECRET;
  delete baseEnv.AGISTACK_DESKTOP_SURFACE_TOKEN;
  delete baseEnv.AGISTACK_DESKTOP_SURFACE_PORT;
  const result = await readLoginShellEnvironment(baseEnv, resolveLoginShellConfig(baseEnv));
  cachedHostEnv = result.environment;
  return cachedHostEnv;
}

function closeActiveBridge(): Promise<void> {
  const bridge = activeBridge;
  activeBridge = null;
  if (!bridge) {
    return pendingBridgeClose ?? Promise.resolve();
  }
  const previousClose = pendingBridgeClose;
  const closePromise = Promise.all([
    bridge.close().catch(() => undefined),
    previousClose,
  ])
    .then(() => {})
    .finally(() => {
      if (pendingBridgeClose === closePromise) {
        pendingBridgeClose = null;
      }
    });
  pendingBridgeClose = closePromise;
  return closePromise;
}

function stopHost(): Promise<void> {
  return Promise.all([hostManager.stop(), closeActiveBridge(), auxBridgeSlot.close()]).then(() => {});
}

function attachIpcSecretInjector(
  port: number,
  ipcSecret: string,
  trustedOrigins: ReadonlySet<string>,
): void {
  const urls = [`http://127.0.0.1:${port}/*`, `ws://127.0.0.1:${port}/*`];
  session.defaultSession.webRequest.onBeforeSendHeaders({ urls }, (details, callback) => {
    const cleanedHeaders = stripHeaderCaseInsensitive(
      details.requestHeaders,
      'x-agistack-ipc-secret',
    );
    if (shouldInjectIpcSecret(details, getMainWindowLike(), trustedOrigins)) {
      callback({
        requestHeaders: {
          ...cleanedHeaders,
          'X-AgiStack-IPC-Secret': ipcSecret,
        },
      });
      return;
    }

    callback({ requestHeaders: cleanedHeaders });
  });
}

function windowTitleForSafeMode(safeMode: boolean): string {
  return safeMode ? 'AGI Stack (Safe Mode)' : 'AGI Stack';
}

const pageRecovery = new PageRecovery(Date.now, stage => hostLogBuffer.pushLine(stage));
bindRestoreReports(ipcMain, assertTrustedSender, hostLogBuffer);
function loadPage(win: BrowserWindow, handshake: HostHandshake, initialHash?: string): void {
  if (win.isDestroyed() || activeHandshake !== handshake || hostManager.stopping || appQuitting) return;
  const baseUrl = process.env.AGISTACK_WEB_DEV_URL || handshake.url;
  const url = initialHash ? `${baseUrl.replace(/\/$/, '')}/${initialHash}` : baseUrl;
  hostLogBuffer.pushLine('PAGE_LOADING');
  pageRecovery.watch(() => win.loadURL(url), stage => recoverPage(win, handshake, stage));
}

function recoverPage(win: BrowserWindow, handshake: HostHandshake, stage: string): void {
  if (win.isDestroyed() || activeHandshake !== handshake || hostManager.stopping || appQuitting) return;
  pageRecovery.reset();
  hostLogBuffer.pushLine(stage);
  if (pageRecovery.canReload()) {
    loadPage(win, handshake);
    return;
  }
  void getRecoveryController().handleFailure({phase:'runtime',safeMode:activeSafeMode,
    errorMessage:stage, recentLogs:hostLogBuffer.snapshot(),appVersion:app.getVersion()});
}

function createWindow(handshake?: HostHandshake, initialHash?: string, safeMode = false): void {
  const dataDir = resolveDataDir();
  const initialTheme = loadPersistedThemeSource(dataDir);
  nativeTheme.themeSource = initialTheme;
  const savedBounds = loadWindowBounds(
    dataDir,
    screen.getAllDisplays().map((d) => d.workArea),
  );
  const win = new BrowserWindow({
    ...(savedBounds.x !== undefined && savedBounds.y !== undefined
      ? { x: savedBounds.x, y: savedBounds.y }
      : {}),
    width: savedBounds.width,
    height: savedBounds.height,
    minWidth: MIN_WINDOW_WIDTH,
    minHeight: MIN_WINDOW_HEIGHT,
    title: windowTitleForSafeMode(Boolean(handshake?.safe_mode ?? safeMode)),
    backgroundColor: resolveWindowBackgroundColor(initialTheme, nativeTheme.shouldUseDarkColors),
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
    },
  });
  if (savedBounds.isMaximized) {
    win.maximize();
  }

  let boundsTimer: NodeJS.Timeout | null = null;
  const scheduleBoundsSave = () => {
    if (win.isDestroyed()) return;
    if (boundsTimer) clearTimeout(boundsTimer);
    boundsTimer = setTimeout(() => {
      boundsTimer = null;
      if (win.isDestroyed()) return;
      const normal = win.isMaximized() ? win.getNormalBounds() : win.getBounds();
      saveWindowBounds(dataDir, { ...normal, isMaximized: win.isMaximized() });
    }, 250);
    boundsTimer.unref();
  };
  win.on('resize', scheduleBoundsSave);
  win.on('move', scheduleBoundsSave);
  win.on('maximize', scheduleBoundsSave);
  win.on('unmaximize', scheduleBoundsSave);

  mainWindow = win;
  win.webContents.on('did-start-navigation',(_event,_url,inPlace,mainFrame)=>{
    if (mainFrame && !inPlace) invalidatePage();
  });
  win.webContents.on('render-process-gone', () => {
    invalidatePage();
    if (activeHandshake) recoverPage(win, activeHandshake, 'RENDERER_EXIT');
  });
  if (handshake) {
    loadPage(win, handshake, initialHash);
  } else {
    const isDark =
      initialTheme === 'dark' || (initialTheme === 'system' && nativeTheme.shouldUseDarkColors);
    const isChinese = menu.chinese() || /^zh\b/i.test(app.getLocale());
    void win.loadURL(buildStartupSplashDataUrl(isDark, isChinese)).catch(() => undefined);
  }

  // Read live activeTrustedOrigins so Retry / Safe Mode restarts on new ephemeral ports work cleanly.
  win.webContents.on('will-navigate', (event, navigationUrl) => {
    if (!isTrustedNavigationUrl(navigationUrl, activeTrustedOrigins)) {
      event.preventDefault();
    }
  });

  win.webContents.setWindowOpenHandler(({ url }) => {
    if (isSafeExternalUrl(url)) {
      void shell.openExternal(url);
    }
    return { action: 'deny' };
  });

  win.on('session-end', () => updateManager?.notifyOsShutdown());

  win.on('closed', () => {
    if (boundsTimer) clearTimeout(boundsTimer);
    invalidatePage();
    pageRecovery.reset();
    mainWindow = null;
    if (appQuitting) return;
    if (shouldKeepResidentOnWindowClose(process.platform, auxBridgeSlot.hasActiveCompanion())) {
      if (process.platform !== 'darwin' && shouldShowResidentNotice(dataDir)) {
        markResidentNoticeShown(dataDir);
        if (Notification.isSupported()) {
          const isChinese = menu.chinese() || /^zh\b/i.test(app.getLocale());
          new Notification(residentNoticeCopy(isChinese)).show();
        }
      }
      return;
    }
    void auxBridgeSlot.close();
    app.quit();
  });
}

async function pickWorkspaceFolder(): Promise<string | null> {
  const opts = {
    title: 'Open AGI Stack Workspace',
    properties: ['openDirectory' as const],
  };
  const result = mainWindow
    ? await dialog.showOpenDialog(mainWindow, opts)
    : await dialog.showOpenDialog(opts);
  if (result.canceled || result.filePaths.length === 0) {
    return null;
  }
  return result.filePaths[0] ?? null;
}

async function pickWorkspaceFolders(title = 'Add Folder(s) to AGI Stack Workspace'): Promise<string[]> {
  const opts = {
    title,
    properties: ['openDirectory' as const, 'multiSelections' as const],
  };
  const result = mainWindow
    ? await dialog.showOpenDialog(mainWindow, opts)
    : await dialog.showOpenDialog(opts);
  if (result.canceled || result.filePaths.length === 0) {
    return [];
  }
  return result.filePaths;
}

const menu=applicationMenu(
  template=>Menu.setApplicationMenu(Menu.buildFromTemplate(template)),
  ()=>mainWindow,
  pickWorkspaceFolders,
  () => {
    const win = mainWindow;
    if (!win || win.isDestroyed()) return;
    void restartReview
      .inspect(win, async (opts) => (await dialog.showMessageBox(win, opts)).response, menu.chinese(), 'page-reload')
      .then((accepted) => {
        if (accepted && mainWindow === win && !win.isDestroyed()) win.webContents.reload();
      })
      .catch(() => undefined);
  },
);
const restartReview=bindRestartReview(ipcMain,assertTrustedSender);
function invalidatePage() {
  restartReview.reset();
  menu.reset();
}
ipcMain.handle('desktop:menu-commands',(event,commands:unknown)=>{
  assertTrustedSender(event);
  return menu.update(commands);
});
let restartingHost = false;
ipcMain.handle('desktop:restart-host', async (event) => {
  assertTrustedSender(event);
  const win = mainWindow; const host = activeHandshake;
  if (restartingHost || !win || !host || !hostManager.child || !isProcessAlive(hostManager.child) || hostManager.stopping || appQuitting) return false;
  restartingHost = true;
  try {
    const accepted = await restartReview.inspect(win, async (opts) => (await dialog.showMessageBox(win, opts)).response, menu.chinese(), 'host-restart');
    if (!accepted || mainWindow !== win || activeHandshake !== host || hostManager.stopping || appQuitting) return false;
    await stopHost();
    await startAndConnectHost({ disableExternalPlugins: activeSafeMode });
    return true;
  } finally { restartingHost = false; }
});

function navigateMainWindow(hash: string): void {
  if (!mainWindow || mainWindow.isDestroyed()) return;
  const baseUrl = process.env.AGISTACK_WEB_DEV_URL || activeHandshake?.url;
  if (!baseUrl) return;
  const targetUrl = `${baseUrl.replace(/\/$/, '')}/${hash}`;
  if (isTrustedNavigationUrl(targetUrl, activeTrustedOrigins)) {
    void mainWindow.loadURL(targetUrl).catch(() => undefined);
  }
}

function focusOrCreateMainWindow(view?: AuxOpenViewTarget): void {
  if (!mainWindow || mainWindow.isDestroyed()) {
    if (activeHandshake) createWindow(activeHandshake, view?.hash);
    return;
  }
  if (mainWindow.isMinimized()) mainWindow.restore();
  mainWindow.show();
  mainWindow.focus();
  if (view) navigateMainWindow(view.hash);
}

async function startAndConnectHost(opts: { disableExternalPlugins: boolean }): Promise<void> {
  pageRecovery.reset();
  await stopHost();
  session.defaultSession.webRequest.onBeforeSendHeaders(null);
  hostLogBuffer.clear();
  activeBridgeToken = '';
  auxBridgeSlot.resetToken();

  const baseEnv = await ensureHostEnv();
  const dataDir = resolveDataDir();
  const workspace = resolveInitialWorkspace();
  const ipcSecret = crypto.randomBytes(32).toString('hex');

  const hostEnv: NodeJS.ProcessEnv = { ...baseEnv };
  delete hostEnv.AGISTACK_DESKTOP_BRIDGE_TOKEN;
  delete hostEnv.AGISTACK_DESKTOP_BRIDGE_PORT;
  delete hostEnv.AGISTACK_DESKTOP_SURFACE_TOKEN;
  delete hostEnv.AGISTACK_DESKTOP_SURFACE_PORT;
  const bridge =
    app.isPackaged || opts.disableExternalPlugins
      ? null
      : await import('./desktopBridge')
          .then((m) => m.startDevelopmentBridge(hostEnv))
          .catch(() => {
            hostLogBuffer.pushLine('DESKTOP_BROWSER_BRIDGE_UNAVAILABLE');
            return null;
          });
  if (bridge) {
    hostEnv.AGISTACK_DESKTOP_BRIDGE_TOKEN = bridge.token;
    hostEnv.AGISTACK_DESKTOP_BRIDGE_PORT = String(bridge.port);
    activeBridgeToken = bridge.token;
  }
  activeBridge = bridge;

  let allowHeadlessQuit = false;
  const auxRuntime = opts.disableExternalPlugins
    ? null
    : await startElectronAuxBridge({
        mainWindowRef,
        recreateMainWindow: (view) => {
          if (activeHandshake) createWindow(activeHandshake, view?.hash);
          return mainWindow;
        },
        onOpenView: (view) => navigateMainWindow(view.hash),
        quitApp: () => app.quit(),
        getBaseUrl: () => process.env.AGISTACK_WEB_DEV_URL || activeHandshake?.url || null,
        getTrustedOrigins: () => activeTrustedOrigins,
        isAppQuitting: () => appQuitting,
        canQuitHeadless: () => allowHeadlessQuit,
      }).catch(() => {
        hostLogBuffer.pushLine('DESKTOP_AUX_BRIDGE_UNAVAILABLE');
        return null;
      });
  if (auxRuntime) {
    hostEnv.AGISTACK_DESKTOP_SURFACE_TOKEN = auxRuntime.token;
    hostEnv.AGISTACK_DESKTOP_SURFACE_PORT = String(auxRuntime.port);
  }
  auxBridgeSlot.set(auxRuntime);

  const readyTimeoutMs = app.isPackaged ? 15_000 : 60_000;
  let handshake: HostHandshake;
  try {
    const spawnPromise = hostManager.spawn(ipcSecret, {
      disableExternalPlugins: opts.disableExternalPlugins,
      baseEnv: hostEnv,
      dataDir,
      workspace,
      readyTimeoutMs,
    });
    const spawnedChild = hostManager.child;
    if (spawnedChild && (bridge || auxRuntime)) {
      spawnedChild.once('close', () => {
        if (bridge) void (activeBridge === bridge ? closeActiveBridge() : bridge.close().catch(() => undefined));
        if (auxRuntime) void auxBridgeSlot.closeRuntime(auxRuntime);
      });
    }
    handshake = await spawnPromise;
  } catch (err) {
    if (bridge) await (activeBridge === bridge ? closeActiveBridge() : bridge.close().catch(() => undefined));
    if (auxRuntime) await auxBridgeSlot.closeRuntime(auxRuntime);
    throw err;
  }

  activeHandshake = handshake;
  activeIpcSecret = ipcSecret;
  activeSafeMode = Boolean(handshake.safe_mode ?? opts.disableExternalPlugins);
  activeTrustedOrigins = buildTrustedOrigins(handshake.url, process.env.AGISTACK_WEB_DEV_URL);
  attachIpcSecretInjector(handshake.port, ipcSecret, activeTrustedOrigins);

  if (mainWindow && !mainWindow.isDestroyed()) {
    mainWindow.setTitle(windowTitleForSafeMode(activeSafeMode));
    loadPage(mainWindow, handshake);
  } else {
    menu.reset();
    createWindow(handshake);
  }
  allowHeadlessQuit = true;
}

let recoveryController: HostRecoveryController | null = null;

function getRecoveryController(): HostRecoveryController {
  if (!recoveryController) {
    recoveryController = new HostRecoveryController({
      dataDir: resolveDataDir(),
      showMessageBox: (options) =>
        mainWindow && !mainWindow.isDestroyed()
          ? dialog.showMessageBox(mainWindow, options)
          : dialog.showMessageBox(options),
      revealPath: (targetPath) => {
        shell.showItemInFolder(targetPath);
      },
      stopHost,
      restartHost: startAndConnectHost,
      quitApp: (exitCode) => {
        appQuitting = true;
        app.exit(exitCode);
      },
      getRecentLogs: () => hostLogBuffer.snapshot(),
      locale: () => (menu.chinese() ? 'zh-CN' : app.getLocale()),
      autoRetryRuntimeOnce: true,
    });
  }
  return recoveryController;
}

bindRecoveryStores(ipcMain, assertTrustedSender, () =>
  activeHandshake && activeIpcSecret && !hostManager.stopping
    ? { handshake: activeHandshake, secret: activeIpcSecret }
    : undefined, resolveDataDir);

ipcMain.handle('desktop:startup-recovery', async event => {
  assertTrustedSender(event);
  await getRecoveryController().handleFailure({phase:'startup',safeMode:activeSafeMode,
    errorMessage:'CLIENT_RESTORE_FAILED',recentLogs:hostLogBuffer.snapshot(),appVersion:app.getVersion()});
});

ipcMain.handle('desktop:get-info', (event): DesktopInfo => {
  assertTrustedSender(event);
  return {
    platform: process.platform,
    appVersion: app.getVersion(),
    hostUrl: activeHandshake?.url ?? '',
    profile: activeHandshake?.profile ?? 'desktop',
    safeMode: activeSafeMode,
  };
});

ipcMain.handle('desktop:pick-workspace', async (event): Promise<string | null> => {
  assertTrustedSender(event);
  return pickWorkspaceFolder();
});

ipcMain.handle('desktop:pick-workspace-folders', async (event): Promise<string[]> => {
  assertTrustedSender(event);
  return pickWorkspaceFolders();
});

ipcMain.handle('desktop:set-theme-source', (event, rawSource: unknown): boolean => {
  assertTrustedSender(event);
  if (rawSource !== 'light' && rawSource !== 'dark' && rawSource !== 'system') {
    return false;
  }
  nativeTheme.themeSource = rawSource;
  persistThemeSource(resolveDataDir(), rawSource);
  if (mainWindow && !mainWindow.isDestroyed()) {
    mainWindow.setBackgroundColor(resolveWindowBackgroundColor(rawSource, nativeTheme.shouldUseDarkColors));
  }
  return true;
});

ipcMain.handle('desktop:set-locale', (event, rawLocale: unknown): boolean => {
  assertTrustedSender(event);
  if (typeof rawLocale !== 'string' || rawLocale.trim().length === 0) {
    return false;
  }
  menu.locale(rawLocale.trim());
  return true;
});

ipcMain.handle('desktop:reveal-path', async (event, rawPath: unknown): Promise<boolean> => {
  assertTrustedSender(event);
  const allowedWorkspaceRoots = await readActiveWorkspaceRoots();
  assertTrustedSender(event);
  const safePath = validateRevealPath(rawPath, allowedWorkspaceRoots, [resolveDataDir()]);
  if (!safePath) return false;
  shell.showItemInFolder(safePath);
  return true;
});

ipcMain.handle('desktop:reveal-plugin-file', async (event, rawPluginId: unknown, rawPath: unknown): Promise<boolean> => {
  assertTrustedSender(event);
  const safePath = validatePluginDataFilePath(rawPluginId, rawPath, resolveDataDir());
  if (!safePath) return false;
  shell.showItemInFolder(safePath);
  return true;
});

ipcMain.handle('desktop:open-in-app', async (event, rawPath: unknown, rawAppName: unknown): Promise<boolean> => {
  assertTrustedSender(event);
  if (!isSupportedOpenInAppTarget(rawAppName)) return false;
  const allowedWorkspaceRoots = await readActiveWorkspaceRoots();
  assertTrustedSender(event);
  const safePath = validateOpenInAppPath(rawPath, allowedWorkspaceRoots);
  if (!safePath) return false;
  return (await shell.openPath(safePath)) === '';
});

ipcMain.handle('desktop:open-external', async (event, rawUrl: unknown) => {
  assertTrustedSender(event);
  if (!isSafeExternalUrl(rawUrl)) return false;
  await shell.openExternal(rawUrl);
  return true;
});

function disposeUpdater(): void { updateManager?.dispose(); updateIpc?.dispose(); }

function initUpdater(): void {
  if (updateManager) return;
  const feedOverride = app.isPackaged ? undefined : process.env.AGISTACK_UPDATE_FEED_URL?.trim() || undefined;
  updateManager = new DesktopUpdateManager({
    currentVersion: app.getVersion(), platform: process.platform, arch: process.arch,
    isPackaged: app.isPackaged, execPath: process.execPath, resourcesPath: process.resourcesPath ?? '',
    dataDir: resolveDataDir(), env: process.env, argv: process.argv, logBuffer: hostLogBuffer,
    reviewRestart: async () => {
      const win=mainWindow;
      const host=activeHandshake;
      if (restartingHost || !win || !host || !hostManager.child || !isProcessAlive(hostManager.child) || hostManager.stopping || appQuitting) return false;
      const accepted=await restartReview.inspect(win, async opts=>(await dialog.showMessageBox(win,opts)).response,menu.chinese(),'desktop-update');
      return accepted && !restartingHost && mainWindow===win && activeHandshake===host && !hostManager.stopping && !appQuitting;
    },
    stopHost, restartHost: () => startAndConnectHost({ disableExternalPlugins: activeSafeMode }),
    beginUpdateQuit: () => { appQuitting = true; }, endUpdateQuit: () => { appQuitting = false; },
    openExternal: (url) => shell.openExternal(url), feedBaseUrlOverride: feedOverride,
    allowLoopbackHttp: !app.isPackaged && Boolean(feedOverride),
    trustedKeysPath: app.isPackaged ? undefined : process.env.AGISTACK_UPDATE_TRUSTED_KEYS?.trim() || undefined,
    onStateChange: (state) => updateIpc?.broadcastState(state),
  });
  updateIpc = bindDesktopUpdateIpc({
    ipcMain, assertTrustedSender, manager: updateManager,
    getWebContents: () => (mainWindow && !mainWindow.isDestroyed() ? mainWindow.webContents : null),
  });
  powerMonitor.on('shutdown', () => updateManager?.notifyOsShutdown());
  updateManager.start();
}

const gotSingleInstanceLock = app.requestSingleInstanceLock();
if (!gotSingleInstanceLock) {
  app.quit();
} else {
  app.on('second-instance', () => focusOrCreateMainWindow());

  app.whenReady().then(async () => {
    const initialSafeMode = process.argv.includes(SAFE_MODE_HOST_FLAG);
    initUpdater();

    // Neither plugins nor the main renderer may use OS notifications or mic/screen
    // media APIs in place of host channels. Only sanitized clipboard writes on mainWindow are allowed.
    function permits(contents: Electron.WebContents | null, permission: string,
      details: {isMainFrame:boolean; requestingUrl?:string}) {
      return permission === 'clipboard-sanitized-write' && details.isMainFrame &&
        !!mainWindow && !mainWindow.isDestroyed() && contents === mainWindow.webContents &&
        isTrustedNavigationUrl(details.requestingUrl ?? '',activeTrustedOrigins);
    }
    session.defaultSession.setPermissionCheckHandler((contents,permission,_origin,details) =>
      permits(contents,permission,details));
    session.defaultSession.setPermissionRequestHandler((contents,permission,respond,details) =>
      respond(permits(contents,permission,details)));
    session.defaultSession.setDisplayMediaRequestHandler((_req, callback) => callback({}));

    app.on('activate', () => focusOrCreateMainWindow());
    createWindow(undefined, undefined, initialSafeMode);

    try {
      await startAndConnectHost({ disableExternalPlugins: initialSafeMode });
    } catch {
      const secretsToRedact = [
        ...hostManager.activeSecrets,
        activeIpcSecret,
        activeBridgeToken,
        auxBridgeSlot.currentToken,
      ].filter(Boolean);
      await getRecoveryController().handleFailure({
        phase: 'startup',
        safeMode: initialSafeMode,
        errorMessage: 'HOST_START_FAILED',
        recentLogs: hostLogBuffer.snapshot(),
        secretsToRedact,
        appVersion: app.getVersion(),
      });
    }
  });
}

installProcessSignalHandlers(
  async () => {
    appQuitting = true;
    disposeUpdater();
    await stopHost();
  },
  (code) => app.exit(code),
);

app.on('before-quit', (event) => {
  if (appQuitting || updateManager?.isInstalling) return;
  disposeUpdater();
  if (
    hostManager.isAlive() ||
    hostManager.hasPendingStop ||
    activeBridge !== null ||
    pendingBridgeClose !== null ||
    auxBridgeSlot.hasPendingWork
  ) {
    event.preventDefault();
    appQuitting = true;
    void stopHost().finally(() => app.exit(0));
  }
});

app.on('will-quit', disposeUpdater);

app.on('window-all-closed', () => {
  if (shouldKeepResidentOnWindowClose(process.platform, auxBridgeSlot.hasActiveCompanion())) return;
  app.quit();
});
