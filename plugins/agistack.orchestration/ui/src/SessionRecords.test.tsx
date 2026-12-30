import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { scheduleTestSdk } from './scheduleTestSdk';
import { SchedulesPanel } from './SchedulesPanel';

afterEach(cleanup);

const jobsTab = 'Background Jobs';
const goalTab = 'Session Goal';
const open = (name: string) => fireEvent.click(screen.getByRole('tab', { name }));

it('does not request records or show refresh actions without a session', async () => {
  const fetch = vi.fn(async (_path: string) => []);
  const { sdk } = scheduleTestSdk({ fetch });
  render(<SchedulesPanel sdk={sdk} />);
  expect(await screen.findByText('No active schedules registered.')).toBeVisible();
  for (const tab of [jobsTab, goalTab]) {
    open(tab);
    expect(screen.getByText(/Select a session/)).toBeVisible();
    expect(screen.queryByRole('button', {name: /Refresh (jobs|goal)/})).toBeNull();
  }
  expect(fetch.mock.calls.filter(([path]) => /^\/(jobs|goals)/.test(path))).toEqual([]);
});

it.each([
  [goalTab, 'Refresh goal', 'No goal has been set for the active session.', null],
  [jobsTab, 'Refresh jobs', 'No background jobs recorded for this session.', []],
] as const)('only shows an empty %s after a confirmed empty read', async (tab, refresh, empty, response) => {
  let finish!: (v: unknown) => void;
  let reply: unknown = new Promise(resolve => { finish = resolve; });
  const fetch = vi.fn(async (path: string) => {
    if (path !== '/goals/s' && path !== '/jobs?session_id=s') return [];
    if (typeof reply === 'number') throw Object.assign(Error('private'), {status: reply});
    return reply;
  });
  const {sdk} = scheduleTestSdk({scope: {sessionId: 's'}, fetch});
  render(<SchedulesPanel sdk={sdk} />);
  open(tab);
  expect(screen.queryByText(empty)).toBeNull();
  await act(async () => finish({}));
  expect(screen.getByRole('alert')).toHaveTextContent(/Could not load/);
  for (const code of [403, 404, 503]) {
    reply = code;
    await act(async () => { fireEvent.click(screen.getByRole('button', {name: refresh})); });
    expect(screen.getByRole('alert')).toHaveTextContent(code === 403 ? /access/ : code === 404 ? /unavailable/ : /Could not load/);
    expect(screen.queryByText(empty)).toBeNull();
    expect(screen.queryByText('private')).toBeNull();
  }
  reply = response;
  fireEvent.click(screen.getByRole('button', {name: refresh}));
  expect(await screen.findByText(empty)).toBeVisible();
  expect(screen.queryByRole('alert')).toBeNull();
});

it('rejects records from another session without showing any label', async () => {
  const {sdk} = scheduleTestSdk({scope: {sessionId: 'my-session'}, fetch: async path =>
    path.startsWith('/jobs?session_id=') ? [{
      job_id:'id', session_id:'other', label:'private', status:'running',
      output_preview:'', created_at_ms:0, updated_at_ms:1,
    }] : []
  });
  render(<SchedulesPanel sdk={sdk} />);
  open(jobsTab);
  expect(await screen.findByRole('alert')).toHaveTextContent(/Could not load/);
  expect(screen.queryByText('private')).toBeNull();
});

it('unmounts unrelated forms on Goals and Jobs while keeping local-only input on return', async () => {
  const {sdk} = scheduleTestSdk({fetch:async()=>[]});
  const screenView = render(<SchedulesPanel sdk={sdk} />);
  await screen.findByText('No active schedules registered.');
  fireEvent.change(screen.getByLabelText('Task instructions'), {target:{value:'private draft'}});
  for (const tab of [goalTab, jobsTab]) {
    open(tab);
    expect(screenView.container.querySelector('.schedule-editor')).toBeNull();
    expect(screen.queryByText('New Civil-Time Schedule')).toBeNull();
  }
  await act(async () => open('Schedules'));
  expect(screen.getByLabelText('Task instructions')).toHaveValue('private draft');
});

it('uses host tab history without loading the schedule editor or list on a direct goal link', async () => {
  const navigate=vi.fn();
  const fetch=vi.fn(async (path:string)=>path.startsWith('/goals/') ? null : []);
  const {sdk}=scheduleTestSdk({scope:{sessionId:'s'},fetch,ui:{navigate}});
  const panel=(scheduleTab:'goals'|'jobs'|'schedules')=><SchedulesPanel sdk={sdk} params={{scheduleTab}}/>;
  const view=render(panel('goals'));
  expect(await screen.findByText('No goal has been set for the active session.')).toBeVisible();
  expect(fetch.mock.calls.map(([url])=>url)).toEqual(['/goals/s']);
  open(jobsTab);
  expect(navigate).toHaveBeenCalledWith('agistack.orchestration:schedules/jobs');
  view.rerender(panel('jobs'));
  expect(await screen.findByText('No background jobs recorded for this session.')).toBeVisible();
  view.rerender(panel('goals'));
  expect(screen.getByRole('tab',{name:goalTab})).toHaveAttribute('aria-selected','true');
  expect(screen.queryByLabelText('Task instructions')).toBeNull();
  open('Schedules');
  expect(navigate).toHaveBeenCalledWith('agistack.orchestration:schedules');
  view.rerender(panel('schedules'));
  expect(await screen.findByText('No active schedules registered.')).toBeVisible();
  expect(screen.getByLabelText('Task instructions')).toBeVisible();
  expect(navigate).toHaveBeenCalledTimes(2);
});

it('links only the verified current job without exposing its output or resubmitting', async () => {
  const fetch = vi.fn(async (path: string) => path.startsWith('/jobs?') ? [{
    job_id: 'server-job', session_id: 'mine', label: 'Check dependencies', status: 'completed',
    output_preview: 'No updates', created_at_ms: 0, updated_at_ms: 1,
  }] : []);
  const { sdk } = scheduleTestSdk({ scope: { sessionId: 'mine' }, fetch,
    ui: { SessionRecords: ({ sessionId }) => <span>Links for {sessionId}</span> } });
  render(<SchedulesPanel sdk={sdk} params={{scheduleTab: 'jobs'}} />);
  expect(await screen.findByText('Links for mine')).toBeVisible();
  const identifier = screen.getByText('server-job');
  expect(identifier).not.toBeVisible();
  fireEvent.click(screen.getByText('Check dependencies'));
  expect(identifier).toBeVisible();
  expect(screen.queryByText('No updates')).toBeNull();
  expect(fetch.mock.calls).toEqual([['/jobs?session_id=mine', undefined]]);
});
