import '@testing-library/jest-dom/vitest';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { task } from './fixtures';
import { StopTaskButton } from './StopButtons';

afterEach(cleanup);

it('confirms cascading stops and invalidates the confirmation if the displayed task changes', () => {
  const parent = task({ task_id: 'parent', state: 'running', revision: 1 });
  const child = task({ task_id: 'child', parent_task_id: 'parent', state: 'running' });
  const onStop = vi.fn();
  const view = render(<StopTaskButton task={parent} tasks={[parent, child]} stopping={false} onStop={onStop} />);
  fireEvent.click(screen.getByRole('button', { name: 'Stop task' }));
  expect(screen.getByRole('dialog', { name: 'Stop this task and its subtasks?' })).toBeVisible();
  expect(onStop).not.toHaveBeenCalled();
  view.rerender(<StopTaskButton task={child} tasks={[child]} stopping={false} onStop={onStop} />);
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(onStop).not.toHaveBeenCalled();
});

it('continues only after explicit confirmation when an active subtask is affected', () => {
  const parent = task({ task_id: 'parent', state: 'running' });
  const child = task({ task_id: 'child', parent_task_id: 'parent', state: 'running' });
  const onStop = vi.fn();
  render(<StopTaskButton task={parent} tasks={[parent, child]} stopping={false} onStop={onStop} />);
  fireEvent.click(screen.getByRole('button', { name: 'Stop task' }));
  const dialog = within(screen.getByRole('dialog'));
  fireEvent.click(dialog.getByRole('button', { name: 'Stop task' }));
  expect(onStop).toHaveBeenCalledOnce();
});
