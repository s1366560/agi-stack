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
  vi.useRealTimers();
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
      if (path === '/permissions') return { permissions: { screen: 'granted' } };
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

    // A lock changed in another view during authorization. A silent check
    // must retire the old target's actions even without a stream update.
    locked = true;
    fireEvent.focus(window);
    await waitFor(() => {
      expect(screen.getByTestId('opensky-live-window-lock').textContent).toContain('Notes - Scratchpad');
      expect(screen.queryByText(/Compose/)).toBeNull();
    });

    fireEvent.click(screen.getByTestId('opensky-live-stop-btn'));
    await waitFor(() => {
      expect(fetch).toHaveBeenCalledWith('/stop', expect.objectContaining({ method: 'POST' }));
    });
  });
});

describe('Opensky emergency stop receipts', () => {
  it('leaves workbench loading independent and permits another stop before a reply', async () => {
    let finish!: (value: unknown) => void;
    const first = new Promise<unknown>((resolve) => { finish = resolve; });
    const stop = vi.fn().mockReturnValueOnce(first).mockResolvedValueOnce({ stopped: false });
    const sdk = makeSdk({
      fetch: async (path) => {
        if (path === '/stop') return stop();
        if (path === '/status') return baseStatus({ recording_active: true });
        return new Promise(() => {});
      },
    });
    render(<OpenskyWorkbench sdk={sdk} />);
    const button = screen.getByRole('button', { name: 'Emergency Stop' });
    await screen.findByRole('button', { name: 'Stop recording' });
    fireEvent.click(button);
    expect(screen.getByText('Stopping...')).toBeTruthy();
    fireEvent.click(button);
    expect(stop).toHaveBeenCalledTimes(2);
    await screen.findByText('Opensky stop result unconfirmed.');
    await act(async () => finish({ stopped: true, status: baseStatus() }));
    expect(screen.getByText('Opensky stop result unconfirmed.')).toBeTruthy();
    expect(screen.queryByText('Requested an Opensky stop.')).toBeNull();
    expect(screen.getByRole('button', { name: 'Stop recording' })).toBeTruthy();
    expect(screen.getByTestId('opensky-toggle-bar').hasAttribute('disabled')).toBe(true);
  });

  it('treats legacy success as a request only and keeps stop available after disconnect', async () => {
    const stop = vi.fn().mockResolvedValueOnce({ stopped: true }).mockRejectedValueOnce(new Error('offline'));
    const sdk = makeSdk({ fetch: async (path) => path === '/stop' ? stop() : baseStatus() });
    render(<OpenskyLiveTab sdk={sdk} />);
    const button = screen.getByTestId('opensky-live-stop-btn');
    fireEvent.click(button);
    await waitFor(() => expect(screen.getByTestId('opensky-live-notice').textContent)
      .toBe('Requested an Opensky stop.'));
    fireEvent.click(button);
    await waitFor(() => expect(screen.getByTestId('opensky-live-notice').textContent)
      .toContain('Opensky stop result unconfirmed.'));
    expect(screen.queryByText(/stopped all desktop/i)).toBeNull();
    expect(button.hasAttribute('disabled')).toBe(false);
  });

  it('recovers a timed-out stop with a read-only check and ignores late replies', async () => {
    vi.useFakeTimers();
    let id = '';
    let done = false;
    let finish!: (value: unknown) => void;
    const hanging = new Promise((resolve) => { finish = resolve; });
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/stop') {
        id = JSON.parse(String(init?.body)).request_id;
        return hanging;
      }
      if (path !== '/status' || !id) return baseStatus();
      return { ...baseStatus(), last_stop: {
        request_id: id, epoch: 99, scope: 'tenant',
        modifiers: done ? 'confirmed' : 'pending', voice: 'not_active',
        browser: 'not_active', recording: 'confirmed', agent: 'not_active',
      } };
    });
    render(<OpenskyLiveTab sdk={makeSdk({ fetch })} />);
    fireEvent.click(screen.getByTestId('opensky-live-stop-btn'));
    await act(() => vi.advanceTimersByTimeAsync(8000));
    const feedback = screen.getByTestId('opensky-live-notice');
    expect(feedback.textContent).toContain('Modifier key release');
    done = true;
    fireEvent.click(screen.getByRole('button', { name: 'Check result' }));
    await act(() => vi.advanceTimersByTimeAsync(0));
    await act(async () => finish({ stopped: true }));
    expect(feedback.textContent).toContain('Opensky confirmed cleanup for this request.');
    expect(fetch.mock.calls.filter(([path]) => path === '/stop')).toHaveLength(1);
  });

  it('can always request stop on hosts without secure-context randomUUID', async () => {
    const original = globalThis.crypto;
    const fetch = vi.fn(async (path: string) => path === '/stop' ? { stopped: true } : baseStatus());
    const sdk = makeSdk({ fetch });
    render(<OpenskyLiveTab sdk={sdk} />);
    vi.stubGlobal('crypto', { getRandomValues: original.getRandomValues.bind(original) });
    try {
      fireEvent.click(screen.getByTestId('opensky-live-stop-btn'));
      await waitFor(() => expect(screen.getByTestId('opensky-live-notice').textContent)
        .toContain('Requested an Opensky stop.'));
      expect(fetch.mock.calls.some(([path]) => path === '/stop')).toBe(true);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it('shows an authorization failure without querying an older receipt', async () => {
    const fetch = vi.fn(async (path: string) => {
      if (path === '/stop') throw Object.assign(new Error('Plugin request failed'), { status: 403 });
      return baseStatus();
    });
    render(<OpenskyLiveTab sdk={makeSdk({ fetch })} />);
    fireEvent.click(screen.getByTestId('opensky-live-stop-btn'));
    await waitFor(() => expect(screen.getByTestId('opensky-live-notice').textContent).toContain('403'));
    expect(fetch.mock.calls.filter(([path]) => path === '/status')).toHaveLength(1);
  });

  it('checks only a matching receipt after a non-success response and never infers release from idle', async () => {
    let requestId: string | undefined;
    let mismatched = false;
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/stop') {
        requestId = JSON.parse(String(init?.body)).request_id;
        throw Object.assign(new Error('Plugin request failed'), { status: 503 });
      }
      if (path !== '/status' || !requestId) return baseStatus();
      return { ...baseStatus(), last_stop: {
        request_id: mismatched ? 'older' : requestId, epoch: 3, scope: 'tenant',
        modifiers: 'failed', voice: 'not_active', recording: 'unconfirmed',
        browser: 'confirmed', agent: 'not_active',
      } };
    });
    render(<OpenskyLiveTab sdk={makeSdk({ fetch })} />);
    const button = screen.getByTestId('opensky-live-stop-btn');
    fireEvent.click(button);
    await waitFor(() => {
      const result = screen.getByTestId('opensky-live-notice');
      expect(result.getAttribute('role')).toBe('alert');
      expect(result.textContent).toContain('Modifier key release');
      expect(result.textContent).toContain('Recording');
    });
    mismatched = true;
    fireEvent.click(button);
    await waitFor(() => expect(screen.getByTestId('opensky-live-notice').textContent)
      .toContain('Opensky stop result unconfirmed.'));
    expect(screen.getByTestId('opensky-live-notice').textContent).not.toContain('Modifier key release');
  });
});

