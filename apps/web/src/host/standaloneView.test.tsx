import React from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, it, expect, vi } from 'vitest';
import { HostAppShell } from './HostAppShell';
import { clientPluginRegistry } from './PluginUiSdk';
import { hostApiClient } from '@/services/hostApiClient';
import { SlotRegistry, SlotRegistryProvider } from '@/slots/SlotRegistry';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';

const baseAssembly: UiAssemblyDto = {
  active_plugins: ['demo.alpha'],
  views: [{
    plugin_id: 'demo.alpha', plugin_name: 'Alpha', full_view_id: 'demo.alpha:main',
    view: { id: 'main', title: 'Alpha', description: '', icon: 'box', nav_group: 'workspace',
      order: 10, chrome: 'standard', renderer: 'client_module', entry: null, declarative_spec: null },
    asset_url: null, module_url: null,
  }],
  commands: [], slots: [], settings_sections: [],
};

const disposers: (() => void)[] = [];
afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose();
  vi.restoreAllMocks();
});

it('keeps only the Bot workspace in an overlay when its navigation moves to Work', async () => {
  const { isStandalone } = await import('./StandaloneView');
  const bot = {
    ...baseAssembly.views[0], plugin_id: 'agistack.bot', full_view_id: 'agistack.bot:workspace',
    view: { ...baseAssembly.views[0].view, id: 'workspace', nav_group: 'work', entry: 'ui/client.mjs' },
  };
  expect(isStandalone(bot)).toBe(true);
  expect(isStandalone({ ...bot, plugin_id: 'other' })).toBe(false);
  expect(isStandalone({ ...bot, full_view_id: 'agistack.bot:other' })).toBe(false);
  expect(isStandalone({ ...bot, view: { ...bot.view, id: 'other' } })).toBe(false);
  expect(isStandalone({ ...bot, view: { ...bot.view, nav_group: 'workspace' } })).toBe(false);
  expect(isStandalone({ ...bot, view: { ...bot.view, renderer: 'sandbox_iframe' } })).toBe(false);
  expect(isStandalone({ ...bot, view: { ...bot.view, chrome: 'fullscreen' } })).toBe(false);
});

it('opens standalone header actions over a live canvas, closes on unload and preserves drafts', async () => {
  vi.spyOn(hostApiClient, 'getHealth').mockRejectedValue(new Error('offline'));
  vi.spyOn(hostApiClient, 'getPrincipal').mockResolvedValue({
    tenant_id: 'example', user_id: 'user', auth_method: 'ipc', email: '', role: 'member', permissions: [],
  });
  let nativeCommand: (cmd: string) => void = () => {};
  const onCommand = vi.fn();
  vi.stubGlobal('agistackDesktop', {
    onMenuCommand: (cb: typeof nativeCommand) => { nativeCommand = cb; return () => { nativeCommand = () => {}; }; },
  });
  disposers.push(() => vi.unstubAllGlobals());
  disposers.push(clientPluginRegistry.registerProvider({
    pluginId: 'demo.alpha', order: 1,
    provider: ({ hostRuntime, children }) => {
      React.useEffect(() => hostRuntime.onMenuCommand?.(onCommand), [hostRuntime]);
      return <>{children}</>;
    },
  }));
  const workspace = {
    ...baseAssembly.views[0],
    plugin_id: 'demo.overlay',
    full_view_id: 'demo.overlay:workspace',
    view: { ...baseAssembly.views[0].view, id: 'workspace', title: 'Overlay', nav_group: 'standalone' },
  };
  vi.spyOn(hostApiClient, 'getUiAssembly').mockResolvedValueOnce({
    ...baseAssembly,
    active_plugins: [...baseAssembly.active_plugins, workspace.plugin_id],
    views: [workspace, ...baseAssembly.views],
    slots: [{
      plugin_id: workspace.plugin_id, id: 'open', title: 'Open overlay', slot: 'header.actions',
      badge: null, renderer: 'client_module', description: '', order: 1,
      action_view: workspace.full_view_id, action_event: null,
      scope: 'root', entry: null, export_name: null, match_key: null, module_url: null, asset_url: null,
    }],
  }).mockResolvedValue(baseAssembly);
  disposers.push(clientPluginRegistry.registerView('demo.alpha:main', () => <input aria-label="Draft" />));
  disposers.push(clientPluginRegistry.registerView(workspace.full_view_id, ({ host }) => (
    <>
      <button onClick={host.onCloseView}>Return</button>
      <button onClick={host.onAssemblyChanged}>Unload</button>
    </>
  )));
  render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
  const input = await screen.findByLabelText('Draft');
  fireEvent.change(input, { target: { value: 'unfinished' } });
  const action = await screen.findByText('Open overlay');
  nativeCommand('new-session');
  expect(onCommand).toHaveBeenCalledTimes(1);
  fireEvent.click(action);
  nativeCommand('new-session');
  fireEvent.keyDown(window, { key: 'k', metaKey: true });
  expect(onCommand).toHaveBeenCalledTimes(1);
  expect(screen.getByRole('dialog')).toBeInTheDocument();
  expect(screen.getByTestId('host-app-shell')).toHaveAttribute('inert');
  const onCanvasDrop = vi.fn();
  window.addEventListener('drop', onCanvasDrop);
  fireEvent.drop(screen.getByRole('dialog'), { dataTransfer: { files: [new File(['a'], 'a.txt')] } });
  window.removeEventListener('drop', onCanvasDrop);
  expect(onCanvasDrop).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Return'));
  expect(screen.queryByRole('dialog')).toBeNull();
  nativeCommand('new-session');
  expect(onCommand).toHaveBeenCalledTimes(2);
  expect(input).toHaveValue('unfinished');
  fireEvent.click(screen.getByTestId('nav-host:settings'));
  expect(screen.getByTestId('host-app-shell')).toHaveAttribute('inert');
  nativeCommand('new-session');
  expect(onCommand).toHaveBeenCalledTimes(2);
  fireEvent.click(screen.getByTestId('settings-close-btn'));
  expect(screen.getByTestId('host-app-shell')).not.toHaveAttribute('inert');
  expect(screen.getByDisplayValue('unfinished')).toBe(input);
  fireEvent.click(action);
  fireEvent.click(screen.getByText('Unload'));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect(action).not.toBeInTheDocument();
  expect(screen.queryByText('Open overlay')).toBeNull();
  expect(screen.getByDisplayValue('unfinished')).toBe(input);
});

