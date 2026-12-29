import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';

import {
  isClusterGloballySynced,
  isClusterWritesPaused,
  PluginClusterSyncBanner,
  PluginTaskClusterSyncPill,
} from './PluginClusterSyncBanner';
import { PluginTasksTab } from './PluginOpsTabs';
import { PluginsPanel } from './PluginsPanel';
import { admin, mockPluginPanel, sampleOverview } from './PluginsPanel.fixtures';
import { marketIssue } from './marketIssues';
import { HttpError } from '@/services/httpBase';
import { hostApiClient } from '@/services/hostApiClient';
import type { PluginClusterSyncDto } from '@/generated/PluginClusterSyncDto';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const syncedCluster: PluginClusterSyncDto = {
  desired_revision: 5,
  active_replicas: 2,
  synced_replicas: 2,
  syncing_replicas: 0,
  degraded_replicas: 0,
  status: 'synced',
  management_mode: 'dynamic',
  replicas: [
    { replica_id: 'pod-a', applied_revision: 5, sync_phase: 'synced', last_sync_ms: 1_700_000_000_000 },
    { replica_id: 'pod-b', applied_revision: 5, sync_phase: 'synced', last_sync_ms: 1_700_000_000_000 },
  ],
};

const syncingCluster: PluginClusterSyncDto = {
  desired_revision: 6,
  active_replicas: 2,
  synced_replicas: 1,
  syncing_replicas: 1,
  degraded_replicas: 0,
  status: 'syncing',
  management_mode: 'dynamic',
  replicas: [
    { replica_id: 'pod-a', applied_revision: 6, sync_phase: 'synced', last_sync_ms: 1_700_000_000_000 },
    { replica_id: 'pod-b', applied_revision: 5, sync_phase: 'syncing', last_sync_ms: 1_700_000_000_000 },
  ],
};

const degradedCluster: PluginClusterSyncDto = {
  desired_revision: 6,
  active_replicas: 2,
  synced_replicas: 1,
  syncing_replicas: 0,
  degraded_replicas: 1,
  status: 'degraded',
  management_mode: 'dynamic',
  replicas: [
    { replica_id: 'pod-a', applied_revision: 6, sync_phase: 'synced', last_sync_ms: 1_700_000_000_000 },
    {
      replica_id: 'pod-b',
      applied_revision: 5,
      sync_phase: 'degraded',
      last_sync_ms: 1_700_000_000_000,
      last_error: 'signature verification failed',
    },
  ],
};

const unknownCluster: PluginClusterSyncDto = {
  desired_revision: 6,
  active_replicas: 0,
  synced_replicas: 0,
  syncing_replicas: 0,
  degraded_replicas: 0,
  status: 'unknown',
  management_mode: 'dynamic',
  replicas: [],
};

function wrap(ui: React.ReactElement) {
  return ui;
}

