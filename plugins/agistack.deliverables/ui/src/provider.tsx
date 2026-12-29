import { usePageIssue, type PageIssue } from './feedback';
import { createContext, useCallback, useContext, useMemo, useRef, useState, type ReactNode } from 'react';
import { usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import type { DeliverablePage } from '@agistack/deliverables-contracts/generated/DeliverablePage';

const Context = createContext({
  active: false,
  failed:false,
  report: (_issue:PageIssue|undefined) => {},
  id: null as string | null,
  items: [] as DeliverableDto[],
  refreshDeliverables: async (_id: string) => {},
});
export const useDeliverables = () => useContext(Context);

export function DeliverablesProvider({ sdk, children }: { sdk: PluginUiSdk; children: ReactNode }) {
  const report = usePageIssue(sdk);
  const { capabilityGeneration, sessionId } = usePluginScope(sdk);
  const [state, setState] = useState<{
    owner: PluginUiSdk;
    access?: number;
    id: string;
    items: DeliverableDto[];
    failed: boolean;
  }>();
  const generation = useRef(0);
  const refreshDeliverables = useCallback(async (id: string) => {
    const seq = ++generation.current;
    const path = '/sessions/' + encodeURIComponent(id) + '/deliverables';
    const items: DeliverableDto[] = [];
    const access = sdk.scope.getSnapshot().capabilityGeneration;
    const current = () => {
      const snapshot = sdk.scope.getSnapshot();
      return seq === generation.current && snapshot.sessionId === id && snapshot.capabilityGeneration === access;
    };
    try {
      let cursor = 0;
      do {
        const page = await sdk.routes.fetch<DeliverablePage | DeliverableDto[]>(
          path + '?limit=32' + (cursor ? '&cursor=' + cursor : ''),
        );
        if (!current()) return;
        if (Array.isArray(page)) {
          items.push(...page);
          break;
        }
        items.push(...page.items);
        if (page.next_cursor === null) break;
        if (page.next_cursor <= cursor) throw new Error('Invalid deliverables cursor');
        cursor = page.next_cursor;
      } while (current());
      // Reverse after joining pages so the newest submission is always
      // first, even when several cards share a timestamp.
      if (current()) setState({ owner:sdk, access, id, items: items.reverse(), failed:false });
    } catch {
      // Never leave another session's history visible after access changes.
      if (current()) setState({ owner:sdk, access, id, items: [], failed:true });
    }
  }, [sdk]);
  // A new grant can retain the same session ID. Never expose the previous grant's
  // report text while the next authorized read is pending.
  const visible = state?.owner === sdk && state.access === capabilityGeneration && state.id === sessionId;
  return <Context.Provider value={{
    id: visible ? state.id : null, items: visible ? state.items : [], failed: visible && state.failed,
    active: true, report, refreshDeliverables,
  }}>{children}</Context.Provider>;
}

export function useDeliverablesHydration() {
  const { active, refreshDeliverables } = useDeliverables();
  return useMemo(() => new Map(active ? [['present_deliverable', refreshDeliverables]] : []),
    [active, refreshDeliverables]);
}