it('keeps an open leased standalone overlay mounted across live publication updates', async () => {
  const { StandaloneSurfaces } = await import('./StandaloneView');
  const { PackageBindings } = await import('@/plugins/packages/composition');
  const { createPluginUiSdk } = await import('./PluginUiSdk');
  const { NotificationCenter } = await import('./notifications/NotificationCenter');
  const { NotificationStore } = await import('./notifications/store');
  const pluginId = 'demo.overlay';
  const fullViewId = `${pluginId}:workspace`;
  const overlay = {
    ...baseAssembly.views[0],
    plugin_id: pluginId,
    full_view_id: fullViewId,
    view: { ...baseAssembly.views[0].view, id: 'workspace', title: 'Overlay', nav_group: 'standalone' },
  };
  const lease = {
    scope: 'page',
    plugin_id: pluginId,
    lease_id: '00000000-0000-4000-8000-000000000099',
    entry: `/api/v1/plugins/${pluginId}/leases/00000000-0000-4000-8000-000000000099/modules/${'a'.repeat(64)}/ui/main.mjs`,
    generation: 'gen-1',
    expires_at_ms: Date.now() + 60_000,
    graph: { plugins: [{ plugin_id: pluginId, rev: 'a'.repeat(64), sandbox: true, config: {}, external_imports: [], entries: [] }] },
    assembly: { ...baseAssembly, active_plugins: [pluginId], views: [overlay] },
  };
  disposers.push(clientPluginRegistry.registerView(fullViewId, () => <input aria-label="Overlay draft" />));
  const store = new NotificationStore();
  const makeSdk = (id: string) => createPluginUiSdk(id, { getPrincipal: () => null, navigate: vi.fn(), notify: vi.fn() });
  const hostContext = {
    principal: null, sidebarOpen: true, rightbarOpen: false,
    onToggleSidebar: vi.fn(), onToggleRightbar: vi.fn(), onOpenFile: vi.fn(),
    onOpenChanges: vi.fn(), onOpenSettings: vi.fn(), onOpenCommandPalette: vi.fn(),
    onNavigateView: vi.fn(), onNotify: vi.fn(), onAssemblyChanged: vi.fn().mockResolvedValue(undefined),
  };
  const tree = (gen: string) => {
    const assembly: UiAssemblyDto = {
      ...baseAssembly, active_plugins: [pluginId], views: [overlay],
      plugin_generations: { [pluginId]: gen },
    };
    return (
      <NotificationCenter store={store} assembly={assembly} status={[]} owner="u" session={null}
        refresh={vi.fn().mockResolvedValue(undefined)} origin={null} onOpen={vi.fn()}>
        <PackageBindings value={{ viewPages: new Map([[fullViewId, lease]]) }}>
          <StandaloneSurfaces overlay={overlay} assembly={assembly} principal={null} hostContext={hostContext}
            makeSdk={makeSdk} onNavigateView={vi.fn()} onNotify={vi.fn()} onRefreshAssembly={vi.fn().mockResolvedValue(undefined)} />
        </PackageBindings>
      </NotificationCenter>
    );
  };
  const ui = render(tree('gen-1'));
  const dialog = screen.getByRole('dialog');
  const draft = screen.getByLabelText('Overlay draft');
  fireEvent.change(draft, { target: { value: 'keep-me' } });
  ui.rerender(tree('gen-2'));
  expect(screen.getByRole('dialog')).toBe(dialog);
  expect(screen.getByLabelText('Overlay draft')).toHaveValue('keep-me');
});

