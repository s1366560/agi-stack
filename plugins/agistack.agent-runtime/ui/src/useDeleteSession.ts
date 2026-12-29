import { useCallback, useRef } from 'react';
import type { HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import type { SessionSummaryDto } from '@agistack/plugin-contracts/generated/SessionSummaryDto';
import type { AgentRuntimeClient } from './agentRuntimeClient';
import { translateLocal } from './locale';
import { getSessionStoreResetEpoch, useSessionStore } from './sessionStore';

export function useDeleteSession(
  client: AgentRuntimeClient, host: HostRuntimeBridgeApi, locale: string,
  refresh: () => Promise<SessionSummaryDto[] | undefined>,
  invalidate: (id: string) => void, select: (id: string) => Promise<void>,
  onEmpty: () => void,
) {
  const pending = useRef(new Set<string>());
  return useCallback(async (id: string) => {
    const epoch = getSessionStoreResetEpoch();
    const state = useSessionStore.getState;
    const created = state().sessionSummaries[id]?.created_at_ms;
    const sameTarget = () => epoch === getSessionStoreResetEpoch() &&
      state().sessions.includes(id) && state().sessionSummaries[id]?.created_at_ms === created;
    const key = JSON.stringify([epoch,id]);
    if (!sameTarget() || pending.current.has(key)) return;
    pending.current.add(key);
    try {
      const result = await client.deleteSession(id).catch(() => undefined);
      if (!sameTarget()) return;
      if (result?.session_id !== id || result.deleted !== true) {
        const declined = result?.session_id === id && result.deleted === false;
        host.notify(translateLocal(declined ? 'session.deleteFailed' : 'session.deleteUnconfirmed', locale));
        // A lost receipt may still mean the server removed the session. Read once,
        // never replay DELETE, and leave the composer alone if the list is uncertain.
        const rows = await refresh();
        if (!rows || !sameTarget() || rows.some(row => row.session_id === id)) return;
      }
      invalidate(id);
      const wasActive = state().activeSessionId === id;
      state().removeSessionLocal(id);
      if (!wasActive) return;
      const next = state().activeSessionId;
      if (next) await select(next);
      else onEmpty();
    } finally {
      pending.current.delete(key);
    }
  }, [client, host, locale, refresh, invalidate, select, onEmpty]);
}
