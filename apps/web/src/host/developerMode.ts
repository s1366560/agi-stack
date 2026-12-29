import { useSyncExternalStore } from 'react';

const STORAGE_KEY = 'agistack.developer.mode';

function readStored(): boolean {
  try {
    return typeof localStorage !== 'undefined' && localStorage.getItem(STORAGE_KEY) === 'true';
  } catch {
    return false;
  }
}

function writeStored(enabled: boolean): void {
  try {
    if (typeof localStorage === 'undefined') return;
    if (enabled) localStorage.setItem(STORAGE_KEY, 'true');
    else localStorage.removeItem(STORAGE_KEY);
  } catch {
    // Ignore private-mode or storage quota errors.
  }
}

/**
 * Progressive-disclosure runtime controlling technical surfaces
 * (Host Inspector, Plugin Diagnostics tab, Desktop profile footer metadata).
 * Defaults to `false` so standard users see a clean interface.
 */
export class DeveloperModeRuntime {
  private listeners = new Set<() => void>();
  private enabled: boolean;

  constructor() {
    this.enabled = readStored();
  }

  getSnapshot = (): boolean => this.enabled;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  setEnabled(enabled: boolean): void {
    const next = Boolean(enabled);
    if (next === this.enabled) return;
    this.enabled = next;
    writeStored(next);
    for (const listener of this.listeners) {
      listener();
    }
  }

  resetDefaults(): void {
    this.setEnabled(false);
  }
}

export const developerModeRuntime = new DeveloperModeRuntime();

export function useDeveloperMode(): boolean {
  return useSyncExternalStore(
    developerModeRuntime.subscribe,
    developerModeRuntime.getSnapshot,
    developerModeRuntime.getSnapshot,
  );
}
