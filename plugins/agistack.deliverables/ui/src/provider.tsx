import { usePageIssue, type PageIssue } from './feedback';
import { createContext, useCallback, useContext, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import type { DeliverablePage } from '@agistack/deliverables-contracts/generated/DeliverablePage';

type Deliveries = {
  id: string | null;
  items: DeliverableDto[];
  phase: 'idle' | 'loading' | 'latest' | 'history' | 'complete' | 'failed' | 'historyFailed';
};
const empty: Deliveries = {id:null, items:[], phase:'idle'};
const Context = createContext({
  ...empty,
  active: false,
  report: (_issue:PageIssue|undefined) => {},
  refreshDeliverables: async (_id: string) => {},
  loadHistory: async (_id:string) => {},
});
export const useDeliverables = () => useContext(Context);

export function DeliverablesProvider({ sdk, children }: { sdk: PluginUiSdk; children: ReactNode }) {
  const report = usePageIssue(sdk);
  const {sessionId, capabilityGeneration} = usePluginScope(sdk);
  const [stored, setState] = useState<Deliveries & {owner?: PluginUiSdk; access?: number}>(empty);
  const state = stored.owner === sdk && stored.access === capabilityGeneration && stored.id === sessionId
    ? stored : empty;
  const generation = useRef(0);
  useLayoutEffect(() => {
    setState(empty);
    return () => { ++generation.current; };
  }, [sdk,sessionId,capabilityGeneration]);

  const read = useCallback(async (id: string, history: boolean) => {
    const allowed = () => {
      const scope = sdk.scope.getSnapshot();
      return scope.sessionId === id && scope.capabilityGeneration === capabilityGeneration;
    };
    if (!allowed()) return;
    const seq = ++generation.current;
    const current = () => seq === generation.current && allowed();
    const path = '/sessions/' + encodeURIComponent(id) + '/deliverables';
    const owner = {id, owner:sdk, access:capabilityGeneration};
    const items: DeliverableDto[] = [];
    setState(previous => ({...owner, items: previous.id === id ? previous.items : [],
      phase: history ? 'history' : 'loading'}));
    try {
      let cursor = 0;
      do {
        const query = history ? '?limit=32' + (cursor ? '&cursor=' + cursor : '') : '?latest=true';
        const page = await sdk.routes.fetch<DeliverablePage | DeliverableDto[]>(path + query);
        if (!current()) return;
        const batch = Array.isArray(page) ? page : page.items;
        if (!Array.isArray(batch) || batch.some(item => item.session_id && item.session_id !== id)) throw Error();
        items.push(...batch);
        if (!history || Array.isArray(page) || page.next_cursor === null) break;
        if (!Number.isSafeInteger(page.next_cursor) || page.next_cursor <= cursor || !batch.length) throw Error();
        cursor = page.next_cursor;
      } while (current());
      if (current()) setState({...owner, items: items.reverse(),
        phase: history || items.length !== 1 ? 'complete' : 'latest'});
    } catch (error) {
      if (!current()) return;
      const denied = error && typeof error === 'object' && 'status' in error &&
        (error.status === 401 || error.status === 403 || error.status === 404);
      setState(previous => history && !denied && previous.id === id
        ? {...previous, phase:'historyFailed'} : {...owner, items:[], phase:'failed'});
    }
  }, [sdk,capabilityGeneration]);
  const refreshDeliverables = useCallback((id:string) => read(id,false),[read]);
  const loadHistory = useCallback((id:string) => read(id,true),[read]);
  return <Context.Provider value={{...state, active:true, report, refreshDeliverables, loadHistory}}>
    {children}
  </Context.Provider>;
}

export function useDeliverablesHydration() {
  const { active, refreshDeliverables } = useDeliverables();
  return useMemo(() => new Map(active ? [['present_deliverable', refreshDeliverables]] : []),
    [active, refreshDeliverables]);
}
