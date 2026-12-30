import '@testing-library/jest-dom/vitest';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { TeamBoardPanel, TeamBoardView } from './TeamBoardPanel';

import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';

describe('TeamBoardPanel', () => {
  it('renders 4-column DAG board, summary counts, and filters by blocked/scoped', () => {
    const tasks: TeamTaskDto[] = [
      {
        id: 't-1',
        subject: 'Audit SQLite WAL fork',
        description: 'Verify zero-copy isolation',
        status: 'completed',
        owner_id: 'w-1',
        owner_name: 'rust-1',
        blocked_by: [],
        write_scopes: ['crates/storage-sqlite/**'],
        revision: 3,
      },
      {
        id: 't-2',
        subject: 'Run CI bundle budget gate',
        description: 'Confirm gzipped JS stays below 500 KB',
        status: 'pending',
        owner_id: null,
        owner_name: null,
        blocked_by: ['t-1', 't-3'],
        write_scopes: [],
        revision: 1,
      },
      {
        id: 't-3',
        subject: 'Apply Obsidian Precision tokens',
        description: 'Refactor CSS tokens and panels',
        status: 'in_progress',
        owner_id: 'w-2',
        owner_name: 'ui-2',
        blocked_by: [],
        write_scopes: ['apps/web/src/styles/**'],
        revision: 2,
      },
    ];

    render(<TeamBoardPanel tasks={tasks} />);

    expect(screen.getByText('3 tasks')).toBeInTheDocument();
    expect(screen.getByText('1 active')).toBeInTheDocument();
    expect(screen.getByText('1 blocked')).toBeInTheDocument();
    expect(screen.getByText('1 completed')).toBeInTheDocument();
    expect(screen.getByText('0 ready')).toBeInTheDocument();
    expect(screen.getByText('Waiting for Apply Obsidian Precision tokens (ui-2)')).toBeInTheDocument();
    expect(screen.getByText('Assigned to ui-2')).toBeInTheDocument();
    expect(screen.getByText('Unassigned')).toBeInTheDocument();
    expect(screen.queryByText(/rev 2/)).toBeNull();
    expect(screen.getByText('Can edit apps/web/src/styles/**')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Blocked' }));
    expect(screen.getByText('Run CI bundle budget gate')).toBeInTheDocument();
    expect(screen.queryByText('Apply Obsidian Precision tokens')).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Write Scopes' }));
    expect(screen.getByText('Apply Obsidian Precision tokens')).toBeInTheDocument();
    expect(screen.queryByText('Run CI bundle budget gate')).not.toBeInTheDocument();

    const inspectButtons = screen.getAllByRole('button', { name: 'Inspect details' });
    fireEvent.click(inspectButtons[0]);
    expect(screen.getByTestId('team-task-detail-t-3')).toBeInTheDocument();
    expect(screen.getByText(/#t-2 Run CI bundle budget gate/)).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Cancel subagent' })).toBeNull();
  });
});

const user = {tenant_id:'tenant',user_id:'user',project_id:'project',role:'member',email:'',auth_method:'jwt'};

it('only offers an assignment with a session and both read and write access', () => {
  const {sdk,setScope} = createTestUiSdk('agistack.subagent-team');
  const view = render(<TeamBoardView sdk={sdk}/>);
  expect(screen.queryByRole('button',{name:'Prepare assignment'})).toBeNull();
  sdk.auth.getPrincipal = () => ({...user, permissions:['agistack.agent-runtime:*']});
  view.rerender(<TeamBoardView sdk={sdk}/>);
  expect(screen.getByText(/Open a chat/)).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:'Prepare assignment'})).toBeNull();
  sdk.auth.getPrincipal = () => ({...user, permissions:['agistack.agent-runtime:read']});
  act(() => setScope({sessionId:'s1'}));
  expect(screen.getByText('No team tasks yet.')).toBeInTheDocument();
  expect(screen.queryByRole('button',{name:'Prepare assignment'})).toBeNull();
  sdk.auth.getPrincipal = () => ({...user, permissions:[]});
  view.rerender(<TeamBoardView sdk={sdk}/>);
  expect(screen.getByText('You do not have access to team tasks.')).toBeInTheDocument();
});