describe('Opensky display selection', () => {
  const primary: OpenskyDisplayDto = {
    id: 'primary', name: 'Built-in', x: 0, y: 0, width: 1920, height: 1080,
    scale_factor: 1, rotation: 0, is_primary: true, is_selected: true,
  };
  const external: OpenskyDisplayDto = {
    ...primary, id: 'external', name: 'Studio', x: 1920, is_primary: false, is_selected: false,
  };

  it.each(['denied', 'wrong receipt', 'unplugged'])('keeps saved preferences separate from an unverified display switch (%s)', async (fault) => {
    let afterWrite = false;
    let reconnected = false;
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path !== '/displays') throw Error('unexpected route');
      if (init?.method === 'POST') {
        afterWrite = true;
        if (!reconnected && fault === 'denied') throw Object.assign(Error('denied'), { status: 403 });
        return { selected_display_id: !reconnected && fault === 'wrong receipt' ? 'primary' : 'external' };
      }
      if (reconnected) return [{ ...primary, is_selected: false }, { ...external, is_selected: true }];
      return afterWrite ? [primary] : [primary, external];
    });
    const onSave = vi.fn(async () => {});
    const settings: UiAssemblySettingsSectionDto = {
      plugin_id: 'agistack.opensky', plugin_name: 'Opensky', description: '',
      scope: 'tenant', category: 'skills-mcp', placement: 'settings', schema: null, ui_schema: {},
      value: { selected_display_id: 'primary' }, secret_fields: [], settings_view: null, settings_asset_url: null,
    };
    render(<OpenskySettingsPanel sdk={makeSdk({ fetch })} section={settings} onSave={onSave} onRefreshAssembly={vi.fn()} />);
    await screen.findByText(/Studio/);
    const select = screen.getByTestId('opensky-setting-display') as HTMLSelectElement;
    fireEvent.change(select, { target: { value: 'external' } });
    fireEvent.click(screen.getByTestId('opensky-settings-save-btn'));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toMatch(/preferences saved/i);
    expect(alert.textContent).toMatch(/display.*unconfirmed/i);
    expect(screen.queryByTestId('opensky-settings-notice')).toBeNull();
    expect(select.value).toBe('external');
    expect(select.selectedOptions[0].textContent).toContain('external');
    expect(select.selectedOptions[0].disabled).toBe(true);
    reconnected = true;
    fireEvent.click(screen.getByRole('button', { name: 'Retry display switch' }));
    await screen.findByTestId('opensky-settings-notice');
    expect(screen.queryByRole('alert')).toBeNull();
    expect(select.value).toBe('external');
    expect(onSave).toHaveBeenCalledTimes(1);
  });
});

