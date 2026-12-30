import { useEffect, useRef, useSyncExternalStore } from 'react';

import type { PluginUpdateCandidateDto } from '@/generated/PluginUpdateCandidateDto';
import { broadcastHostSignal, subscribeHostSignals } from './crossTab';
import { clearLocalAuthSession } from './rightbar/panelLeases';
import { hostApiClient } from '@/services/hostApiClient';
import { getHostAuthToken, onHostAuthTokenChange } from '@/services/httpBase';

export const UPDATE_DISCOVERY_STARTUP_MS = 15_000;
export const UPDATE_DISCOVERY_INTERVAL_MS = 3_600_000;

interface DiscoveryStoreState {
  updates: PluginUpdateCandidateDto[];
  lastCheckedAt: number;
}

const EMPTY_UPDATES: PluginUpdateCandidateDto[] = [];
let storeState: DiscoveryStoreState = { updates: EMPTY_UPDATES, lastCheckedAt: 0 };
const storeListeners = new Set<() => void>();

function emitStore(): void {
  for (const listener of storeListeners) {
    try {
      listener();
    } catch {
      // Isolate subscriber errors
    }
  }
}

function clearStore(): void {
  if (storeState.updates.length === 0 && storeState.lastCheckedAt === 0) return;
  storeState = { updates: EMPTY_UPDATES, lastCheckedAt: 0 };
  emitStore();
}

onHostAuthTokenChange(() => {
  clearStore();
});

export function countActionableUpdates(updates: readonly PluginUpdateCandidateDto[]): number {
  let count = 0;
  for (const item of updates) {
    if (!item.requires_client_upgrade && item.latest_version !== item.current_version) {
      count += 1;
    }
  }
  return count;
}

export function getDiscoveredPluginUpdates(): PluginUpdateCandidateDto[] {
  return storeState.updates;
}

export function subscribeDiscoveredPluginUpdates(listener: () => void): () => void {
  storeListeners.add(listener);
  return () => {
    storeListeners.delete(listener);
  };
}

export function publishDiscoveredPluginUpdates(
  updates: PluginUpdateCandidateDto[],
  broadcast = true,
  checkedAt = Date.now(),
): void {
  storeState = { updates, lastCheckedAt: checkedAt };
  emitStore();
  if (broadcast) {
    broadcastHostSignal({ type: 'plugins:updates', checkedAt, updates });
  }
}

export function notifyPluginsMutated(pluginId?: string): void {
  clearStore();
  broadcastHostSignal({
    type: 'plugins:mutated',
    ...(pluginId !== undefined ? { pluginId } : {}),
    at: Date.now(),
  });
}

export function resetDiscoveredPluginUpdatesForTests(): void {
  storeState = { updates: EMPTY_UPDATES, lastCheckedAt: 0 };
  emitStore();
}

function canPollNow(): boolean {
  if (typeof document !== 'undefined' && document.hidden) return false;
  if (typeof navigator !== 'undefined' && navigator.onLine === false) return false;
  return true;
}

export function usePluginUpdateDiscovery({
  enabled,
  generationKey,
}: {
  enabled: boolean;
  generationKey: string;
}): {
  updates: PluginUpdateCandidateDto[];
  actionableCount: number;
} {
  const updates = useSyncExternalStore(
    subscribeDiscoveredPluginUpdates,
    getDiscoveredPluginUpdates,
    getDiscoveredPluginUpdates,
  );
  const prevGenerationRef = useRef(generationKey);
  const inFlightRef = useRef(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const dueSinceRef = useRef<number>(0);

  // Invalidate cached update candidates when active plugin generations change.
  useEffect(() => {
    if (prevGenerationRef.current !== generationKey) {
      prevGenerationRef.current = generationKey;
      clearStore();
    }
  }, [generationKey]);

  // Cross-tab auth:logout always applies (even for non-superadmins),
  // while plugin update signals apply only when update discovery is enabled.
  useEffect(() => {
    return subscribeHostSignals((signal) => {
      if (signal.type === 'auth:logout') {
        clearStore();
        if (getHostAuthToken()) {
          clearLocalAuthSession();
        }
        return;
      }
      if (!enabled) return;
      if (signal.type === 'plugins:updates') {
        if (signal.checkedAt >= storeState.lastCheckedAt) {
          publishDiscoveredPluginUpdates(signal.updates, false, signal.checkedAt);
        }
      } else if (signal.type === 'plugins:mutated') {
        clearStore();
      }
    });
  }, [enabled]);

  useEffect(() => {
    if (!enabled) {
      if (timerRef.current) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      return;
    }

    let cancelled = false;
    const clearTimer = () => {
      if (timerRef.current) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };

    const scheduleNext = (delayMs: number) => {
      clearTimer();
      if (cancelled) return;
      timerRef.current = setTimeout(() => {
        timerRef.current = null;
        void runCheck(false);
      }, Math.max(0, delayMs));
    };

    const runCheck = async (fromWake: boolean) => {
      if (cancelled || inFlightRef.current) return;
      const now = Date.now();
      const sinceLast = storeState.lastCheckedAt > 0 ? now - storeState.lastCheckedAt : Infinity;
      if (sinceLast < UPDATE_DISCOVERY_INTERVAL_MS) {
        scheduleNext(UPDATE_DISCOVERY_INTERVAL_MS - sinceLast);
        return;
      }
      if (!canPollNow()) {
        dueSinceRef.current = now;
        return;
      }
      if (fromWake && dueSinceRef.current === 0 && storeState.lastCheckedAt === 0) {
        return;
      }
      dueSinceRef.current = 0;
      inFlightRef.current = true;
      try {
        const found = await hostApiClient.checkPluginUpdates(false);
        if (!cancelled) {
          publishDiscoveredPluginUpdates(found, true, Date.now());
        }
      } catch {
        // Silent background failure: retry on next interval.
      } finally {
        inFlightRef.current = false;
        if (!cancelled) {
          scheduleNext(UPDATE_DISCOVERY_INTERVAL_MS);
        }
      }
    };

    const onWake = () => {
      if (!canPollNow()) return;
      const now = Date.now();
      const overdue =
        dueSinceRef.current > 0 ||
        (storeState.lastCheckedAt > 0 && now - storeState.lastCheckedAt >= UPDATE_DISCOVERY_INTERVAL_MS);
      if (overdue) {
        void runCheck(true);
      }
    };

    const initialDelay =
      storeState.lastCheckedAt > 0
        ? Math.max(0, UPDATE_DISCOVERY_INTERVAL_MS - (Date.now() - storeState.lastCheckedAt))
        : UPDATE_DISCOVERY_STARTUP_MS;
    scheduleNext(initialDelay);

    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onWake);
    }
    if (typeof window !== 'undefined') {
      window.addEventListener('online', onWake);
    }

    return () => {
      cancelled = true;
      clearTimer();
      if (typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', onWake);
      }
      if (typeof window !== 'undefined') {
        window.removeEventListener('online', onWake);
      }
    };
  }, [enabled, generationKey]);

  return {
    updates,
    actionableCount: countActionableUpdates(updates),
  };
}