it('lets a rendered non-retained standalone view publish its own indicator while isolating sibling views and split-entry root launchers', async () => {
  const { act, cleanup, renderHook } = await import('@testing-library/react');
  const { ExternalClientModuleHost } = await import('./ExternalClientModuleHost');
  const { PackageBindings } = await import('@/plugins/packages/composition');
  const { useHostPluginSdk } = await import('./useHostPluginSdk');
  const { clearPluginUiSlots, syncPluginUiSlots } = await import('./syncPluginUiSlots');
  const { SlotHost } = await import('@/slots/SlotRegistry');
  const pluginId = 'vendor.multi';
  const firstViewId = `${pluginId}:first`;
  const secondViewId = `${pluginId}:second`;
  const thirdViewId = `${pluginId}:third`;
  const firstLeaseId = crypto.randomUUID();
  const secondLeaseId = crypto.randomUUID();
  const rev = 'a'.repeat(64);
  const clientEntry = 'ui/client.mjs';
  const splitEntry = 'ui/launcher.mjs';
  const firstEntry = `/api/v1/plugins/${pluginId}/leases/${firstLeaseId}/modules/${rev}/${clientEntry}`;
  const secondEntry = `/api/v1/plugins/${pluginId}/leases/${secondLeaseId}/modules/${rev}/${clientEntry}`;
  const publishedClientUrl = `/api/v1/plugins/${pluginId}/assets/${clientEntry}?rev=${rev}`;
  const publishedSplitUrl = `/api/v1/plugins/${pluginId}/assets/${splitEntry}?rev=${rev}`;

  const viewDto = (id: string, moduleUrl: string, navGroup = 'standalone') => ({
    plugin_id: pluginId, plugin_name: 'Multi', full_view_id: `${pluginId}:${id}`,
    asset_url: null, module_url: moduleUrl,
    view: {
      id, title: id, description: '', icon: 'box', nav_group: navGroup, order: 1,
      chrome: 'standard' as const, renderer: 'client_module' as const, entry: clientEntry, declarative_spec: null,
    },
  });
  const slotDto = (id: string, actionView: string, entry: string, moduleUrl: string, exportName: string) => ({
    plugin_id: pluginId, id, title: id, slot: 'header.actions', badge: null,
    renderer: 'client_module' as const, description: '', order: 1,
    action_view: actionView, action_event: null, scope: 'root' as const,
    entry, export_name: exportName, match_key: null, module_url: moduleUrl, asset_url: null,
  });

  const firstSlot = slotDto('open-first', firstViewId, clientEntry, publishedClientUrl, 'FirstAction');
  const secondSlot = slotDto('open-second', secondViewId, clientEntry, publishedClientUrl, 'SecondAction');
  const thirdSlot = slotDto('open-third', thirdViewId, clientEntry, publishedClientUrl, 'ThirdAction');
  const splitSlot = slotDto('open-split', secondViewId, splitEntry, publishedSplitUrl, 'SplitAction');

  const firstLease = {
    scope: 'page' as const, plugin_id: pluginId, lease_id: firstLeaseId, entry: firstEntry, generation: 'gen-1',
    expires_at_ms: Date.now() + 60_000,
    graph: { plugins: [{ plugin_id: pluginId, rev, config: {}, sandbox: true, external_imports: [], entries: [firstEntry] }] },
    assembly: {
      ...baseAssembly, active_plugins: [pluginId],
      views: [viewDto('first', firstEntry)],
      slots: [{ ...firstSlot, module_url: firstEntry }],
    },
  };
  const secondLease = {
    scope: 'page' as const, plugin_id: pluginId, lease_id: secondLeaseId, entry: secondEntry, generation: 'gen-2',
    expires_at_ms: Date.now() + 60_000,
    graph: { plugins: [{ plugin_id: pluginId, rev, config: {}, sandbox: true, external_imports: [], entries: [secondEntry] }] },
    assembly: {
      ...baseAssembly, active_plugins: [pluginId],
      views: [viewDto('second', secondEntry)],
      slots: [{ ...secondSlot, module_url: secondEntry }],
    },
  };

  const pages = new Map([[pluginId, firstLease]]);
  const viewPages = new Map([[firstViewId, firstLease], [secondViewId, secondLease]]);
  const principal = {
    tenant_id: 't1', user_id: 'u1', auth_method: 'ipc', email: '', role: 'member', permissions: [],
  };
  const sdkHook = renderHook(() => useHostPluginSdk(
    [pluginId], principal, vi.fn(), vi.fn(), vi.fn(), { [pluginId]: 'gen-2' },
    undefined, undefined, pages, undefined, undefined, viewPages,
  ));

  let seenViewProps: Record<string, unknown> | undefined;
  let seenNonStandaloneProps: Record<string, unknown> | undefined;
  let seenMismatchedLeaseProps: Record<string, unknown> | undefined;
  let seenMismatchedUrlProps: Record<string, unknown> | undefined;
  const SecondView = (props: Record<string, unknown>) => {
    seenViewProps = props;
    const publish = props.publishIndicator as ((u: number | null, p: number | null) => void) | undefined;
    return <button type="button" data-testid="emit-second-indicator" onClick={() => publish?.(3, 1)}>Emit</button>;
  };
  const InsightsView = (props: Record<string, unknown>) => {
    seenNonStandaloneProps = props;
    return <span data-testid="insights-view">insights</span>;
  };
  const MismatchedLeaseView = (props: Record<string, unknown>) => {
    seenMismatchedLeaseProps = props;
    return <span data-testid="mismatched-lease-view">mismatch-lease</span>;
  };
  const MismatchedUrlView = (props: Record<string, unknown>) => {
    seenMismatchedUrlProps = props;
    return <span data-testid="mismatched-url-view">mismatch-url</span>;
  };
  const seenActionProps = new Map<string, Record<string, unknown>>();
  const renderAction = (testId: string) => (props: {
    sdk: { execution?: { id: string } };
    indicator?: { unread: number; pending: number } | null;
    requireStandaloneProvider?: boolean;
  }) => {
    seenActionProps.set(testId, props as Record<string, unknown>);
    const { sdk, indicator } = props;
    return (
      <span
        data-testid={testId}
        data-lease={sdk.execution?.id ?? 'none'}
        data-indicator={indicator === undefined ? 'disabled' : indicator === null ? 'neutral' : `${indicator.unread}/${indicator.pending}`}
      />
    );
  };

  const registry = new SlotRegistry();
  const load = vi.fn(async () => ({
    FirstAction: renderAction('header-first'),
    SecondAction: renderAction('header-second'),
    ThirdAction: renderAction('header-third'),
    SplitAction: renderAction('header-split'),
  }));
  const viewLoader = vi.fn(async () => ({
    agistackUi: {
      sdkVersion: 1,
      views: {
        second: SecondView,
        insights: InsightsView,
        mismatchLease: MismatchedLeaseView,
        mismatchUrl: MismatchedUrlView,
      },
    },
  }));
  vi.stubGlobal('fetch', vi.fn(async () => Response.json({
    plugins: [{
      plugin_id: pluginId, rev, config: {}, sandbox: true, external_imports: [],
      entries: [
        `/api/v1/plugins/${pluginId}/modules/${rev}/${clientEntry}`,
        `/api/v1/plugins/${pluginId}/modules/${rev}/${splitEntry}`,
      ],
    }],
  })));
  const hostContext = {
    principal, sidebarOpen: true, rightbarOpen: false,
    onToggleSidebar: vi.fn(), onToggleRightbar: vi.fn(), onOpenFile: vi.fn(),
    onOpenChanges: vi.fn(), onOpenSettings: vi.fn(), onOpenCommandPalette: vi.fn(),
    onNavigateView: vi.fn(), onNotify: vi.fn(), onAssemblyChanged: vi.fn().mockResolvedValue(undefined),
  };
  const secondOtherEntry = `/api/v1/plugins/${pluginId}/leases/${secondLeaseId}/modules/${rev}/ui/other.mjs`;
  const secondLeaseWithInsights = {
    ...secondLease,
    graph: {
      plugins: [{
        ...secondLease.graph.plugins[0],
        entries: [secondEntry, secondOtherEntry],
      }],
    },
    assembly: {
      ...secondLease.assembly,
      views: [
        ...secondLease.assembly.views,
        viewDto('insights', secondEntry, 'insights'),
        viewDto('mismatchLease', secondEntry, 'standalone'),
        viewDto('mismatchUrl', secondEntry, 'standalone'),
      ],
    },
  };

  try {
    syncPluginUiSlots(registry, [firstSlot, secondSlot, thirdSlot, splitSlot], vi.fn(), sdkHook.result.current, load);
    render(
      <PackageBindings value={{ pages, viewPages, pageOwners: new Set() }}>
        <SlotRegistryProvider registry={registry}>
          <SlotHost name="header.actions" props={{}} />
          <ExternalClientModuleHost
            fullViewId={secondViewId}
            title="Second"
            moduleUrl={secondEntry}
            lease={secondLeaseWithInsights}
            sdk={sdkHook.result.current(pluginId, secondViewId)}
            host={hostContext}
            moduleLoader={viewLoader as never}
            standaloneIndicator
          />
          <ExternalClientModuleHost
            fullViewId={`${pluginId}:insights`}
            title="Insights"
            moduleUrl={secondEntry}
            lease={secondLeaseWithInsights}
            sdk={sdkHook.result.current(pluginId, secondViewId)}
            host={hostContext}
            moduleLoader={viewLoader as never}
            standaloneIndicator
          />
          <ExternalClientModuleHost
            fullViewId={`${pluginId}:mismatchLease`}
            title="MismatchLease"
            moduleUrl={secondEntry}
            lease={secondLeaseWithInsights}
            sdk={sdkHook.result.current(pluginId, firstViewId)}
            host={hostContext}
            moduleLoader={viewLoader as never}
            standaloneIndicator
          />
          <ExternalClientModuleHost
            fullViewId={`${pluginId}:mismatchUrl`}
            title="MismatchUrl"
            moduleUrl={secondOtherEntry}
            lease={secondLeaseWithInsights}
            sdk={sdkHook.result.current(pluginId, secondViewId)}
            host={hostContext}
            moduleLoader={viewLoader as never}
            standaloneIndicator
          />
        </SlotRegistryProvider>
      </PackageBindings>,
    );

    const firstEl = await screen.findByTestId('header-first');
    const secondEl = await screen.findByTestId('header-second');
    const thirdEl = await screen.findByTestId('header-third');
    const splitEl = await screen.findByTestId('header-split');
    const emitBtn = await screen.findByTestId('emit-second-indicator');
    await screen.findByTestId('insights-view');
    await screen.findByTestId('mismatched-lease-view');
    await screen.findByTestId('mismatched-url-view');

    expect(seenViewProps?.pageServices).toBeUndefined();
    expect(typeof seenViewProps?.publishIndicator).toBe('function');
    expect(seenNonStandaloneProps?.publishIndicator).toBeUndefined();
    expect(seenMismatchedLeaseProps?.publishIndicator).toBeUndefined();
    expect(seenMismatchedUrlProps?.publishIndicator).toBeUndefined();
    expect(seenActionProps.get('header-second')?.requireStandaloneProvider).toBeUndefined();
    expect(secondEl).toHaveAttribute('data-indicator', 'neutral');

    await act(async () => { fireEvent.click(emitBtn); });

    expect(secondEl).toHaveAttribute('data-lease', secondLeaseId);
    expect(secondEl).toHaveAttribute('data-indicator', '3/1');
    expect(firstEl).toHaveAttribute('data-lease', firstLeaseId);
    expect(firstEl).toHaveAttribute('data-indicator', 'neutral');
    expect(thirdEl).toHaveAttribute('data-lease', 'none');
    expect(thirdEl).toHaveAttribute('data-indicator', 'disabled');
    expect(splitEl).toBeVisible();
    expect(splitEl).toHaveAttribute('data-lease', 'none');
    expect(splitEl).toHaveAttribute('data-indicator', 'disabled');
    act(() => clearPluginUiSlots(registry));
  } finally {
    clearPluginUiSlots(registry);
    vi.unstubAllGlobals();
    cleanup();
  }
});

