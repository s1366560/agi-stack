import {
  attachIsolatedBrowserToBridge,
  createElectronIsolatedBrowserController,
} from './isolatedBrowser';
import {
  startSurfaceBridge,
  type SurfaceBridgeServer,
} from './surfaceBridge';

const SAFE_SEGMENT_RE = /^[A-Za-z0-9._-]+$/;

export interface AuxMainWindowLike {
  isDestroyed(): boolean;
  isMinimized(): boolean;
  restore(): void;
  show(): void;
  focus(): void;
  loadURL?(url: string): Promise<void> | void;
  readonly webContents?: {
    send?(channel: string, ...args: unknown[]): void;
  };
}

export interface MainWindowRef {
  readonly current: AuxMainWindowLike | null;
}

export interface AuxOpenViewTarget {
  readonly target: 'workbench' | 'settings';
  readonly pluginId?: string;
  readonly hash: string;
}

export interface ElectronAuxBridgeRuntime {
  readonly port: number;
  readonly token: string;
  readonly bridge: SurfaceBridgeServer;
  hasActiveCompanion(): boolean;
  close(): Promise<void>;
}

export interface StartElectronAuxBridgeDeps {
  readonly mainWindowRef: MainWindowRef;
  readonly recreateMainWindow: (view?: AuxOpenViewTarget) => AuxMainWindowLike | null | void;
  readonly quitApp: () => void;
  readonly electronMod?: typeof import('electron');
  readonly getBaseUrl?: () => string | null;
  readonly getTrustedOrigins?: () => ReadonlySet<string>;
  readonly isAppQuitting?: () => boolean;
  readonly canQuitHeadless?: () => boolean;
  readonly platform?: NodeJS.Platform;
  readonly onOpenView?: (view: AuxOpenViewTarget) => void;
  readonly startBridgeFn?: typeof startSurfaceBridge;
  readonly orphanQuitGraceMs?: number;
}

const DEFAULT_ORPHAN_QUIT_GRACE_MS = 5_000;

/**
 * Keeps Electron + agistack-host + native companion alive in the background
 * on Windows/Linux when mainWindow closes while the companion is active (or
 * in standby tray), and always stays resident on macOS.
 */
export function shouldKeepResidentOnWindowClose(
  platform: NodeJS.Platform,
  hasActiveCompanion: boolean,
): boolean {
  return platform === 'darwin' || hasActiveCompanion;
}

/**
 * Zero-orphan invariant: on Windows/Linux, if the native companion exits while
 * mainWindow is already closed/destroyed (and app is not already quitting),
 * Electron must quit rather than remaining a windowless, trayless orphan.
 */
export function shouldQuitOnCompanionExit(opts: {
  readonly platform: NodeJS.Platform;
  readonly mainWindowClosed: boolean;
  readonly appQuitting: boolean;
  readonly companionAlive: boolean;
}): boolean {
  return !opts.appQuitting && opts.platform !== 'darwin' && opts.mainWindowClosed && !opts.companionAlive;
}

function parseOpenViewTarget(params: Record<string, unknown>): AuxOpenViewTarget {
  const rawTarget = params.target;
  if (rawTarget !== 'workbench' && rawTarget !== 'settings') {
    throw new Error("Invalid window.open_view target (expected 'workbench' or 'settings')");
  }
  let pluginId: string | undefined;
  if (params.plugin_id !== undefined && params.plugin_id !== null) {
    if (typeof params.plugin_id !== 'string') {
      throw new Error('Invalid plugin_id for window.open_view');
    }
    const trimmed = params.plugin_id.trim();
    if (
      trimmed.length === 0 ||
      trimmed.length > 128 ||
      trimmed === '.' ||
      trimmed === '..' ||
      !SAFE_SEGMENT_RE.test(trimmed)
    ) {
      throw new Error('Invalid plugin_id for window.open_view');
    }
    pluginId = trimmed;
  }
  const hash =
    rawTarget === 'settings'
      ? pluginId
        ? `#/settings/${encodeURIComponent(`section:${pluginId}`)}`
        : '#/settings/general'
      : pluginId
        ? `#/environment/${encodeURIComponent(pluginId)}`
        : '#/environment';
  return { target: rawTarget, pluginId, hash };
}

