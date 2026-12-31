import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { PrincipalDto } from '@agistack/plugin-contracts';
import type { HostViewContext, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyDiagnosticsDto } from '@agistack/opensky-contracts/generated/OpenskyDiagnosticsDto';
import type { OpenskyDisplayDto } from '@agistack/opensky-contracts/generated/OpenskyDisplayDto';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyStreamEvent } from '@agistack/opensky-contracts/generated/OpenskyStreamEvent';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';

import {
  agistackUi,
  OpenskyHeaderAction,
  OpenskyLiveTab,
  OpenskySettingsPanel,
  OpenskyWorkbench,
} from './index';
import { translateOpensky } from './locale';
import { formatOpenskyError, useOpenskyStream } from './openskyApi';
import { resolvePermissionStatus } from './WorkbenchEnvSection';

afterEach(() => {
  cleanup();
  vi.useRealTimers();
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
    active_model: 'openai/gpt-4o',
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

function makeSdk(opts: {
  fetch: (path: string, init?: RequestInit) => Promise<unknown>;
  eventSource?: (
    path: string,
    options?: { signal?: AbortSignal; lastEventId?: string },
  ) => AsyncIterable<unknown>;
  principal?: PrincipalDto | null;
}): PluginUiSdk {
  const snapshot = Object.freeze({
    sessionId: 'sess-opensky',
    locale: 'en',
    folderCount: 0,
    projections: Object.freeze({}),
  });
  return {
    pluginId: 'agistack.opensky',
    scope: {
      getSnapshot: () => snapshot,
      subscribe: () => () => {},
    },
    routes: {
      url: (p: string) => `/api/v1/p/agistack.opensky${p}`,
      fetch: opts.fetch as PluginUiSdk['routes']['fetch'],
      eventSource: opts.eventSource as PluginUiSdk['routes']['eventSource'],
      stream: () => {
        throw new Error('stream not implemented');
      },
    },
    commands: { available: () => false, execute: async () => undefined },
    assets: { url: (p: string) => p },
    events: { publish: async () => ({ delivered: 0 }), subscribe: () => () => {} },
    settings: { get: async () => ({}), update: async (c: Record<string, unknown>) => c },
    ui: {
      translate: (key: string) => key,
      Markdown: ({ text }: { text: string }) => text,
      navigate: vi.fn(),
      notify: vi.fn(),
    },
    auth: {
      getPrincipal: () => opts.principal ?? null,
    },
  } as unknown as PluginUiSdk;
}

function makeHost(): HostViewContext {
  return {
    principal: null,
    sidebarOpen: false,
    rightbarOpen: false,
    onToggleSidebar: vi.fn(),
    onOpenFile: vi.fn(),
    onOpenChanges: vi.fn(),
    onOpenSettings: vi.fn(),
    onOpenCommandPalette: vi.fn(),
    onNavigateView: vi.fn(),
    onNotify: vi.fn(),
    onAssemblyChanged: vi.fn(async () => {}),
    onCloseView: vi.fn(),
  };
}

function StreamHarness({
  sdk,
  onEvent,
}: {
  sdk: PluginUiSdk;
  onEvent: (ev: OpenskyStreamEvent) => void;
}) {
  useOpenskyStream(sdk, onEvent);
  return <div data-testid="stream-harness" />;
}

describe('agistack.opensky resilience and RBAC', () => {
  it('workbench_renders_bridge_permissions_and_boolean_values', async () => {
    // Null bridge value falls back to driver permissions and normalizes booleans
    expect(
      resolvePermissionStatus(
        {
          platform: 'linux',
          permissions: { accessibility: true, screen: false },
          bridge_permissions: { accessibility: null, screen: null, microphone: 'restricted' },
        },
        'accessibility',
      ),
    ).toBe('granted');
    expect(
      resolvePermissionStatus(
        {
          platform: 'linux',
          permissions: { accessibility: true, screen: false },
          bridge_permissions: { accessibility: null, screen: null, microphone: 'restricted' },
        },
        'screen',
      ),
    ).toBe('denied');

    expect(
      resolvePermissionStatus(
        {
          platform: 'macos',
          permission_owner: 'agistack-host',
          surface_bridge_connected: false,
          permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
          bridge_permissions: null,
          driver_helpers: { screencapture: true, pbcopy: true, pbpaste: true },
        },
        'screen',
      ),
    ).toBe('unknown');

    const fetch = vi.fn(async (path: string) => {
      if (path === '/status') return baseStatus();
      if (path === '/workflows') return [];
      if (path === '/diagnostics') {
        const diag: OpenskyDiagnosticsDto = {
          platform: 'macos',
          all_ok: true,
          items: [],
          checked_at_ms: 1700000000000,
        };
        return diag;
      }
      if (path === '/displays') return [];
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
            microphone: 'denied',
          },
          driver_helpers: { screencapture: true, pbcopy: true, pbpaste: true },
        };
      }
      throw new Error(`Unexpected fetch: ${path}`);
    });

    const sdk = makeSdk({ fetch });
    render(<OpenskyWorkbench sdk={sdk} host={makeHost()} />);

    await waitFor(() => {
      expect(screen.getByTestId('opensky-perm-status-accessibility').textContent).toBe('granted');
      expect(screen.getByTestId('opensky-perm-status-screen').textContent).toBe('granted');
      expect(screen.getByTestId('opensky-perm-status-microphone').textContent).toBe('denied');
    });
  });

  it('sse_stream_halts_on_403_reconnects_on_clean_eof_and_aborts_on_unmount', async () => {
    vi.useFakeTimers();

    // Case A: HTTP 401 and 403 halt retries completely
    for (const status of [401, 403]) {
      const deniedEventSource = vi.fn(() => ({
        [Symbol.asyncIterator]() {
          return {
            next: async () => {
              throw Object.assign(new Error(`HTTP ${status}`), { status });
            },
          };
        },
      }));
      const deniedSdk = makeSdk({ fetch: vi.fn(), eventSource: deniedEventSource });
      const { unmount: unmountDenied } = render(
        <StreamHarness sdk={deniedSdk} onEvent={vi.fn()} />,
      );

      await act(async () => {
        await Promise.resolve();
        await Promise.resolve();
      });
      expect(deniedEventSource).toHaveBeenCalledTimes(1);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(60_000);
      });
      expect(deniedEventSource).toHaveBeenCalledTimes(1);
      unmountDenied();
    }

    // Case B: Clean EOF reconnects with exponential backoff, resets after healthy message, aborts on unmount
    let callCount = 0;
    const abortSignals: AbortSignal[] = [];
    const eofEventSource = vi.fn((_path: string, options?: { signal?: AbortSignal }) => {
      callCount += 1;
      const currentCall = callCount;
      if (options?.signal) abortSignals.push(options.signal);
      let delivered = false;
      return {
        [Symbol.asyncIterator]() {
          return {
            async next() {
              // Call 1: clean EOF immediately (attempt 0 -> 1000ms)
              if (currentCall === 1) {
                return { value: undefined, done: true };
              }
              // Call 2: deliver 1 healthy status frame (resets attempt -> 0), then clean EOF (1000ms)
              if (currentCall === 2 && !delivered) {
                delivered = true;
                return {
                  value: { kind: 'status', status: baseStatus() } as OpenskyStreamEvent,
                  done: false,
                };
              }
              if (currentCall === 2) {
                return { value: undefined, done: true };
              }
              // Call 3: clean EOF immediately (attempt 0 -> 1000ms)
              if (currentCall === 3) {
                return { value: undefined, done: true };
              }
              // Call 4: stays pending until aborted on unmount
              return await new Promise<IteratorResult<OpenskyStreamEvent>>((resolve) => {
                options?.signal?.addEventListener(
                  'abort',
                  () => resolve({ value: undefined as unknown as OpenskyStreamEvent, done: true }),
                  { once: true },
                );
              });
            },
          };
        },
      };
    });

    const onEvent = vi.fn();
    const eofSdk = makeSdk({ fetch: vi.fn(), eventSource: eofEventSource });
    const { unmount } = render(<StreamHarness sdk={eofSdk} onEvent={onEvent} />);

    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(eofEventSource).toHaveBeenCalledTimes(1);

    // Reconnect #1 after 1000ms -> delivers healthy frame + EOF -> resets backoff to 1000ms
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(eofEventSource).toHaveBeenCalledTimes(2);
    expect(onEvent).toHaveBeenCalledTimes(1);

    // Reconnect #2 after 1000ms (proving backoff reset!) -> immediate EOF -> next delay 2000ms
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(eofEventSource).toHaveBeenCalledTimes(3);

    // After 1000ms, should NOT have reconnected yet because backoff is now 2000ms
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(eofEventSource).toHaveBeenCalledTimes(3);

    // After remaining 1000ms (total 2000ms), Reconnect #3 fires
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(eofEventSource).toHaveBeenCalledTimes(4);

    // Unmount aborts active signal and prevents any future reconnects
    unmount();
    expect(abortSignals.every((s) => s.aborted)).toBe(true);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(eofEventSource).toHaveBeenCalledTimes(4);
  });

  it('workbench_surfaces_refresh_errors_and_gates_manage_controls_for_members', async () => {
    // Part A: Failed /status read surfaces clear error banner
    const failingFetch = vi.fn(async (path: string) => {
      if (path === '/status') throw new Error('Host Opensky service unreachable');
      throw new Error(`Unavailable: ${path}`);
    });
    const failingSdk = makeSdk({ fetch: failingFetch });
    const { unmount } = render(<OpenskyWorkbench sdk={failingSdk} host={makeHost()} />);

    await waitFor(() => {
      const errBanner = screen.getByTestId('opensky-workbench-error');
      expect(errBanner.textContent).toContain('Refresh');
      expect(errBanner.textContent).not.toContain('Host Opensky service unreachable');
      expect(screen.queryByText('No saved workflows yet.')).toBeNull();
    });
    unmount();

    // Part B: Member principal with only agistack.opensky:use disables manage-only controls
    const workflows: OpenskyWorkflowDto[] = [
      {
        id: 'daily-sync',
        name: 'Daily Sync',
        description: 'Run daily check',
        version: 1,
        steps: [{ action: 'open', text: 'mail', raw_line: 'open mail' }],
        variables: [],
        created_at_ms: 1700000000000,
        updated_at_ms: 1700000000000,
      },
    ];
    const displays: OpenskyDisplayDto[] = [
      {
        id: 'display-1',
        name: 'Primary',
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
        name: 'Secondary',
        x: 1920,
        y: 0,
        width: 1920,
        height: 1080,
        scale_factor: 1,
        rotation: 0,
        is_primary: false,
        is_selected: false,
      },
    ];
    let workflowsDenied = false;
    const memberFetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return baseStatus({ learning_workflow_name: 'draft-lesson' });
      if (path === '/workflows' && workflowsDenied) {
        throw Object.assign(new Error('private diagnostic'), { status: 403, failure: { code: 'private details' } });
      }
      if (path === '/workflows') return workflows;
      if (path === '/diagnostics') {
        return { platform: 'linux', all_ok: true, items: [], checked_at_ms: 1700000000000 };
      }
      if (path === '/displays') return displays;
      if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
      if (path === '/recordings') return [];
      if (path === '/learning/review' && init?.method === 'POST') {
        return {
          active: true,
          name: 'draft-lesson',
          steps: ['click 1'],
          max_steps: 32,
          failed: false,
          draft_command: 'click 1',
        };
      }
      if (path === '/permissions') {
        return {
          platform: 'linux',
          surface_bridge_connected: false,
          permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
          bridge_permissions: null,
          driver_helpers: { xdotool: true, import: true },
        };
      }
      throw new Error(`Unexpected member fetch: ${path}`);
    });
    const memberPrincipal: PrincipalDto = {
      tenant_id: 't1',
      user_id: 'u-member',
      email: 'member@example.com',
      role: 'member',
      permissions: ['agistack.opensky:use'],
      auth_method: 'session',
    };
    const memberSdk = makeSdk({ fetch: memberFetch, principal: memberPrincipal });
    render(<OpenskyWorkbench sdk={memberSdk} host={makeHost()} />);

    await waitFor(() => {
      expect(screen.getByText('Daily Sync')).toBeTruthy();
      expect(screen.getByText('Secondary')).toBeTruthy();
    });

    // Members with :use can review the draft but must never reach manage-only actions.
    expect(await screen.findByText('click 1')).toBeTruthy();
    expect(screen.getByText('Review draft')).toBeTruthy();
    expect(
      (screen.getByTestId('opensky-toggle-create-workflow') as HTMLButtonElement).disabled,
    ).toBe(true);
    expect(screen.queryByTestId('opensky-more-workflow-daily-sync')).toBeNull();
    expect(screen.queryByTestId('opensky-delete-workflow-daily-sync')).toBeNull();
    expect(screen.queryByTestId('opensky-learning-start-btn')).toBeNull();
    expect(screen.queryByTestId('opensky-learning-save-btn')).toBeNull();
    expect(
      (screen.getByTestId('opensky-select-display-display-2') as HTMLButtonElement).disabled,
    ).toBe(true);
    expect(
      (screen.getByTestId('opensky-perm-request-accessibility') as HTMLButtonElement).disabled,
    ).toBe(true);
    expect(
      (screen.getByTestId('opensky-perm-settings-accessibility') as HTMLButtonElement).disabled,
    ).toBe(true);

    // Use-only buttons remain enabled
    expect(
      (screen.getByTestId('opensky-run-workflow-daily-sync') as HTMLButtonElement).disabled,
    ).toBe(false);
    expect(
      (screen.getByTestId('opensky-run-diagnostics-btn') as HTMLButtonElement).disabled,
    ).toBe(false);

    workflowsDenied = true;
    fireEvent.click(screen.getByText('Refresh'));
    await screen.findByText('Workflows could not be loaded. Refresh to check again.');
    expect(screen.queryByText('Daily Sync')).toBeNull();
    expect(screen.queryByText('No saved workflows yet.')).toBeNull();
    expect(document.body.textContent).not.toContain('private');
    workflowsDenied = false;
    fireEvent.click(screen.getByText('Refresh'));
    await screen.findByText('Daily Sync');
  });

  it('exports_agistack_ui_contract_without_opensky_bar_and_renders_header_action', async () => {
    expect(agistackUi.sdkVersion).toBe(1);
    expect('opensky-bar' in agistackUi.views).toBe(false);
    expect(agistackUi.views['opensky-workbench']).toBe(OpenskyWorkbench);
    expect(agistackUi.views['opensky-live']).toBe(OpenskyLiveTab);
    expect(agistackUi.settings['opensky-settings']).toBe(OpenskySettingsPanel);
    expect(Object.keys(agistackUi.translations).sort()).toEqual(['en', 'ko', 'zh-CN', 'zh-TW']);

    const open = vi.fn();
    const toggleFetch = vi.fn(async () => ({ handled_locally: true, status: 'completed' }));
    render(<OpenskyHeaderAction sdk={makeSdk({ fetch: toggleFetch })} open={open} />);
    fireEvent.click(screen.getByTestId('opensky-header-action'));
    await waitFor(() => expect(toggleFetch).toHaveBeenCalledWith('/command', expect.objectContaining({ method: 'POST' })));
    expect(open).not.toHaveBeenCalled();
  });

  it('workbench_recording_reveal_reports_denied_reveal_and_falls_back_when_desktop_unavailable', async () => {
    const savedPath = '/tmp/data/plugins/agistack.opensky/recordings/1700000000000-rec-denied.mp4';
    const fetch = vi.fn(async (path: string) => {
      if (path === '/status') return baseStatus();
      if (path === '/workflows') return [];
      if (path === '/diagnostics') {
        return { platform: 'linux', all_ok: true, items: [], checked_at_ms: 1700000000000 };
      }
      if (path === '/displays') return [];
      if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
      if (path === '/permissions') {
        return {
          platform: 'linux',
          surface_bridge_connected: false,
          permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
          bridge_permissions: null,
          driver_helpers: {},
        };
      }
      if (path === '/recordings') {
        return [
          {
            id: 'rec-denied',
            status: 'completed',
            duration_seconds: 5,
            display_id: 'display-1',
            window_id: null,
            output_path: savedPath,
            started_at_ms: 1700000000000,
            completed_at_ms: 1700000005000,
          },
        ];
      }
      throw new Error(`Unexpected fetch: ${path}`);
    });

    // 1. Host reveal returns false -> displays reveal unavailable error.
    const baseSdk = makeSdk({ fetch });
    const deniedReveal = vi.fn(async () => false);
    const { unmount } = render(
      <OpenskyWorkbench
        sdk={{ ...baseSdk, ui: { ...baseSdk.ui, revealPluginFile: deniedReveal } }}
        host={makeHost()}
      />,
    );
    await waitFor(() => expect(screen.getByTestId('opensky-recording-rec-denied')).toBeTruthy());
    fireEvent.click(screen.getByTestId('opensky-reveal-recording-rec-denied'));
    await waitFor(() => expect(deniedReveal).toHaveBeenCalledWith(savedPath));
    expect(screen.getByTestId('opensky-workbench-error')).toBeTruthy();
    unmount();

    // 2. Non-desktop mode (sdk.ui.revealPluginFile undefined) -> copies path and shows notice.
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    render(<OpenskyWorkbench sdk={baseSdk} host={makeHost()} />);
    await waitFor(() => expect(screen.getByTestId('opensky-recording-rec-denied')).toBeTruthy());
    fireEvent.click(screen.getByTestId('opensky-reveal-recording-rec-denied'));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(savedPath));
    expect(screen.getByTestId('opensky-workbench-notice').textContent).toContain(savedPath);
  });

  it('workbench_recordings_list_duration_and_reveal_export_bridge', async () => {
    const savedPath = '/tmp/data/plugins/agistack.opensky/recordings/1700000000000-rec-1.mp4';
    const revealPluginFile = vi.fn(async () => true);
    const prevDesktop = (window as unknown as { agistackDesktop?: unknown }).agistackDesktop;
    // Production plugin views execute inside <iframe sandbox="allow-scripts allow-forms">
    // where window.agistackDesktop is strictly unavailable.
    (window as unknown as { agistackDesktop?: unknown }).agistackDesktop = undefined;

    try {
      const recordingPosts: unknown[] = [];
      const fetch = vi.fn(async (path: string, init?: RequestInit) => {
        if (path === '/status') return baseStatus();
        if (path === '/workflows') return [];
        if (path === '/diagnostics') {
          return {
            platform: 'linux',
            all_ok: true,
            items: [],
            checked_at_ms: 1700000000000,
          };
        }
        if (path === '/displays') return [];
        if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
        if (path === '/permissions') {
          return {
            platform: 'linux',
            surface_bridge_connected: false,
            permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
            bridge_permissions: null,
            driver_helpers: {},
          };
        }
        if (path === '/recordings' && init?.method === 'POST') {
          const parsed = JSON.parse(String(init.body));
          recordingPosts.push(parsed);
          return {
            id: 'rec-2',
            status: 'recording',
            duration_seconds: parsed.duration_seconds,
            display_id: 'display-1',
            window_id: null,
            output_path: null,
            started_at_ms: 1700000001000,
            completed_at_ms: null,
          };
        }
        if (path === '/recordings') {
          return [
            {
              id: 'rec-1',
              status: 'completed',
              duration_seconds: 5,
              display_id: 'display-1',
              window_id: null,
              output_path: savedPath,
              started_at_ms: 1700000000000,
              completed_at_ms: 1700000005000,
            },
          ];
        }
        throw new Error(`Unexpected fetch: ${path}`);
      });

      const baseSdk = makeSdk({ fetch });
      const sdk: PluginUiSdk = {
        ...baseSdk,
        ui: {
          ...baseSdk.ui,
          revealPluginFile,
        } as PluginUiSdk['ui'],
      };
      render(<OpenskyWorkbench sdk={sdk} host={makeHost()} />);

      await waitFor(() => {
        expect(screen.getByTestId('opensky-recording-rec-1')).toBeTruthy();
      });
      expect(screen.getByTestId('opensky-recording-path-rec-1').textContent).toBe(
        '1700000000000-rec-1.mp4',
      );

      // Reveal / Export invokes host-bridged sdk.ui.revealPluginFile without window.agistackDesktop.
      fireEvent.click(screen.getByTestId('opensky-reveal-recording-rec-1'));
      await waitFor(() => expect(revealPluginFile).toHaveBeenCalledWith(savedPath));
      expect(screen.getByTestId('opensky-workbench-notice').textContent).toContain(savedPath);

      // Duration selector clamps out-of-range values to 1..15 and posts clamped duration.
      fireEvent.change(screen.getByTestId('opensky-recording-duration'), {
        target: { value: '99' },
      });
      fireEvent.click(screen.getByTestId('opensky-recording-toggle'));
      await waitFor(() => expect(recordingPosts).toHaveLength(1));
      expect(recordingPosts[0]).toMatchObject({
        action: 'start',
        duration_seconds: 15,
      });
    } finally {
      (window as unknown as { agistackDesktop?: unknown }).agistackDesktop = prevDesktop;
    }
  });

  it('workbench_discloses_disconnected_bridge_and_formats_sandbox_denial_errors_clearly', async () => {
    const forbiddenErr = Object.assign(new Error('Plugin request failed'), {
      status: 403,
      failure: { code: 'FORBIDDEN' },
    });
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') {
        return {
          mounted: true,
          active: false,
          mode: 'idle',
          locale: 'en',
          hotkey: 'CommandOrControl+Shift+Space',
          window_locked: false,
          locked_window_title: null,
          selected_display_id: 'display-1',
          voice_active: false,
          recording_active: false,
          model_bound: false,
          active_model: null,
          active_realtime_model: null,
          active_workflow_id: null,
          learning_workflow_name: null,
          pending_consent_id: null,
        };
      }
      if (path === '/workflows') return [];
      if (path === '/diagnostics') {
        return {
          platform: 'macos',
          all_ok: false,
          items: [
            {
              name: 'surface_bridge',
              ok: false,
              skipped: false,
              detail: 'Desktop surface bridge disconnected; OS permissions and physical consent UI unverified',
            },
          ],
          checked_at_ms: 1700000000000,
        };
      }
      if (path === '/displays') return [];
      if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
      if (path === '/recordings') return [];
      if (path === '/permissions') {
        return {
          platform: 'macos',
          surface_bridge_connected: false,
          permissions: { accessibility: 'unknown', screen: 'unknown', microphone: 'unknown' },
          bridge_permissions: null,
          driver_helpers: { capture_helper: true },
        };
      }
      if (path === '/command' && init?.method === 'POST') {
        throw forbiddenErr;
      }
      throw new Error(`Unexpected fetch: ${path}`);
    });

    const sdk = makeSdk({ fetch });
    render(<OpenskyWorkbench sdk={sdk} host={makeHost()} />);

    const bridgeNotice = await screen.findByTestId('opensky-bridge-disconnected-notice');
    expect(bridgeNotice.textContent).toMatch(/floating bar is disconnected/i);
    expect(
      (screen.getByTestId('opensky-perm-request-screen') as HTMLButtonElement).disabled,
    ).toBe(false);

    // Triggering a sandboxed 403 command denial renders an explicit HTTP 403 / permission-denied prompt,
    // never bare opaque "Plugin request failed".
    fireEvent.click(screen.getByTestId('opensky-toggle-bar'));
    const errBox = await screen.findByTestId('opensky-workbench-error');
    expect(errBox.textContent).toMatch(/403|permission denied/i);
    expect(errBox.textContent).toContain('FORBIDDEN');
    expect(errBox.textContent).not.toBe('Plugin request failed');
  });

  it('keeps the native grant authoritative, rechecks on focus and never resumes a task on its own', async () => {
    let microphone = 'not-determined';
    let status = baseStatus({ sharing: 'permission-required', pending_workflow: {
      workflow_id: 'example', run_id: 'run-1', step_index: 1, total_steps: 2,
      permission: 'screen_recording', outcome_unknown: false,
    } });
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return status;
      if (path === '/workflows' || path === '/recordings' || path === '/displays') return [];
      if (path === '/window-lock') return { window_locked: false };
      if (path === '/diagnostics') return { items: [] };
      if (path === '/permissions') return {
        platform: 'macos', permission_owner: 'agistack-host',
        permissions: { microphone, screen: status.sharing === 'permission-required' ? 'denied' : 'granted' },
        bridge_permissions: { screen: 'granted' },
      };
      if (path === '/sharing') {
        const enabled = JSON.parse(String(init?.body)).enabled;
        status = { ...status, sharing: enabled ? 'sharing' : 'stopped' };
        return status;
      }
      throw new Error(path);
    });
    render(<OpenskyWorkbench sdk={makeSdk({ fetch })} host={makeHost()} />);
    await waitFor(() => expect(screen.getByTestId('opensky-perm-status-screen').textContent).toBe('denied'));
    expect((screen.getByText('Continue') as HTMLButtonElement).disabled).toBe(true);
    status = { ...status, sharing: 'sharing' };
    fireEvent.focus(window);
    await waitFor(() => expect(screen.getByTestId('opensky-perm-status-screen').textContent).toBe('granted'));
    expect(screen.getByTestId('opensky-workflow-wait')).toBeTruthy();
    expect((screen.getByText('Continue') as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(screen.getByTestId('opensky-sharing-toggle'));
    await waitFor(() => expect(screen.getByTestId('opensky-sharing').dataset.state).toBe('stopped'));
    expect(fetch.mock.calls.some(([path]) => path.endsWith('/run') || path === '/stop')).toBe(false);

    // AVFoundation can complete asynchronously without returning window focus.
    vi.useFakeTimers();
    await act(async () => { fireEvent.click(screen.getByTestId('opensky-perm-request-microphone')); });
    microphone = 'granted';
    await act(async () => { await vi.advanceTimersByTimeAsync(1200); });
    expect(screen.getByTestId('opensky-perm-status-microphone').textContent).toBe('granted');
    await act(async () => { await vi.advanceTimersByTimeAsync(12000); });
    const reads = () => fetch.mock.calls.filter(([path]) => path === '/permissions').length;
    const finished = reads();
    await act(async () => { await vi.advanceTimersByTimeAsync(30000); });
    expect(reads()).toBe(finished);
    expect(fetch.mock.calls.filter(([path, init]) =>
      path === '/permissions' && init?.method === 'POST')).toHaveLength(1);
  });

  it('formats recording_encoder_unavailable with localized guidance', () => {
    const encoderErr = Object.assign(new Error('Plugin request failed'), {
      status: 503,
      failure: { code: 'recording_encoder_unavailable' },
    });
    const enMsg = formatOpenskyError(encoderErr, (k, p) => translateOpensky(k, 'en', undefined, p));
    expect(enMsg).toContain('ffmpeg');
    expect(enMsg).toContain('recording_encoder_unavailable');

    const zhMsg = formatOpenskyError(encoderErr, (k, p) =>
      translateOpensky(k, 'zh-CN', undefined, p),
    );
    expect(zhMsg).toContain('ffmpeg');
    expect(zhMsg).toContain('recording_encoder_unavailable');
  });
});
