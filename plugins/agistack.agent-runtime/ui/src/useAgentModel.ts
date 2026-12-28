import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { AgentModelStateDto } from '@agistack/plugin-contracts/generated/AgentModelStateDto';
import type { PluginUiSdk, HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import { getSessionStoreResetEpoch, useSessionStore } from './sessionStore';

export type ModelState = 'unknown'|'ready'|'echo'|'unavailable';

export interface AgentModel {
  readonly modelState?: ModelState;
  readonly contextLimit?: number;
  readonly readContext?: (session:string)=>Promise<number>;
  readonly refreshModel?: ()=>Promise<ModelState>;
  readonly checkModel?: ()=>Promise<boolean>;
  readonly changedModel?: string;
}

function stateOf(model:AgentModelStateDto|null|undefined):ModelState {
  if (model === undefined) return 'unknown';
  if (!model || typeof model.model !== 'string' || typeof model.provider !== 'string' ||
      !model.model.trim() || !model.provider.trim()) return 'unavailable';
  if (model.provider === 'local' && model.model === 'echo') return 'echo';
  return model.llm_intelligence === true ? 'ready' : 'unavailable';
}

export function useAgentModel(sdk:PluginUiSdk, host:HostRuntimeBridgeApi, draft?:string):AgentModel {
  const [binding,setBinding] = useState<AgentModelStateDto|null>();
  const [changed,setChanged] = useState<string>();
  const seq = useRef(0);
  const active = host.isViewActive?.() ?? true;
  const session = useSessionStore(s=>s.activeSessionId);
  const liveDraft = useRef(draft);
  useLayoutEffect(()=>{liveDraft.current=draft;},[draft]);

  const read = useCallback(async () => {
    const request=++seq.current;
    let model:AgentModelStateDto|null;
    try {
      model=await sdk.routes.fetch<AgentModelStateDto>('/presets?view=model',{cache:'no-store'});
    } catch { model=null; }
    if (seq.current!==request) return null;
    setBinding(old=>old && model && old.model===model.model && old.provider===model.provider &&
      old.llm_intelligence===model.llm_intelligence && old.context_limit===model.context_limit ? old : model);
    return model;
  },[sdk.routes]);
  const refreshModel = useCallback(async ()=>stateOf(await read()),[read]);

  useEffect(()=>{
    const refresh=()=>{void read();};
    if (active) refresh();
    window.addEventListener('focus',refresh);
    const reconnect=host.onReconnect?.(refresh);
    return ()=>{
      ++seq.current;
      reconnect?.();
      window.removeEventListener('focus',refresh);
    };
  },[read,active,host.onReconnect]);

  useEffect(()=>setChanged(undefined),[session,draft]);
  const checkModel=useCallback(async ()=>{
    if (!binding || stateOf(binding)!=='ready') return false;
    const epoch=getSessionStoreResetEpoch();
    const current=await read();
    if (!current || stateOf(current)!=='ready' || epoch!==getSessionStoreResetEpoch() ||
        session!==useSessionStore.getState().activeSessionId || draft!==liveDraft.current) return false;
    if (binding.provider!==current.provider || binding.model!==current.model) {
      setChanged(current.provider+' / '+current.model);
      return false;
    }
    setChanged(undefined);
    return true;
  },[read,binding,session,draft]);
  const readContext=useCallback((id:string)=>sdk.routes.fetch<number>(
    '/sessions/'+encodeURIComponent(id)+'?view=context',{cache:'no-store'}),[sdk.routes]);

  return useMemo(()=>{
    const modelState=stateOf(binding);
    const limit=binding?.context_limit;
    return {modelState, refreshModel, checkModel, readContext, changedModel:changed,
      contextLimit: modelState==='ready' && limit && Number.isSafeInteger(limit) && limit>0 ? limit : undefined};
  },[binding,refreshModel,checkModel,readContext,changed]);
}
