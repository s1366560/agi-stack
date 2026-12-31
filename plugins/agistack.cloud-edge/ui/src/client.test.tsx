import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import type { ClientPluginViewProps, PluginSettingsViewProps, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { afterEach, expect, it, vi } from 'vitest';
import { CloudEdgeSettingsView, DevicesAndTasksView, ExecutionTargetSelector } from './client';

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const desktop = { device_id: 'edge', device_name: 'Laptop', kind: 'desktop', status: 'online', platform: 'Mac' };
const cloud = { runtime_profile: 'cloud', device_id: 'host', connected: false, tunnel_state: 'disconnected' };
const bound = { ...cloud, allow_remote_dispatch: true, runtime_profile: 'desktop', connected: true, tunnel_state: 'connected', device_id: 'me' };
const web = { ...desktop, kind: 'web', device_id: 'web', device_name: 'Browser' };
const task = { task_id: 'run', prompt: 'Test', status: 'running', target_device_id: 'edge' };

function fixture(route: (url: string, init?: RequestInit) => unknown, permissions = ['*'], locale = 'en') {
  const fetch = vi.fn(async (url: string, init?: RequestInit) => route(url, init));
  const listeners = new Map<string, () => void>();
  const scope = { sessionId: 'chat', locale, projections: {}, folderCount: 1 };
  const sdk = {
    pluginId: 'agistack.cloud-edge',
    auth: { getPrincipal: () => ({ permissions, user_id: 'user', tenant_id: 'tenant' }) },
    routes: { fetch },
    events: { subscribe: (topic: string, notify: () => void) => {
      listeners.set(topic, notify);
      return () => listeners.delete(topic);
    } },
    scope: { subscribe: () => () => {}, getSnapshot: () => scope },
  } as unknown as PluginUiSdk;
  return { sdk, fetch, listeners, view: { sdk } as ClientPluginViewProps, settings: { sdk } as PluginSettingsViewProps };
}

it('reports only the active session’s verified target and flags an unconfirmed write', async () => {
  const { sdk } = fixture((path, init) => {
    if (path === '/cloud/status') return bound;
    if (path === '/devices') return { devices: [desktop] };
    if (init?.method === 'PUT') throw Error('lost reply');
    return { session_id: 'chat', target: { mode: 'device', device_id: 'edge' } };
  });
  const execute = vi.fn(async () => undefined);
  const client = { ...sdk, commands: { available: () => true, execute } } as PluginUiSdk;
  render(<ExecutionTargetSelector sdk={client} />);
  await waitFor(() => expect(execute).toHaveBeenLastCalledWith('execution.target.status', {
    session: 'chat', mode: 'remote', label: 'Laptop',
  }));
  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'local' } });
  await screen.findByRole('alert');
  expect(execute).toHaveBeenLastCalledWith('execution.target.status', {
    session: 'chat', mode: 'unknown', label: undefined,
  });
});

it('does not display local execution for an unknown target or change an inactive session', async () => {
  const { sdk, fetch } = fixture(url => url === '/devices' ? { devices: [] } : bound);
  const { rerender } = render(<ExecutionTargetSelector sdk={sdk} sessionId={null} />);
  expect(screen.getByRole('combobox')).toBeDisabled();
  expect(fetch.mock.calls.some(([path]) => path.includes('/sessions/'))).toBe(false);
  rerender(<ExecutionTargetSelector sdk={sdk} sessionId="chat" />);
  expect(await screen.findByRole('alert')).toBeInTheDocument();
  expect(screen.getByRole('combobox')).toBeDisabled();
});

it('discards old session reads and keeps a confirmed target if PUT is rejected', async () => {
  let finish!: (data: unknown) => void;
  const late = new Promise(resolve => { finish = resolve; });
  const { sdk, fetch } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [web, desktop] };
    if (url.includes('/one/')) return late;
    if (init?.method === 'PUT') throw Error('private token');
    return { session_id: 'two', target: { mode: 'cloud' } };
  });
  const { rerender } = render(<ExecutionTargetSelector sdk={sdk} sessionId="one" />);
  await waitFor(() => expect(fetch).toHaveBeenCalledWith('/sessions/one/target'));
  rerender(<ExecutionTargetSelector sdk={sdk} sessionId="two" />);
  const select = screen.getByRole('combobox');
  await waitFor(() => expect(select).toHaveValue('cloud'));
  await act(async () => finish({ session_id: 'one', target: { mode: 'local' } }));
  expect(select).toHaveValue('cloud');
  fireEvent.change(select, { target: { value: 'local' } });
  expect(await screen.findByRole('alert')).not.toHaveTextContent('private token');
  expect(select).toHaveValue('cloud');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
});

