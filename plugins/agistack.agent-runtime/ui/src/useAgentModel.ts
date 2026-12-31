import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { AgentModelStateDto } from '@agistack/plugin-contracts/generated/AgentModelStateDto';
import type { SessionModelStateDto } from '@agistack/plugin-contracts/generated/SessionModelStateDto';
import type { PluginUiSdk, HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import type { AgentPorts } from './ports';
import { getSessionStoreResetEpoch, useSessionStore } from './sessionStore';

export type ModelState = 'unknown'|'ready'|'echo'|'unavailable';

export interface AgentModel {
  readonly modelState?: ModelState;
  readonly execution?: SessionModelStateDto|null;
  readonly contextLimit?: number;
  readonly readContext?: (session:string)=>Promise<number>;
  readonly refreshModel?: (invalidateTarget?:boolean)=>Promise<ModelState>;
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

async function readExecution(routes:PluginUiSdk['routes'],session:string|null,
  confirmLocalTarget:AgentPorts['confirmLocalTarget']):Promise<SessionModelStateDto|null> {
  const path='/presets?view=model'+(session ? '&session_id='+encodeURIComponent(session) : '');
  try {
    const value=await routes.fetch<SessionModelStateDto|AgentModelStateDto>(path,{cache:'no-store'});
    if ('target' in value) {
      const {target,binding}=value;
      if (typeof target!=='string' || !/^(local|cloud|device:\S+)$/.test(target)) return null;
      return {target,binding:binding ?? null};
    }
    // Older hosts ignore the session query parameter and only return a local
    // binding. A missing/invalid reply must never trigger a second local read.
    if ('model' in value && 'provider' in value) {
      if (session && confirmLocalTarget && !await confirmLocalTarget(session)) return null;
      return {target:'local',binding:value};
    }
  } catch { /* Unconfirmed session target. */ }
  return session ? null : {target:'local',binding:null};
}

type Snapshot={session:string|null; execution:SessionModelStateDto|null};

function unchanged(a:SessionModelStateDto|null,b:SessionModelStateDto|null) {
  return a?.target===b?.target && a?.binding?.provider===b?.binding?.provider &&
    a?.binding?.model===b?.binding?.model && a?.binding?.llm_intelligence===b?.binding?.llm_intelligence &&
    a?.binding?.context_limit===b?.binding?.context_limit;
}

export function useAgentModel(sdk:PluginUiSdk, host:HostRuntimeBridgeApi, draft?:string,
  confirmLocalTarget?:AgentPorts['confirmLocalTarget']):AgentModel {
  const [snapshot,setSnapshot] = useState<Snapshot>();
  const [changed,setChanged] = useState(false);
  const seq = useRef(0);
  const pending = useRef(false);
  const active = host.isViewActive?.() ?? true;
  const session = useSessionStore(s=>s.activeSessionId);
  const execution = snapshot?.session===session ? snapshot.execution : undefined;
  const binding = execution===null ? null : execution?.binding;
  const liveDraft = useRef(draft);
  useLayoutEffect(()=>{liveDraft.current=draft;},[draft]);

  const read = useCallback(async (invalidateTarget=false) => {
    if (session!==useSessionStore.getState().activeSessionId) return null;
    const request=++seq.current;
    const epoch=getSessionStoreResetEpoch();
    pending.current=true;
    if (invalidateTarget) setSnapshot(undefined);
    const value=await readExecution(sdk.routes,session,confirmLocalTarget);
    if (seq.current!==request) return null;
    pending.current=false;
    if (epoch!==getSessionStoreResetEpoch() || session!==useSessionStore.getState().activeSessionId) return null;
    setSnapshot(old=>old?.session===session && unchanged(old.execution,value) ? old : {session,execution:value});
    return value;
  },[sdk.routes,session,confirmLocalTarget]);
  const refreshModel = useCallback(async (invalidateTarget=false)=>
    stateOf((await read(invalidateTarget))?.binding ?? null),[read]);

  useEffect(()=>{
    const refresh=()=>{void read();};
    const visible=()=>{if (!document.hidden && !pending.current) refresh();};
    if (active) refresh();
    window.addEventListener('focus',refresh);
    document.addEventListener('visibilitychange',visible);
    const reconnect=host.onReconnect?.(refresh);
    // Destination model changes from a different device have no local UI event.
    const timer=active && session ? window.setInterval(visible,5000) : undefined;
    return ()=>{
      ++seq.current;
      pending.current=false;
      reconnect?.();
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange',visible);
      window.removeEventListener('focus',refresh);
    };
  },[read,active,host.onReconnect,session]);

  useEffect(()=>setChanged(false),[session,draft]);
  const checkModel=useCallback(async ()=>{
    if (!binding || stateOf(binding)!=='ready') return false;
    const epoch=getSessionStoreResetEpoch();
    const current=await read();
    if (!current?.binding || stateOf(current.binding)!=='ready' || epoch!==getSessionStoreResetEpoch() ||
        session!==useSessionStore.getState().activeSessionId || draft!==liveDraft.current) return false;
    const hold=execution?.target!==current.target || binding.provider!==current.binding.provider ||
      binding.model!==current.binding.model;
    setChanged(hold);
    return !hold;
  },[read,execution,binding,session,draft]);
  const readContext=useCallback((id:string)=>sdk.routes.fetch<number>(
    '/sessions/'+encodeURIComponent(id)+'?view=context',{cache:'no-store'}),[sdk.routes]);

  return useMemo(()=>{
    const modelState=stateOf(binding);
    const limit=binding?.context_limit;
    const changedModel=changed && binding ? binding.provider+' / '+binding.model : undefined;
    return {modelState, execution, refreshModel, checkModel, readContext, changedModel,
      contextLimit: modelState==='ready' && limit && Number.isSafeInteger(limit) && limit>0 ? limit : undefined};
  },[execution,binding,refreshModel,checkModel,readContext,changed]);
}
