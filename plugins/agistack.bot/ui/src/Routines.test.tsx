import '@testing-library/jest-dom/vitest';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { task } from './fixtures';
import { draftBot, type BotClient } from './client';
import { ConsoleRoutinesPanel } from './TeamConsoleRoutines';
import { Routines } from './Routines';
import type { BotRoutine } from '@agistack/bot-contracts/generated/BotRoutine';
import type { BotRoutineControl } from '@agistack/bot-contracts/generated/BotRoutineControl';
import type { BotRun } from '@agistack/bot-contracts/generated/BotRun';

const routine: BotRoutine = {
  id: 'r', name: 'Week in review', version: 4, conversation_id: 'bot:host',
  report: true, enabled: false, objective: '', schedule: { kind: 'weekly', weekdays: [1], time: '09:00', time_zone: 'UTC' },
  next_run_at: null, exhausted: false, last_error: '',
};

function setup(items: BotRoutine[] = [], runs: BotRun[] = [], conflict?: BotRoutine) {
  const { sdk } = createTestUiSdk('agistack.bot');
  const inspect = vi.fn();
  const refresh = vi.fn();
  const writes: BotRoutine[] = [];
  const controls: BotRoutineControl[] = [];
  const tasks = [task({ routine_id: 'r', state: 'completed' })];
  const pages: string[] = [];
  vi.spyOn(sdk.routes, 'fetch').mockImplementation(async (path, init) => {
    if (path.startsWith('/runs?')) {
      pages.push(path);
      const before = new URL(path, 'http://localhost').searchParams.get('before');
      return runs.filter(row => !before || row.seq < Number(before)).slice(0, 20);
    }
    switch (path) {
      case '/routines': return items;
      case '/routines/save': {
        const saved = JSON.parse(String(init?.body));
        writes.push(saved);
        if (conflict && writes.length === 1) {
          items = [conflict];
          throw Object.assign(new Error('private remote error'), { status: 409 });
        }
        items = [{ ...saved, id: 'new', version: 1 }];
        return items[0];
      }
      case '/routines/control': {
        const command = JSON.parse(String(init?.body));
        controls.push(command);
        const enabled = command.action === 'resume';
        items = [{ ...items[0], enabled, version: items[0].version + 1, next_run_at: enabled ? Date.now() : null }];
        return items[0];
      }
      default: throw new Error('Unexpected path ' + path);
    }
  });
  render(<Routines sdk={sdk} conversation="bot:host" tasks={tasks} data={{revision:1,bots:[{ ...draftBot(), id:'host', name:'Host' }],rooms:[],messages:[],tasks}}
    inspect={inspect} refresh={refresh} />);
  return { writes, controls, inspect, refresh, tasks, pages };
}