it('labels local execution on Cloud correctly and advertises browser presence only as web', async () => {
  const { sdk, fetch } = fixture(url => {
    if (url === '/cloud/status') return cloud;
    if (url === '/devices') return { devices: [web, desktop] };
    return { session_id: 'chat', target: { mode: 'local' } };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  expect(await screen.findByRole('option', { name: 'Cloud' })).toHaveValue('local');
  expect(screen.queryByRole('option', { name: /Disconnected|Browser/ })).toBeNull();
  await waitFor(() => expect(fetch.mock.calls.some(([path]) => path === '/devices/presence')).toBe(true));
  const body = JSON.parse(String(fetch.mock.calls.find(([url]) => url === '/devices/presence')?.[1]?.body));
  expect(body).toMatchObject({ kind: 'web', device_id: expect.stringMatching(/^web-/), workspaces: [] });
});

it('does not expose outbound credentials in Cloud settings', async () => {
  const { settings } = fixture(() => cloud);
  render(<CloudEdgeSettingsView {...settings} />);
  await screen.findByText(/Cloud host/i);
  expect(screen.queryByLabelText(/API Key/)).toBeNull();
  expect(screen.queryByRole('button', { name: /Connect to Cloud/ })).toBeNull();
});

it('keeps disconnect available during reconnect and never displays private diagnostics', async () => {
  const { settings } = fixture(() => ({ ...bound, connected: false, tunnel_state: 'connecting',
    cloud_url: 'https://example.test', last_error: 'private diagnostic' }));
  render(<CloudEdgeSettingsView {...settings} />);
  expect(await screen.findByRole('button', { name: 'Disconnect' })).toBeEnabled();
  expect(screen.queryByText(/private diagnostic/)).toBeNull();
});

it('limits dispatch to reachable devices, confirms cancellation only from the task state', async () => {
  const { view, fetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [desktop, web, { ...desktop, device_id: 'me', device_name: 'Self' }] };
    if (url.endsWith('/cancel')) return task;
    return { tasks: [task] };
  });
  render(<DevicesAndTasksView {...view} />);
  await screen.findByRole('option', { name: /Laptop/ });
  expect(screen.queryByRole('option', { name: /Browser/ })).toBeNull();
  expect(screen.getByRole('option', { name: /This device via Cloud/ })).toHaveValue('me');
  fireEvent.click(screen.getByRole('button', { name: 'Cancel task' }));
  expect(await screen.findByText(/Cancellation requested/)).toBeInTheDocument();
  expect(screen.queryByText(/cancelled/i)).toBeNull();
  expect(fetch.mock.calls.filter(([path]) => path === '/tasks/run/cancel')).toHaveLength(1);
});

it('refreshes task and device lists from event notifications, coalesces bursts and unsubscribes', async () => {
  vi.useFakeTimers();
  let running = true;
  const { view, listeners, fetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: running ? [desktop] : [] };
    return { tasks: [running ? task : { ...task, status: 'completed', final_text: 'Finished remotely' }] };
  });
  const page = render(<DevicesAndTasksView {...view} />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(screen.getByRole('option', { name: /Laptop/ })).toBeEnabled();
  running = false;
  listeners.get('cloud_edge.task.updated')!();
  listeners.get('cloud_edge.device.changed')!();
  await act(() => vi.advanceTimersByTimeAsync(250));
  expect(screen.getByText('Finished remotely')).toBeVisible();
  expect(screen.queryByRole('option', { name: /Laptop/ })).toBeNull();
  expect(fetch.mock.calls.filter(([url]) => url === '/tasks')).toHaveLength(2);
  listeners.get('cloud_edge.task.updated')!();
  page.unmount();
  expect(listeners.size).toBe(0);
  await act(() => vi.advanceTimersByTimeAsync(6000));
  expect(fetch.mock.calls.filter(([url]) => url === '/tasks')).toHaveLength(2);
});

