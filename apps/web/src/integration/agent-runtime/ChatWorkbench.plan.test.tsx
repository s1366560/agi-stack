import { render } from '@/integration/render';
import { PlanProvider, usePlan } from '@agistack/plan-todo-ui/provider';
import { useEffect } from 'react';
import { createPluginUiSdk } from '@/integration/packages';
import { act, fireEvent, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { ChatWorkbench } from '@/integration/views';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';

describe('ChatWorkbench', () => {
  afterEach(() => {
    act(() => {
      useSessionStore.getState().reset();
    });
  });

  it('renders Execute/Plan switcher, Plan Review approval card, and Live Todo checklist', async () => {
    let confirm!: () => void;
    const onChangeExecutionMode = vi.fn(() => new Promise<void>(resolve => { confirm = resolve; }));
    const onSend = vi.fn();
    const onApprovePlan = vi.fn();

    const store = useSessionStore.getState();
    store.setActiveSession('sess-plan');
    let planStatus = 'pending_approval';
    const plan = () => ({
      session_id: 'sess-plan',
      version: 2,
      title: 'Refactor Storage Layer',
      content_markdown: '1. Add local blob store\n2. Run cargo test',
      status: planStatus,
      updated_at_ms: 1700000000000,
    });
    const todos = [
      { id: 't1', content: 'Draft local blob store', status: 'completed' },
      { id: 't2', content: 'Wire API routes', status: 'in_progress' },
    ];
    const sdk = createPluginUiSdk('agistack.plan-todo', {
      getPrincipal: () => null, navigate: vi.fn(), notify: vi.fn(),
    });
    const routes = { ...sdk.routes, fetch: async <T,>(path: string) =>
      (path.endsWith('/plan') ? plan() : path.endsWith('/todos') ? todos : { mode: 'plan' }) as T };
    let refreshPlanRef: ((sid: string) => Promise<void>) | undefined;
    function Hydrate() {
      const { refreshTodos, refreshPlanAndMode } = usePlan();
      refreshPlanRef = refreshPlanAndMode;
      useEffect(() => {
        void refreshTodos('sess-plan');
        void refreshPlanAndMode('sess-plan');
      }, [refreshTodos, refreshPlanAndMode]);
      return null;
    }

    render(
      <PlanProvider sdk={{ ...sdk, routes }}>
        <Hydrate />
        <ChatWorkbench
        onSend={onSend}
        onSteer={vi.fn()}
        onCancel={vi.fn()}
        onFork={vi.fn()}
        onChangeExecutionMode={onChangeExecutionMode}
        onApprovePlan={onApprovePlan}
        />
      </PlanProvider>,
    );

    expect(await screen.findByTestId('plan-review-card')).toHaveTextContent(/Refactor Storage Layer/);
    expect(screen.getByTestId('todo-checklist')).toHaveTextContent('Checklist · 1/2 completed');
    fireEvent.click(screen.getByTestId('composer-plus-btn'));
    expect(screen.getByTestId('plus-command-popover')).toBeVisible();
    expect(screen.queryByRole('button',{name:'Execute'})).toBeNull();
    expect(screen.queryByRole('button',{name:'Plan'})).toBeNull();
    const draft = screen.getByRole('textbox', {name:'Message'});
    fireEvent.pointerDown(draft);
    fireEvent.change(draft,{target:{value:'A separate draft'}});
    fireEvent.keyDown(draft,{key:'Enter'});
    expect(onSend).not.toHaveBeenCalled();
    expect(screen.queryByRole('button',{name:'Send'})).toBeNull();

    fireEvent.change(screen.getByLabelText('Plan feedback'), {
      target: { value: 'Ship it' },
    });
    fireEvent.click(screen.getByRole('button', { name: /Approve & Execute/i }));
    expect(onApprovePlan).toHaveBeenCalledWith(true, 'Ship it');

    planStatus = 'approved';
    await act(async () => { await refreshPlanRef?.('sess-plan'); });
    expect(screen.queryByRole('button', { name: 'Execute' })).toBeNull();
    const editor = screen.getByRole('textbox', { name: 'Message' });
    expect(editor).toHaveValue('A separate draft');
    fireEvent.change(editor, { target: { value: 'Keep this draft' } });
    fireEvent.click(screen.getByTestId('composer-plus-btn'));
    expect(screen.getByTestId('plus-command-popover')).toBeVisible();
    fireEvent.pointerDown(editor);
    expect(screen.queryByTestId('plus-command-popover')).toBeNull();
    expect(editor).toHaveValue('Keep this draft');
    expect(editor).toHaveFocus();
    fireEvent.click(screen.getByTestId('composer-plus-btn'));
    fireEvent.click(screen.getByRole('button', { name: 'Execute' }));
    expect(screen.queryByTestId('plus-command-popover')).toBeNull();
    expect(onChangeExecutionMode).toHaveBeenCalledWith('execute');
    expect(editor).toHaveFocus();
    expect(screen.getByRole('button', { name: 'Send' })).toBeDisabled();
    fireEvent.keyDown(editor, { key: 'Enter' });
    expect(onSend).not.toHaveBeenCalled();
    await act(async () => confirm());
    expect(editor).toHaveValue('Keep this draft');
    expect(screen.getByRole('button', { name: 'Send' })).toBeEnabled();
  });
});