describe('Personal Bot routines', () => {
  it('opens directly on a disabled routine for this chat without submitting a message', async () => {
    const { sdk } = createTestUiSdk('agistack.bot');
    const fetch = vi.spyOn(sdk.routes,'fetch').mockResolvedValue([]);
    render(<Routines sdk={sdk} conversation="bot:host" tasks={[]} data={{revision:1,bots:[],rooms:[],messages:[],tasks:[]}}
      inspect={vi.fn()} refresh={vi.fn()} controlledOpen startCreating hideTrigger />);
    expect(await screen.findByLabelText('Name')).toBeVisible();
    expect(screen.getByLabelText('Enable on save')).not.toBeChecked();
    expect(fetch.mock.calls.every(([path]) => path === '/routines')).toBe(true);
  });

  it('configures daily and weekly reports with automation off by default', async () => {
    const { writes, refresh } = setup();
    fireEvent.click(await screen.findByRole('button', {name: /Routines/}));
    const view = within(await screen.findByRole('dialog'));
    fireEvent.click(view.getByText('New report'));
    expect(view.getByLabelText('Enable on save')).not.toBeChecked();
    expect(view.getByLabelText('Frequency')).toHaveValue('daily');
    fireEvent.change(view.getByLabelText('Frequency'), { target: { value: 'weekly' } });
    fireEvent.click(view.getByRole('button', {name: 'Wed'}));
    fireEvent.change(view.getByLabelText('Time zone'), { target: { value: 'Asia/Shanghai' } });
    fireEvent.change(view.getByLabelText('Name'), { target: { value: 'Progress notes' } });
    expect(view.getByLabelText('Routine preview')).toHaveTextContent(/Host.*Weekly.*Mon.*Wed.*09:00.*Asia\/Shanghai.*Paused/);
    fireEvent.click(view.getByText('Save'));
    await view.findByText('Progress notes');
    expect(writes).toMatchObject([{name:'Progress notes',report:true, enabled:false,conversation_id:'bot:host',
      schedule:{kind:'weekly', weekdays:[1,3],time_zone:'Asia/Shanghai'}}]);
    expect(refresh).toHaveBeenCalledOnce();
  });

  it('keeps local edits on version conflict and requires review before retrying against the latest routine', async () => {
    const latest = { ...routine, version: 5, name: 'Team update', objective: 'Server focus', enabled: true };
    const { writes } = setup([routine], [], latest);
    fireEvent.click(await screen.findByRole('button', {name:/Routines/}));
    const view = within(await screen.findByRole('dialog'));
    fireEvent.click(await view.findByText('Edit'));
    fireEvent.change(view.getByLabelText('Name'), { target: { value: 'Local draft' } });
    fireEvent.click(view.getByText('Save'));
    await view.findByText('Team update');
    expect(view.getByLabelText('Name')).toHaveValue('Local draft');
    expect(view.getByText('Save')).toBeDisabled();
    expect(writes).toHaveLength(1);
    fireEvent.click(view.getByText('Apply my edits to the latest version'));
    expect(view.getByLabelText('Name')).toHaveValue('Local draft');
    expect(view.getByLabelText('Report focus (optional)')).toHaveValue('Server focus');
    expect(view.getByLabelText('Enable on save')).toBeChecked();
    expect(writes).toHaveLength(1);
    fireEvent.click(view.getByText('Save'));
    await view.findByText('Local draft');
    expect(writes[1]).toMatchObject({ name: 'Local draft', objective: 'Server focus', version: 5, enabled: true });
  });

  it('controls a versioned routine and opens its actual run, isolated by conversation', async () => {
    const { controls, inspect, tasks } = setup([routine, {...routine, conversation_id:'room:outside',id:'other',name:'Elsewhere'}]);
    fireEvent.click(await screen.findByRole('button',{name:/Routines/}));
    const view = within(await screen.findByRole('dialog'));
    fireEvent.click(await view.findByText('Resume'));
    expect(view.queryByText('Elsewhere')).toBeNull();
    await view.findByText('Pause');
    expect(controls).toEqual([{id:'r',version:4,action:'resume'}]);
    fireEvent.click(view.getByText('Run now'));
    await view.findByText('Resume');
    expect(controls[1]).toEqual({id:'r',version:5,action:'run'});
    fireEvent.click(view.getByText(/Run history/));
    await act(async () => { fireEvent.click(view.getByText('Completed')); });
    expect(inspect).toHaveBeenCalledWith(tasks[0]);
  });

  it('saves the exact calendar rule and requires explicit enablement', async () => {
    const { writes } = setup();
    fireEvent.click(await screen.findByRole('button', {name:/Routines/}));
    const view=within(await screen.findByRole('dialog'));
    fireEvent.click(view.getByText('New routine'));
    fireEvent.change(view.getByLabelText('Name'),{target:{value:'Monthly review'}});
    fireEvent.change(view.getByLabelText('Instructions'),{target:{value:'Review files'}});
    fireEvent.change(view.getByLabelText('Frequency'),{target:{value:'monthly'}});
    fireEvent.change(view.getByLabelText('Day of month'),{target:{value:'26'}});
    fireEvent.click(view.getByLabelText('Enable on save'));
    fireEvent.click(view.getByText('Save'));
    await view.findByText('Monthly review');
    expect(writes).toMatchObject([{report:false,enabled:true,schedule:{kind:'monthly',day:26}}]);
  });

  it('merges archived pages with live status and opens read-only details for older runs', async () => {
    const archived: BotRun[] = Array.from({length:21}, (_, index) => ({
      seq: 101 - index,
      task: task({task_id: index ? 'archived-' + index : 'task', routine_id: 'r', created_at: 101 - index,
        state: index === 20 ? 'cancelled' : 'failed', result: 'Archived report ' + index}),
    }));
    const { pages, inspect } = setup([routine], archived);
    fireEvent.click(await screen.findByRole('button', {name:/Routines/}));
    const view = within(await screen.findByRole('dialog'));
    const summary = await view.findByText(/Run history/);
    expect(pages).toEqual([]);
    fireEvent.click(summary);
    const next = await view.findByText('Older runs');
    expect(pages).toEqual(['/runs?routine_id=r']);
    expect(view.getAllByText('Failed')).toHaveLength(19);
    expect(view.getAllByText('Completed')).toHaveLength(1);
    fireEvent.click(next);
    fireEvent.click(await view.findByText('Cancelled'));
    expect(pages[1]).toBe('/runs?routine_id=r&before=82');
    expect(view.getByText('Archived report 20')).toBeVisible();
    expect(view.queryByText('Older runs')).toBeNull();
    expect(inspect).not.toHaveBeenCalled();
  });
});

