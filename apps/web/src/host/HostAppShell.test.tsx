import React from 'react';
import { usePluginSdk } from '@agistack/plugin-ui-sdk';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { DeclarativeViewRenderer } from '@/host/DeclarativeViewRenderer';
import { HostAppShell } from '@/host/HostAppShell';
import { usePanel } from './notifications/panels';
import {
  clientPluginRegistry,
  createPluginUiSdk,
  type HostViewContext,
  type PluginUiSdk,
} from '@/host/PluginUiSdk';
import { SandboxIframeHost } from '@/host/SandboxIframeHost';
import { UnifiedSettingsAssembler } from '@/host/UnifiedSettingsAssembler';
import { hostApiClient } from '@/services/hostApiClient';
import { SlotRegistry, SlotRegistryProvider } from '@/slots/SlotRegistry';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';

import { baseAssembly, samplePrincipal, StubWebSocket } from '@/integration/ShellFixtures';

describe('HostAppShell & Zero-Privilege Frontend Assembly', () => {
  const disposers: (() => void)[] = [];
  const origWebSocket = globalThis.WebSocket;

  beforeEach(() => {
    vi.restoreAllMocks();
    (globalThis as unknown as { WebSocket: unknown }).WebSocket = StubWebSocket;
    vi.spyOn(hostApiClient, 'getHealth').mockResolvedValue({
      status: 'ok',
      profile: 'desktop',
      version: '0.2.0',
      active_capabilities: [],
      active_plugins: ['demo.alpha', 'demo.declarative', 'demo.sandbox'],
    });
    vi.spyOn(hostApiClient, 'getPrincipal').mockResolvedValue(samplePrincipal);
    vi.spyOn(hostApiClient, 'getUiAssembly').mockResolvedValue(baseAssembly);
  });

  afterEach(() => {
    while (disposers.length > 0) {
      disposers.pop()?.();
    }
    (globalThis as unknown as { WebSocket: unknown }).WebSocket = origWebSocket;
  });

  it('keeps search, sidebar and history on the confirmed instance and guards a dirty editor', async () => {
    const sections = ['demo.alpha', 'demo.sandbox'].map((plugin_id, i) => ({
      ...baseAssembly.settings_sections[0], plugin_id, category:'workspace',
      plugin_name: i ? 'Another tool' : 'First tool',
    }));
    vi.mocked(hostApiClient.getUiAssembly).mockResolvedValue({
      ...baseAssembly, settings_sections: sections, host_access: { can_manage_plugins: true } as UiAssemblyDto['host_access'],
    });
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockImplementation(async plugin_id =>
      ({ plugin_id, config: { endpoint: plugin_id }, revision: 2, patchRevision: 5 }));
    disposers.push(clientPluginRegistry.registerView('demo.alpha:main', () => <div>Editor</div>));
    const start = () => render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
    const app = start();
    fireEvent.click(await screen.findByTestId('nav-host:settings'));
    fireEvent.change(screen.getByRole('searchbox'), {target: {value: 'Another tool'}});
    fireEvent.click(screen.getByRole('button', {name: 'Another tool'}));
    const field = await screen.findByDisplayValue('demo.sandbox');
    const selected = '#/settings/workspace/demo.sandbox%3Aconfig';
    expect(location.hash).toBe(selected);
    fireEvent.change(field, {target:{value:'unsaved'}});
    fireEvent.click(screen.getByTestId('settings-cat-general'));
    expect(location.hash).toBe(selected);
    fireEvent.click(screen.getByRole('button', {name:'Cancel'}));
    expect(field).toHaveValue('unsaved');
    act(() => {
      history.pushState(null, '', '#/settings/general');
      window.dispatchEvent(new HashChangeEvent('hashchange'));
    });
    expect(location.hash).toBe(selected);
    fireEvent.click(screen.getByRole('button', {name:'Cancel'}));
    expect(field).toHaveValue('unsaved');
    fireEvent.click(screen.getByTestId('settings-cat-general'));
    fireEvent.click(screen.getByRole('button', {name: /Discard changes/i}));
    expect(location.hash).toBe('#/settings/general');
    fireEvent.click(screen.getByTestId('settings-cat-workspace'));
    await screen.findByDisplayValue('demo.alpha');
    expect(location.hash).toBe('#/settings/workspace/demo.alpha%3Aconfig');
    app.unmount();
    const original = location.href;
    try {
      history.replaceState(null, '', selected);
      const restored = start();
      await screen.findByDisplayValue('demo.sandbox');
      expect(screen.getByTestId('settings-cat-workspace')).toHaveAttribute('aria-current', 'page');
      restored.unmount();
      history.replaceState(null, '', '#/settings/workspace/missing%3Aconfig');
      const missing = start();
      await screen.findByTestId('general-settings-pane');
      expect(screen.getByText(/settings are unavailable/i)).toBeVisible();
      expect(screen.queryByDisplayValue('demo.alpha')).toBeNull();
      expect(location.hash).toBe('#/settings/general');
      missing.unmount();
    } finally {
      history.replaceState(null, '', original);
    }
  });

  it('keeps a settings issue addressable after removing an unrelated provider', async () => {
    disposers.push(clientPluginRegistry.registerProvider({ pluginId:'demo.declarative', order:1, provider:({children}) => <>{children}</> }));
    disposers.push(clientPluginRegistry.registerView('demo.alpha:main', ({ host }) => {
      const panel = usePanel('config:demo.alpha', false);
      return <><button onClick={() => { panel.report('write','notice.checkChange'); void host.onAssemblyChanged(); }}>Change plugins</button>
        <button onClick={() => panel.resolve('write')}>Verify change</button></>;
    }));
    const next = { ...baseAssembly, active_plugins:['demo.alpha'], views:[baseAssembly.views[0]] };
    vi.mocked(hostApiClient.getUiAssembly).mockResolvedValueOnce(baseAssembly).mockResolvedValue(next);
    render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
    fireEvent.click(await screen.findByText('Change plugins'));
    await waitFor(() => expect(screen.queryByTestId('nav-view-demo.declarative:analyzer')).toBeNull());
    expect(screen.getByRole('button', {name:/Notifications, items/})).toBeVisible();
    fireEvent.click(screen.getByText('Verify change'));
    expect(screen.getByRole('button', {name:'Notifications'})).toBeVisible();
  });

  it('returns from palette notifications to the editor with its selection intact', async () => {
    disposers.push(clientPluginRegistry.registerView('demo.alpha:main', () => <textarea aria-label="Task" />));
    render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
    const editor = await screen.findByRole('textbox', {name:'Task'}) as HTMLTextAreaElement;
    editor.focus();
    fireEvent.change(editor, {target:{value:'Keep writing'}});
    editor.setSelectionRange(1,5);
    fireEvent.keyDown(editor, { ctrlKey:true, key:'k' });
    const search = screen.getByLabelText('Filter commands');
    fireEvent.change(search, { target:{ value:'notifications' } });
    fireEvent.keyDown(search, { key:'Enter' });
    fireEvent.keyDown(screen.getByRole('dialog', { name:'Notifications' }), {key:'Escape'});
    expect(editor).toHaveFocus();
    expect([editor.selectionStart, editor.selectionEnd]).toEqual([1,5]);
  });

  it('opens notifications without the sidebar and keeps identity verification in the active layer', async () => {
    disposers.push(clientPluginRegistry.registerView('demo.alpha:main', () => <div>Editor</div>));
    render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
    const bell = await screen.findByRole('button', { name:'Notifications' });
    fireEvent.click(screen.getByRole('button', { name:'Collapse sidebar' }));
    fireEvent.keyDown(window, { ctrlKey:true, key:'k' });
    const search = screen.getByLabelText('Filter commands');
    fireEvent.change(search, { target:{ value:'notifications' } });
    fireEvent.keyDown(search, { key:'Enter' });
    const panel = screen.getByRole('dialog', { name:'Notifications' });
    fireEvent.keyDown(panel, {key:'Escape'});
    expect(bell).toHaveFocus();
    act(() => window.dispatchEvent(new Event('agistack:identity-check')));
    expect(screen.getByRole('alert')).toHaveTextContent('Writes are paused.');
    fireEvent.keyDown(window, { ctrlKey:true, key:',' });
    expect(screen.getByTestId('settings-modal')).toContainElement(screen.getByRole('alert'));
    expect(screen.getAllByText(/Writes are paused/)).toHaveLength(1);
    await act(async () => { window.dispatchEvent(new Event('agistack:identity-ok')); });
    expect(screen.queryByText(/Writes are paused/)).toBeNull();
  });

  it('dynamically assembles plugin views, sandboxed iframes, declarative views, and sidebar widgets from /api/v1/ui/assembly', async () => {
    disposers.push(
      clientPluginRegistry.registerView('demo.alpha:main', ({ sdk }) => (
        <div data-testid="alpha-client-view">Alpha Mounted ({sdk.pluginId}) via {usePluginSdk().pluginId}</div>
      )),
    );
    disposers.push(
      clientPluginRegistry.registerSidebarWidget({
        pluginId: 'demo.alpha',
        id: 'alpha-sidebar',
        order: 1,
        component: () => <div data-testid="alpha-sidebar-widget">Alpha Sidebar {usePluginSdk().pluginId}</div>,
      }),
    );

    const reg = new SlotRegistry();
    render(
      <SlotRegistryProvider registry={reg}>
        <HostAppShell />
      </SlotRegistryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('nav-view-demo.alpha:main')).toBeInTheDocument();
      expect(screen.getByTestId('nav-view-demo.declarative:analyzer')).toBeInTheDocument();
      expect(screen.getByTestId('nav-view-demo.sandbox:playground')).toBeInTheDocument();
      expect(screen.getByTestId('alpha-client-view')).toHaveTextContent('Alpha Mounted (demo.alpha) via demo.alpha');
      expect(screen.getByTestId('alpha-sidebar-widget')).toHaveTextContent('Alpha Sidebar demo.alpha');
    });

    // Switch to sandbox_iframe view and verify strict opaque sandbox without allow-same-origin
    fireEvent.click(screen.getByTestId('nav-view-demo.sandbox:playground'));
    const iframeHost = await screen.findByTestId('sandbox-iframe-host-demo.sandbox');
    const iframe = iframeHost.querySelector('iframe');
    expect(iframe).not.toBeNull();
    expect(iframe?.getAttribute('sandbox')).toBe('allow-scripts');
    expect(iframe?.getAttribute('src')).toBe('/api/v1/plugins/demo.sandbox/assets/ui/index.html');

    // Switch to declarative view
    fireEvent.click(screen.getByTestId('nav-view-demo.declarative:analyzer'));
    expect(await screen.findByTestId('declarative-view-demo.declarative')).toBeInTheDocument();

    // Switch to Host Unified Settings Assembler
    fireEvent.click(screen.getByTestId('nav-host:settings'));
    expect(await screen.findByTestId('general-settings-pane')).toBeInTheDocument();
    expect(screen.queryByTestId('schema-settings-demo.alpha')).toBeNull();
  });

  it('isolates crashing plugin views via SlotEntryBoundary without crashing Host navigation', async () => {
    const consoleSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    const CrashingView = (): React.JSX.Element => {
      throw new Error('simulated plugin crash');
    };
    disposers.push(clientPluginRegistry.registerView('demo.alpha:main', CrashingView));

    render(
      <SlotRegistryProvider registry={new SlotRegistry()}>
        <HostAppShell />
      </SlotRegistryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('plugin-view-crashed')).toBeInTheDocument();
    });

    // Host Platform navigation remains completely responsive
    fireEvent.click(screen.getByTestId('nav-host:settings'));
    expect(await screen.findByTestId('general-settings-pane')).toBeInTheDocument();
    consoleSpy.mockRestore();
  });

  it('dispatches DeclarativeViewRenderer submissions through PluginUiSdk scoped route', async () => {
    const fetchMock = vi.fn().mockResolvedValue({ words: 3, chars: 15 });
    const sdk: PluginUiSdk = {
      ...createPluginUiSdk('demo.declarative', {
        getPrincipal: () => samplePrincipal,
        navigate: vi.fn(),
        notify: vi.fn(),
      }),
      routes: {
        stream: vi.fn(),
        url: (p) => `/api/v1/p/demo.declarative${p}`,
        fetch: fetchMock,
      },
    };

    render(
      <DeclarativeViewRenderer
        pluginId="demo.declarative"
        title="Text Analyzer"
        spec={baseAssembly.views[1].view.declarative_spec}
        sdk={sdk}
      />,
    );

    fireEvent.change(screen.getByLabelText('Input Text'), {
      target: { value: 'hello zero priv' },
    });
    fireEvent.click(screen.getByText('Analyze'));

    await waitFor(() => {
      expect(fetchMock).toHaveBeenCalledWith(
        '/analyze',
        expect.objectContaining({
          method: 'POST',
          body: JSON.stringify({ text: 'hello zero priv' }),
        }),
      );
      expect(screen.getByTestId('declarative-result-demo.declarative')).toHaveTextContent(
        '"words": 3',
      );
    });
  });

  it('bridges SandboxIframeHost postMessage SDK requests and responds cleanly', async () => {
    const notifySpy = vi.fn();
    const sdk = createPluginUiSdk('demo.sandbox', {
      getPrincipal: () => samplePrincipal,
      navigate: vi.fn(),
      notify: notifySpy,
    });

    const { container } = render(
      <SandboxIframeHost
        pluginId="demo.sandbox"
        title="JSON Playground"
        assetUrl="/api/v1/plugins/demo.sandbox/assets/ui/index.html"
        sdk={sdk}
      />,
    );

    const iframe = container.querySelector('iframe') as HTMLIFrameElement;
    expect(iframe.getAttribute('sandbox')).toBe('allow-scripts');
    const mockPostMessage = vi.fn();
    Object.defineProperty(iframe, 'contentWindow', {
      value: { postMessage: mockPostMessage },
      configurable: true,
    });

    act(() => {
      window.dispatchEvent(
        new MessageEvent('message', {
          source: iframe.contentWindow,
          data: {
            type: 'agistack:sdk:request',
            id: 42,
            method: 'ui.notify',
            params: { message: 'hello from sandbox iframe' },
          },
        }),
      );
    });

    await waitFor(() => {
      expect(notifySpy).not.toHaveBeenCalled();
      expect(mockPostMessage).toHaveBeenCalledWith(
        { type: 'agistack:sdk:response', id: 42, result: { ok: true } },
        '*',
      );
    });
  });

  it('removes disabled surfaces immediately and restores the selected view after a hot upgrade', async () => {
    disposers.push(
      clientPluginRegistry.registerView('demo.alpha:main', ({ host }) => (
        <button
          type="button"
          data-testid="trigger-assembly-refresh"
          onClick={() => void host.onAssemblyChanged()}
        >
          Refresh Assembly
        </button>
      )),
    );
    disposers.push(
      clientPluginRegistry.registerSidebarWidget({
        pluginId: 'demo.alpha',
        id: 'alpha-sidebar',
        order: 1,
        component: () => <div data-testid="alpha-sidebar-widget">Alpha Sidebar</div>,
      }),
    );

    const reducedAssembly: UiAssemblyDto = {
      ...baseAssembly,
      active_plugins: ['demo.declarative'],
      views: [baseAssembly.views[1]],
      settings_sections: [],
    };
    const asmSpy = vi
      .spyOn(hostApiClient, 'getUiAssembly')
      .mockResolvedValueOnce(baseAssembly)
      .mockResolvedValueOnce(reducedAssembly)
      .mockResolvedValue(baseAssembly);

    render(
      <SlotRegistryProvider registry={new SlotRegistry()}>
        <HostAppShell />
      </SlotRegistryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('nav-view-demo.alpha:main')).toBeInTheDocument();
      expect(screen.getByTestId('alpha-sidebar-widget')).toBeInTheDocument();
    });

    fireEvent.click(screen.getByTestId('trigger-assembly-refresh'));

    await waitFor(() => {
      expect(asmSpy).toHaveBeenCalledTimes(2);
      expect(screen.queryByTestId('nav-view-demo.alpha:main')).not.toBeInTheDocument();
      expect(screen.queryByTestId('alpha-sidebar-widget')).not.toBeInTheDocument();
      expect(screen.getByTestId('declarative-view-demo.declarative')).toBeInTheDocument();
    });
    fireEvent(window, new Event('online'));
    await screen.findByTestId('trigger-assembly-refresh');
    expect(screen.queryByTestId('declarative-view-demo.declarative')).not.toBeInTheDocument();
  });

  it('saves plugin settings through UnifiedSettingsAssembler and refreshes assembly', async () => {
    vi.spyOn(hostApiClient, 'getPluginConfigVersioned').mockResolvedValue({
      plugin_id: 'demo.alpha', revision: 1, patchRevision: 9, config: baseAssembly.settings_sections[0].value,
    });
    const updateSpy = vi.spyOn(hostApiClient, 'updatePluginConfig').mockResolvedValue({
      plugin_id: 'demo.alpha',
      config: { endpoint: 'https://updated.example', api_token: '[REDACTED]' },
      revision: 2,
    });
    const refreshSpy = vi.fn().mockResolvedValue(undefined);
    const notifySpy = vi.fn();

    render(
      <SlotRegistryProvider registry={new SlotRegistry()}>
        <UnifiedSettingsAssembler
          section={baseAssembly.settings_sections[0]} canManageConfig
          principal={samplePrincipal}
          onNavigateView={vi.fn()}
          onNotify={notifySpy}
          onRefreshAssembly={refreshSpy}
        />
      </SlotRegistryProvider>,
    );

    const endpointInput = await screen.findByDisplayValue('https://alpha.example');
    fireEvent.change(endpointInput, { target: { value: 'https://updated.example' } });
    fireEvent.click(screen.getByText('Save Settings'));

    await waitFor(() => {
      expect(updateSpy).toHaveBeenCalledWith(
        'demo.alpha',
        expect.objectContaining({
          config: expect.objectContaining({ endpoint: 'https://updated.example' }), expected_revision: 1, expected_patch_revision: 9,
        }),
      );
      expect(refreshSpy).toHaveBeenCalled();
    });
  });

  it('suppresses host workspace header when view declares chrome=fullscreen without hardcoded plugin IDs', async () => {
    disposers.push(
      clientPluginRegistry.registerView('demo.alpha:main', () => (
        <div data-testid="alpha-fullscreen-view">Fullscreen Studio</div>
      )),
    );
    const fullscreenAssembly: UiAssemblyDto = {
      ...baseAssembly,
      views: [
        {
          ...baseAssembly.views[0],
          view: {
            ...baseAssembly.views[0].view,
            chrome: 'fullscreen',
          },
        },
        ...baseAssembly.views.slice(1),
      ],
    };
    vi.spyOn(hostApiClient, 'getUiAssembly').mockResolvedValue(fullscreenAssembly);

    render(
      <SlotRegistryProvider registry={new SlotRegistry()}>
        <HostAppShell />
      </SlotRegistryProvider>,
    );

    await waitFor(() => {
      expect(screen.getByTestId('alpha-fullscreen-view')).toBeInTheDocument();
    });
    expect(screen.queryByTestId('host-workspace-header')).not.toBeInTheDocument();

    fireEvent.click(screen.getByTestId('nav-view-demo.declarative:analyzer'));
    await waitFor(() => {
      expect(screen.getByTestId('host-workspace-header')).toBeInTheDocument();
    });
  });

  it('gates Host SSE subscription on principal permissions so Cloud viewer never opens /api/v1/events/stream', async () => {
    const openedUrls: string[] = [];
    class SpyEventSource {
      onopen: (() => void) | null = null;
      onmessage: ((ev: { data: string }) => void) | null = null;
      onerror: (() => void) | null = null;
      constructor(url: string) {
        openedUrls.push(url);
      }
      close(): void {}
    }
    const origEs = globalThis.EventSource;
    (globalThis as unknown as { EventSource: unknown }).EventSource = SpyEventSource;

    try {
      const viewerPrincipal: PrincipalDto = {
        user_id: 'usr-viewer',
        email: 'viewer@cloud.test',
        tenant_id: 'acme',
        role: 'viewer',
        permissions: ['agistack.agent-runtime:read'],
        auth_method: 'jwt',
      };
      vi.spyOn(hostApiClient, 'getPrincipal').mockResolvedValue(viewerPrincipal);

      const { unmount } = render(
        <SlotRegistryProvider registry={new SlotRegistry()}>
          <HostAppShell />
        </SlotRegistryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByTestId('nav-view-demo.alpha:main')).toBeInTheDocument();
      });
      expect(openedUrls).toHaveLength(1);
      expect(openedUrls.shift()).toContain('/api/v1/ui/stream?topics=host.ui.changed');
      unmount();

      // Member with host:events:inspect DOES open the multiplexed SSE stream.
      const memberPrincipal: PrincipalDto = {
        ...viewerPrincipal,
        role: 'member',
        permissions: ['host:events:inspect'],
      };
      vi.spyOn(hostApiClient, 'getPrincipal').mockResolvedValue(memberPrincipal);

      render(
        <SlotRegistryProvider registry={new SlotRegistry()}>
          <HostAppShell />
        </SlotRegistryProvider>,
      );

      await waitFor(() => {
        expect(openedUrls).toHaveLength(1);
      });
      expect(openedUrls[0]).toContain('/api/v1/events/stream?topics=');
      expect(openedUrls[0]).toContain('host.ui.changed');
    } finally {
      (globalThis as unknown as { EventSource: unknown }).EventSource = origEs;
    }
  });

  it('caches per-plugin PluginUiSdk stably across shell updates and isolates crashing ClientPluginProviders', async () => {
    const seenSdks: PluginUiSdk[] = [];
    const seenHosts: HostViewContext[] = [];
    let providerUnmounted = false;
    let triggerProviderLocalTick: (() => void) | null = null;

    disposers.push(
      clientPluginRegistry.registerProvider({
        pluginId: 'demo.alpha',
        order: 1,
        provider: ({ children }) => {
          const [tick, setTick] = React.useState(0);
          triggerProviderLocalTick = () => setTick((t) => t + 1);
          React.useEffect(() => {
            return () => {
              providerUnmounted = true;
            };
          }, []);
          return <div data-provider-tick={tick}>{children}</div>;
        },
      }),
    );

    disposers.push(
      clientPluginRegistry.registerProvider({
        pluginId: 'demo.declarative',
        order: 2,
        provider: () => {
          throw new Error('boom provider crash');
        },
      }),
    );

    disposers.push(
      clientPluginRegistry.registerView('demo.alpha:main', ({ sdk, host }) => {
        seenSdks.push(sdk);
        seenHosts.push(host);
        return (
          <div data-testid="alpha-stable-view">
            <button
              type="button"
              data-testid="emit-notice"
              onClick={() => host.onNotify('hello notice')}
            >
              Notify
            </button>
          </div>
        );
      }),
    );

    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      const { unmount } = render(
        <SlotRegistryProvider registry={new SlotRegistry()}>
          <HostAppShell />
        </SlotRegistryProvider>,
      );

      // Even though demo.declarative's provider threw, HostAppShell still renders demo.alpha:main!
      await waitFor(() => {
        expect(screen.getByTestId('alpha-stable-view')).toBeInTheDocument();
      });

      const settledSdk = seenSdks[seenSdks.length - 1];
      const settledHost = seenHosts[seenHosts.length - 1];
      const renderCountBeforeTick = seenHosts.length;
      expect(settledSdk.auth.getPrincipal()?.user_id).toBe('usr-admin');

      // Local state tick inside ClientPluginProvider does NOT invalidate HostViewContext or PluginUiSdk
      act(() => {
        triggerProviderLocalTick?.();
      });
      expect(seenHosts.length).toBe(renderCountBeforeTick);
      expect(seenSdks[seenSdks.length - 1]).toBe(settledSdk);
      expect(seenHosts[seenHosts.length - 1]).toBe(settledHost);

      // An undeclared plugin cannot display a shell notification.
      fireEvent.click(screen.getByTestId('emit-notice'));
      expect(screen.queryByText('hello notice')).toBeNull();
      fireEvent.click(screen.getByRole('button', {name:/Notifications/}));
      expect(screen.queryByText('hello notice')).toBeNull();
      expect(seenSdks[seenSdks.length - 1]).toBe(settledSdk);
      expect(seenHosts[seenHosts.length - 1]).toBe(settledHost);

      unmount();
      expect(providerUnmounted).toBe(true);
    } finally {
      errSpy.mockRestore();
    }
  });

  it('mounts React.lazy plugin views inside Suspense and isolates rejected lazy chunks via SlotEntryBoundary', async () => {
    let resolveLazy!: (mod: { default: React.ComponentType }) => void;
    const LazyGood = React.lazy(
      () =>
        new Promise<{ default: React.ComponentType }>((resolve) => {
          resolveLazy = resolve;
        }),
    );
    const LazyBad = React.lazy(() => Promise.reject(new Error('chunk load failed')));

    disposers.push(
      clientPluginRegistry.registerView('demo.alpha:main', () => <LazyGood />),
    );
    disposers.push(
      clientPluginRegistry.registerView('demo.declarative:analyzer', () => <LazyBad />),
    );
    vi.spyOn(hostApiClient, 'getUiAssembly').mockResolvedValue({
      ...baseAssembly,
      views: [
        baseAssembly.views[0],
        {
          ...baseAssembly.views[1],
          view: { ...baseAssembly.views[1].view, renderer: 'client_module' },
        },
      ],
    });

    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      render(
        <SlotRegistryProvider registry={new SlotRegistry()}>
          <HostAppShell />
        </SlotRegistryProvider>,
      );

      // Loading fallback appears while lazy chunk is pending
      await waitFor(() => {
        expect(screen.getByText('Loading...')).toBeInTheDocument();
      });

      // Resolving chunk mounts the lazy plugin view
      act(() => {
        resolveLazy({
          default: () => <div data-testid="lazy-resolved-view">Loaded Lazy View</div>,
        });
      });
      await waitFor(() => {
        expect(screen.getByTestId('lazy-resolved-view')).toBeInTheDocument();
      });

      // Navigating to a rejecting lazy view triggers outer SlotEntryBoundary fallback
      fireEvent.click(screen.getByTestId('nav-view-demo.declarative:analyzer'));
      await waitFor(() => {
        expect(screen.getByTestId('plugin-view-crashed')).toBeInTheDocument();
      });
    } finally {
      errSpy.mockRestore();
    }
  });

  it('transitions cleanly across 1280px docked -> 768px docked -> 767px overlay drawer -> backdrop close -> reopen -> 1280px docked', async () => {
    const origInnerWidth = window.innerWidth;
    const setViewport = (width: number) => {
      Object.defineProperty(window, 'innerWidth', { value: width, configurable: true });
      act(() => {
        window.dispatchEvent(new Event('resize'));
      });
    };

    try {
      Object.defineProperty(window, 'innerWidth', { value: 1280, configurable: true });
      render(
        <SlotRegistryProvider registry={new SlotRegistry()}>
          <HostAppShell />
        </SlotRegistryProvider>,
      );

      await waitFor(() => {
        expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();
        expect(screen.getByTestId('nav-view-demo.alpha:main')).toBeInTheDocument();
      });

      const shell = screen.getByTestId('host-app-shell');

      // 1280px: docked desktop layout with resize separator and no backdrop
      expect(shell.className).not.toContain('left-overlay-mode');
      expect(screen.queryByTestId('sidebar-drawer-backdrop')).not.toBeInTheDocument();
      expect(screen.getByRole('separator', { name: 'Resize left sidebar' })).toBeInTheDocument();

      // 768px: exact boundary still docked with resize separator and no backdrop
      setViewport(768);
      expect(shell.className).not.toContain('left-overlay-mode');
      expect(screen.queryByTestId('sidebar-drawer-backdrop')).not.toBeInTheDocument();
      expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();
      expect(screen.getByRole('separator', { name: 'Resize left sidebar' })).toBeInTheDocument();

      // The docked sidebar must not take over the work surface when the viewport shrinks.
      setViewport(767);
      expect(shell.className).toContain('left-overlay-mode');
      expect(screen.queryByTestId('sidebar-drawer-backdrop')).toBeNull();
      expect(screen.getByRole('main')).not.toHaveAttribute('inert');
      setViewport(1280);
      expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();

      // Keep keyboard navigation inside an already focused sidebar during a resize.
      const settings = screen.getByTestId('nav-host:settings');
      settings.focus();
      setViewport(767);
      expect(settings).toHaveFocus();
      await waitFor(() => {
        expect(screen.getByTestId('sidebar-drawer-backdrop')).toBeInTheDocument();
      });
      expect(shell.className).toContain('left-overlay-mode');
      expect(shell.style.gridTemplateColumns).toBe('minmax(0px, 1fr)');
      expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();
      expect(
        screen.queryByRole('separator', { name: 'Resize left sidebar' }),
      ).not.toBeInTheDocument();

      // Clicking backdrop closes the overlay drawer
      fireEvent.click(screen.getByTestId('sidebar-drawer-backdrop'));
      await waitFor(() => {
        expect(screen.queryByTestId('sidebar-drawer-backdrop')).not.toBeInTheDocument();
        expect(screen.queryByTestId('host-sidebar')).not.toBeInTheDocument();
      });

      // Clicking Open sidebar reopens the overlay drawer at 767px
      fireEvent.click(screen.getByRole('button', { name: 'Open sidebar' }));
      await waitFor(() => {
        expect(screen.getByTestId('sidebar-drawer-backdrop')).toBeInTheDocument();
        expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();
      });
      expect(shell.className).toContain('left-overlay-mode');
      expect(
        screen.queryByRole('separator', { name: 'Resize left sidebar' }),
      ).not.toBeInTheDocument();

      // Resizing back to 1280px restores docked layout with drag separator and no backdrop
      setViewport(1280);
      await waitFor(() => {
        expect(screen.queryByTestId('sidebar-drawer-backdrop')).not.toBeInTheDocument();
      });
      expect(shell.className).not.toContain('left-overlay-mode');
      expect(screen.getByTestId('host-sidebar')).toBeInTheDocument();
      expect(screen.getByRole('separator', { name: 'Resize left sidebar' })).toBeInTheDocument();
    } finally {
      Object.defineProperty(window, 'innerWidth', { value: origInnerWidth, configurable: true });
    }
  });
});
