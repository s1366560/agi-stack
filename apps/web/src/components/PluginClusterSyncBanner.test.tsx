import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';

import {
  isClusterGloballySynced,
  isClusterWritesPaused,
  PluginClusterSyncBanner,
  PluginTaskClusterSyncPill,
} from './PluginClusterSyncBanner';
import { PluginTasksTab } from './PluginOpsTabs';
import { PluginMarketPacks } from './PluginMarketPacks';
import { PluginMarketTab } from './PluginMarketTab';
import { PluginInstallReview } from './PluginInstallReview';
import { PluginBatchUpdateReview } from './PluginUpdateReview';
import { PluginsPanel } from './PluginsPanel';
import { admin, mockPluginPanel, sampleInspection, sampleOverview } from './PluginsPanel.fixtures';
import { marketIssue } from './marketIssues';
import { HttpError } from '@/services/httpBase';
import { hostApiClient } from '@/services/hostApiClient';
import type { MarketPackSummaryDto } from '@/generated/MarketPackSummaryDto';
import type { MarketSearchResponseDto } from '@/generated/MarketSearchResponseDto';
import type { PluginClusterSyncDto } from '@/generated/PluginClusterSyncDto';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';
import type { PluginUpdateReviewDto } from '@/generated/PluginUpdateReviewDto';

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

  it('keeps partially_ready task pill neutral within 60s window and escalates to yellow warning past 60s', () => {
    const now = 1_700_000_100_000;
    vi.spyOn(Date, 'now').mockReturnValue(now);
    const partiallyReadyCluster: PluginClusterSyncDto = {
      ...syncingCluster,
      status: 'partially_ready',
    };
    const recentTask: PluginTaskDto = {
      id: 'ptask-pr',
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
      created_at_ms: now - 10_000,
      started_at_ms: now - 9_000,
      finished_at_ms: now - 5_000,
      target_desired_revision: 6,
      cluster_sync: partiallyReadyCluster,
    };

    const { rerender } = render(wrap(<PluginTaskClusterSyncPill task={recentTask} />));
    const withinWindow = screen.getByTestId('task-cluster-sync-pill');
    expect(withinWindow.className).toBe('pill');
    expect(withinWindow.textContent).toContain('Committed · syncing (1/2)');

    rerender(
      wrap(
        <PluginTaskClusterSyncPill
          task={{ ...recentTask, finished_at_ms: now - 65_000 }}
        />,
      ),
    );
    const pastWindow = screen.getByTestId('task-cluster-sync-pill');
    expect(pastWindow.className).toBe('pill warn');
    expect(pastWindow.textContent).toContain('Partially ready (1/2)');

    rerender(
      wrap(<PluginTaskClusterSyncPill task={recentTask} convergenceTimedOut />),
    );
    const explicitTimeout = screen.getByTestId('task-cluster-sync-pill');
    expect(explicitTimeout.className).toBe('pill warn');
    expect(explicitTimeout.textContent).toContain('Partially ready (1/2)');
  });

  it('disables pack install, version switch, install review, and batch update confirmations when writesPaused is true', async () => {
    const pack: MarketPackSummaryDto = {
      id: 'starter-pack',
      name: 'Starter Pack',
      description: 'Core starter bundle',
      category: 'tools',
      plugin_ids: ['agistack-plugin-text-metrics'],
      installed_count: 0,
      total_count: 1,
    };
    const onPlanInstall = vi.fn().mockResolvedValue(null);
    const onBatchInstall = vi.fn().mockResolvedValue(undefined);
    const onConfirmBatch = vi.fn();
    const onInstall = vi.fn().mockResolvedValue(undefined);
    const review: PluginUpdateReviewDto = {
      plugin_id: 'agistack-plugin-json-tools',
      current_version: '1.0.0',
      target_version: '1.1.0',
      previous_signer_key_id: 'pub-a',
      signer_key_id: 'pub-a',
      expected_sha256: 'a'.repeat(64),
      missing_permissions: [],
      review_token: 'b'.repeat(64),
    };
    const report: PluginInspectDto = {
      ...sampleInspection,
      id: 'demo.echo',
      signer_key_id: 'pub-a',
      trusted: true,
      requires_publisher_trust: false,
      name: 'Demo Echo',
      version: '1.0.0',
      description: 'Echo plugin',
      kind: 'wasm_js',
      entries_valid: true,
      entry_error: null,
      declared_tools: [],
      declared_routes: [],
      permissions_required: [],
      permissions_optional: [],
      installed: false,
      installed_version: null,
      compatibility: {
        state: 'compatible',
        host_api_version: '0.2.0',
        required_engine: '^0.2.0',
        current_platform: 'linux',
        reason: null,
      },
    };
    const market: MarketSearchResponseDto = {
      items: [
        {
          id: 'demo.echo',
          name: 'Demo Echo',
          version: '2.0.0',
          description: 'Echo plugin',
          author: 'Test',
          category: 'tools',
          kind: 'wasm_js',
          keywords: [],
          index_id: 'agistack-official',
          engine_range: '^0.2.0',
          platforms: ['linux'],
          stars: 1,
          forks: 0,
          homepage: null,
          repository: null,
          icon_url: null,
          updated_at: '2026-04-02T00:00:00Z',
          versions: [],
          install_spec: 'demo.echo',
          installed: false,
          installed_version: null,
          update_available: false,
          compatibility: report.compatibility,
        },
      ],
      total: 1,
      page: 1,
      page_size: 24,
      categories: ['tools'],
      warnings: [],
    };

    render(
      wrap(
        <>
          <PluginMarketPacks
            canManageGrants
            writesPaused
            packs={[pack]}
            onPlanInstall={onPlanInstall}
            onBatchInstall={onBatchInstall}
          />
          <PluginBatchUpdateReview
            reviews={[review]}
            canManageGrants
            writesPaused
            onConfirm={onConfirmBatch}
            onCancel={vi.fn()}
          />
          <PluginInstallReview
            spec="demo.echo@1.0.0"
            report={report}
            profile="cloud"
            canManageGrants
            writesPaused
            onInstall={onInstall}
          />
          <PluginMarketTab
            market={market}
            loading={false}
            query=""
            category="all"
            sort="relevance"
            writesPaused
            canManageGrants
            onQueryChange={vi.fn()}
            onCategoryChange={vi.fn()}
            onSortChange={vi.fn()}
            onSearch={vi.fn()}
            onInspect={vi.fn().mockResolvedValue(report)}
            onListVersions={vi.fn().mockResolvedValue([
              {
                version: '2.0.0',
                prerelease: false,
                engine_range: '^0.2.0',
                published_at: '2026-04-02T00:00:00Z',
                signer_key_id: 'pub-a',
                download_url: 'https://example.invalid/demo.echo-2.0.0.agipkg',
                sha256: 'a'.repeat(64),
                install_spec: 'demo.echo@2.0.0',
              },
            ])}
            onInstall={onInstall}
            onUpdate={vi.fn().mockResolvedValue(undefined)}
          />
        </>,
      ),
    );

    const packBtn = within(screen.getByTestId('market-pack-starter-pack')).getByRole('button') as HTMLButtonElement;
    expect(packBtn.disabled).toBe(true);
    fireEvent.click(packBtn);
    expect(onPlanInstall).not.toHaveBeenCalled();

    const batchConfirm = screen.getByTestId('plugin-batch-update-confirm') as HTMLButtonElement;
    expect(batchConfirm.disabled).toBe(true);
    fireEvent.click(batchConfirm);
    expect(onConfirmBatch).not.toHaveBeenCalled();

    const installConfirm = screen.getByTestId('plugin-confirm-install') as HTMLButtonElement;
    expect(installConfirm.disabled).toBe(true);
    fireEvent.click(installConfirm);
    expect(onInstall).not.toHaveBeenCalled();

    fireEvent.click(
      within(screen.getByTestId('market-card-demo.echo')).getByRole('button', { name: /details/i }),
    );
    const versionBtn = (await screen.findByTestId('market-version-action-2.0.0')) as HTMLButtonElement;
    expect(versionBtn.disabled).toBe(true);
  });
});

