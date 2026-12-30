import { translateLocal } from './locale';
import { useCallback,useEffect,useRef } from 'react';
import type { HostRuntimeBridgeApi, LocalOperation } from '@agistack/plugin-ui-sdk';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { AgentRuntimeClient } from './agentRuntimeClient';
import { getSessionStoreResetEpoch,useSessionStore } from './sessionStore';
import { operationBindings } from './operationPath';

const state=useSessionStore.getState;
export function boundTurn(events:readonly SessionEventDto[],id:string) {
  const bindings=operationBindings(events);
  const turn=[...bindings].find(([,op])=>op===id)?.[0];
  if (!turn) return undefined;
  if ([...bindings.keys()].some(n=>n>turn) || events.some(({payload:p})=>
      p.type==='turn_end' && p.data.turn>=turn || p.type==='turn_start' && p.data.turn>turn)) return null;
  return turn;
}

export function useStopTurn(session:string|null,client:AgentRuntimeClient,
  send:(sid:string,op:LocalOperation)=>Promise<boolean>,host:HostRuntimeBridgeApi,locale:string,
  preventRetry:(sid:string,id:string)=>void) {
  const waiting=useRef(new Map<string,()=>void>()).current;
  const cancelling=useRef(new Set<string>()).current;
  useEffect(()=>()=>{for (const stop of waiting.values()) stop();}, [waiting]);
  return useCallback(async function stop(expectedTurn?:number) {
    if (!session) return;
    const snapshot=state().snapshotsBySession[session];
    const pending=state().pendingInputsBySession[session]?.find(p=>p.placement==='turn'&&!p.deferred);
    const id=expectedTurn ? undefined : pending?.operationId;
    const epoch=getSessionStoreResetEpoch();
    const created=state().sessionSummaries[session]?.created_at_ms;
    const key=JSON.stringify([session,created,id,expectedTurn]);
    if (waiting.has(key)) return;
    const unknown=()=>host.notify(translateLocal('stop.unconfirmed', locale));
    const current=()=>epoch===getSessionStoreResetEpoch() &&
      (!created || state().sessionSummaries[session]?.created_at_ms===created);
    const submit=async (turn:number)=>{
      // The first projection can replace the pending-input control while
      // the same cancellation is still being persisted or transmitted.
      const target=JSON.stringify([epoch,session,turn]);
      if (cancelling.has(target) || !current()) return;
      cancelling.add(target);
      try {
        if (!await send(session,{id:crypto.randomUUID(),kind:'cancel',turn}) && current()) unknown();
      } catch { if (current()) unknown(); }
      finally { cancelling.delete(target); }
    };
    host.notify(translateLocal('stop.stopping', locale));
    if (!id) {
      const turn=expectedTurn ?? state().streamingBySession[session]?.turn ?? snapshot?.current_turn;
      if (!turn) return unknown();
      return submit(turn);
    }
    // A submission can already be on the wire without a snapshot. Only its
    // own operation binding may authorize the eventual stop.
    preventRetry(session,id);
    let reading=false;
    const dispose=()=>{
      unsubscribe();
      clearTimeout(timeout);
      clearInterval(poll);
      waiting.delete(key);
    };
    const observe=(events:SessionEventDto[])=>{
      if (waiting.get(key)!==dispose) return;
      if (!current()) return dispose();
      const turn=boundTurn(events,id);
      if (turn===undefined) return;
      dispose();
      if (turn) void submit(turn);
      else host.notify(translateLocal('stop.ended', locale));
    };
    const check=()=>observe(state().eventsBySession[session]??[]);
    const unsubscribe=useSessionStore.subscribe(check);
    const timeout=setTimeout(()=>{dispose();if (current()) unknown();},30_000);
    const poll=setInterval(()=>{
      if (reading || !current()) return;
      reading=true;
      void client.getEvents(session).then(observe).catch(()=>{}).finally(()=>{reading=false;});
    },1500);
    waiting.set(key,dispose);
    check();
  },[session,client,send,host,locale,waiting,cancelling,preventRetry]);
}
