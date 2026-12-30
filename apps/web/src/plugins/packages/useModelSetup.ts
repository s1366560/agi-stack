import { useLayoutEffect, useState } from 'react';
import type { HostRuntimeBridgeApi, HostViewContext, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { LlmRouterStatusDto } from '@agistack/llm-router-contracts/generated/LlmRouterStatusDto';
import { watchChatBindings } from '@/host/frame/editorChannel';

/** Read provider permissions with the model page's own lease. Only the
 * resulting boolean belongs in chat, never the provider list or endpoint. */
export function useModelSetup(sdk: PluginUiSdk | undefined, viewId: string | undefined,
  open: HostViewContext['onOpenSettings'], onReconnect?: HostRuntimeBridgeApi['onReconnect']) {
  const [access, setAccess] = useState<{
    sdk: PluginUiSdk; viewId: string; allowed: boolean;
    refresh: () => void; configure?: () => Promise<void>;
  }>();
  useLayoutEffect(() => {
    if (!sdk || !viewId) {
      setAccess(undefined);
      return;
    }
    const lifecycle = new AbortController();
    let latest: AbortController | undefined;
    const verify = async (navigate: boolean) => {
      if (lifecycle.signal.aborted) return;
      latest?.abort();
      latest = new AbortController();
      const {signal} = latest;
      let allowed = false;
      try {
        const status = await sdk.routes.fetch<LlmRouterStatusDto>('/status', {signal, cache:'no-store'});
        allowed = status?.can_configure === true;
      } catch { /* Unverified permissions cannot authorize a configuration action. */ }
      if (signal.aborted || lifecycle.signal.aborted) return;
      setAccess({sdk, viewId, allowed, refresh, configure: allowed ? () => verify(true) : undefined});
      if (allowed && navigate) open('models', {viewId, tab:'providers'});
    };
    const refresh = () => { void verify(false); };
    refresh();
    const off = onReconnect?.(refresh);
    watchChatBindings(lifecycle.signal, change => { if (change === 'modelChanged') refresh(); });
    window.addEventListener('focus', refresh);
    return () => {
      lifecycle.abort();
      latest?.abort();
      off?.();
      window.removeEventListener('focus', refresh);
    };
  }, [sdk, viewId, open, onReconnect]);
  return access && access.sdk === sdk && access.viewId === viewId
    ? access : {allowed:false, refresh:()=>{}, configure:undefined};
}
