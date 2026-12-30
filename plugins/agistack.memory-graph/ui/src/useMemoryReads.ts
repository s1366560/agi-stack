import { useCallback, useLayoutEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { GraphSliceDto } from '@agistack/memory-graph-contracts/generated/GraphSliceDto';
import type { MemoryItemDto } from '@agistack/memory-graph-contracts/generated/MemoryItemDto';
import { lookupMemoryGraphMessage } from './locale';

const VIEW_ID = 'agistack.memory-graph:memory';
type Resource = 'memories' | 'graph';
type Read<T> = { status: 'loading' | 'failed' | 'denied' } | { status: 'ready'; value: T };
type Source = 'auto' | 'search' | 'check';

function denied(error: unknown) {
  return !!error && typeof error === 'object' && 'status' in error &&
    (error.status === 401 || error.status === 403);
}

export function useMemoryReads(
  sdk: PluginUiSdk, project: string, owner: string, scope: string,
  locale: string, onDenied: () => void,
) {
  const { routes, ui } = sdk;
  const [verified, setVerified] = useState<{sdk: PluginUiSdk; scope: string}>();
  const [memories, setMemories] = useState<Read<MemoryItemDto[]>>({ status: 'loading' });
  const [graph, setGraph] = useState<Read<GraphSliceDto>>({ status: 'loading' });
  const requests = useRef<Partial<Record<Resource, AbortController>>>({});
  const submitted = useRef('');
  const graphRequested = useRef(false);
  const previous = useRef({ sdk, owner });
  const language = useRef(locale);
  useLayoutEffect(() => { language.current = locale; }, [locale]);
  const abort = useCallback(() => {
    requests.current.memories?.abort();
    requests.current.graph?.abort();
  }, []);
  // GET /memories and GET /graph share one read permission. A slow reply
  // from either endpoint must not restore data after revocation.
  const revoke = useCallback(() => {
    abort();
    setVerified(undefined);
    setMemories({ status: 'denied' });
    setGraph({ status: 'denied' });
    onDenied();
    ui.withdrawNotice?.('memory-load', 'removed');
    ui.withdrawNotice?.('graph-load', 'removed');
  }, [abort, onDenied, ui]);

  const read = useCallback(async (resource: Resource, source: Source, query = '') => {
    requests.current[resource]?.abort();
    const controller = new AbortController();
    const { signal } = controller;
    requests.current[resource] = controller;
    const params = new URLSearchParams();
    if (project) params.set('project_id', project);
    const listing = resource === 'memories';
    const notice = listing ? 'memory-load' : 'graph-load';
    if (listing) {
      submitted.current = query.trim();
      if (submitted.current) params.set('q', submitted.current);
      setMemories({ status: 'loading' });
    } else {
      setGraph({ status: 'loading' });
    }
    const url = '/' + resource + (params.size ? '?' + params : '');
    try {
      if (listing) {
        const value = await routes.fetch<MemoryItemDto[]>(url, { signal });
        if (signal.aborted) return false;
        if (!Array.isArray(value) || !value.every(m => typeof m?.id === 'string' &&
          (!project || m.project_id === project) && typeof m.title === 'string' && Array.isArray(m.tags))) throw Error('Invalid memories');
        setVerified({sdk, scope});
        setMemories({ status: 'ready', value });
      } else {
        const value = await routes.fetch<GraphSliceDto>(url, { signal });
        if (signal.aborted) return false;
        if (!Array.isArray(value?.nodes) || !Array.isArray(value.edges) || (project && value.project_id !== project) ||
          !value.nodes.every(n => typeof n?.uuid === 'string') ||
          !value.edges.every(e => typeof e?.uuid === 'string')) throw Error('Invalid graph');
        setGraph({ status: 'ready', value });
      }
      ui.withdrawNotice?.(notice, 'resolved');
      return true;
    } catch (error) {
      if (signal.aborted) return false;
      if (denied(error)) {
        revoke();
        return false;
      }
      if (listing) setMemories({ status: 'failed' });
      else setGraph({ status: 'failed' });
      if (source === 'auto') {
        const key = listing ? 'memory.listFailed' : 'memory.graphFailed';
        ui.publishNotice?.({
          id: notice, title: lookupMemoryGraphMessage(language.current, key), viewId: VIEW_ID,
          suppressWhenVisible: true,
          action: {
            id: 'open_record', label: lookupMemoryGraphMessage(language.current, 'memory.view'),
            run: () => ui.navigate(VIEW_ID)
          },
        });
      }
      return false;
    }
  }, [sdk, scope, routes, ui, project, revoke]);

  useLayoutEffect(() => {
    const sameOwner = previous.current.sdk === sdk && previous.current.owner === owner;
    previous.current = { sdk, owner };
    void read('memories', 'auto', sameOwner ? submitted.current : '');
    if (!sameOwner) graphRequested.current = false;
    if (graphRequested.current) void read('graph', 'auto');
    return abort;
  }, [sdk, owner, scope, read, abort]);

  return {
    memories, graph, revoke, submitted,
    verified: verified?.sdk === sdk && verified.scope === scope,
    denied: memories.status === 'denied' || graph.status === 'denied',
    search: (query: string) => read('memories', 'search', query),
    retryGraph: () => { graphRequested.current=true; return read('graph', 'check'); },
    async reload(query: string, includeGraph: boolean, source: 'auto' | 'check') {
      // Start independent reads immediately. Only the explicit check for a
      // distillation has to confirm both sides before enabling another write.
      const [listOk, graphOk] = await Promise.all([
        read('memories', source, query),
        includeGraph ? read('graph', source) : true,
      ]);
      return { listOk, graphOk };
    },
  };
}
