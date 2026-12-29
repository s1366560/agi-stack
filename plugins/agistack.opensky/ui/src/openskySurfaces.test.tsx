import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { UiAssemblySettingsSectionDto } from '@agistack/plugin-contracts';
import type { HostViewContext, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyDiagnosticsDto } from '@agistack/opensky-contracts/generated/OpenskyDiagnosticsDto';
import type { OpenskyDisplayDto } from '@agistack/opensky-contracts/generated/OpenskyDisplayDto';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyStreamEvent } from '@agistack/opensky-contracts/generated/OpenskyStreamEvent';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';

import { OpenskyLiveTab, OpenskySettingsPanel, OpenskyWorkbench } from './index';

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

function baseStatus(overrides: Partial<OpenskyStatusDto> = {}): OpenskyStatusDto {
  return {
    mounted: true,
    active: false,
    mode: 'idle',
    locale: 'en',
    model_bound: true,
    realtime_bound: false,
    active_model: 'gpt-4o-mini',
    active_realtime_model: null,
    window_locked: false,
    locked_window_title: null,
    selected_display_id: 'display-1',
    voice_active: false,
    sharing: 'ready',
    recording_active: false,
    active_workflow_id: null,
    learning_workflow_name: null,
    updated_at_ms: 1700000000000,
    ...overrides,
  };
}

function createSseController() {
  const queue: OpenskyStreamEvent[] = [];
  let notify: (() => void) | null = null;
  let closed = false;

  const eventSource = <T = unknown>(_path: string, options?: { signal?: AbortSignal }) => {
    options?.signal?.addEventListener('abort', () => {
      closed = true;
      notify?.();
    });
    return {
      async *[Symbol.asyncIterator](): AsyncIterator<T> {
        while (!closed) {
          if (queue.length > 0) {
            yield queue.shift() as unknown as T;
            continue;
          }
          await new Promise<void>((resolve) => {
            notify = resolve;
          });
          notify = null;
        }
      },
    };
  };

  return {
    eventSource,
    push(ev: OpenskyStreamEvent) {
      queue.push(ev);
      notify?.();
    },
  };
}

function makeSdk(opts: {
  fetch: (path: string, init?: RequestInit) => Promise<unknown>;
  eventSource?: PluginUiSdk['routes']['eventSource'];
}): PluginUiSdk {
  const snapshot = {
    sessionId: 'sess-1',
    folderCount: 1,
    locale: 'en',
    projections: {},
  };
  return {
    pluginId: 'agistack.opensky',
    routes: {
      stream: async function* () {},
      eventSource: opts.eventSource,
      url: (p) => `/api/v1/p/agistack.opensky${p}`,
      fetch: opts.fetch as PluginUiSdk['routes']['fetch'],
    },
    scope: {
      getSnapshot: () => snapshot,
      subscribe: () => () => {},
    },
    commands: {
      available: () => false,
      execute: async <T = unknown>() => undefined as unknown as T,
    },
    assets: { url: (p) => p },
    events: {
      publish: async () => ({ delivered: 1 }),
      subscribe: () => () => {},
    },
    settings: {
      get: async () => ({}),
      update: async (c) => c,
    },
    ui: {
      translate: (k) => k,
      Markdown: () => null,
      navigate: vi.fn(),
      notify: vi.fn(),
    },
    auth: {
      getPrincipal: () => ({
        user_id: 'local-desktop-user',
        tenant_id: 'default',
        email: 'local@desktop.local',
        role: 'owner',
        permissions: ['*'],
        auth_method: 'desktop_ipc',
      }),
    },
  };
}

function makeHost(): HostViewContext {
  return {
    principal: null,
    sidebarOpen: true,
    rightbarOpen: false,
    onToggleSidebar: vi.fn(),
    onOpenFile: vi.fn(),
    onOpenChanges: vi.fn(),
    onOpenSettings: vi.fn(),
    onOpenCommandPalette: vi.fn(),
    onNavigateView: vi.fn(),
    onNotify: vi.fn(),
    onAssemblyChanged: async () => {},
  };
}

