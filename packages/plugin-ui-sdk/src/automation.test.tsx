import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { AutomationReceipt } from '@agistack/plugin-contracts/generated/AutomationReceipt';
import type { AutomationRequest } from '@agistack/plugin-contracts/generated/AutomationRequest';
import type { PluginUiSdk } from './types';
import { AutomationControls } from './automation';

const initial: AutomationReceipt = {
  status: 'running', target_id: 'browser-A', operation_id: null,
  revision: 1, manual: true, can_control: true, blocked_by_other: false,
};
function setup(fetch: ReturnType<typeof vi.fn>) {
  const snapshot = {locale:'en',sessionId:null};
  const sdk = { routes: { fetch }, scope:{getSnapshot:()=>snapshot,subscribe:()=>()=>{}} } as unknown as PluginUiSdk;
  return render(<AutomationControls sdk={sdk} target="browser" zh={false} />);
}
afterEach(cleanup);
describe('AutomationControls', () => {
  it('never promises an interactive browser window for headless execution', async () => {
    let state: AutomationReceipt = { ...initial, manual: false };
    const fetch = vi.fn(async (_path: string, init?: RequestInit) => {
      if (init?.method !== 'POST') return state;
      const command: AutomationRequest = JSON.parse(String(init.body));
      state = { ...state, revision: 2, status: 'paused', operation_id: command.operation_id };
      return state;
    });
    setup(fetch);
    fireEvent.click(await screen.findByText('Pause automation'));
    expect(await screen.findByText(/no interactive window/)).toBeTruthy();
    expect(screen.queryByText(/take control/i)).toBeNull();
  });

  it('only checks status when the pause acknowledgement gets lost', async () => {
    let state = initial;
    const fetch = vi.fn(async (_path: string, init?: RequestInit) => {
      if (init?.method !== 'POST') return state;
      const command: AutomationRequest = JSON.parse(String(init.body));
      state = { ...initial, revision: 2, status: 'paused', operation_id: command.operation_id };
      throw Error('offline');
    });
    setup(fetch);
    fireEvent.click(await screen.findByText('Take over now'));
    expect(await screen.findByText('Resume automation')).toBeTruthy();
    state = { ...initial, revision: 3 };
    fireEvent(window, new Event('focus'));
    expect(await screen.findByText('Take over now')).toBeTruthy();
    expect(fetch.mock.calls.filter(([, init]) => init?.method === 'POST')).toHaveLength(1);
  });

  it('does not report takeover from an unrelated receipt or let another user resume', async () => {
    const fetch = vi.fn().mockResolvedValueOnce(initial)
      .mockResolvedValueOnce({ ...initial, target_id: 'other', revision: 2, status: 'paused' })
      .mockRejectedValueOnce(Error('offline'))
      .mockResolvedValueOnce({ ...initial, can_control: false, status: 'paused', revision: 2 });
    setup(fetch);
    fireEvent.click(await screen.findByText('Take over now'));
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(3));
    expect(screen.queryByText(/take control/i)).toBeNull();
    fireEvent(window, new Event('online'));
    expect(await screen.findByText(/Another user/)).toBeTruthy();
    expect(screen.queryByText('Resume automation')).toBeNull();
  });

  it('discards a delayed pause acknowledgement when a different window has already resumed', async () => {
    let resumed = false;
    const fetch = vi.fn(async (_path: string, init?: RequestInit) => {
      if (init?.method !== 'POST') return resumed ? { ...initial, revision: 3 } : initial;
      const command: AutomationRequest = JSON.parse(String(init.body));
      resumed = true;
      return { ...initial, revision: 2, status: 'paused', operation_id: command.operation_id };
    });
    setup(fetch);
    fireEvent.click(await screen.findByText('Take over now'));
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(4));
    expect(screen.queryByText(/Automation paused/)).toBeNull();
    expect(await screen.findByText('Take over now')).toBeTruthy();
  });

  it('does not offer a browser bypass while the whole computer is paused', async () => {
    setup(vi.fn().mockResolvedValue({ ...initial, blocked_by_other: true }));
    expect(await screen.findByText(/Whole-computer takeover/)).toBeTruthy();
    expect(screen.queryByText('Automation enabled.')).toBeNull();
    expect(screen.queryByRole('button')).toBeNull();
  });

  it('offers no mutation when the service rejects device access', async () => {
    setup(vi.fn().mockRejectedValue({ status: 403 }));
    expect(await screen.findByText(/authorized device manager/)).toBeTruthy();
    expect(screen.queryByRole('button')).toBeNull();
  });
});

it('names the target and requires a fresh check after replacement or a permission change', async()=>{
  const fetch = vi.fn().mockResolvedValueOnce(initial).mockResolvedValueOnce({...initial,target_id:'browser-B'})
    .mockResolvedValue({...initial,target_id:'browser-B',can_control:false});
  setup(fetch);
  expect(await screen.findByText('Browser · A')).toBeTruthy();
  fireEvent(window,new Event('focus'));
  expect(await screen.findByText('Browser · B')).toBeTruthy();
  expect(screen.queryByText('Take over now')).toBeNull();
  fireEvent.click(screen.getByText('Check again'));
  expect(await screen.findByText('Read only. You cannot change automation on this device.')).toBeTruthy();
  expect(screen.queryByText('Take over now')).toBeNull();
  expect(fetch.mock.calls.some(([,init])=>init?.method==='POST')).toBe(false);
});

it('keeps the other source visible when releasing only the browser takeover', async()=>{
  let state: AutomationReceipt = {...initial,blocked_by_other:true,status:'paused'};
  const fetch=vi.fn(async (_path:string,init?:RequestInit)=>{
    if(init?.method==='POST'){
      const command: AutomationRequest=JSON.parse(String(init.body));
      state={...state,operation_id:command.operation_id,status:'running',revision:2};
    }
    return state;
  });
  setup(fetch);
  fireEvent.click(await screen.findByRole('button',{name:'Release this browser pause'}));
  await waitFor(()=>expect(screen.queryByRole('button')).toBeNull());
  expect(screen.getByText(/Whole-computer takeover/)).toBeTruthy();
  expect(screen.queryByText('Automation enabled.')).toBeNull();
});