it('prevents writes and presence for a viewer and localizes the panel', async () => {
  const { view, fetch } = fixture(url => url === '/cloud/status' ? cloud :
    url === '/devices' ? { devices: [desktop] } : { tasks: [task] }, ['agistack.cloud-edge:read'], 'zh-CN');
  render(<DevicesAndTasksView {...view} />);
  await screen.findAllByText(/Laptop/);
  expect(screen.getByRole('button', { name: '刷新' })).toBeEnabled();
  expect(screen.queryByRole('button', { name: /派发|取消|移除/ })).toBeNull();
  expect(fetch.mock.calls.some(([, opts]) => opts?.method === 'POST')).toBe(false);
});

it('polls updated targets without silently switching a missing device to local', async () => {
  vi.useFakeTimers();
  let devices = [desktop];
  const { sdk, fetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices };
    return { session_id: 'chat', target: { mode: 'device', device_id: 'edge' } };
  });
  const page = render(<ExecutionTargetSelector sdk={sdk} />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(screen.getByRole('combobox')).toHaveValue('device:edge');
  devices = [];
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(screen.getByRole('combobox')).toHaveDisplayValue('Device unavailable');
  page.unmount();
  const calls = fetch.mock.calls.length;
  await act(() => vi.advanceTimersByTimeAsync(20000));
  expect(fetch).toHaveBeenCalledTimes(calls);
});

it('holds the typed prompt and retry identity until dispatch is confirmed', async () => {
  const attempts: { idempotency_key: string }[] = [];
  const { view } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [desktop] };
    if (init?.method === 'POST') {
      const request = JSON.parse(String(init.body));
      attempts.push(request);
      return attempts.length === 1 ? {} : { ...task, idempotency_key: request.idempotency_key };
    }
    return { tasks: [] };
  });
  render(<DevicesAndTasksView {...view} />);
  await screen.findByRole('option', { name: /Laptop/ });
  const field = screen.getByRole('textbox');
  const button = screen.getByRole('button', { name: 'Dispatch to Laptop' });
  fireEvent.change(field, { target: { value: 'Test' } });
  fireEvent.click(button);
  await screen.findByRole('alert');
  expect(field).toHaveValue('Test');
  expect(button).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
  await waitFor(() => expect(button).toBeEnabled());
  expect(attempts).toHaveLength(1);
  fireEvent.click(button);
  await waitFor(() => expect(field).toHaveValue(''));
  expect(attempts[1].idempotency_key).toBeTruthy();
  expect(attempts[1].idempotency_key).toEqual(attempts[0].idempotency_key);
});

it('disables remote execution on a disconnected desktop', async () => {
  const { sdk } = fixture(url => {
    if (url === '/cloud/status') return { ...bound, connected: false };
    if (url === '/devices') return { devices: [desktop] };
    return { session_id: 'chat', target: { mode: 'local' } };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveValue('local'));
  expect(screen.getByRole('option', { name: /Disconnected/ })).toBeDisabled();
  expect(screen.queryByRole('option', { name: /Laptop/ })).toBeNull();
});

it('requires an explicit secure endpoint and clears the token before an uncertain connect', async () => {
  const { settings } = fixture((url, init) => {
    if (url === '/cloud/status') return { ...bound, connected: false };
    if (init?.method === 'POST') throw Error('private diagnostic');
  });
  render(<CloudEdgeSettingsView {...settings} />);
  const button = await screen.findByRole('button', { name: 'Connect to Cloud' });
  const token = screen.getByLabelText(/Session Token/);
  const url = screen.getByLabelText('Cloud Host URL');
  fireEvent.change(url, { target: { value: 'http://example.test' } });
  fireEvent.change(token, { target: { value: 'synthetic' } });
  expect(button).toBeDisabled();
  fireEvent.change(url, { target: { value: 'http://127.0.0.1:8000' } });
  expect(token).toHaveValue('');
  fireEvent.change(token, { target: { value: 'synthetic' } });
  fireEvent.click(button);
  expect(await screen.findByRole('alert')).not.toHaveTextContent('private diagnostic');
  expect(token).toHaveValue('');
  expect(button).toBeDisabled();
});

for (const outcome of ['success', 'failure']) {
  it.each(['connect', 'disconnect', 'dispatch'])(
    'publishes a busy close guard during %s and releases it on ' + outcome,
    async operation => {
      const endpoint = 'https://example.test';
      let finish!: () => void;
      const pending = new Promise<void>(resolve => { finish = resolve; });
      const write = vi.fn(async () => {
        await pending;
        if (outcome === 'failure') throw Error('Unconfirmed update');
        return { ...bound, connected: operation !== 'disconnect', cloud_url: operation === 'connect' ? endpoint : null };
      });
      const { settings } = fixture(url => url === '/cloud/status'
        ? { ...bound, connected: operation !== 'connect' }
        : write());
      const sdk = { ...settings.sdk, settings: { get: async () => ({}), update: write } };
      // Isolated editors send a snapshot on registration. The host cannot call
      // the original function when the user attempts to leave.
      let mayClose = true;
      const registerCloseGuard = (guard: () => boolean) => {
        mayClose = guard();
        return () => { mayClose = true; };
      };
      render(<CloudEdgeSettingsView {...settings} sdk={sdk} registerCloseGuard={registerCloseGuard} />);
      await screen.findByTestId('edge-status');
      expect(mayClose).toBe(true);
      if (operation === 'connect') {
        fireEvent.change(screen.getByTestId('edge-url'), { target: { value: endpoint } });
        fireEvent.change(screen.getByTestId('edge-token'), { target: { value: 'synthetic' } });
        fireEvent.click(screen.getByTestId('edge-connect'));
      } else if (operation === 'disconnect') {
        fireEvent.click(screen.getByTestId('edge-disconnect'));
        fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: 'Disconnect' }));
      } else {
        fireEvent.click(screen.getByRole('checkbox'));
      }
      expect(write).toHaveBeenCalledOnce();
      expect(mayClose).toBe(false);
      await act(async () => finish());
      expect(mayClose).toBe(true);
      expect(Boolean(screen.queryByRole('alert'))).toBe(outcome === 'failure');
    },
  );
}