function focusExistingWindow(win: AuxMainWindowLike): void {
  if (win.isMinimized()) {
    win.restore();
  }
  win.show();
  win.focus();
}

export async function startElectronAuxBridge(
  deps: StartElectronAuxBridgeDeps,
): Promise<ElectronAuxBridgeRuntime> {
  // Lazy-load electron so pure-Node DI tests never execute require('electron').
  // eslint-disable-next-line @typescript-eslint/no-require-imports
  const electronMod = deps.electronMod ?? (require('electron') as typeof import('electron'));
  const platform = deps.platform ?? process.platform;
  const getBaseUrl = deps.getBaseUrl ?? (() => null);
  const getTrustedOrigins = deps.getTrustedOrigins ?? (() => new Set<string>());
  const isAppQuitting = deps.isAppQuitting ?? (() => false);
  const canQuitHeadless = deps.canQuitHeadless ?? (() => true);
  const orphanQuitGraceMs = Math.max(0, deps.orphanQuitGraceMs ?? DEFAULT_ORPHAN_QUIT_GRACE_MS);

  let bridgeRef: SurfaceBridgeServer | null = null;
  let companionAlive = false;
  let companionReplacing = false;
  let orphanQuitTimer: ReturnType<typeof setTimeout> | null = null;
  let closing = false;
  let quitTriggered = false;

  const isMainWindowClosed = (): boolean => {
    const win = deps.mainWindowRef.current;
    return !win || win.isDestroyed();
  };

  const clearOrphanQuitTimer = (): void => {
    if (orphanQuitTimer !== null) {
      clearTimeout(orphanQuitTimer);
      orphanQuitTimer = null;
    }
  };

  const triggerQuitOnce = (): void => {
    clearOrphanQuitTimer();
    if (quitTriggered || isAppQuitting()) return;
    quitTriggered = true;
    deps.quitApp();
  };

  const canQuitOrphanNow = (): boolean =>
    !closing &&
    !companionReplacing &&
    canQuitHeadless() &&
    shouldQuitOnCompanionExit({
      platform,
      mainWindowClosed: isMainWindowClosed(),
      appQuitting: isAppQuitting(),
      companionAlive,
    });

  const maybeQuitHeadlessOrphan = (): void => {
    if (!canQuitOrphanNow()) {
      clearOrphanQuitTimer();
      return;
    }
    if (orphanQuitGraceMs === 0) {
      triggerQuitOnce();
      return;
    }
    if (orphanQuitTimer !== null) return;
    orphanQuitTimer = setTimeout(() => {
      orphanQuitTimer = null;
      if (canQuitOrphanNow()) {
        triggerQuitOnce();
      }
    }, orphanQuitGraceMs);
  };

  const isolatedBrowser = createElectronIsolatedBrowserController(electronMod, {
    getBaseUrl,
    getTrustedOrigins,
    getBridgePort: () => bridgeRef?.port ?? null,
  });

  const navigateExistingWindow = (win: AuxMainWindowLike, view: AuxOpenViewTarget): void => {
    if (deps.onOpenView) {
      deps.onOpenView(view);
      return;
    }
    const baseUrl = getBaseUrl();
    if (baseUrl && typeof win.loadURL === 'function') {
      const targetUrl = `${baseUrl.replace(/\/$/, '')}/${view.hash}`;
      void Promise.resolve(win.loadURL(targetUrl)).catch(() => undefined);
      return;
    }
    if (view.target === 'settings') {
      win.webContents?.send?.('desktop:menu-command', 'open-settings');
    }
  };

  let bridge: SurfaceBridgeServer;
  try {
    const startFn = deps.startBridgeFn ?? startSurfaceBridge;
    bridge = await startFn({
      handlers: {
        'companion.lifecycle': (params) => {
          if (typeof params.companion_alive !== 'boolean') {
            throw new Error('companion.lifecycle requires boolean companion_alive');
          }
          if (
            params.companion_replacing !== undefined &&
            typeof params.companion_replacing !== 'boolean'
          ) {
            throw new Error('companion.lifecycle companion_replacing must be boolean');
          }
          companionAlive = params.companion_alive;
          if (typeof params.companion_replacing === 'boolean') {
            companionReplacing = params.companion_replacing;
          } else if (companionAlive) {
            companionReplacing = false;
          }
          if (companionAlive || companionReplacing) {
            clearOrphanQuitTimer();
          } else {
            maybeQuitHeadlessOrphan();
          }
          return { ok: true, companion_alive: companionAlive };
        },
        'window.focus_main': () => {
          const win = deps.mainWindowRef.current;
          if (win && !win.isDestroyed()) {
            focusExistingWindow(win);
            return { ok: true, recreated: false };
          }
          deps.recreateMainWindow();
          return { ok: true, recreated: true };
        },
        'window.open_view': (params) => {
          const view = parseOpenViewTarget(params);
          const win = deps.mainWindowRef.current;
          if (win && !win.isDestroyed()) {
            focusExistingWindow(win);
            navigateExistingWindow(win, view);
            return { ok: true, recreated: false, target: view.target, hash: view.hash };
          }
          deps.recreateMainWindow(view);
          return { ok: true, recreated: true, target: view.target, hash: view.hash };
        },
        'app.quit': () => {
          triggerQuitOnce();
          return { ok: true };
        },
      },
      onTeardown: () => {
        const wasAlive = companionAlive;
        companionAlive = false;
        companionReplacing = false;
        void isolatedBrowser.destroy();
        if (wasAlive) {
          maybeQuitHeadlessOrphan();
        }
      },
    });

    bridgeRef = bridge;
    attachIsolatedBrowserToBridge(bridge, isolatedBrowser);
  } catch (err) {
    closing = true;
    clearOrphanQuitTimer();
    await Promise.allSettled([
      isolatedBrowser.destroy(),
      ...(bridgeRef ? [bridgeRef.close()] : []),
    ]);
    throw err;
  }

  return {
    port: bridge.port,
    token: bridge.token,
    bridge,
    hasActiveCompanion: () => companionAlive,
    close: async () => {
      if (closing) return;
      closing = true;
      clearOrphanQuitTimer();
      companionAlive = false;
      companionReplacing = false;
      await Promise.allSettled([isolatedBrowser.destroy()]);
      await bridge.close();
    },
  };
}

