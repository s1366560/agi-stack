import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AutomationRequest } from '@agistack/plugin-contracts/generated/AutomationRequest';
import { CuaLiveTab } from './CuaLiveTab';

describe('CuaLiveTab', () => {
  it('pauses the device without a selected session and resumes only from the confirmed receipt', async () => {
    const target_id = 'device-1';
    const commands: AutomationRequest[] = [];
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return { connected: true, provider_name: 'cua-macos' };
      if (path !== '/automation') throw new Error('Unexpected ' + path);
      if (init?.method === 'POST') commands.push(JSON.parse(String(init.body)));
      const last = commands.at(-1);
      return {
        target_id, revision: commands.length + 1, manual: true, can_control: true, blocked_by_other: false,
        operation_id: last?.operation_id ?? null, status: last?.pause ? 'paused' : 'running',
      };
    });
    const snapshot = { locale: 'en', sessionId: null };
    const sdk = {
      pluginId: 'agistack.cua',
      routes: { fetch },
      scope: { getSnapshot: () => snapshot, subscribe: () => () => {} },
    } as unknown as PluginUiSdk;

    render(<CuaLiveTab sdk={sdk} />);
    expect(await screen.findByText('cua-macos')).toBeTruthy();
    const button = await screen.findByRole('button', { name: 'Take over now' });
    fireEvent.click(button);
    fireEvent.click(button);
    expect(await screen.findByText(/Automation paused/)).toBeTruthy();
    expect(commands).toEqual([{ target_id, pause: true, expected_revision: 1, operation_id: expect.any(String) }]);
    fireEvent.click(screen.getByRole('button', { name: 'Resume automation' }));
    expect(await screen.findByText(/Automation enabled/)).toBeTruthy();
    expect(commands[1]).toEqual({ target_id, pause: false, expected_revision: 2, operation_id: expect.any(String) });
    expect(commands[1].operation_id).not.toBe(commands[0].operation_id);
  });
});

it('shows the last background action only for the selected session', async () => {
  let cleared = false;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path === '/reset') {
      expect(init?.method).toBe('POST');
      expect(JSON.parse(String(init?.body))).toEqual({session_id: 'demo'});
      cleared = true;
      return {reset: true, session_id: 'demo', released_held_inputs: 1};
    }
    if (path === '/automation') return {
      target_id: 'local', revision: 1, status: 'running', manual: true, can_control: false, blocked_by_other: false,
    };
    return {
      connected: true, platform: 'linux', provider_name: 'CUA',
      input: !cleared && path === '/status?session_id=demo' ? {
        application: 'Sketch', method: 'drag', held: 1, system: false,
        effect: 'unverified', overlay: true, uncertain: false,
        pointer: { x: 24, y: 78, width: 300, height: 200 },
      } : undefined,
    };
  });
  const scope = {locale: 'en', sessionId: 'demo'};
  const sdk = { pluginId:'agistack.cua', routes:{fetch},
    scope:{getSnapshot: () => scope, subscribe: () => () => {}} } as unknown as PluginUiSdk;
  const view = render(<CuaLiveTab sdk={sdk}/>);
  const state = await screen.findByTestId('cua-last-input');
  expect(state.textContent).toContain('Sketch');
  expect(state.textContent).toContain('24, 78');
  expect(state.textContent).toContain('Background');
  expect(state.textContent).toContain('Unverified');
  fireEvent.click(screen.getByRole('button', {name: 'Reset session input'}));
  await waitFor(() => expect(screen.queryByTestId('cua-last-input')).toBeNull());
  expect(cleared).toBe(true);
  view.unmount();
});

it('separates denied macOS grants from the saved input policy and leaves takeover reachable', async()=>{
  const navigate = vi.fn();
  const fetch = vi.fn(async(path:string)=>{
    if (path==='/status') return {connected:true,system_input_blocked:false};
    if (path==='/access/system') return {
      platform:'darwin', accessibility:'granted',screen_recording:'denied',helper_available:true,
      helper_error:'private details', responsible_process:{path:'/private/tool'},
    };
    return {target_id:'device-1', revision:2, can_control:true,manual:true,status:'running',blocked_by_other:false};
  });
  const snapshot={locale:'en',sessionId:null};
  const sdk={routes:{fetch},ui:{navigate},scope:{getSnapshot:()=>snapshot,subscribe:()=>()=>{}}} as unknown as PluginUiSdk;
  render(<CuaLiveTab sdk={sdk}/>);
  expect(await screen.findByText('Screen Recording · Not authorized')).toBeTruthy();
  expect(screen.queryByText(/private/)).toBeNull();
  expect(screen.getByRole('button',{name:'Take over now'})).toBeTruthy();
  fireEvent.click(screen.getByRole('button',{name:'Check permissions'}));
  expect(navigate).toHaveBeenCalledWith('agistack.cua:computer-use');
});

it('reports an unavailable helper without suggesting unrelated OS grant changes', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path === '/status') return {connected:false};
    if (path === '/access/system') return {
      platform:'darwin', helper_available:false, helper_error:'private diagnostic',
      accessibility:'unknown', screen_recording:'unknown', capture_available:false,
    };
    return {target_id:'fixture', revision:1, can_control:true, manual:true, status:'running'};
  });
  const snapshot = {locale:'en', sessionId:null};
  const sdk = {routes:{fetch}, scope:{getSnapshot:()=>snapshot, subscribe:()=>()=>{}}} as unknown as PluginUiSdk;
  const {container} = render(<CuaLiveTab sdk={sdk}/>);
  expect(await screen.findByText('The desktop helper is unavailable.')).toBeTruthy();
  expect(container.textContent).not.toMatch(/private|Screen Recording|Accessibility/);
});
