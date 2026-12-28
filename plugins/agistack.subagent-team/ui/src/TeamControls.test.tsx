import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';
import type { TeamActionReceipt } from '@agistack/plugin-contracts/generated/TeamActionReceipt';
import { TeamControls } from './TeamControls';
import { TeamBoardView } from './TeamBoardPanel';

const task: TeamTaskDto = {
  id: 'a', owner_id: 'child', subject: 'Repair', description: '', status: 'in_progress',
  owner_name: 'worker', blocked_by: [], write_scopes: [], revision: 1,
};
const active: TeamActionReceipt = {
  owner_id: 'child', session_id: 'sid', task_id: 'a', revision: 1, status: 'running',
  attempt_id: 'child', descendants: 2, can_cancel: true, can_retry: false,
};
function setup(fetch: ReturnType<typeof vi.fn>, assigned = task) {
  const sdk = {
    routes: { fetch }, scope: { getSnapshot: () => ({ sessionId: 'sid' }) },
    auth: { getPrincipal: () => ({ permissions: ['*'] }) },
  } as unknown as PluginUiSdk;
  return render(<TeamControls sid="sid" sdk={sdk} task={assigned} zh={false} />);
}
afterEach(cleanup);

describe('Team controls', () => {
  it('mounts the action from the production board only for an authorized task', async () => {
    const fetch = vi.fn().mockResolvedValueOnce({ ...active, descendants: 0 })
      .mockResolvedValueOnce({ ...active, status: 'cancelled', descendants: 0, can_cancel: false });
    const snapshot = { locale: 'en', sessionId: 'sid', projections: { team_tasks: [task] } };
    function board(permissions: string[]) {
      const sdk = {
        routes: { fetch },
        scope: { getSnapshot: () => snapshot, subscribe: () => () => {} },
        auth: { getPrincipal: () => ({ permissions }) },
      } as unknown as PluginUiSdk;
      const view = render(<TeamBoardView sdk={sdk} />);
      fireEvent.click(screen.getByRole('button', { name: 'Inspect details' }));
      return view;
    }
    const viewer = board(['agistack.agent-runtime:read']);
    expect(screen.queryByText('Cancel subagent')).toBeNull();
    expect(fetch).not.toHaveBeenCalled();
    viewer.unmount();
    board(['*']);
    const button = await screen.findByText('Cancel subagent');
    fireEvent.click(button);
    fireEvent.click(button);
    expect(await screen.findByText('Subagent stopped')).toBeTruthy();
    expect(fetch.mock.calls.filter(([, init]) => init?.method === 'POST')).toHaveLength(1);
  });

  it('confirms the subtree and waits for a stopped observation after cancellation', async () => {
    const fetch = vi.fn().mockResolvedValueOnce(active)
      .mockResolvedValueOnce({ ...active, status: 'cancelling', can_cancel: false })
      .mockResolvedValueOnce({ ...active, status: 'cancelled', can_cancel: false });
    setup(fetch);
    fireEvent.click(await screen.findByText('Cancel subagent'));
    expect(fetch).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByText('Confirm stop'));
    await screen.findByText('Stopping…');
    expect(JSON.parse(fetch.mock.calls[1][1].body)).toEqual({
      session_id: 'sid', task_id: 'a', owner_id: 'child', action: 'cancel',
      revision: 1, expected_attempt: 'child', expected_descendants: 2,
    });
    expect(screen.queryByText('Subagent stopped')).toBeNull();
    fireEvent(window, new Event('online'));
    expect(await screen.findByText('Subagent stopped')).toBeTruthy();
  });

  it('never retries a generic failure or a task with no owner', async () => {
    const fetch = vi.fn().mockResolvedValue({ ...active, can_cancel: false, status: 'failed' });
    setup(fetch, { ...task, owner_id: null }).unmount();
    setup(fetch, { ...task, status: 'blocked' }).unmount();
    expect(fetch).not.toHaveBeenCalled();
    setup(fetch);
    await screen.findByText('Subagent failed');
    expect(screen.queryByText('Retry task')).toBeNull();
  });

  it('reconciles a lost retry reply on the same task without sending it twice', async () => {
    const fetch = vi.fn()
      .mockResolvedValueOnce({ ...active, status: 'failed', descendants: 0, can_cancel: false, can_retry: true })
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValueOnce({ ...active, attempt_id: 'second', descendants: 0 });
    setup(fetch);
    const button = await screen.findByText('Retry task');
    fireEvent.click(button);
    fireEvent.click(button);
    expect(await screen.findByRole('alert')).toBeTruthy();
    fireEvent(window, new Event('online'));
    expect(await screen.findByText('Running')).toBeTruthy();
    expect(fetch.mock.calls.filter(([, init]) => init?.method === 'POST')).toHaveLength(1);
    expect(JSON.parse(fetch.mock.calls[1][1].body)).toMatchObject({ action: 'retry', expected_attempt: 'child' });
    expect(fetch.mock.calls[2][0]).toEqual(fetch.mock.calls[0][0]);
  });
});
