import '@testing-library/jest-dom/vitest';
import { afterEach, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { scheduleTestSdk } from './scheduleTestSdk';
import { SchedulesPanel } from './SchedulesPanel';

afterEach(cleanup);
const button = (name: string) => screen.getByRole('button', {name});

it('requires a time and creates a one-off schedule by default', async () => {
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path.endsWith('action=preview')) return {
      scope_id:'tenant:default', time_zone:JSON.parse(String(init?.body)).time_zone,
      anchor_ms:1, next_fire_at_ms:60001, session_created_at_ms:null,
    };
    return path.endsWith('action=create') ? {id:'once'} : [];
  });
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk}/>);
  expect(screen.getByLabelText('kind')).toHaveValue('at');
  expect(screen.queryByRole('alert')).toBeNull();
  await waitFor(() => expect(screen.getByLabelText('Schedule title')).toBeEnabled());
  fireEvent.change(screen.getByLabelText('Schedule title'), {target:{value:'Review'}});
  fireEvent.change(screen.getByLabelText('Task instructions'), {target:{value:'Check progress'}});
  expect(button('Create')).toBeDisabled();
  const timestamp = '2037-08-01T10:00';
  fireEvent.change(screen.getByLabelText('Schedule time or interval'), {target:{value:timestamp}});
  await waitFor(() => expect(button('Create')).toBeEnabled());
  fireEvent.click(button('Create'));
  await waitFor(() => expect(screen.getByLabelText('Schedule title')).toHaveValue(''));
  const created = fetch.mock.calls.filter(([path]) => path.endsWith('action=create'));
  expect(created).toHaveLength(1);
  expect(JSON.parse(String(created[0][1]?.body)).timing).toEqual({kind: 'at', timestamp});
  expect(screen.getByLabelText('Schedule time or interval')).toHaveValue('');
});

it('confirms stopping only future runs and never offers another stop on inactive rows', async () => {
  let active = true;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (init?.method === 'DELETE') { active = false; return {cancelled:true}; }
    return path.startsWith('/schedules?scope=') ? [
      { id: 'one', title: 'Check logs', kind: 'every', active, next_fire_at_ms: 1234 },
      { id: 'old', title: 'Finished', kind: 'at', active:false, next_fire_at_ms:null },
    ] : [];
  });
  const {sdk} = scheduleTestSdk({fetch});
  render(<SchedulesPanel sdk={sdk}/>);
  await screen.findByText('Finished');
  expect(screen.queryByText('paused')).toBeNull();
  const stop = button('Stop future runs');
  const writes = () => fetch.mock.calls.filter(([, init]) => init?.method === 'DELETE');
  fireEvent.click(stop);
  expect(screen.getByText(/already started/i)).toBeVisible();
  expect(button('Keep schedule')).toHaveFocus();
  fireEvent.click(button('Keep schedule'));
  expect(button('Stop future runs')).toHaveFocus();
  fireEvent.click(button('Stop future runs'));
  fireEvent.keyDown(button('Confirm stop'), {key:'Escape'});
  expect(button('Stop future runs')).toHaveFocus();
  expect(writes()).toHaveLength(0);
  fireEvent.click(button('Stop future runs'));
  await act(async () => {fireEvent.click(button('Confirm stop'));});
  expect(writes()).toHaveLength(1);
  expect(writes()[0][0]).toBe('/schedules/one');
  expect(screen.queryByRole('button', {name: 'Stop future runs'})).toBeNull();
});

it('does not claim schedules are empty after a failed read', async () => {
  const {sdk} = scheduleTestSdk({fetch: async path => {
    if (path.startsWith('/schedules?scope=')) throw Error('offline');
    return [];
  }});
  render(<SchedulesPanel sdk={sdk}/>);
  await screen.findByText('Could not load schedules.');
  expect(screen.queryByText(/No active schedules|0 registered/)).toBeNull();
});

it('keeps schedule details but removes editing, supervision and pending confirmations on revocation', async () => {
  const fetch = vi.fn(async (path:string, _init?:RequestInit) => {
    if (path.includes('review=1')) return [{ schedule_id:'Run A', due_ms:12, session_id:'s',
      status:'awaiting_user', operation_id:'op', revision:2, actions:['guide','end_task'] }];
    return path.includes('scope=') ? [{ id:'one', title:'Daily notes', active:true, next_fire_at_ms:null }] : [];
  });
  const host = scheduleTestSdk({ fetch });
  const principal = host.sdk.auth.getPrincipal()!;
  render(<SchedulesPanel sdk={host.sdk}/>);
  fireEvent.click(await screen.findByText('Stop future runs'));
  const confirm = button('Confirm stop');
  expect(screen.getByLabelText('Task instructions')).toBeVisible();
  fetch.mockClear();
  host.sdk.auth.getPrincipal = () => ({...principal, permissions:['agistack.orchestration:read']});
  await act(async () => host.setScope({capabilityGeneration:3}));
  expect(await screen.findByText('Daily notes')).toBeVisible();
  expect(screen.getByText(/Run A/)).toBeVisible();
  expect(screen.queryByLabelText('Task instructions')).toBeNull();
  expect(screen.queryByText('Stop future runs')).toBeNull();
  expect(screen.queryByText('Confirm stop')).toBeNull();
  expect(screen.queryByRole('textbox')).toBeNull();
  fireEvent.click(confirm);
  expect(fetch.mock.calls.every(([,init]) => (init?.method ?? 'GET') === 'GET')).toBe(true);
});
