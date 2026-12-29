import fs from 'node:fs';
import path from 'node:path';

export interface DisplayWorkArea {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

export interface WindowBoundsState {
  readonly x?: number;
  readonly y?: number;
  readonly width: number;
  readonly height: number;
  readonly isMaximized?: boolean;
}

export const MIN_WINDOW_WIDTH = 960;
export const MIN_WINDOW_HEIGHT = 620;

export const DEFAULT_WINDOW_BOUNDS: WindowBoundsState = {
  width: 1360,
  height: 860,
  isMaximized: false,
};

function isFiniteInt(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function overlapsWorkArea(bounds: Required<Pick<WindowBoundsState, 'x' | 'y' | 'width' | 'height'>>, area: DisplayWorkArea): boolean {
  const minVisibleW = Math.min(200, Math.floor(bounds.width / 2));
  const minVisibleH = Math.min(120, Math.floor(bounds.height / 2));
  const overlapX = Math.min(bounds.x + bounds.width, area.x + area.width) - Math.max(bounds.x, area.x);
  const overlapY = Math.min(bounds.y + bounds.height, area.y + area.height) - Math.max(bounds.y, area.y);
  return overlapX >= minVisibleW && overlapY >= minVisibleH;
}

export function sanitizeWindowBounds(
  raw: unknown,
  workAreas: readonly DisplayWorkArea[],
): WindowBoundsState {
  if (!raw || typeof raw !== 'object') {
    return { ...DEFAULT_WINDOW_BOUNDS };
  }
  const candidate = raw as Record<string, unknown>;
  const width = isFiniteInt(candidate.width)
    ? Math.max(MIN_WINDOW_WIDTH, Math.round(candidate.width))
    : DEFAULT_WINDOW_BOUNDS.width;
  const height = isFiniteInt(candidate.height)
    ? Math.max(MIN_WINDOW_HEIGHT, Math.round(candidate.height))
    : DEFAULT_WINDOW_BOUNDS.height;
  const isMaximized = Boolean(candidate.isMaximized);

  if (!isFiniteInt(candidate.x) || !isFiniteInt(candidate.y) || workAreas.length === 0) {
    return { width, height, isMaximized };
  }

  const x = Math.round(candidate.x);
  const y = Math.round(candidate.y);
  const visibleArea = workAreas.find((area) => overlapsWorkArea({ x, y, width, height }, area));
  if (!visibleArea) {
    return { width, height, isMaximized };
  }

  const clampedWidth = Math.min(width, Math.max(MIN_WINDOW_WIDTH, visibleArea.width));
  const clampedHeight = Math.min(height, Math.max(MIN_WINDOW_HEIGHT, visibleArea.height));
  return { x, y, width: clampedWidth, height: clampedHeight, isMaximized };
}

function windowBoundsPath(dataDir: string): string {
  return path.join(dataDir, 'window-bounds.json');
}

export function loadWindowBounds(
  dataDir: string,
  workAreas: readonly DisplayWorkArea[],
): WindowBoundsState {
  try {
    const raw = fs.readFileSync(windowBoundsPath(dataDir), 'utf8');
    return sanitizeWindowBounds(JSON.parse(raw), workAreas);
  } catch {
    return { ...DEFAULT_WINDOW_BOUNDS };
  }
}

export function saveWindowBounds(dataDir: string, state: WindowBoundsState): void {
  try {
    const target = windowBoundsPath(dataDir);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(
      target,
      JSON.stringify({
        ...(typeof state.x === 'number' ? { x: Math.round(state.x) } : {}),
        ...(typeof state.y === 'number' ? { y: Math.round(state.y) } : {}),
        width: Math.max(MIN_WINDOW_WIDTH, Math.round(state.width)),
        height: Math.max(MIN_WINDOW_HEIGHT, Math.round(state.height)),
        isMaximized: Boolean(state.isMaximized),
      }),
      'utf8',
    );
  } catch {
    // Ignore disk persistence errors so window moves/resizes never fail.
  }
}

export function buildStartupSplashDataUrl(isDark: boolean, isChinese: boolean): string {
  const bg = isDark ? '#212121' : '#ffffff';
  const fg = isDark ? '#e5e7eb' : '#18181b';
  const muted = isDark ? '#9ca3af' : '#6b7280';
  const track = isDark ? 'rgba(255,255,255,0.12)' : 'rgba(24,24,27,0.12)';
  const accent = isDark ? '#38bdf8' : '#0284c7';
  const heading = isChinese ? '正在启动 AGI Stack' : 'Starting AGI Stack';
  const detail = isChinese ? '正在准备本地运行时与工作区...' : 'Preparing local runtime and workspace...';
  const html = `<!doctype html><html><head><meta charset="utf-8"><style>
html,body{margin:0;height:100%;background:${bg};color:${fg};font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;display:grid;place-items:center;user-select:none}
.card{text-align:center;display:grid;gap:12px;justify-items:center}
.ring{width:28px;height:28px;border-radius:50%;border:2.5px solid ${track};border-top-color:${accent};animation:s .8s linear infinite}
h1{margin:0;font-size:15px;font-weight:600;letter-spacing:.01em}
p{margin:0;font-size:12.5px;color:${muted}}
@keyframes s{to{transform:rotate(360deg)}}
</style></head><body><main class="card"><div class="ring" aria-hidden="true"></div><h1>${heading}</h1><p>${detail}</p></main></body></html>`;
  return `data:text/html;charset=utf-8,${encodeURIComponent(html)}`;
}

function residentNoticeMarkerPath(dataDir: string): string {
  return path.join(dataDir, 'resident-notice-shown.json');
}

export function shouldShowResidentNotice(dataDir: string): boolean {
  try {
    return !fs.existsSync(residentNoticeMarkerPath(dataDir));
  } catch {
    return false;
  }
}

export function markResidentNoticeShown(dataDir: string): void {
  try {
    const target = residentNoticeMarkerPath(dataDir);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, JSON.stringify({ shown: true }), 'utf8');
  } catch {
    // Best-effort marker write.
  }
}

export function residentNoticeCopy(isChinese: boolean): { title: string; body: string } {
  return isChinese
    ? {
        title: 'AGI Stack 仍在后台运行',
        body: '窗口已关闭，但桌面助手仍在系统托盘保持运行。可从托盘重新打开或退出。',
      }
    : {
        title: 'AGI Stack is still running',
        body: 'The desktop companion stays active in the system tray. Reopen or quit from the tray icon.',
      };
}

export type ThemeSource = 'light' | 'dark' | 'system';

export function loadPersistedThemeSource(dataDir: string): ThemeSource {
  try {
    const raw = fs.readFileSync(path.join(dataDir, 'theme-source.json'), 'utf8');
    const parsed = JSON.parse(raw) as { themeSource?: unknown };
    if (
      parsed.themeSource === 'light' ||
      parsed.themeSource === 'dark' ||
      parsed.themeSource === 'system'
    ) {
      return parsed.themeSource;
    }
  } catch {
    // Missing or unreadable preference falls back to OS system theme.
  }
  return 'system';
}

export function persistThemeSource(dataDir: string, source: ThemeSource): void {
  try {
    const target = path.join(dataDir, 'theme-source.json');
    fs.mkdirSync(path.dirname(target), { recursive: true });
    fs.writeFileSync(target, JSON.stringify({ themeSource: source }), 'utf8');
  } catch {
    // Ignore disk persistence errors so theme switching never fails interactively.
  }
}

export function resolveWindowBackgroundColor(source: ThemeSource, systemDark: boolean): string {
  const isDark = source === 'dark' || (source === 'system' && systemDark);
  return isDark ? '#212121' : '#ffffff';
}
