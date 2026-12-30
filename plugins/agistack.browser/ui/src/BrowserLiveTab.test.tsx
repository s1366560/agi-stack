import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { BrowserLiveTab } from './BrowserLiveTab';

afterEach(cleanup);

function setup(status: () => Promise<unknown>, open?: () => void) {
  let scope = {locale:'en',sessionId:'private-session',capabilityGeneration:0};
  const listeners = new Set<()=>void>();
  const fetch = vi.fn(async (path:string, init?:RequestInit) => {
    if (init?.method === 'POST') throw Error('Unexpected command');
    if (path === '/status') return status();
    return {target_id:'browser-A',revision:2,manual:true,status:'running',can_control:true,blocked_by_other:false};
  });
  const sdk = {
    routes:{fetch},scope:{getSnapshot:()=>scope,subscribe:(fn:()=>void)=>{
      listeners.add(fn);
      return ()=>listeners.delete(fn);
    }},
  } as unknown as PluginUiSdk;
  render(<BrowserLiveTab sdk={sdk} open={open} />);
  return {fetch,changeScope:()=>{
    scope = {...scope,capabilityGeneration:1};
    listeners.forEach(fn=>fn());
  }};
}

it('shows the connection and scoped control without exposing remote previews or private addresses',async()=>{
  setup(async()=>({
    connected:true,bridge_url:'wss://private',current_url:'https://example.test/?token=private',preview_data_url:'https://private',
    mcp_server:'browser',servers:[{connected:true,tool_count:8,name:'browser'}],
  }));
  expect(await screen.findByText('Browser connection')).toBeTruthy();
  expect(await screen.findByText('Available tools · 8')).toBeTruthy();
  expect(await screen.findByText('Browser · A')).toBeTruthy();
  expect(screen.queryByRole('img')).toBeNull();
  expect(screen.queryByText(/private/)).toBeNull();
});

it('opens settings only on request and never replays automation after a lost connection',async()=>{
  const open=vi.fn();
  const {fetch}=setup(async()=>({connected:false}),open);
  fireEvent.click(await screen.findByRole('button',{name:'Connection settings'}));
  expect(open).toHaveBeenCalledOnce();
  expect(fetch.mock.calls.some(([,init])=>init?.method==='POST')).toBe(false);
  expect(screen.getByRole('button',{name:'Take over now'})).toBeTruthy();
});

it('invalidates legacy snapshots on a grant change and retains control while status is unavailable',async()=>{
  const status=vi.fn().mockResolvedValueOnce({connected:true,preview_data_url:'data:image/png;base64,AAAA'})
    .mockRejectedValueOnce({status:403});
  const {changeScope}=setup(status);
  expect(await screen.findByRole('img')).toBeTruthy();
  await act(async()=>changeScope());
  expect(await screen.findByRole('alert')).toBeTruthy();
  expect(screen.queryByRole('img')).toBeNull();
  expect(screen.queryByRole('button',{name:'Connection settings'})).toBeNull();
  expect(screen.getByRole('button',{name:'Take over now'})).toBeTruthy();
});