it('requires StandaloneProvider compatibility on owned provider header actions while keeping non-owned header actions unconstrained', async () => {
  const { act, cleanup, renderHook } = await import('@testing-library/react');
  const { PackageBindings } = await import('@/plugins/packages/composition');
  const { useHostPluginSdk } = await import('./useHostPluginSdk');
  const { clearPluginUiSlots, syncPluginUiSlots } = await import('./syncPluginUiSlots');
  const { SlotHost } = await import('@/slots/SlotRegistry');
  const pluginId = 'agistack.bot';
  const viewId = `${pluginId}:inbox`;
  const leaseId = crypto.randomUUID();
  const rev = 'b'.repeat(64);
  const entry = 'ui/client.mjs';
  const leasedUrl = `/api/v1/plugins/${pluginId}/leases/${leaseId}/modules/${rev}/${entry}`;
  const slot = {
    plugin_id: pluginId, id: 'open-bot', title: 'Bot', slot: 'header.actions', badge: null,
    renderer: 'client_module' as const, description: '', order: 1,
    action_view: pluginId + ':workspace', action_event: null, scope: 'root' as const,
    entry, export_name: 'BotAction', match_key: null,
    module_url: `/api/v1/plugins/${pluginId}/assets/${entry}?rev=${rev}`, asset_url: null,
  };
  const lease = {
    scope: 'page' as const, plugin_id: pluginId, lease_id: leaseId, entry: leasedUrl, generation: 'gen-1',
    expires_at_ms: Date.now() + 60_000,
    graph: { plugins: [{ plugin_id: pluginId, rev, config: {}, sandbox: true, external_imports: [], entries: [leasedUrl] }] },
    assembly: {
      ...baseAssembly, active_plugins: [pluginId], sandbox_plugins:[pluginId],
      surface_bindings: { [pluginId]: {version:1,role:'standalone',target:'view' as const,key:'inbox',provider:'StandaloneProvider'} },
      views: [{
        plugin_id: pluginId, plugin_name: 'Bot', full_view_id: viewId, asset_url: null, module_url: leasedUrl,
        view: {
          id: 'inbox', title: 'Bot', description: '', icon: 'bot', nav_group: 'standalone',
          order: 1, chrome: 'standard' as const, renderer: 'client_module' as const, entry, declarative_spec: null,
        },
      }],
      slots: [{ ...slot, module_url: leasedUrl }],
    },
  };
  const principal = { tenant_id: 't1', user_id: 'u1', auth_method: 'ipc', email: '', role: 'member', permissions: ['agistack.bot:use'] };
  const pages = new Map([[pluginId, lease]]);
  const navigate = vi.fn();
  const sdkHook = renderHook(() => useHostPluginSdk(
    [pluginId], principal, navigate, vi.fn(), vi.fn(), { [pluginId]: 'gen-1' }, undefined, undefined, pages,
  ));
  let seenOwnedProps: Record<string, unknown> | undefined;
  const registry = new SlotRegistry();
  const load = vi.fn(async () => ({
    BotAction: (props: Record<string, unknown>) => {
      seenOwnedProps = props;
      return <span data-testid="owned-bot-action" />;
    },
  }));
  try {
    syncPluginUiSlots(registry, [slot], vi.fn(), sdkHook.result.current, load);
    render(
      <PackageBindings value={{ pages, viewPages: new Map(), pageOwners: new Set([pluginId]) }}>
        <SlotRegistryProvider registry={registry}><SlotHost name="header.actions" props={{}} /></SlotRegistryProvider>
      </PackageBindings>,
    );
    await screen.findByTestId('owned-bot-action');
    expect(seenOwnedProps?.requireStandaloneProvider).toBe(true);
    (seenOwnedProps?.open as () => void)();
    expect(navigate).toHaveBeenCalledWith(viewId);
    act(() => clearPluginUiSlots(registry));
  } finally {
    clearPluginUiSlots(registry);
    cleanup();
  }
});

