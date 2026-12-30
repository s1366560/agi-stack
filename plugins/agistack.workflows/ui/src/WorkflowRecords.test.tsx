import '@testing-library/jest-dom/vitest';
import { useLayoutEffect } from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { workflowTestSdk } from './testSdk';
import { WorkflowPanel } from './WorkflowPanel';
import { WorkflowProvider } from './WorkflowProvider';

afterEach(cleanup);
const hostRuntime = { notify: vi.fn(), navigate: vi.fn(), setConnectionStatus: vi.fn(),
  setRuntimeError: vi.fn(), setActiveScopeKey: vi.fn() };

it('opens the current session history by label, verifies its ID and only shows manual entry and YAML on demand', async () => {
  const run = { session_id: 'mine', workflow_id: 'wf', run_id: 'id/9', status: 'completed', steps: [] };
  const fetch = vi.fn(async (path: string, _init?: RequestInit) => {
    if (path.includes('run_id=')) return run;
    if (path.startsWith('/runs?')) return [run, { ...run, run_id: 'foreign', session_id: 'other' }];
    return [{ id: 'wf', name: 'Review build', step_count: 1 }];
  });
  const { sdk } = workflowTestSdk({ fetch, scope: { sessionId: 'mine' },
    ui: { SessionRecords: ({ sessionId }) => <span>Links for {sessionId}</span> } });
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  const review = await screen.findByRole('button', { name: 'Review' });
  expect(review.closest('.worktree-row')).toHaveTextContent('Review build');
  expect(screen.queryByText(/foreign/)).toBeNull();
  expect(screen.getByLabelText('Workflow run ID')).not.toBeVisible();
  expect(screen.getByText(/\.yaml/)).not.toBeVisible();
  fireEvent.click(review);
  expect(await screen.findByText('Links for mine')).toBeVisible();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(expect.arrayContaining([
    '/runs?limit=20&session_id=mine', '/workflows?session_id=mine&run_id=id%2F9',
  ]));
  expect(fetch.mock.calls.every(([, init]) => !init?.method)).toBe(true);
  fireEvent.click(screen.getByText('Advanced options'));
  expect(screen.getByLabelText('Workflow run ID')).toBeVisible();
  expect(screen.getByLabelText('Workflow run ID')).toHaveValue('id/9');
  expect(screen.getByText(/\.yaml/)).toBeVisible();
});

it('restores only the selected run on return, rereads it without writes and clears the link on a session change', async () => {
  const run = { session_id: 'mine', workflow_id: 'wf', run_id: 'id/9', status: 'completed', steps: [] };
  const fetch = vi.fn(async (path: string, _init?: RequestInit) => {
    if (path.includes('run_id=')) return run;
    if (path.startsWith('/runs?')) return [run];
    return [{ id: 'wf', name: 'Review build', step_count: 1 }];
  });
  const { sdk, setScope } = workflowTestSdk({ fetch, scope: { sessionId: 'mine' },
    ui: { SessionRecords: ({ onOpen }) => <button onClick={onOpen}>Other records</button> } });
  const surface = (show: boolean) =>
    <WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}>{show && <WorkflowPanel />}</WorkflowProvider>;
  const view = render(surface(true));
  fireEvent.click(await screen.findByRole('button', { name: 'Review' }));
  fireEvent.click(await screen.findByText('Other records'));
  view.rerender(surface(false));
  view.rerender(surface(true));
  fireEvent.click(await screen.findByText('Other records'));
  view.rerender(surface(false));
  act(() => setScope({ sessionId: 'other' }));
  view.rerender(surface(true));
  await screen.findByText('Review build');
  expect(screen.queryByText('Other records')).toBeNull();
  expect(fetch.mock.calls.filter(([path]) => path.includes('run_id='))).toEqual([
    ['/workflows?session_id=mine&run_id=id%2F9', undefined],
    ['/workflows?session_id=mine&run_id=id%2F9', undefined],
  ]);
  expect(fetch.mock.calls.every(([, init]) => !init?.method)).toBe(true);
});

it('does not lose the next history read when a previous session is still loading', async () => {
  let finish!: (rows: unknown[]) => void;
  const run = { workflow_id: 'wf', run_id: 'recent', status: 'completed', steps: [] };
  const fetch = vi.fn(async (path: string) => {
    if (!path.startsWith('/runs?')) return [];
    if (path.endsWith('=first')) return new Promise(resolve => { finish = resolve; });
    return [{ ...run, session_id: 'next' }];
  });
  const { sdk, setScope } = workflowTestSdk({ fetch, scope: { sessionId: 'first' },
    ui: { SessionRecords: () => null } });
  render(<WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}><WorkflowPanel /></WorkflowProvider>);
  act(() => setScope({ sessionId: 'next' }));
  expect(await screen.findByText(/recent ·/)).toBeVisible();
  await act(async () => finish([{ ...run, session_id: 'first', run_id: 'old' }]));
  expect(screen.queryByText(/old ·/)).toBeNull();
});

it('keeps a fast navigation request for the next visit until the editor remounts', async () => {
  const run = { session_id:'mine', workflow_id:'wf', run_id:'id/9', status:'completed', steps:[] };
  const detail = vi.fn(async () => run);
  const fetch = async (path:string) => {
    if (path.includes('run_id=')) return detail();
    if (path.startsWith('/runs?')) return [run];
    return [{id:'wf', name:'Build', step_count:1}];
  };
  let leaving = false;
  function Related({onOpen}:{onOpen?:()=>void}) {
    // Navigate as soon as controls are interactive, before passive effects flush.
    useLayoutEffect(() => {
      if (!leaving) {
        leaving = true;
        onOpen?.();
      }
    }, []);
    return <span>Related records</span>;
  }
  const {sdk} = workflowTestSdk({fetch,scope:{sessionId:'mine'},ui:{SessionRecords:Related}});
  const surface = (show:boolean) =>
    <WorkflowProvider sdk={sdk} hostRuntime={hostRuntime}>{show && <WorkflowPanel />}</WorkflowProvider>;
  const page = render(surface(true));
  const review = await screen.findByRole('button',{name:'Review'});
  await act(async () => { fireEvent.click(review); });
  expect(detail).toHaveBeenCalledOnce();
  page.rerender(surface(false));
  page.rerender(surface(true));
  expect(await screen.findByText('Related records')).toBeVisible();
  expect(detail).toHaveBeenCalledTimes(2);
});