it('routes the linked desktop through Cloud only after explicit inline confirmation', async () => {
  const { sdk, fetch } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [{ ...desktop, device_id: 'me' }] };
    const target = init?.method === 'PUT' ? JSON.parse(String(init.body)) : { mode: 'local' };
    return { session_id: 'chat', target };
  }, ['*'], 'zh-CN');
  render(<ExecutionTargetSelector sdk={sdk} />);
  const select = screen.getByRole('combobox');
  await waitFor(() => expect(select).toHaveDisplayValue('本地'));
  expect(screen.getByRole('option', { name: /本机（经云端）/ })).toHaveValue('device:me');
  fireEvent.change(select, { target: { value: 'device:me' } });
  expect(screen.getByTestId('edge-target-confirm')).toHaveTextContent('本机（经云端）');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);
  fireEvent.click(screen.getByTestId('edge-target-confirm-btn'));
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveValue('device:me'));
  const body = fetch.mock.calls.find(([, init]) => init?.method === 'PUT')?.[1]?.body;
  expect(JSON.parse(String(body))).toEqual({ mode: 'device', device_id: 'me' });
});

it('displays the desktop dispatch policy and hides the loopback route when disabled', async () => {
  let enabled = true;
  const { sdk, settings } = fixture(url => {
    if (url === '/cloud/status') return { ...bound, allow_remote_dispatch: enabled };
    if (url === '/devices') return { devices: [{ ...desktop, device_id: 'me' }, desktop] };
    return { session_id: 'chat', target: { mode: 'local' } };
  });
  render(<CloudEdgeSettingsView {...settings} />);
  expect(await screen.findByTestId('edge-dispatch-policy')).toHaveTextContent('Remote dispatch enabled');
  enabled = false;
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
  await waitFor(() => expect(screen.getByTestId('edge-dispatch-policy')).toHaveTextContent('Remote dispatch disabled'));
  render(<ExecutionTargetSelector sdk={sdk} />);
  expect(await screen.findByRole('option', { name: /Laptop/ })).toHaveValue('device:edge');
  expect(screen.queryByRole('option', { name: /This device via Cloud/ })).toBeNull();
});

it('shows clear Local or Cloud host context before a session is created', async () => {
  const { sdk: desktopSdk } = fixture(url => url === '/devices' ? { devices: [] } : bound);
  const { rerender } = render(<ExecutionTargetSelector sdk={desktopSdk} sessionId={null} />);
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveDisplayValue('Local · Start session'));
  expect(screen.getByRole('combobox').closest('label')).toHaveAttribute('data-location', 'undetermined');

  const { sdk: cloudSdk } = fixture(url => url === '/devices' ? { devices: [] } : cloud, ['*'], 'zh-CN');
  rerender(<ExecutionTargetSelector sdk={cloudSdk} sessionId={null} />);
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveDisplayValue('云端 · 先创建会话'));
  expect(screen.getByRole('combobox').closest('label')).toHaveAttribute('data-location', 'undetermined');
});

