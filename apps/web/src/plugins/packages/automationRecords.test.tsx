import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { activeSession } from '@agistack/agent-runtime-ui/scope';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import { createPluginUiSdk, disposePluginUiSdk } from '@/host/PluginUiSdk';
import { AutomationNavigation } from './automationNavigation';
import { SessionRecords } from '@/host/frame/SessionRecords';
import { connectFrame } from '@/host/frame/bridge';

const workflows = 'agistack.workflows';
const schedules = 'agistack.orchestration';
const edge = 'agistack.cloud-edge';
const team = 'agistack.subagent-team';
const runtime = 'agistack.agent-runtime';
const views = ['host:workflows', schedules + ':schedules', team + ':team', edge + ':cloud-edge-devices', runtime + ':chat'];

afterEach(() => {
  cleanup();
  useSessionStore.getState().reset();
});

function setup(owner = workflows) {
  useSessionStore.getState().setActiveSession('active');
  const active = [workflows, schedules, team, edge, runtime];
  const permissions = active.map(id => id + ':read');
  const navigate = vi.fn();
  const automation = new AutomationNavigation();
  automation.update(views);
  const sdk = createPluginUiSdk(owner, {
    sources: { session: activeSession }, automation, getActivePlugins: () => active, navigate, notify: vi.fn(),
    getPrincipal: () => ({ tenant_id: 'tenant', user_id: 'user', email: '', role: 'viewer', auth_method: 'jwt', permissions }),
  });
  return { sdk, active, permissions, automation, navigate };
}

it('only opens a mounted read destination for the current record and never accepts alternate sessions or writes', async () => {
  const { sdk, active, permissions, automation, navigate } = setup();
  const open = (command: string, sessionId = 'active') => sdk.commands.execute(command, { sessionId });
  expect(sdk.commands.available('automation.workflows')).toBe(false);
  await expect(open('automation.jobs', 'other')).rejects.toThrow();
  await expect(open('automation.run')).rejects.toThrow();
  await open('automation.jobs');
  await open('automation.team');
  await open('automation.remote');
  await open('automation.chat');
  expect(navigate.mock.calls.flat()).toEqual([schedules + ':schedules/jobs', team + ':team', edge + ':cloud-edge-devices', runtime + ':chat']);
  active.splice(active.indexOf(team), 1);
  permissions.splice(permissions.indexOf(edge + ':read'), 1);
  automation.update(views.filter(view => view !== schedules + ':schedules'));
  for (const command of ['automation.team', 'automation.remote', 'automation.jobs']) {
    expect(sdk.commands.available(command)).toBe(false);
    await expect(open(command)).rejects.toThrow();
  }
  useSessionStore.getState().setActiveSession('new');
  await expect(open('automation.chat')).rejects.toThrow();
  expect(navigate).toHaveBeenCalledTimes(4);
  disposePluginUiSdk(sdk);
  await expect(open('automation.chat', 'new')).rejects.toThrow();
});

it('does not advertise records without the owning permission, a session or a supported owner', () => {
  const { sdk, permissions } = setup(edge);
  expect(sdk.commands.available('automation.workflows')).toBe(true);
  permissions.splice(permissions.indexOf(edge + ':read'), 1);
  expect(sdk.commands.available('automation.workflows')).toBe(false);
  expect(setup('other').sdk.commands.available('automation.workflows')).toBe(false);
  const other = setup(team);
  useSessionStore.getState().setActiveSession(null);
  expect(other.sdk.commands.available('automation.workflows')).toBe(false);
});

it('offers only related actions and closes the menu when navigating', () => {
  const { sdk, navigate } = setup();
  const tr = (key: string) => key;
  const { rerender } = render(<SessionRecords sessionId="wrong" sdk={sdk} t={tr} />);
  expect(screen.queryByText('automation.sameSession')).toBeNull();
  rerender(<SessionRecords sessionId="active" sdk={sdk} t={tr} />);
  const trigger = screen.getByText('automation.sameSession');
  fireEvent.click(trigger);
  fireEvent.click(screen.getByRole('button', { name: 'automation.jobs' }));
  expect(navigate).toHaveBeenCalledWith(schedules + ':schedules/jobs');
  expect(trigger.closest('details')?.open).toBe(false);
});

it('authorizes a gesture only from the declared workflow slot', async () => {
  const { sdk, navigate } = setup();
  const signal = new AbortController();
  let gesture = false;
  const send = (slot: string) => {
    const port = { close: vi.fn() } as unknown as MessagePort;
    connectFrame({ sdk, surface: 'slot', name: 'WorkflowPanel', slot, props: () => ({}), send: vi.fn(),
      width: vi.fn(), fail: vi.fn(), gesture: () => gesture }, port, signal.signal);
    port.onmessage!(new MessageEvent('message', {
      data: { id: 1, method: 'command', args: ['automation.jobs', { sessionId: 'active' }] },
    }));
  };
  send('orchestration.workflows');
  gesture = true;
  send('header.actions');
  await Promise.resolve();
  expect(navigate).not.toHaveBeenCalled();
  send('orchestration.workflows');
  expect(navigate).toHaveBeenCalledWith(schedules + ':schedules/jobs');
  signal.abort();
});