it('edits a session-local assignment without dispatching it or carrying it over to another session', async () => {
  const fetch = vi.fn();
  const execute = vi.fn();
  const {sdk,setScope} = createTestUiSdk('agistack.subagent-team',{
    scope:{sessionId:'s1'}, fetch, commands:{available:()=>true,execute},
  });
  sdk.auth.getPrincipal = () => ({...user, permissions:['agistack.agent-runtime:*']});
  const saveDraft = vi.fn(async () => {});
  const open = vi.fn(() => ({load:async()=>({draft:'',operations:[]}),saveDraft}));
  Object.assign(sdk,{drafts:{open}});
  render(<TeamBoardView sdk={sdk}/>);
  const prepare = () => fireEvent.click(screen.getByRole('button',{name:'Prepare assignment'}));
  prepare();
  await waitFor(()=>expect(screen.getByRole('textbox',{name:'Assignment draft'})).toBeEnabled());
  const input = () => screen.getByRole('textbox',{name:'Assignment draft'});
  expect((input() as HTMLTextAreaElement).value).toContain('Please assign');
  fireEvent.change(input(),{target:{value:'my first assignment'}});
  await waitFor(()=>expect(saveDraft).toHaveBeenCalledOnce());
  fireEvent.click(screen.getByRole('button',{name:'Hide draft'}));
  expect(screen.queryByRole('textbox')).toBeNull();
  prepare();
  expect(input()).toHaveValue('my first assignment');
  fireEvent.click(screen.getByRole('button',{name:'Copy draft'}));
  expect(await screen.findByText(/Copy the selected text/)).toBeInTheDocument();
  expect(input()).toHaveFocus();
  act(()=>setScope({sessionId:'s2'}));
  expect(screen.queryByRole('textbox')).toBeNull();
  prepare();
  await waitFor(()=>expect(input()).toBeEnabled());
  expect(input()).not.toHaveValue('my first assignment');
  expect(new Set(open.mock.calls.map(call => JSON.stringify(call))).size).toBe(2);
  expect(fetch).not.toHaveBeenCalled();
  expect(execute).not.toHaveBeenCalled();
});

it('navigates to real dependencies and session records without editing or starting work', () => {
  const row = { id: 'child', subject: 'Review', status: 'pending', blocked_by: ['parent', 'missing'],
    owner_id: null, owner_name: null, revision: 2, description: '', write_scopes: [] };
  const fetch = vi.fn();
  const { sdk } = createTestUiSdk('agistack.subagent-team', { fetch,
    scope: { sessionId: 'mine', projections: { team_tasks: [row, { ...row, id: 'parent', subject: 'Build', blocked_by: [] }] } },
    ui: { SessionRecords: ({ sessionId }) => <span>Links for {sessionId}</span> } });
  sdk.auth.getPrincipal = () => ({ ...user, permissions: ['agistack.agent-runtime:read'] });
  render(<TeamBoardView sdk={sdk} />);
  fireEvent.click(screen.getByText('Review').closest('article')!.querySelector('button')!);
  expect(screen.getByText('Links for mine')).toBeVisible();
  expect(screen.queryByRole('button', { name: /missing/ })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: /Build/ }));
  expect(screen.getByTestId('team-task-detail-parent')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: /Review/ }));
  expect(screen.getByTestId('team-task-detail-child')).toBeVisible();
  expect(fetch).not.toHaveBeenCalled();
});

it('preserves inspected task selection when blocked filter hint toggles without remounting', () => {
  const tasks: TeamTaskDto[] = [
    {
      id: 't-keep',
      subject: 'Keep detail open',
      description: 'Should survive blocked toggle',
      status: 'in_progress',
      owner_id: 'w-1',
      owner_name: 'agent-1',
      blocked_by: [],
      write_scopes: [],
      revision: 1,
    },
    {
      id: 't-blk',
      subject: 'Blocked task',
      description: 'Waiting',
      status: 'blocked',
      owner_id: null,
      owner_name: null,
      blocked_by: ['t-keep'],
      write_scopes: [],
      revision: 1,
    },
  ];
  const { rerender } = render(<TeamBoardPanel tasks={tasks} blocked={false} />);
  fireEvent.click(screen.getAllByRole('button', { name: 'Inspect details' })[0]);
  expect(screen.getByTestId('team-task-detail-t-keep')).toBeVisible();
  rerender(<TeamBoardPanel tasks={tasks} blocked={true} />);
  expect(screen.getByTestId('team-task-detail-t-keep')).toBeVisible();
  expect(screen.getByRole('button', { name: 'Blocked' })).toHaveAttribute('aria-pressed', 'true');
});

