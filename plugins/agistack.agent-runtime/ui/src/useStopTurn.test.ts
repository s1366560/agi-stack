import { expect,it,vi } from 'vitest';
import { act,renderHook } from '@testing-library/react';
import type { HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import type { AgentRuntimeClient } from './agentRuntimeClient';
import { useSessionStore } from './sessionStore';
import { boundTurn, useStopTurn } from './useStopTurn';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';

const event=(turn:number,id:string):SessionEventDto=>({
  seq:turn,timestamp_ms:1,event_type:'plugin_custom',text:null,
  payload:{type:'plugin_custom',data:{plugin_id:'agistack.agent-runtime',event_type:'operation.bound.v1',
    payload:{message:'op-'+id,turn}}},
});
it('waits for the requested message and never guesses from an old or later turn',()=>{
  const before=event(1,'first');
  const target=event(2,'second');
  expect(boundTurn([],'second')).toBeUndefined();
  expect(boundTurn([before],'second')).toBeUndefined();
  expect(boundTurn([before,target],'second')).toBe(2);
  expect(boundTurn([before,target,event(3,'later')],'second')).toBeNull();
  expect(boundTurn([target,{...target,payload:{type:'turn_end',data:{turn:2,reason:'completed'}}}],'second')).toBeNull();
});

it('responds before the first projection and stops the bound first round only once',async()=>{
  const state=useSessionStore.getState();
  state.setActiveSession('s');
  state.addPendingInput('s',{placement:'turn',operationId:'first',id:'first',createdAtMs:1,text:'hello',attachmentIds:[]});
  const send=vi.fn().mockResolvedValue(true),notify=vi.fn(),prevent=vi.fn();
  const hook=renderHook(()=>useStopTurn('s',{} as AgentRuntimeClient,send,
    {notify} as unknown as HostRuntimeBridgeApi,false,prevent));
  await act(async()=>{await hook.result.current();await hook.result.current();});
  expect(send).not.toHaveBeenCalled();
  expect(notify).toHaveBeenCalledWith('Stopping…');
  expect(prevent).toHaveBeenCalledExactlyOnceWith('s','first');
  await act(async()=>state.ingestWireFrame({wire:'session_event',session_id:'s',event:event(1,'first')}));
  expect(send).toHaveBeenCalledExactlyOnceWith('s',expect.objectContaining({kind:'cancel',turn:1}));
  hook.unmount();
  state.reset();
});

it('coalesces repeated stops across the handoff from a pending operation to a bound turn',async()=>{
  const state=useSessionStore.getState();
  state.setActiveSession('s');
  state.addPendingInput('s',{placement:'turn',operationId:'first',id:'first',createdAtMs:1,text:'hello',attachmentIds:[]});
  let finish!:(result:boolean)=>void;
  const send=vi.fn(()=>new Promise<boolean>(resolve=>{finish=resolve;}));
  const hook=renderHook(()=>useStopTurn('s',{} as AgentRuntimeClient,send,
    {notify:vi.fn()} as unknown as HostRuntimeBridgeApi,false,vi.fn()));
  try {
    await act(async()=>hook.result.current());
    await act(async()=>state.ingestWireFrame({wire:'session_event',session_id:'s',event:event(1,'first')}));
    act(()=>{ void hook.result.current(1); });
    expect(send).toHaveBeenCalledOnce();
    expect(send).toHaveBeenCalledWith('s',expect.objectContaining({kind:'cancel',turn:1}));
  } finally {
    finish?.(true);
    hook.unmount();
    state.reset();
  }
});
