import { describe, expect, it } from 'vitest';

import { formatShortcut, isMacPlatform } from './shortcuts';

describe('OS-aware keyboard shortcut formatting', () => {
  it('detects Apple platforms from navigator metadata', () => {
    expect(isMacPlatform({ platform: 'MacIntel' })).toBe(true);
    expect(isMacPlatform({ userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)' })).toBe(true);
    expect(isMacPlatform({ platform: 'Win32', userAgent: 'Mozilla/5.0 (Windows NT 10.0)' })).toBe(false);
    expect(isMacPlatform({ platform: 'Linux x86_64' })).toBe(false);
    expect(isMacPlatform(null)).toBe(false);
  });

  it('formats canonical chords natively for macOS vs Windows/Linux', () => {
    expect(formatShortcut('Mod+K', { isMac: true })).toBe('⌘K');
    expect(formatShortcut('Mod+Alt+B', { isMac: true })).toBe('⌘⌥B');
    expect(formatShortcut('Mod+,', { isMac: true })).toBe('⌘,');
    expect(formatShortcut('Mod+Shift+Enter', { isMac: true })).toBe('⌘⇧↵');

    expect(formatShortcut('Mod+K', { isMac: false })).toBe('Ctrl + K');
    expect(formatShortcut('Mod+Alt+B', { isMac: false })).toBe('Ctrl + Alt + B');
    expect(formatShortcut('Mod+,', { isMac: false })).toBe('Ctrl + ,');
    expect(formatShortcut('Mod+Shift+Enter', { isMac: false })).toBe('Ctrl + Shift + Enter');
  });

  it('normalizes legacy Cmd/Ctrl chords cleanly', () => {
    expect(formatShortcut('Cmd/Ctrl + Alt + B', { isMac: true })).toBe('⌘⌥B');
    expect(formatShortcut('Cmd/Ctrl + Alt + B', { isMac: false })).toBe('Ctrl + Alt + B');
  });
});
