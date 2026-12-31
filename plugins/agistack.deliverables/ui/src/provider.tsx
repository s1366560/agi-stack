import { usePageIssue, type PageIssue } from './feedback';
import { createContext, useCallback, useContext, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { DeliverableDto } from '@agistack/deliverables-contracts/generated/DeliverableDto';
import type { DeliverablePage } from '@agistack/deliverables-contracts/generated/DeliverablePage';

type Deliveries = {
  id: string | null;
  items: DeliverableDto[];
  cursor: number | null;
  phase: 'idle' | 'loading' | 'latest' | 'history' | 'complete' | 'failed' | 'historyFailed';
};
const empty: Deliveries = {id:null, items:[], cursor:null, phase:'idle'};
const Context = createContext({
  ...empty,
  active: false,
  report: (_issue:PageIssue|undefined) => {},
  refreshDeliverables: async (_id: string) => {},
  loadOlder: undefined as (() => Promise<void>) | undefined,
});
export const useDeliverables = () => useContext(Context);

async function readHistory(sdk: PluginUiSdk, id: string, cursor: number | null, signal: AbortSignal) {
  const path = '/sessions/' + encodeURIComponent(id) + '/deliverables';
  const read = (query: string) => sdk.routes.fetch<DeliverablePage | DeliverableDto[]>(path + query, {signal});
  const first = await read('?newest=true&limit=' + (cursor === null ? '1' : '12&cursor=' + cursor));
  if (!Array.isArray(first) && first.newest === true) {
    const next = first.next_cursor;
    if (next !== null && (!Number.isSafeInteger(next) || next < 1 ||
        !first.items.length || (cursor !== null && next >= cursor))) {
      throw new Error('Invalid deliverables cursor');
    }
    return {items: first.items, cursor: next};
  }
  // Older releases either return the whole array or ignore "newest" and
  // start at the oldest card. Their cursors count forward from zero.
  if (cursor !== null) throw new Error('Deliverables pagination changed');
  const items: DeliverableDto[] = [];
  let page = first;
  let start = 0;
  while (!signal.aborted) {
    if (Array.isArray(page)) {
      items.push(...page);
      break;
    }
    items.push(...page.items);
    if (page.next_cursor === null) break;
    if (!Number.isSafeInteger(page.next_cursor) || page.next_cursor <= start || !page.items.length) {
      throw new Error('Invalid deliverables cursor');
    }
    start = page.next_cursor;
    page = await read('?limit=32&cursor=' + start);
  }
  return {items: items.reverse(), cursor: null};
}

export function DeliverablesProvider({ sdk, children }: { sdk: PluginUiSdk; children: ReactNode }) {
  const report = usePageIssue(sdk);
  const {sessionId, capabilityGeneration} = usePluginScope(sdk);
  const [stored, setState] = useState<Deliveries & {owner?: PluginUiSdk; access?: number}>(empty);
  const state = stored.owner === sdk && stored.access === capabilityGeneration && stored.id === sessionId
    ? stored : empty;
  const request = useRef<AbortController | null>(null);
  useLayoutEffect(() => {
    setState(empty);
    return () => {
      request.current?.abort();
      request.current = null;
    };
  }, [sdk,sessionId,capabilityGeneration]);

  const read = useCallback(async (id: string, cursor: number | null) => {
    const allowed = () => {
      const scope = sdk.scope.getSnapshot();
      return scope.sessionId === id && scope.capabilityGeneration === capabilityGeneration;
    };
    const history = cursor !== null;
    if (!allowed() || (history && request.current)) return;
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    const current = () => !controller.signal.aborted && allowed();
    const owner = {id, owner:sdk, access:capabilityGeneration};
    setState(old => ({...old, ...owner, phase:history ? 'history' : 'loading'}));
    try {
      const page = await readHistory(sdk,id,cursor,controller.signal);
      if (!current()) return;
      if (page.items.some(item => item.session_id !== undefined && item.session_id !== id)) {
        throw Object.assign(new Error('Invalid deliverable session'), {status:403});
      }
      setState(old => ({...owner, items:history ? [...old.items,...page.items] : page.items,
        cursor:page.cursor, phase:page.cursor === null ? 'complete' : 'latest'}));
    } catch (error) {
      if (!current()) return;
      const denied = error && typeof error === 'object' && 'status' in error &&
        (error.status === 401 || error.status === 403 || error.status === 404);
      setState(old => history && !denied && old.id === id
        ? {...old, phase:'historyFailed'} : {...empty, ...owner, phase:'failed'});
    } finally {
      if (request.current === controller) request.current = null;
    }
  }, [sdk,capabilityGeneration]);
  const refreshDeliverables = useCallback((id:string) => read(id,null),[read]);
  const {id,cursor} = state;
  const loadOlder = id && cursor !== null ? () => read(id,cursor) : undefined;
  return <Context.Provider value={{...state, active:true, report, refreshDeliverables, loadOlder}}>
    {children}
  </Context.Provider>;
}

export function useDeliverablesHydration() {
  const { active, refreshDeliverables } = useDeliverables();
  return useMemo(() => new Map(active ? [['present_deliverable', refreshDeliverables]] : []),
    [active, refreshDeliverables]);
}
