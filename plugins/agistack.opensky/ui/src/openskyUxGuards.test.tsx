import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';

import { OpenskyHeaderAction, OpenskyWorkbench } from './index';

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

function makeSdk(fetch: (path: string, init?: RequestInit) => Promise<unknown>): PluginUiSdk {
  const snapshot = Object.freeze({
    sessionId: 'sess-opensky',
    locale: 'en',
    folderCount: 0,
    projections: Object.freeze({}),
  });
  return {
    pluginId: 'agistack.opensky',
    auth: { getPrincipal: () => null },
    routes: { fetch },
    events: { subscribe: () => () => {} },
    scope: { getSnapshot: () => snapshot, subscribe: () => () => {} },
    ui: { navigate: vi.fn(), notify: vi.fn() },
  } as unknown as PluginUiSdk;
}

describe('Opensky UX guards', () => {
  it('workbench_confirms_workflow_deletion_and_reports_permission_request_notice', async () => {
    const wf: OpenskyWorkflowDto = {
      id: 'wf-demo',
      name: 'Morning Check',
      description: 'Open dashboard',
      steps: [{ action: 'wait', duration_ms: 10, raw_line: 'wait 10' }],
      variables: [],
      created_at_ms: 1700000000000,
      updated_at_ms: 1700000000000,
      version: 2,
    };
    let deleted = false;
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return baseStatus({ guarded_workflow_writes: true });
      if (path === '/workflows') return deleted ? [] : [wf];
      if (path === '/workflows/@checked' && init?.method === 'DELETE') {
        deleted = true;
        return { deleted: true, id: 'wf-demo', version: 2 };
      }
      if (path === '/diagnostics') {
        return { platform: 'darwin', all_ok: false, items: [], checked_at_ms: 1700000000000 };
      }
      if (path === '/displays') return [];
      if (path === '/window-lock') return { window_locked: false, window_id: null, title: null };
      if (path === '/permissions' && init?.method === 'POST') {
        return {
          platform: 'darwin',
          surface_bridge_connected: true,
          opened_settings: true,
          requested: 'accessibility',
          guidance: 'Opened System Settings for Accessibility.',
          permissions: { accessibility: 'denied', screen: 'granted', microphone: 'granted' },
          bridge_permissions: null,
        };
      }
      if (path === '/permissions') {
        return {
          platform: 'darwin',
          surface_bridge_connected: true,
          permissions: { accessibility: 'denied', screen: 'granted', microphone: 'granted' },
          bridge_permissions: null,
        };
      }
      if (path === '/recordings') return [];
      return {};
    });

    render(<OpenskyWorkbench sdk={makeSdk(fetch)} />);
    await screen.findByText('Morning Check');

    fireEvent.click(screen.getByTestId('opensky-more-workflow-wf-demo'));
    fireEvent.click(screen.getByTestId('opensky-delete-workflow-wf-demo'));
    fireEvent.click(screen.getByTestId('opensky-keep-workflow-wf-demo'));
    expect(deleted).toBe(false);
    expect(screen.getByText('Morning Check')).toBeTruthy();

    fireEvent.click(screen.getByTestId('opensky-more-workflow-wf-demo'));
    fireEvent.click(screen.getByTestId('opensky-delete-workflow-wf-demo'));
    fireEvent.click(screen.getByTestId('opensky-confirm-delete-wf-demo'));
    await waitFor(() => expect(deleted).toBe(true));

    fireEvent.click(screen.getByTestId('opensky-perm-request-accessibility'));
    await waitFor(() => {
      expect(screen.getByTestId('opensky-workbench-notice').textContent).toContain(
        'Opened System Settings for Accessibility.',
      );
    });
  });

  it('header_action_falls_back_to_opening_workbench_when_toggle_fails', async () => {
    const open = vi.fn();
    const fallbackSdk = makeSdk(async () => {
      throw new Error('offline');
    });
    const { rerender } = render(<OpenskyHeaderAction sdk={fallbackSdk} open={open} />);
    fireEvent.click(screen.getByTestId('opensky-header-action'));
    await waitFor(() => expect(open).toHaveBeenCalledTimes(1));

    rerender(<OpenskyHeaderAction sdk={fallbackSdk} />);
    fireEvent.click(screen.getByTestId('opensky-header-action'));
    await waitFor(() =>
      expect(fallbackSdk.ui.navigate).toHaveBeenCalledWith('agistack.opensky:opensky-workbench'),
    );
  });
});