describe('PluginClusterSyncBanner & helpers', () => {
  it('evaluates global convergence and write-pause helpers accurately', () => {
    expect(isClusterGloballySynced(undefined)).toBe(false);
    expect(isClusterWritesPaused(undefined)).toBe(false);

    expect(isClusterGloballySynced(syncedCluster, 5)).toBe(true);
    expect(isClusterGloballySynced(syncedCluster, 6)).toBe(false);
    expect(isClusterWritesPaused(syncedCluster)).toBe(false);

    expect(isClusterGloballySynced(syncingCluster, 6)).toBe(false);
    expect(isClusterWritesPaused(syncingCluster)).toBe(false);

    expect(isClusterGloballySynced(degradedCluster, 6)).toBe(false);
    expect(isClusterWritesPaused(degradedCluster)).toBe(false);

    expect(isClusterGloballySynced(unknownCluster)).toBe(false);
    expect(isClusterWritesPaused(unknownCluster)).toBe(true);

    expect(isClusterWritesPaused({ ...syncedCluster, management_mode: 'declarative_only' })).toBe(true);
  });

  it('renders nothing in single-node mode when clusterSync is undefined', () => {
    const { container } = render(wrap(<PluginClusterSyncBanner onRefresh={vi.fn()} />));
    expect(container.firstChild).toBeNull();
  });

  it('renders positive synced badge without polling when globally converged', () => {
    vi.useFakeTimers();
    const onRefresh = vi.fn();
    render(wrap(<PluginClusterSyncBanner clusterSync={syncedCluster} onRefresh={onRefresh} />));
    const banner = screen.getByTestId('cluster-sync-banner');
    expect(banner.getAttribute('data-sync-state')).toBe('synced');
    expect(banner.textContent).toContain('Synced across 2/2 replicas');
    expect(banner.textContent).toContain('rev 5');
    vi.advanceTimersByTime(10_000);
    expect(onRefresh).not.toHaveBeenCalled();
  });

  it('renders syncing status with bounded 2s polling and escalates to partially_ready warning past 60s', () => {
    vi.useFakeTimers();
    const onRefresh = vi.fn();
    render(wrap(<PluginClusterSyncBanner clusterSync={syncingCluster} onRefresh={onRefresh} />));
    const banner = screen.getByTestId('cluster-sync-banner');
    expect(banner.getAttribute('data-sync-state')).toBe('syncing');
    expect(banner.textContent).toContain('Syncing across cluster: 1/2 replicas ready');

    act(() => {
      vi.advanceTimersByTime(2_000);
    });
    expect(onRefresh).toHaveBeenCalledTimes(1);

    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    const escalated = screen.getByTestId('cluster-sync-banner');
    expect(escalated.getAttribute('data-sync-state')).toBe('partially_ready');
    expect(escalated.textContent).toContain('Partially ready: 1/2 replicas converged');
    expect(escalated.textContent).toContain('pod-b');

    const countAfterTimeout = onRefresh.mock.calls.length;
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(onRefresh.mock.calls.length).toBe(countAfterTimeout);

    fireEvent.click(screen.getByTestId('cluster-sync-refresh'));
    expect(onRefresh).toHaveBeenCalledTimes(countAfterTimeout + 1);
  });

  it('renders degraded alert listing degraded replica_id and last_error, never claiming synced', () => {
    const onRefresh = vi.fn();
    render(wrap(<PluginClusterSyncBanner clusterSync={degradedCluster} onRefresh={onRefresh} />));
    const banner = screen.getByTestId('cluster-sync-banner');
    expect(banner.getAttribute('data-sync-state')).toBe('degraded');
    expect(banner.textContent).toContain('pod-b');
    expect(banner.textContent).toContain('signature verification failed');
    expect(banner.textContent).not.toContain('Synced across');
    fireEvent.click(screen.getByTestId('cluster-sync-refresh'));
    expect(onRefresh).toHaveBeenCalledTimes(1);
  });

  it('renders unknown status banner and declarative_only governance banner', () => {
    render(
      wrap(
        <PluginClusterSyncBanner
          clusterSync={{ ...unknownCluster, management_mode: 'declarative_only' }}
          onRefresh={vi.fn()}
        />,
      ),
    );
    const banner = screen.getByTestId('cluster-sync-banner');
    expect(banner.getAttribute('data-sync-state')).toBe('unknown');
    expect(banner.textContent).toContain('write actions paused');
    const decl = screen.getByTestId('cluster-sync-declarative-banner');
    expect(decl.textContent).toContain('DeclarativeOnly');
  });

  it('maps HTTP 403 PLUGIN_MANAGEMENT_DECLARATIVE_ONLY to dedicated i18n key', () => {
    const err = new HttpError(
      403,
      JSON.stringify({
        error: 'PLUGIN_MANAGEMENT_DECLARATIVE_ONLY',
        code: 'PLUGIN_MANAGEMENT_DECLARATIVE_ONLY',
        message: 'Runtime plugin mutations are disabled in declarative_only management mode',
      }),
      'Forbidden',
    );
    expect(marketIssue(err)?.key).toBe('plugin.error.declarativeOnly');
  });

  it('disables runtime write controls in PluginsPanel when writes are paused by unknown or declarative_only', async () => {
    mockPluginPanel();
    vi.mocked(hostApiClient.getPluginsOverview).mockResolvedValue({
      ...sampleOverview,
      patchRevision: 6,
      cluster_sync: { ...syncedCluster, management_mode: 'declarative_only' },
    });
    render(wrap(<PluginsPanel access={admin} />));
    expect(await screen.findByTestId('cluster-sync-declarative-banner')).toBeTruthy();
    expect(screen.queryByTestId('toggle-plugin-agistack.llm-router')).toBeNull();
  });

  it('renders accurate per-task cluster convergence pills in PluginTasksTab', () => {
    const baseTask: PluginTaskDto = {
      id: 'ptask-1',
      kind: 'install',
      plugin_id: 'demo.echo',
      spec: 'demo.echo@1.0.0',
      status: 'done',
      progress: 100,
      stage: 'done',
      lines: [],
      error: null,
      needs_restart: false,
      needs_reload: false,
      created_at_ms: 1_700_000_000_000,
      started_at_ms: 1_700_000_000_100,
      finished_at_ms: 1_700_000_000_500,
      target_desired_revision: 5,
      cluster_sync: syncedCluster,
    };

    const { rerender } = render(
      wrap(
        <PluginTasksTab
          tasks={[baseTask]}
          pendingRestarts={[]}
          onCancelTask={vi.fn()}
        />,
      ),
    );
    expect(screen.getByTestId('task-cluster-sync-pill').textContent).toContain('Synced (2/2)');

    rerender(
      wrap(
        <PluginTaskClusterSyncPill
          task={{ ...baseTask, target_desired_revision: 6, cluster_sync: syncingCluster }}
        />,
      ),
    );
    expect(screen.getByTestId('task-cluster-sync-pill').textContent).toContain('Committed · syncing (1/2)');

    rerender(
      wrap(
        <PluginTaskClusterSyncPill
          task={{ ...baseTask, target_desired_revision: 6, cluster_sync: degradedCluster }}
        />,
      ),
    );
    expect(screen.getByTestId('task-cluster-sync-pill').textContent).toContain('Degraded');
  });
});
