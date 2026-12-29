export interface PlatformNavigatorLike {
  platform?: string;
  userAgent?: string;
}

/**
 * Detects whether the current host platform uses Apple-style modifier symbols
 * (macOS / iPadOS / iOS). Defaults safely to `false` in SSR or headless tests.
 */
export function isMacPlatform(nav?: PlatformNavigatorLike | null): boolean {
  const target =
    nav !== undefined
      ? nav
      : typeof navigator !== 'undefined'
        ? navigator
        : null;
  if (!target) return false;
  const platform = target.platform ?? '';
  const ua = target.userAgent ?? '';
  return /mac|iphone|ipad|ipod/i.test(platform) || /mac os x|macintosh/i.test(ua);
}

const MAC_KEY_MAP: Record<string, string> = {
  mod: '⌘',
  cmd: '⌘',
  meta: '⌘',
  command: '⌘',
  'cmd/ctrl': '⌘',
  'ctrl/cmd': '⌘',
  alt: '⌥',
  option: '⌥',
  opt: '⌥',
  shift: '⇧',
  ctrl: '⌃',
  control: '⌃',
  enter: '↵',
  return: '↵',
  escape: 'Esc',
  esc: 'Esc',
  backspace: '⌫',
  delete: '⌦',
  tab: '⇥',
  up: '↑',
  down: '↓',
  left: '←',
  right: '→',
};

const OTHER_KEY_MAP: Record<string, string> = {
  mod: 'Ctrl',
  cmd: 'Ctrl',
  meta: 'Ctrl',
  command: 'Ctrl',
  'cmd/ctrl': 'Ctrl',
  'ctrl/cmd': 'Ctrl',
  alt: 'Alt',
  option: 'Alt',
  opt: 'Alt',
  shift: 'Shift',
  ctrl: 'Ctrl',
  control: 'Ctrl',
  enter: 'Enter',
  return: 'Enter',
  escape: 'Esc',
  esc: 'Esc',
  backspace: 'Backspace',
  delete: 'Delete',
  tab: 'Tab',
  up: 'Up',
  down: 'Down',
  left: 'Left',
  right: 'Right',
};

/**
 * Formats a canonical shortcut chord (e.g. `"Mod+K"`, `"Mod+Alt+B"`, `"Mod+,"`)
 * using native macOS symbols (`⌘K`, `⌘⌥B`, `⌘,`) or Windows/Linux labels
 * (`Ctrl + K`, `Ctrl + Alt + B`, `Ctrl + ,`).
 */
export function formatShortcut(
  chord: string,
  options?: { isMac?: boolean; navigator?: PlatformNavigatorLike | null },
): string {
  const mac = options?.isMac ?? isMacPlatform(options?.navigator);
  const map = mac ? MAC_KEY_MAP : OTHER_KEY_MAP;
  const parts = chord
    .split('+')
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => {
      const normalized = part.toLowerCase();
      return map[normalized] ?? (part.length === 1 ? part.toUpperCase() : part);
    });
  return mac ? parts.join('') : parts.join(' + ');
}