export class AuxBridgeSlot {
  private active: ElectronAuxBridgeRuntime | null = null;
  private pendingClose: Promise<void> | null = null;
  private token = '';

  get current(): ElectronAuxBridgeRuntime | null {
    return this.active;
  }

  get currentToken(): string {
    return this.token;
  }

  get hasPendingWork(): boolean {
    return this.active !== null || this.pendingClose !== null;
  }

  hasActiveCompanion(): boolean {
    return Boolean(this.active?.hasActiveCompanion());
  }

  resetToken(): void {
    this.token = '';
  }

  set(runtime: ElectronAuxBridgeRuntime | null): void {
    this.active = runtime;
    this.token = runtime?.token ?? '';
  }

  close(): Promise<void> {
    const runtime = this.active;
    this.active = null;
    if (!runtime) return this.pendingClose ?? Promise.resolve();
    const prev = this.pendingClose;
    const task = Promise.all([runtime.close().catch(() => undefined), prev])
      .then(() => {})
      .finally(() => {
        if (this.pendingClose === task) this.pendingClose = null;
      });
    this.pendingClose = task;
    return task;
  }

  closeRuntime(runtime: ElectronAuxBridgeRuntime): Promise<void> {
    return this.active === runtime ? this.close() : runtime.close().catch(() => undefined);
  }
}