describe('workflow safeguards', () => {
  function workflowSdk(status: Partial<OpenskyStatusDto>, action: (path: string, init?: RequestInit) => unknown) {
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return baseStatus({ guarded_workflow_writes: true, ...status });
      if (path === '/workflows') return [{
        id: 'daily-sync', name: 'Daily Sync', version: 3, steps: [{ action: 'wait' }],
        variables: [], description: '', created_at_ms: 123, updated_at_ms: 456,
      }];
      if (path === '/displays' || path === '/recordings') return [];
      if (path === '/diagnostics') return { platform: 'linux', all_ok: true, items: [] };
      if (path === '/window-lock') return { window_locked: false };
      if (path === '/permissions') return { permissions: null, driver_helpers: null };
      return action(path, init);
    });
    render(<OpenskyWorkbench sdk={makeSdk({ fetch })} host={makeHost()} />);
    return fetch;
  }

  it('requires explicit, cancellable confirmation and an exact delete receipt', async () => {
    const action = vi.fn().mockResolvedValueOnce({ deleted: true, id: 'other' })
      .mockResolvedValueOnce({ deleted: true, id: 'daily-sync' });
    workflowSdk({}, action);
    await screen.findByText('Daily Sync');
    expect(screen.queryByTestId('opensky-delete-workflow-daily-sync')).toBeNull();
    const more = screen.getByTestId('opensky-more-workflow-daily-sync');
    fireEvent.click(more);
    fireEvent.click(screen.getByTestId('opensky-delete-workflow-daily-sync'));
    expect(screen.getByText(/Daily Sync.*cannot be undone/)).toBeTruthy();
    fireEvent.click(screen.getByTestId('opensky-keep-workflow-daily-sync'));
    expect(action).not.toHaveBeenCalled();
    fireEvent.click(more);
    fireEvent.click(screen.getByTestId('opensky-delete-workflow-daily-sync'));
    fireEvent.click(screen.getByTestId('opensky-confirm-delete-daily-sync'));
    await screen.findByText(/Deletion could not be confirmed/);
    expect(screen.getByText('Daily Sync')).toBeTruthy();
    expect(action).toHaveBeenCalledWith('/workflows/@checked', expect.objectContaining({
      method: 'DELETE', body: JSON.stringify({ workflow_id: 'daily-sync', expected_version: 3, expected_created_at_ms: 123 }),
    }));
    fireEvent.click(screen.getByTestId('opensky-confirm-delete-daily-sync'));
    await waitFor(() => expect(screen.queryByText('Daily Sync')).toBeNull());
  });

  it('does not offer to delete a running workflow', async () => {
    const action = vi.fn();
    workflowSdk({ active_workflow_id: 'daily-sync' }, action);
    fireEvent.click(await screen.findByTestId('opensky-more-workflow-daily-sync'));
    expect(screen.getByText(/Daily Sync.*running/)).toBeTruthy();
    expect((screen.getByTestId('opensky-delete-workflow-daily-sync') as HTMLButtonElement).disabled).toBe(true);
    expect(action).not.toHaveBeenCalled();
  });

  it('keeps a permission checkpoint protected when a tenant stop returns only shared status', async () => {
    const action = vi.fn().mockResolvedValueOnce({
      stopped: true, status: baseStatus({ guarded_workflow_writes: true, sharing: 'stopped' }),
    });
    workflowSdk({ sharing: 'stopped', pending_workflow: {
      workflow_id: 'daily-sync', run_id: 'paused', step_index: 0, total_steps: 1,
      permission: 'accessibility', outcome_unknown: false,
    } }, action);
    await screen.findByTestId('opensky-workflow-wait');
    fireEvent.click(screen.getByRole('button', { name: 'Emergency Stop' }));
    await screen.findByTestId('opensky-workbench-stop-notice');
    expect(screen.getByTestId('opensky-workflow-wait')).toBeTruthy();
    expect(screen.getByTestId('opensky-sharing').dataset.state).toBe('stopped');
    fireEvent.click(screen.getByTestId('opensky-more-workflow-daily-sync'));
    expect(screen.getByTestId('opensky-delete-workflow-daily-sync').hasAttribute('disabled')).toBe(true);
    expect(screen.getByTestId('opensky-run-workflow-daily-sync').hasAttribute('disabled')).toBe(true);
    expect(action.mock.calls.map(([path]) => path)).toEqual(['/stop']);
  });

  const draft = {
    active: true, name: 'draft', steps: ['wait 1'], max_steps: 32, failed: false,
    remaining_seconds: 3, revision: 'rev-1',
  };

  it('keeps workflows readable without sending guarded edits to a legacy host', async () => {
    const action = vi.fn();
    workflowSdk({ guarded_workflow_writes: undefined }, action);
    await screen.findByText('Daily Sync');
    expect(screen.queryByTestId('opensky-more-workflow-daily-sync')).toBeNull();
    expect(screen.queryByTestId('opensky-learning-start-btn')).toBeNull();
    expect(screen.getByText(/update the desktop app/i)).toBeTruthy();
    expect(action).not.toHaveBeenCalled();
  });

  it('only reviews a learning draft without a revision', async () => {
    const action = vi.fn(async () => ({ ...draft, revision: undefined }));
    workflowSdk({ learning_workflow_name: 'draft' }, action);
    await screen.findByText('wait 1');
    expect(screen.queryByTestId('opensky-learning-save-btn')).toBeNull();
    expect(screen.queryByTestId('opensky-learning-discard-btn')).toBeNull();
    expect(action).toHaveBeenCalledTimes(1);
  });

  it('restores a learning draft with its step limit and protects discard with the reviewed revision', async () => {
    const action = vi.fn(async (path: string) => path === '/learning/review' ? draft : { active: false });
    workflowSdk({ learning_workflow_name: 'draft' }, action);
    await screen.findByText('wait 1');
    expect(screen.getByText(/1\/32/)).toBeTruthy();
    expect(screen.queryByTestId('opensky-learning-start-btn')).toBeNull();
    fireEvent.click(screen.getByTestId('opensky-learning-discard-btn'));
    fireEvent.click(screen.getByTestId('opensky-learning-keep-btn'));
    expect(action).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId('opensky-learning-discard-btn'));
    fireEvent.click(screen.getByTestId('opensky-learning-confirm-discard'));
    await screen.findByTestId('opensky-learning-start-btn');
    expect(action).toHaveBeenCalledWith('/learning/cancel', expect.objectContaining({
      body: JSON.stringify({ expected_revision: 'rev-1' }),
    }));
  });

  it('rereads a conflicting draft without silently saving the added steps', async () => {
    const action = vi.fn()
      .mockResolvedValueOnce(draft)
      .mockRejectedValueOnce(Object.assign(new Error('changed'), { status: 409 }))
      .mockResolvedValueOnce({ ...draft, revision: 'rev-2', steps: ['wait 2'] });
    workflowSdk({ learning_workflow_name: 'draft' }, action);
    await screen.findByText('wait 1');
    fireEvent.click(screen.getByTestId('opensky-learning-save-btn'));
    await screen.findByText('wait 2');
    expect(screen.getByText(/active draft changed/i)).toBeTruthy();
    expect(action).toHaveBeenCalledWith('/learning/save', expect.objectContaining({
      body: JSON.stringify({ expected_revision: 'rev-1' }),
    }));
    expect(action.mock.calls.filter(([path]) => path === '/learning/save')).toHaveLength(1);
  });

  it('expires a draft locally without attempting to save or discard it', async () => {
    const action = vi.fn(async () => draft);
    workflowSdk({}, action);
    await screen.findByText('Daily Sync');
    vi.useFakeTimers();
    fireEvent.change(screen.getByTestId('opensky-learning-name'), { target: { value: 'draft' } });
    await act(async () => fireEvent.click(screen.getByTestId('opensky-learning-start-btn')));
    expect(screen.getByText(/0:03/)).toBeTruthy();
    await act(async () => { await vi.advanceTimersByTimeAsync(3500); });
    expect(screen.getByText(/draft expired/i)).toBeTruthy();
    expect(screen.queryByTestId('opensky-learning-save-btn')).toBeNull();
    expect(action).toHaveBeenCalledTimes(1);
  });
});

it('keeps emergency stop available on a denied snapshot without assuming the primary display or a free window', async()=>{
  const fetch = vi.fn(async()=>{throw Object.assign(Error('private path'),{status:403});});
  render(<OpenskyLiveTab sdk={makeSdk({fetch})}/>);
  await screen.findByTestId('opensky-live-error');
  expect(screen.queryByText('primary')).toBeNull();
  expect(screen.queryByText('offline-local')).toBeNull();
  expect(screen.queryByTestId('opensky-live-window-lock-toggle')).toBeNull();
  expect(screen.getByTestId('opensky-live-stop-btn')).toBeTruthy();
});