it('requires inline confirmation before switching from Local workspace to Cloud and preserves cancel', async () => {
  let savedTarget: { mode: string } = { mode: 'local' };
  const { sdk, fetch } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [] };
    if (init?.method === 'PUT') savedTarget = JSON.parse(String(init.body));
    return { session_id: 'chat', target: savedTarget };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  const select = screen.getByRole('combobox');
  await waitFor(() => expect(select).toHaveValue('local'));

  fireEvent.change(select, { target: { value: 'cloud' } });
  const prompt = screen.getByTestId('edge-target-confirm');
  expect(prompt).toHaveTextContent('Cloud');
  expect(prompt).toHaveTextContent('No local file sync');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);

  fireEvent.click(screen.getByTestId('edge-target-cancel-btn'));
  expect(screen.queryByTestId('edge-target-confirm')).toBeNull();
  expect(screen.getByRole('combobox')).toHaveValue('local');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);

  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'cloud' } });
  fireEvent.keyDown(screen.getByTestId('edge-target-confirm'), { key: 'Escape' });
  expect(screen.queryByTestId('edge-target-confirm')).toBeNull();
  expect(screen.getByRole('combobox')).toHaveValue('local');

  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'cloud' } });
  fireEvent.click(screen.getByTestId('edge-target-confirm-btn'));
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveValue('cloud'));
  expect(screen.queryByTestId('edge-target-mismatch')).toBeNull();
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
});

it('shows inline mismatch notice for a saved Cloud target on Desktop without auto-switching', async () => {
  let savedTarget: { mode: string } = { mode: 'cloud' };
  const { sdk, fetch } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [] };
    if (init?.method === 'PUT') savedTarget = JSON.parse(String(init.body));
    return { session_id: 'chat', target: savedTarget };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  const select = screen.getByRole('combobox');
  await waitFor(() => expect(select).toHaveValue('cloud'));
  const notice = screen.getByTestId('edge-target-mismatch');
  expect(notice).toHaveTextContent('Not local');
  expect(notice).toHaveTextContent('No sync');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);

  fireEvent.click(screen.getByTestId('edge-target-ack-btn'));
  expect(screen.queryByTestId('edge-target-mismatch')).toBeNull();
  expect(select).toHaveValue('cloud');
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);
});

it('allows explicit return to Local from mismatch notice and hides write actions for viewers', async () => {
  let savedTarget: { mode: string } = { mode: 'cloud' };
  const { sdk: viewerSdk, fetch: viewerFetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [] };
    return { session_id: 'chat', target: savedTarget };
  }, ['agistack.cloud-edge:read'], 'zh-CN');
  const { unmount } = render(<ExecutionTargetSelector sdk={viewerSdk} />);
  const viewerNotice = await screen.findByTestId('edge-target-mismatch');
  expect(viewerNotice).toHaveTextContent('非本地');
  expect(viewerNotice).toHaveTextContent('不同步');
  expect(screen.queryByTestId('edge-target-return-btn')).toBeNull();
  expect(viewerFetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(0);
  unmount();

  const { sdk, fetch } = fixture((url, init) => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [] };
    if (init?.method === 'PUT') savedTarget = JSON.parse(String(init.body));
    return { session_id: 'chat', target: savedTarget };
  }, ['*'], 'zh-CN');
  render(<ExecutionTargetSelector sdk={sdk} />);
  await screen.findByTestId('edge-target-mismatch');
  fireEvent.click(screen.getByTestId('edge-target-return-btn'));
  await waitFor(() => expect(screen.getByRole('combobox')).toHaveValue('local'));
  expect(fetch.mock.calls.filter(([, init]) => init?.method === 'PUT')).toHaveLength(1);
});

it('shows an inline alert when a selected remote device becomes unavailable', async () => {
  const { sdk } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [] };
    return { session_id: 'chat', target: { mode: 'device', device_id: 'edge' } };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  const alert = await screen.findByTestId('edge-target-undetermined');
  expect(alert).toHaveRole('alert');
  expect(alert).toHaveTextContent('Offline · Pick target');
  expect(screen.getByRole('combobox').closest('label')).toHaveAttribute('data-location', 'undetermined');
});

