import { act, cleanup, fireEvent, render, renderHook, screen, within } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { EventStreamFrameDto } from '@/generated/EventStreamFrameDto';
import { localeRuntime } from '@/i18n/localeRuntime';
import { hostEventStream } from '@/services/hostEventStream';
import { PackageBindings, type Bindings } from '@/plugins/packages/composition';
import { activeSession } from '@agistack/agent-runtime-ui/scope';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import { createPluginUiSdk, disposePluginUiSdk } from './PluginUiSdk';
import { NotificationButton, NotificationCenter } from './notifications/NotificationCenter';
import { NotificationStore } from './notifications/store';
import { useWorkspaceStatusEvents, WorkspaceStatusBar } from './WorkspaceStatusBar';

const frame = (topic: string, payload: Record<string, unknown>, source = 'agistack.tools-workspace'): EventStreamFrameDto => ({
  seq: 1,
  event_id: 'evt-1',
  trace_id: 'trace-1',
  topic,
  source_plugin: source,
  tenant_id: 'default',
  payload,
  timestamp_ms: 1000,
});

describe('WorkspaceStatusBar', () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    act(() => localeRuntime.setLocale('en'));
  });

  it('accepts only a live selector for the current runtime, generation and session', async () => {
    const owner = 'agistack.cloud-edge';
    const command = 'execution.target.status';
    const sdkFor = (id: string, grant: boolean, version = 'current') => createPluginUiSdk(id, {
      sources: { session: activeSession }, generation: version, notificationGeneration: 'current',
      getActivePlugins: () => [id], navigate: vi.fn(), notify: vi.fn(),
      getPrincipal: () => ({
        tenant_id:'tenant', user_id:'user', email:'', role:'member', auth_method:'jwt',
        permissions: grant ? [owner + ':read'] : [],
      }),
    });
    const sdk = sdkFor(owner, true);
    const frame = new AbortController();
    const send = (session: string, mode: string, label?: string) =>
      sdk.commands.execute(command, { session, mode, label, frame: frame.signal });
    const store = useSessionStore.getState();
    store.setActiveSession('one');
    const chat = { activeSession } as Bindings['chat'];
    render(<PackageBindings value={{ chat, cloudEdgeSdk:sdk }}>
      <WorkspaceStatusBar profile="local" runtimeConnected hasHealth />
    </PackageBindings>);
    const target = screen.getByTestId('workspace-execution-target');
    expect(target).toHaveTextContent('Target unconfirmed');
    for (const denied of [sdkFor(owner, false), sdkFor('other', true), sdkFor(owner, true, 'old')]) {
      expect(denied.commands.available(command)).toBe(false);
      disposePluginUiSdk(denied);
    }
    await expect(sdk.commands.execute(command, { session: 'one', mode: 'cloud' })).rejects.toThrow();
    await act(async () => { await send('one', 'remote', 'Work laptop'); });
    expect(target).toHaveTextContent('Target: Work laptop');
    act(() => store.setActiveSession('two'));
    expect(target).toHaveTextContent('Target unconfirmed');
    await expect(send('one', 'cloud')).rejects.toThrow();
    await act(async () => { await send('two', 'cloud'); });
    expect(target).toHaveTextContent('Cloud Remote');
    act(() => frame.abort());
    expect(target).toHaveTextContent('Target unconfirmed');
    await expect(send('two', 'remote', 'Stale')).rejects.toThrow();
    disposePluginUiSdk(sdk);
    act(() => store.reset());
  });

  it('shows only a known host and the connection, never another session’s execution target', () => {
    vi.spyOn(hostEventStream, 'getConnectionState').mockReturnValue('live');
    const { rerender } = render(<WorkspaceStatusBar profile="desktop" runtimeConnected hasHealth />);
    expect(screen.getByTestId('workspace-connection-pill')).toHaveTextContent('Live');
    expect(screen.getByTestId('workspace-host')).toHaveTextContent('Local host');
    expect(screen.queryByRole('button')).toBeNull();
    expect(screen.queryByTestId('workspace-attention-pill')).toBeNull();

    rerender(<WorkspaceStatusBar profile="cloud" runtimeConnected={false} hasHealth />);
    expect(screen.getByTestId('workspace-connection-pill')).toHaveTextContent('Reconnecting');
    expect(screen.getByTestId('workspace-host')).toHaveTextContent('Cloud host');
    rerender(<WorkspaceStatusBar profile="local" runtimeConnected={null} hasHealth={false} />);
    expect(screen.queryByTestId('workspace-host')).toBeNull();
  });

  it('opens a workflow approval through the sole notification button and keeps it pending until resolved', () => {
    const store = new NotificationStore();
    const jump = vi.fn();
    const { result } = renderHook(() => useWorkspaceStatusEvents(store, jump, {workflows:true,chat:'agistack.agent-runtime:chat'}));
    function Shell() {
      const [origin, setOrigin] = useState<HTMLElement | null>(null);
      return <NotificationCenter store={store} origin={origin} onOpen={setOrigin} refresh={vi.fn()}
        assembly={{ active_plugins: [], slots: [], views: [], commands: [], settings_sections: [] }}
        owner="admin" status={[]} view="host:plugins" session={null}>
        <WorkspaceStatusBar profile="desktop" runtimeConnected hasHealth />
        <NotificationButton />
      </NotificationCenter>;
    }
    render(<Shell />);
    const payload = { approval_call_id: 'private-call', error: 'private diagnostics' };
    act(() => {
      result.current.handleStatusFrame(frame('sandbox.config.updated', { backend: 'docker' }));
      result.current.handleStatusFrame(frame('execution.target.changed', { device_name: 'Other account', session_id: 'other' }));
      result.current.handleStatusFrame(frame('workflow.approval.requested', payload));
      result.current.handleStatusFrame(frame('workflow.approval.requested', payload));
    });
    expect(screen.getByTestId('workspace-host')).toHaveTextContent('Local host');
    expect(screen.queryByText(/Other account/)).toBeNull();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(store.read().current).toHaveLength(1);
    const bell = screen.getByRole('button');
    expect(bell).toHaveAccessibleName(/items need attention/);
    fireEvent.click(bell);
    const dialog = within(screen.getByRole('dialog'));
    expect(dialog.getByText('A workflow is awaiting approval.')).toBeVisible();
    expect(screen.getByRole('dialog')).not.toHaveTextContent(/private/);
    fireEvent.click(dialog.getByRole('button', { name: 'View details' }));
    expect(jump).toHaveBeenCalledExactlyOnceWith('host:workflows');
    expect(store.read().current).toHaveLength(1);
    act(() => result.current.handleStatusFrame(frame('workflow.approval.resolved', payload)));
    expect(bell).toHaveAccessibleName('Notifications');
    expect(store.read().current).toHaveLength(0);
    expect(store.read().recent).toHaveLength(1);
  });

  it('separates failures, approvals, sources and sessions even when the correlation IDs match', () => {
    const store = new NotificationStore();
    const { result } = renderHook(() => useWorkspaceStatusEvents(store, vi.fn(), {workflows:true,chat:'agistack.agent-runtime:chat'}));
    const send = result.current.handleStatusFrame;
    const data = { session_id: 's', run_id: '42', approval_call_id: '42' };
    act(() => {
      send(frame('approval.requested', data));
      send(frame('approval.requested', { ...data, session_id: 'other' }));
      send(frame('approval.requested', data, 'other.source'));
      send(frame('workflow.approval.requested', data));
      send(frame('agent.run.failed', data));
      send(frame('approval.requested', { ...data, tenant_id: 'foreign' }));
      send(frame('approval.requested', {}));
    });
    expect(store.read().current).toHaveLength(5);
    act(() => {
      send(frame('agent.turn.completed', { session_id: 's', run_id: '42' }));
      send(frame('approval.resolved', data));
      send(frame('approval.resolved', data));
    });
    expect(store.read().current).toHaveLength(3);
    expect(store.read().recent).toHaveLength(2);
    expect(store.read().current.map(row => row.sessionId).sort()).toEqual(['other', 's', 's']);
    expect(store.read().current.filter(row => row.source === 'other.source')).toHaveLength(1);
  });

  it('removes stale jumps when a destination is no longer available', () => {
    const store = new NotificationStore();
    const jump = vi.fn();
    const {result,rerender} = renderHook(
      (workflows:boolean) => useWorkspaceStatusEvents(store, jump, {workflows,chat:undefined}),
      {initialProps:true},
    );
    act(()=>result.current.handleStatusFrame(frame('workflow.approval.requested', {call_id:'first'})));
    const previous = store.read().current[0].action!;
    rerender(false);
    previous.run();
    expect(jump).not.toHaveBeenCalled();
    expect(store.read().current[0].action).toBeUndefined();
    rerender(true);
    store.read().current[0].action?.run();
    expect(jump).toHaveBeenCalledExactlyOnceWith('host:workflows');
  });

  it('retires actions and streams when access changes and uses the latest navigation and locale', () => {
    const first = new NotificationStore();
    const jump = vi.fn();
    const next = vi.fn();
    const initialProps: { store?: NotificationStore; open: typeof jump } = { store: first, open: jump };
    const { result, rerender, unmount } = renderHook(
      ({ store, open }) =>
        useWorkspaceStatusEvents(store, open, {workflows:true,chat:'agistack.agent-runtime:chat'}),
      { initialProps },
    );
    const issue = frame('agent.run.failed', { run_id: '42' });
    const old = result.current.handleStatusFrame;
    act(() => old(issue));
    expect(first.read().current[0].title).toBe('An agent run failed.');
    rerender({ store: first, open: next });
    act(() => localeRuntime.setLocale('zh-CN'));
    const current = first.read().current[0];
    expect(current.title).toBe('智能体运行失败。');
    current.action?.run();
    expect(next).toHaveBeenCalledExactlyOnceWith('agistack.agent-runtime:chat');
    rerender({ store: undefined, open: next });
    expect(first.read().current).toHaveLength(0);
    const replacement = new NotificationStore();
    rerender({ store: replacement, open: jump });
    act(() => old(issue));
    current.action?.run();
    expect(next).toHaveBeenCalledOnce();
    expect(jump).not.toHaveBeenCalled();
    expect(replacement.read().current).toHaveLength(0);
    act(() => result.current.handleStatusFrame(issue));
    expect(replacement.read().current).toHaveLength(1);
    unmount();
    expect(replacement.read().current).toHaveLength(0);
  });
});