describe('Opensky surviving web surfaces (Workbench, Settings, LiveTab)', () => {
  it('workbench_runs_workflows_with_variables_and_displays_diagnostics', async () => {
    const workflows: OpenskyWorkflowDto[] = [
      {
        id: 'morning-brief',
        name: 'Morning Brief',
        description: 'Open inbox and summarize',
        version: 1,
        steps: [
          { action: 'open', raw_line: 'open mail' },
          { action: 'summarize', placeholder: 'topic', raw_line: 'summarize {{topic}}' },
        ],
        variables: ['topic'],
        created_at_ms: 1700000000000,
        updated_at_ms: 1700000000000,
      },
    ];
    const diagnostics: OpenskyDiagnosticsDto = {
      platform: 'macos',
      all_ok: true,
      checked_at_ms: 1700000000000,
      items: [
        { name: 'Input driver available', ok: true, skipped: false, detail: 'ready' },
        {
          name: 'Accessibility control inspection ready',
          ok: true,
          skipped: false,
          detail: 'granted',
        },
      ],
    };
    const displays: OpenskyDisplayDto[] = [
      {
        id: 'display-1',
        name: 'Built-in Display',
        x: 0,
        y: 0,
        width: 1440,
        height: 900,
        scale_factor: 2,
        rotation: 0,
        is_primary: true,
        is_selected: true,
      },
    ];

    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return baseStatus();
      if (path === '/workflows' && (!init?.method || init.method === 'GET')) return workflows;
      if (path === '/workflows/morning-brief/run' && init?.method === 'POST') {
        return {
          workflow_id: 'morning-brief',
          run_id: 'run-42',
          steps_executed: 2,
          status: 'completed',
        };
      }
      if (path === '/diagnostics') return diagnostics;
      if (path === '/displays') return displays;
      if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
      if (path === '/recordings') return [];
      if (path === '/permissions') {
        return {
          platform: 'macos',
          surface_bridge_connected: true,
          permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
          bridge_permissions: {
            platform: 'darwin',
            accessibility: true,
            screen: 'granted',
            microphone: 'not-determined',
          },
          driver_helpers: { screencapture: true },
        };
      }
      throw new Error(`Unexpected workbench fetch: ${path}`);
    });

    render(<OpenskyWorkbench sdk={makeSdk({ fetch })} host={makeHost()} />);

    await waitFor(() => {
      expect(screen.getByTestId('opensky-onboarding')).toBeTruthy();
      expect(screen.getByText('Morning Brief')).toBeTruthy();
    });

    fireEvent.change(screen.getByTestId('opensky-workflow-var-morning-brief-topic'), {
      target: { value: 'quarterly review' },
    });
    fireEvent.click(screen.getByTestId('opensky-run-workflow-morning-brief'));

    await waitFor(() => {
      expect(fetch).toHaveBeenCalledWith(
        '/workflows/morning-brief/run',
        expect.objectContaining({
          method: 'POST',
          body: expect.stringContaining('quarterly review'),
        }),
      );
      expect(screen.getByTestId('opensky-workbench-notice').textContent).toContain('Morning Brief');
    });

    const diagSection = screen.getByTestId('opensky-diagnostics-section');
    expect(diagSection.textContent).toContain('macos');
    expect(diagSection.textContent).toContain('Input driver available');
  });

  it('settings_panel_persists_review_mode_sensitivity_display_and_share_controls', async () => {
    const displays: OpenskyDisplayDto[] = [
      {
        id: 'display-1',
        name: 'Primary Monitor',
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1,
        rotation: 0,
        is_primary: true,
        is_selected: true,
      },
      {
        id: 'display-2',
        name: 'Studio Display',
        x: 1920,
        y: 0,
        width: 2560,
        height: 1440,
        scale_factor: 2,
        rotation: 0,
        is_primary: false,
        is_selected: false,
      },
    ];
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/displays' && (!init?.method || init.method === 'GET')) return displays;
      if (path === '/displays' && init?.method === 'POST') {
        const parsed = JSON.parse(String(init.body));
        return { selected_display_id: parsed.display_id };
      }
      throw new Error(`Unexpected settings fetch: ${path}`);
    });

    const onSave = vi.fn(async () => {});
    const onRefreshAssembly = vi.fn(async () => {});
    const section: UiAssemblySettingsSectionDto = {
      plugin_id: 'agistack.opensky',
      plugin_name: 'Opensky Desktop Assistant',
      description: 'Configure Opensky desktop preferences',
      category: 'skills-mcp',
      placement: 'settings',
      scope: 'tenant',
      schema: null,
      ui_schema: {},
      value: {
        locale: 'auto',
        hotkey: 'CommandOrControl+Shift+Space',
        window_only: false,
        voice_enabled: false,
        selected_display_id: 'display-1',
        show_overlay_marks: true,
        max_recording_seconds: 15,
        require_hand_for_risky: true,
        review_mode: 'matters',
        sensitivity: 'standard',
        share_controls: false,
      },
      secret_fields: [],
      settings_view: null,
      settings_asset_url: null,
    };

    render(
      <OpenskySettingsPanel
        sdk={makeSdk({ fetch })}
        section={section}
        onSave={onSave}
        onRefreshAssembly={onRefreshAssembly}
        canManageConfig
      />,
    );

    await waitFor(() => expect(screen.getByText(/Studio Display/)).toBeTruthy());

    fireEvent.change(screen.getByTestId('opensky-setting-review-mode'), {
      target: { value: 'every' },
    });
    fireEvent.change(screen.getByTestId('opensky-setting-sensitivity'), {
      target: { value: 'strict' },
    });
    fireEvent.change(screen.getByTestId('opensky-setting-display'), {
      target: { value: 'display-2' },
    });
    fireEvent.click(screen.getByTestId('opensky-setting-share-controls'));
    fireEvent.click(screen.getByTestId('opensky-settings-save-btn'));

    await waitFor(() => {
      expect(onSave).toHaveBeenCalledWith(
        'agistack.opensky',
        expect.objectContaining({
          review_mode: 'every',
          sensitivity: 'strict',
          selected_display_id: 'display-2',
          share_controls: true,
        }),
      );
    });
  });

  it('live_rightbar_tab_shows_window_lock_badges_and_emergency_stop', async () => {
    const sse = createSseController();
    let locked = true;
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') {
        return baseStatus({
          mode: 'acting',
          active: true,
          window_locked: locked,
          locked_window_title: locked ? 'Notes - Scratchpad' : null,
        });
      }
      if (path === '/window-lock' && (!init?.method || init.method === 'GET')) {
        return { window_locked: locked, window_id: 'win-notes-1', title: 'Notes - Scratchpad' };
      }
      if (path === '/window-lock' && init?.method === 'POST') {
        const body = JSON.parse(String(init.body));
        locked = !body.release;
        return { window_locked: locked, window_id: null, title: null };
      }
      if (path === '/stop' && init?.method === 'POST') {
        return { stopped: true, status: baseStatus({ mode: 'idle', active: false }) };
      }
      throw new Error(`Unexpected live tab fetch: ${path}`);
    });

    render(<OpenskyLiveTab sdk={makeSdk({ fetch, eventSource: sse.eventSource })} />);

    await waitFor(() => {
      expect(screen.getByTestId('opensky-live-window-lock').textContent).toContain('Notes - Scratchpad');
    });

    fireEvent.click(screen.getByTestId('opensky-live-window-lock-toggle'));
    await waitFor(() => {
      expect(fetch).toHaveBeenCalledWith(
        '/window-lock',
        expect.objectContaining({ method: 'POST', body: JSON.stringify({ release: true }) }),
      );
    });

    await act(async () => {
      sse.push({
        kind: 'badges_updated',
        badges: [
          {
            number: 1,
            control_ref: 'c0123456789ab-1',
            label: 'Compose',
            role: 'button',
            x: 100,
            y: 120,
            width: 80,
            height: 30,
            target_x: 140,
            target_y: 135,
          },
        ],
      });
    });
    await waitFor(() => {
      expect(screen.getByTestId('opensky-live-badges').textContent).toContain('Compose');
    });

    fireEvent.click(screen.getByTestId('opensky-live-stop-btn'));
    await waitFor(() => {
      expect(fetch).toHaveBeenCalledWith('/stop', expect.objectContaining({ method: 'POST' }));
    });
  });
});