it('explains remote pauses in place and checks only the original unconfirmed receipt', async () => {
  const rows = ['AWAITING_HUMAN','private data','AGENT_COMPLETION_UNCONFIRMED'].map((error, index) =>
    ({ ...task, status: index === 2 ? 'running' : 'waiting_intervention', task_id:'r'+index,
       remote_session_id:'chat'+index, idempotency_key:'key'+index, error }));
  const {view, fetch} = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices:[desktop] };
    if (url === '/tasks/r2') return {...rows[2], status:'completed', error:null, final_text:'Done'};
    return { tasks: rows };
  }, ['*'], 'zh-CN');
  render(<DevicesAndTasksView {...view} />);
  expect(await screen.findByText('Done')).toBeVisible();
  for (const text of [/需要你补充信息/, /chat0/]) {
    expect(screen.getByText(text)).toBeVisible();
  }
  expect(screen.queryByText(/private data/)).toBeNull();
  await act(async () => { fireEvent.click(screen.getByTestId('edge-refresh')); });
  expect(screen.getByText('Done')).toBeVisible();
  expect(fetch.mock.calls.filter(([path]) => path.startsWith('/tasks/'))).toEqual([['/tasks/r2']]);
  expect(fetch.mock.calls.some(([, init]) => init?.method === 'POST')).toBe(false);
});

it('shows counts only for verified lists and preserves drafts during refresh failures', async () => {
  let fail = true;
  const { view } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/tasks') return { tasks: [] };
    if (fail) throw Error('device read failed');
    return { devices: [desktop] };
  });
  render(<DevicesAndTasksView {...view} />);
  expect(screen.queryByText(/\(0\)/)).toBeNull();
  await screen.findByRole('alert');
  expect(screen.queryByText(/\(0\)|No devices registered/)).toBeNull();
  expect(screen.queryByRole('button', { name: 'Dispatch Task' })).toBeNull();
  fail = false;
  fireEvent.click(screen.getByTestId('edge-refresh'));
  await screen.findByText('Dispatched Tasks (0)');
  fireEvent.change(screen.getByTestId('edge-prompt'), { target: { value: 'Keep my draft' } });
  fail = true;
  fireEvent.click(screen.getByTestId('edge-refresh'));
  expect(await screen.findByRole('alert')).toHaveTextContent(/last successful refresh/i);
  expect(screen.queryByText(/\(0\)|No devices registered/)).toBeNull();
  expect(screen.getByTestId('edge-prompt')).toHaveValue('Keep my draft');
  expect(screen.getByTestId('edge-dispatch')).toBeDisabled();
  expect(screen.getByRole('option', { name: /Laptop/ })).toBeInTheDocument();
});

it.each(['disappears', 'loses permission'])('blocks a pending target when it %s', async (reason) => {
  vi.useFakeTimers();
  let devices = [desktop];
  const permissions = ['*'];
  const { sdk, fetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices };
    return { session_id: 'chat', target: { mode: 'local' } };
  }, permissions);
  render(<ExecutionTargetSelector sdk={sdk} />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  fireEvent.change(screen.getByRole('combobox'), { target: { value: 'device:edge' } });
  if (reason === 'disappears') devices = [];
  else permissions.pop();
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(screen.getByTestId('edge-target-confirm-btn')).toBeDisabled();
  const alert = screen.getByRole('alert');
  expect(alert).toHaveTextContent('Laptop');
  expect(alert).toHaveTextContent(reason === 'disappears' ? 'Device unavailable' : /permission/i);
  fireEvent.click(screen.getByTestId('edge-target-cancel-btn'));
  expect(screen.getByRole('combobox')).toHaveValue('local');
  expect(fetch.mock.calls.some(([, init]) => init?.method === 'PUT')).toBe(false);
});

