import { act, renderHook, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { testSdk } from '@/integration/render';
import { useModelSetup } from './useModelSetup';

const view = 'agistack.llm-router:models-config';
const router = (fetch: (path:string, init?:RequestInit)=>Promise<unknown>) => {
  const sdk = testSdk('llm-router');
  return {...sdk, routes:{...sdk.routes, fetch:fetch as typeof sdk.routes.fetch}};
};

it('opens the provider editor only after rechecking live permission and never posts', async () => {
  let access = true;
  const fetch = vi.fn(async (_path: string, _init?: RequestInit) => ({can_configure:access}));
  const sdk = router(fetch);
  const open = vi.fn();
  const {result} = renderHook(() => useModelSetup(sdk, view, open));
  await waitFor(() => expect(result.current.allowed).toBe(true));
  await act(async () => { await result.current.configure!(); });
  expect(open).toHaveBeenCalledWith('models',{viewId:view,tab:'providers'});
  access = false;
  await act(async () => { await result.current.configure!(); });
  expect(open).toHaveBeenCalledOnce();
  expect(result.current.allowed).toBe(false);
  expect(result.current.configure).toBeUndefined();
  for (const [path, init] of fetch.mock.calls) {
    expect(path).toBe('/status');
    expect(init?.cache).toBe('no-store');
    expect(init?.body).toBeUndefined();
    expect(init?.method ?? 'GET').toBe('GET');
  }
});

it('rejects a late grant from a previous authority and skips missing settings', async () => {
  let finish!: (value: unknown) => void;
  const fetch = vi.fn(async () => new Promise(resolve=>{finish = resolve;}));
  const previous = router(fetch);
  const current = router(async()=>({}));
  const open = vi.fn();
  const {result, rerender} = renderHook(({sdk, viewId}) => useModelSetup(sdk, viewId, open),
    {initialProps:{sdk:previous,viewId:undefined as string|undefined}});
  expect(fetch).not.toHaveBeenCalled();
  rerender({sdk:previous,viewId:view});
  rerender({sdk:current,viewId:view});
  await act(async () => finish({can_configure:true}));
  expect(result.current.allowed).toBe(false);
  expect(result.current.configure).toBeUndefined();
  expect(open).not.toHaveBeenCalled();
});
