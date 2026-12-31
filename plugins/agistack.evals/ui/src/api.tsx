import { createContext, useCallback, useContext, useEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { Message } from './locale';

export const Api = createContext<PluginUiSdk | null>(null);
export function useApi() {
  const sdk = useContext(Api);
  if (!sdk) throw new Error('Missing plugin SDK');
  return sdk;
}

export const active = (run: EvalRunDto) =>
  !['cancelled', 'completed', 'infrastructure_error'].includes(run.status);

export const canManage = (catalog: EvalCatalogDto) => ['admin', 'owner'].includes(catalog.role);
export const canRun = (catalog: EvalCatalogDto) => canManage(catalog) || ['member','superadmin'].includes(catalog.role);
export const canBind = (catalog: EvalCatalogDto) => canManage(catalog) || catalog.role === 'superadmin';

// The sandbox supplies HTTP status only. Never echo exception text, credentials or request bodies.
function message(error: unknown, write = false): Message {
  const status = (error as {status?: number} | null)?.status;
  if (status === 403 || status === 401) return 'denied';
  if (status === 503) return 'unavailableService';
  if (status === 404) return 'missing';
  if (status === 409) return 'conflict';
  if (status === 413) return 'tooLarge';
  if (status === 429) return 'limited';
  if (status === 400 || status === 422) return 'invalid';
  return write ? 'unconfirmed' : 'readError';
}

export function post<T>(sdk: PluginUiSdk, path: string, data: unknown, signal: AbortSignal) {
  return sdk.routes.fetch<T>(path, {
    method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(data), signal,
  });
}

function validResponse(path: string, value: unknown) {
  if (!value || typeof value !== 'object') return false;
  const record = value as Record<string, unknown>;
  if (path === '/catalog') return ['agents','models','suites','providers'].every(key => Array.isArray(record[key]));
  if (path === '/runs') return Array.isArray(record.runs);
  if (path.endsWith('/export')) return ['csv','jsonl','atif'].every(key => typeof record[key] === 'string');
  if (path.startsWith('/trials/')) return !!record.trial && !!record.checks && !!record.evidence && Array.isArray(record.usage);
  return Array.isArray(record.trials) && Array.isArray(record.by_agent) && Array.isArray(record.agent_ids);
}

export function useRead<T>(path: string, shouldPoll?: (data: T) => boolean) {
  const sdk = useApi();
  const [query, setQuery] = useState<{path: string; data?: T; error?: Message; loading: boolean}>();
  const [revision, reload] = useState(0);
  const refresh = useCallback(() => reload(n => n + 1), []);
  const data = path === query?.path ? query.data : undefined;
  const loading = path !== query?.path || query.loading;
  const error = path === query?.path ? query.error : undefined;
  useEffect(() => {
    const controller = new AbortController();
    const {signal} = controller;
    setQuery(prev => ({ path, loading: true, data: prev?.path === path ? prev.data : undefined }));
    void sdk.routes.fetch<T>(path, { signal, cache: 'no-store' }).then(result => {
      if (signal.aborted) return;
      if (!validResponse(path,result)) {
        setQuery({path, loading:false, error:'selectFailure'});
        return;
      }
      setQuery({ path, loading: false, data: result });
    }).catch(reason => {
      if (!signal.aborted) setQuery({ path, loading: false, error: message(reason) });
    });
    return () => controller.abort();
  }, [sdk, path, revision]);
  const polling = !loading && !!data && shouldPoll?.(data);
  useEffect(() => {
    if (!polling) return;
    const timer = setTimeout(refresh, 3000);
    return () => clearTimeout(timer);
  }, [polling, refresh]);
  return { data, loading, error, refresh };
}

export function useAction() {
  const pending = useRef<AbortController | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<Message>();
  useEffect(() => () => pending.current?.abort(), []);
  async function submit<T>(request: (signal: AbortSignal) => Promise<T>, accepted: (data: T) => void) {
    if (pending.current) return;
    const controller = new AbortController();
    pending.current = controller;
    setBusy(true);
    setError(undefined);
    try {
      const data = await request(controller.signal);
      if (!controller.signal.aborted) accepted(data);
    } catch (reason) {
      if (!controller.signal.aborted) setError(message(reason, true));
    } finally {
      pending.current = null;
      if (!controller.signal.aborted) setBusy(false);
    }
  }
  return { submit, busy, error, clear: () => setError(undefined) };
}