it('keeps the chosen Bot on a changing team and reads its saved version in chat', async () => {
  const { sdk } = createTestUiSdk('agistack.bot');
  const bot = { ...draftBot(), id: 'host', name: 'Host' };
  const data = { revision: 1, bots: [bot], rooms: [], tasks: [], messages: [] };
  const items: BotRoutine[] = [];
  const fetch = vi.spyOn(sdk.routes, 'fetch').mockImplementation(async (path, init) => {
    if (path === '/routines') return [...items];
    if (path !== '/routines/save') throw new Error('Unexpected path ' + path);
    const saved = { ...JSON.parse(String(init?.body)), version: 9, id: 'r-9' };
    items.push(saved);
    return saved;
  });
  const client = { getLocale: () => 'en', refresh: vi.fn() } as unknown as BotClient;
  const props = { sdk, client, data, onClose: vi.fn(), onSelectConversation: vi.fn() };
  const { rerender } = render(<ConsoleRoutinesPanel {...props} />);
  fireEvent.click(await screen.findByText('New report'));
  expect(screen.getByLabelText('Conversation')).toHaveValue('bot:host');
  expect(within(screen.getByLabelText('Frequency')).getAllByRole('option')).toHaveLength(2);
  fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Check-in' } });
  rerender(<ConsoleRoutinesPanel {...props} data={{ ...data, revision: 2, bots: [{ ...bot, id: 'other' }] }} />);
  expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
  expect(screen.getByLabelText('Conversation')).not.toHaveValue('bot:other');
  rerender(<ConsoleRoutinesPanel {...props} data={{ ...data, revision: 3 }} />);
  fireEvent.click(screen.getByRole('button', { name: 'Save' }));
  await screen.findByText('Check-in');
  expect(items).toMatchObject([{ conversation_id: 'bot:host', enabled: false }]);
  rerender(<Routines sdk={sdk} conversation="bot:host" data={data} tasks={[]} inspect={vi.fn()}
    refresh={vi.fn()} controlledOpen hideTrigger />);
  fireEvent.click(await screen.findByText('Edit'));
  expect(screen.getByLabelText('Name')).toHaveValue('Check-in');
  fireEvent.click(screen.getByText('Save'));
  await waitFor(() => expect(items).toHaveLength(2));
  expect(JSON.parse(String(fetch.mock.calls.filter(([p]) => p === '/routines/save')[1][1]?.body)))
    .toMatchObject({ id: 'r-9', version: 9, report: true, conversation_id: 'bot:host' });
});