it.each([true, false])('surfaces a lost Cloud connection without writing the target (confirmed=%s)', async (confirmed) => {
  vi.useFakeTimers();
  let connected = true;
  const { sdk, fetch } = fixture((url) => {
    if (url === '/cloud/status') return { ...bound, connected };
    if (url === '/devices') return { devices: [] };
    return { session_id: 'chat', target: { mode: confirmed ? 'cloud' : 'local' } };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  if (!confirmed) fireEvent.change(screen.getByRole('combobox'), { target: { value: 'cloud' } });
  connected = false;
  await act(() => vi.advanceTimersByTimeAsync(5000));
  expect(screen.getByRole('alert')).toHaveTextContent(/disconnected/i);
  if (confirmed) {
    expect(screen.getByRole('combobox')).toHaveValue('cloud');
    expect(screen.queryByTestId('edge-target-mismatch')).toBeNull();
  } else {
    expect(screen.getByTestId('edge-target-confirm-btn')).toBeDisabled();
  }
  expect(fetch.mock.calls.some(([, init]) => init?.method === 'PUT')).toBe(false);
});

it('locates only tasks with a verified source session, without treating a remote session as the source', async () => {
  const { sdk, view, fetch } = fixture(url => {
    if (url === '/cloud/status') return bound;
    if (url === '/devices') return { devices: [desktop] };
    return { tasks: [
      { ...task, task_id: 'other', source_session_id: 'other', remote_session_id: 'chat', prompt: 'Other request' },
      { ...task, task_id: 'mine', source_session_id: 'chat', remote_session_id: 'remote', prompt: 'My request' },
    ] };
  }, ['agistack.cloud-edge:read']);
  Object.assign(sdk, { ui: { SessionRecords: ({ sessionId }: { sessionId: string }) => <span>Links for {sessionId}</span> } });
  render(<DevicesAndTasksView {...view} />);
  const mine = await screen.findByText('My request');
  expect(screen.getAllByText('Links for chat')).toHaveLength(1);
  expect(mine.closest('[data-testid="edge-task"]')).toHaveTextContent('Links for chat');
  const filter = screen.getByRole('button', { name: 'This session (1)' });
  fireEvent.click(filter);
  expect(screen.queryByText('Other request')).toBeNull();
  fireEvent.click(filter);
  expect(screen.getByText('Other request')).toBeVisible();
  expect(fetch.mock.calls.every(([, init]) => !init?.method || init.method === 'GET')).toBe(true);
});

it('requires a device choice with multiple destinations and hides records without read access', async () => {
  const { view, fetch } = fixture(url => url === '/cloud/status' ? bound :
    url === '/devices' ? { devices: [desktop, { ...desktop, device_id: 'other' }] } : { tasks: [] });
  const ui = render(<DevicesAndTasksView {...view} />);
  expect(await screen.findByTestId('edge-device')).toHaveValue('');
  fireEvent.change(screen.getByTestId('edge-prompt'), { target: { value: 'Review' } });
  expect(screen.getByTestId('edge-dispatch')).toBeDisabled();
  ui.unmount();
  const denied = fixture(() => ({ tasks: [task] }), []);
  render(<DevicesAndTasksView {...denied.view} />);
  expect(screen.getByRole('status')).toHaveTextContent(/access/);
  expect(denied.fetch).not.toHaveBeenCalled();
  expect(fetch.mock.calls.some(([,init]) => init?.method === 'POST')).toBe(false);
});

it('preserves token on same-origin URL edit and provides an inline refresh button inside error alerts', async () => {
  let failWrite = true;
  const { settings } = fixture((url, init) => {
    if (url === '/cloud/status') return { ...bound, connected: false, cloud_url: null };
    if (init?.method === 'POST' && failWrite) throw Error('timeout');
    return { ...bound, connected: true, cloud_url: 'https://cloud.example.test' };
  });
  render(<CloudEdgeSettingsView {...settings} />);
  const urlInput = await screen.findByTestId('edge-url');
  const tokenInput = screen.getByTestId('edge-token');
  fireEvent.change(urlInput, { target: { value: 'https://cloud.example.test/a' } });
  fireEvent.change(tokenInput, { target: { value: 'tok-same-origin' } });
  fireEvent.change(urlInput, { target: { value: 'https://cloud.example.test/b' } });
  expect(tokenInput).toHaveValue('tok-same-origin');
  fireEvent.click(screen.getByRole('button', { name: 'Connect to Cloud' }));
  const alert = await screen.findByRole('alert');
  const inlineRefresh = within(alert).getByTestId('edge-error-refresh');
  failWrite = false;
  fireEvent.click(inlineRefresh);
  await waitFor(() => expect(screen.queryByTestId('edge-error-refresh')).toBeNull());
});

it('stops 5s idle polling on an unpaired disconnected desktop host', async () => {
  vi.useFakeTimers();
  const { sdk, fetch } = fixture((url) => {
    if (url === '/cloud/status') {
      return {
        runtime_profile: 'desktop',
        device_id: 'me',
        connected: false,
        cloud_url: null,
        tunnel_state: 'disconnected',
      };
    }
    if (url === '/devices') return { devices: [] };
    return { session_id: 'chat', target: { mode: 'local' } };
  });
  render(<ExecutionTargetSelector sdk={sdk} />);
  await act(() => vi.advanceTimersByTimeAsync(0));
  const initialCalls = fetch.mock.calls.length;
  expect(initialCalls).toBeGreaterThan(0);
  await act(() => vi.advanceTimersByTimeAsync(15000));
  expect(fetch).toHaveBeenCalledTimes(initialCalls);
});

it('offers verified organizations only after sign-in and resubmits the selected identifier', async () => {
  const choices = [{ id: 'one', name: 'Design' }, { id: 'two', name: 'Design' }];
  const requests: unknown[] = [];
  const endpoint = 'https://example.test';
  const { settings } = fixture((url, init) => {
    if (url === '/cloud/status') return { ...bound, connected: false };
    const body = JSON.parse(String(init?.body));
    expect(url).toBe('/cloud/connect?interactive=true');
    requests.push([body.email, body.tenant_id, Boolean(body.password)]);
    return !body.tenant_id ? { organizations: choices } : { login_issue: 'rejected' };
  });
  render(<CloudEdgeSettingsView {...settings} />);
  fireEvent.change(await screen.findByLabelText('Cloud Host URL'), { target: {value:endpoint} });
  fireEvent.click(screen.getByRole('tab', {name:'Email & Password'}));
  fireEvent.change(screen.getByLabelText('Account Email'), {target:{value:'member@example.test'}});
  fireEvent.change(screen.getByLabelText('Account Password'), {target:{value:'fixture'}});
  expect(screen.queryByRole('combobox')).toBeNull();
  const connect = screen.getByTestId('edge-connect');
  fireEvent.click(connect);
  const select = await screen.findByRole('combobox', {name:'Organization'});
  expect(select).toHaveValue('');
  expect(connect).toBeDisabled();
  expect(screen.getByRole('option', {name:/Design.*two/})).toBeVisible();
  fireEvent.change(select,{target:{value:'two'}});
  fireEvent.click(connect);
  expect(await screen.findByRole('alert')).toHaveTextContent(/email, password or organization/);
  expect(screen.getByLabelText('Account Password')).toHaveValue('');
  expect(screen.queryByRole('combobox')).toBeNull();
  expect(requests).toEqual([['member@example.test',null,true],['member@example.test','two',true]]);
});

it('keeps credentials only for a retry at the same endpoint, clearing them on identity changes', async () => {
  const { settings } = fixture(url => url === '/cloud/status' ? { ...bound, connected:false } : { login_issue:'network' });
  render(<CloudEdgeSettingsView {...settings} />);
  const url = await screen.findByLabelText('Cloud Host URL');
  fireEvent.change(url, {target:{value:'https://example.test'}});
  fireEvent.click(screen.getByRole('tab',{name:'Email & Password'}));
  fireEvent.change(screen.getByLabelText('Account Email'), {target:{value:'member@example.test'}});
  const password = screen.getByLabelText('Account Password');
  fireEvent.change(password, {target:{value:'fixture'}});
  fireEvent.click(screen.getByTestId('edge-connect'));
  expect(await screen.findByRole('alert')).toHaveTextContent(/connection/i);
  expect(password).toHaveValue('fixture');
  expect(screen.getByTestId('edge-connect')).toBeEnabled();
  fireEvent.change(url, {target:{value:'https://other.test'}});
  expect(password).toHaveValue('');
  expect(screen.queryByRole('alert')).toBeNull();
});

it('never chooses between several remote destinations and does not retarget a lost explicit choice', async () => {
  let devices = [desktop, {...desktop,device_id:'another',device_name:'Studio'}];
  const { view } = fixture(url => url === '/cloud/status' ? bound :
    url === '/devices' ? { devices } : { tasks: [] });
  render(<DevicesAndTasksView {...view} />);
  await screen.findByRole('option',{name:/Studio/});
  const device = screen.getByTestId('edge-device');
  fireEvent.change(screen.getByTestId('edge-prompt'),{target:{value:'Study'}});
  expect(device).toHaveValue('');
  expect(screen.getByTestId('edge-dispatch')).toBeDisabled();
  fireEvent.change(device,{target:{value:'another'}});
  expect(screen.getByTestId('edge-dispatch')).toHaveTextContent('Studio');
  devices = [desktop];
  fireEvent.click(screen.getByTestId('edge-refresh'));
  await waitFor(()=> expect(device).toHaveValue(''));
  expect(screen.getByTestId('edge-dispatch')).toBeDisabled();
  expect(screen.getByTestId('edge-prompt')).toHaveValue('Study');
});
