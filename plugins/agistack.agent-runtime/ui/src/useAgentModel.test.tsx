import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import type { PluginUiSdk, HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import { afterEach, expect, it, vi } from 'vitest';
import { useSessionStore } from './sessionStore';
import { useAgentModel } from './useAgentModel';

const model = {provider:'acme',model:'original',llm_intelligence:true,context_limit:1024};
const local = {target:'local',binding:model};
const cloud = {target:'cloud',binding:{...model,model:'remote'}};

function deferred<T>() {
  let resolve!:(value:T)=>void;
  const promise=new Promise<T>(done=>{resolve=done;});
  return {promise,resolve};
}

function mount(fetch:ReturnType<typeof vi.fn>,verifyLocal?:(session:string)=>Promise<boolean>) {
  const sdk={routes:{fetch}} as unknown as PluginUiSdk;
  const listeners=new Set<()=>void>();
  const host={onReconnect:(fn:()=>void)=>{listeners.add(fn);return ()=>listeners.delete(fn);}} as unknown as HostRuntimeBridgeApi;
  const hook=renderHook(()=>useAgentModel(sdk,host,undefined,verifyLocal));
  return {...hook,reconnect:()=>listeners.forEach(fn=>fn())};
}

function select(id:string|null) {
  act(()=>useSessionStore.getState().setActiveSession(id));
}

afterEach(()=>{
  cleanup();
  useSessionStore.getState().reset();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

it('isolates session reads and ignores late answers after changing the session',async()=>{
  const a=deferred<typeof local>();
  const b=deferred<typeof cloud>();
  const fetch=vi.fn().mockReturnValueOnce(a.promise).mockReturnValueOnce(b.promise).mockResolvedValue(model);
  select('A & B');
  const {result}=mount(fetch);
  expect(fetch).toHaveBeenCalledWith('/presets?view=model&session_id=A%20%26%20B',{cache:'no-store'});
  select('C');
  expect(result.current.modelState).toBe('unknown');
  await act(async()=>b.resolve(cloud));
  expect(result.current.execution).toEqual(cloud);
  await act(async()=>a.resolve(local));
  expect(result.current.execution).toEqual(cloud);
  select(null);
  expect(result.current.execution).toBeUndefined();
  await waitFor(()=>expect(result.current.execution).toEqual(local));
  expect(fetch).toHaveBeenLastCalledWith('/presets?view=model',{cache:'no-store'});
});

it('invalidates the old selector immediately and discards a stale send check',async()=>{
  select('one');
  const preflight=deferred<typeof local>();
  const refreshed=deferred<typeof cloud>();
  const fetch=vi.fn().mockResolvedValueOnce(local).mockReturnValueOnce(preflight.promise)
    .mockReturnValueOnce(refreshed.promise);
  const {result}=mount(fetch);
  await waitFor(()=>expect(result.current.modelState).toBe('ready'));
  const send=result.current.checkModel!();
  act(()=>{void result.current.refreshModel!(true);});
  expect(result.current.execution).toBeUndefined();
  expect(result.current.modelState).toBe('unknown');
  await act(async()=>refreshed.resolve(cloud));
  await act(async()=>preflight.resolve(local));
  expect(await send).toBe(false);
  expect(result.current.execution).toEqual(cloud);
});

it('refreshes visible sessions, skips hidden windows and recovers from lost contact',async()=>{
  vi.useFakeTimers();
  select('one');
  const hidden=vi.spyOn(document,'hidden','get').mockReturnValue(false);
  const next={...cloud,binding:{...cloud.binding,model:'next'}};
  const fetch=vi.fn().mockResolvedValueOnce(cloud).mockResolvedValueOnce(next)
    .mockRejectedValueOnce(Error('offline')).mockResolvedValue(local);
  const {result,reconnect,unmount}=mount(fetch);
  await act(async()=>{await vi.advanceTimersByTimeAsync(0);});
  expect(result.current.execution).toEqual(cloud);
  hidden.mockReturnValue(true);
  await act(async()=>{await vi.advanceTimersByTimeAsync(5000);});
  expect(fetch).toHaveBeenCalledTimes(1);
  hidden.mockReturnValue(false);
  await act(async()=>{await vi.advanceTimersByTimeAsync(5000);});
  expect(result.current.execution).toEqual(next);
  await act(async()=>reconnect());
  expect(result.current.execution).toBeNull();
  expect(result.current.modelState).toBe('unavailable');
  await act(async()=>{document.dispatchEvent(new Event('visibilitychange'));});
  expect(result.current.execution).toEqual(local);
  unmount();
  reconnect();
  await vi.advanceTimersByTimeAsync(5000);
  expect(fetch).toHaveBeenCalledTimes(4);
});

it('keeps local legacy responses but never substitutes them for a remote or unconfirmed target',async()=>{
  select('old');
  const fetch=vi.fn().mockResolvedValue(model);
  const verify=vi.fn().mockResolvedValueOnce(true).mockResolvedValueOnce(false)
    .mockRejectedValueOnce(Error('unavailable'));
  const {result}=mount(fetch,verify);
  await waitFor(()=>expect(result.current.execution).toEqual(local));
  expect(verify).toHaveBeenCalledWith('old');
  await act(async()=>{await result.current.refreshModel!(true);});
  expect(result.current.execution).toBeNull();
  await act(async()=>{await result.current.refreshModel!();});
  expect(result.current.execution).toBeNull();
  fetch.mockResolvedValueOnce(cloud);
  await act(async()=>{await result.current.refreshModel!();});
  expect(result.current.execution).toEqual(cloud);
  expect(verify).toHaveBeenCalledTimes(3);
});

it.each([null,{}, {target:'device:',binding:model}, {target:'invalid',binding:model}])(
  'never retries an invalid session binding as a local query (%j)',async value=>{
    select('one');
    const fetch=vi.fn().mockResolvedValueOnce(value).mockResolvedValue(model);
    const {result}=mount(fetch);
    await waitFor(()=>expect(result.current.modelState).toBe('unavailable'));
    expect(result.current.execution).toBeNull();
    expect(await result.current.checkModel!()).toBe(false);
    expect(fetch).toHaveBeenCalledTimes(1);
  });
