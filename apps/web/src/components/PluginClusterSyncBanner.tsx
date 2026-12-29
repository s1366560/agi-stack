import React, { useCallback, useEffect, useRef, useState } from 'react';
import { RefreshCw } from 'lucide-react';
import { StatusBanner } from '@agistack/ui-primitives';

import { useI18n } from '@/i18n/localeRuntime';
import type { PluginClusterSyncDto } from '@/generated/PluginClusterSyncDto';
import type { PluginReplicaSyncDto } from '@/generated/PluginReplicaSyncDto';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';

export const CLUSTER_SYNC_POLL_INTERVAL_MS = 2_000;
export const CLUSTER_SYNC_CONVERGENCE_TIMEOUT_MS = 60_000;

function sanitizeReplicaError(raw?: string): string | undefined {
  if (!raw) return undefined;
  const cleaned = raw
    .replace(/https?:\/\/\S+/gi, '')
    .replace(/(?:^|\s)(?:\/|[A-Za-z]:\\)\S+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  if (!cleaned) return undefined;
  return cleaned.length > 160 ? `${cleaned.slice(0, 157)}...` : cleaned;
}

function activeNonDrainingReplicas(replicas: readonly PluginReplicaSyncDto[]): PluginReplicaSyncDto[] {
  return replicas.filter((r) => r.sync_phase !== 'draining');
}

export function isClusterGloballySynced(
  sync?: PluginClusterSyncDto,
  targetRev?: number,
): boolean {
  if (!sync) return false;
  if (
    sync.status !== 'synced' ||
    sync.active_replicas < 1 ||
    sync.synced_replicas !== sync.active_replicas ||
    sync.degraded_replicas !== 0
  ) {
    return false;
  }
  if (targetRev == null) return true;
  if (sync.desired_revision < targetRev) return false;
  const active = activeNonDrainingReplicas(sync.replicas);
  if (active.length === 0) return true;
  return active.every((r) => r.sync_phase === 'synced' && r.applied_revision >= targetRev);
}

export function isClusterWritesPaused(sync?: PluginClusterSyncDto): boolean {
  if (!sync) return false;
  return (
    sync.status === 'unknown' ||
    sync.active_replicas === 0 ||
    sync.management_mode === 'declarative_only'
  );
}

function isSyncingPhase(sync?: PluginClusterSyncDto): boolean {
  if (!sync) return false;
  if (sync.status === 'unknown' || sync.active_replicas === 0) return false;
  if (sync.status === 'degraded' || sync.degraded_replicas > 0) return false;
  if (isClusterGloballySynced(sync)) return false;
  return true;
}

export function useClusterSyncPolling(
  sync: PluginClusterSyncDto | undefined,
  onRefresh: () => void | Promise<void>,
): { convergenceTimedOut: boolean; resetConvergenceTimer: () => void } {
  const [convergenceTimedOut, setConvergenceTimedOut] = useState(false);
  const [resetTick, setResetTick] = useState(0);
  const refreshRef = useRef(onRefresh);
  refreshRef.current = onRefresh;

  const shouldPoll = isSyncingPhase(sync);
  const desiredRev = sync?.desired_revision;

  const resetConvergenceTimer = useCallback(() => {
    setConvergenceTimedOut(false);
    setResetTick((tick) => tick + 1);
  }, []);

  useEffect(() => {
    setConvergenceTimedOut(false);
  }, [desiredRev, shouldPoll]);

  useEffect(() => {
    if (!shouldPoll || convergenceTimedOut) return;
    const intervalId = setInterval(() => {
      void refreshRef.current();
    }, CLUSTER_SYNC_POLL_INTERVAL_MS);
    const timeoutId = setTimeout(() => {
      clearInterval(intervalId);
      setConvergenceTimedOut(true);
    }, CLUSTER_SYNC_CONVERGENCE_TIMEOUT_MS);
    return () => {
      clearInterval(intervalId);
      clearTimeout(timeoutId);
    };
  }, [shouldPoll, convergenceTimedOut, desiredRev, resetTick]);

  return { convergenceTimedOut, resetConvergenceTimer };
}

export function PluginClusterSyncBanner({
  clusterSync,
  onRefresh,
  refreshing = false,
}: {
  clusterSync?: PluginClusterSyncDto;
  onRefresh: () => void | Promise<void>;
  refreshing?: boolean;
}): React.JSX.Element | null {
  const { t } = useI18n();
  const { convergenceTimedOut, resetConvergenceTimer } = useClusterSyncPolling(clusterSync, onRefresh);

  if (!clusterSync) return null;

  const handleManualRefresh = () => {
    resetConvergenceTimer();
    void onRefresh();
  };

  const refreshButton = (
    <button
      type="button"
      className="btn ghost sm"
      data-testid="cluster-sync-refresh"
      disabled={refreshing}
      onClick={handleManualRefresh}
    >
      <RefreshCw size={12} aria-hidden="true" />
      {t('common.refresh')}
    </button>
  );

  const isDeclarativeOnly = clusterSync.management_mode === 'declarative_only';
  const isUnknown = clusterSync.status === 'unknown' || clusterSync.active_replicas === 0;
  const isDegraded = !isUnknown && (clusterSync.status === 'degraded' || clusterSync.degraded_replicas > 0);
  const isSynced = !isUnknown && !isDegraded && isClusterGloballySynced(clusterSync);
  const isTimedOutPartial = !isUnknown && !isDegraded && !isSynced && convergenceTimedOut;

  const activeReplicas = activeNonDrainingReplicas(clusterSync.replicas);
  const degradedReplicas = activeReplicas.filter((r) => r.sync_phase === 'degraded');
  const laggingReplicas = activeReplicas.filter(
    (r) => r.sync_phase !== 'synced' || r.applied_revision < clusterSync.desired_revision,
  );

  let stateAttr: 'synced' | 'syncing' | 'partially_ready' | 'degraded' | 'unknown';
  let tone: 'success' | 'info' | 'warning' | 'danger';
  let role: 'status' | 'alert';
  let headline: string;
  let showRefresh = false;

  if (isUnknown) {
    stateAttr = 'unknown';
    tone = 'warning';
    role = 'alert';
    headline = t('plugin.cluster.unknown');
    showRefresh = true;
  } else if (isDegraded) {
    stateAttr = 'degraded';
    tone = 'danger';
    role = 'alert';
    headline = t('plugin.cluster.degraded', {
      degraded: Math.max(clusterSync.degraded_replicas, degradedReplicas.length || 1),
      active: clusterSync.active_replicas,
      rev: clusterSync.desired_revision,
    });
    showRefresh = true;
  } else if (isSynced) {
    stateAttr = 'synced';
    tone = 'success';
    role = 'status';
    headline = t('plugin.cluster.synced', {
      synced: clusterSync.synced_replicas,
      active: clusterSync.active_replicas,
      rev: clusterSync.desired_revision,
    });
  } else if (isTimedOutPartial) {
    stateAttr = 'partially_ready';
    tone = 'warning';
    role = 'alert';
    headline = t('plugin.cluster.partiallyReady', {
      synced: clusterSync.synced_replicas,
      active: clusterSync.active_replicas,
      rev: clusterSync.desired_revision,
    });
    showRefresh = true;
  } else {
    stateAttr = 'syncing';
    tone = 'info';
    role = 'status';
    headline = t('plugin.cluster.syncing', {
      synced: clusterSync.synced_replicas,
      active: clusterSync.active_replicas,
      rev: clusterSync.desired_revision,
    });
  }

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
      {isDeclarativeOnly && (
        <div data-testid="cluster-sync-declarative-banner">
          <StatusBanner tone="info" role="status">
            {t('plugin.cluster.declarativeOnly')}
          </StatusBanner>
        </div>
      )}
      <div data-testid="cluster-sync-banner" data-sync-state={stateAttr}>
        <StatusBanner tone={tone} role={role} action={showRefresh ? refreshButton : undefined}>
          <div>{headline}</div>
          {isTimedOutPartial && laggingReplicas.length > 0 && (
            <div style={{ fontSize: 12, marginTop: 4 }}>
              {t('plugin.cluster.laggingReplicas', {
                replicas: laggingReplicas.map((r) => r.replica_id).join(', '),
              })}
            </div>
          )}
          {isDegraded && degradedReplicas.length > 0 && (
            <ul style={{ margin: '6px 0 0', paddingLeft: 18, fontSize: 12 }}>
              {degradedReplicas.map((r) => {
                const err = sanitizeReplicaError(r.last_error);
                return (
                  <li key={r.replica_id} className="mono">
                    {r.replica_id} ({t('plugin.cluster.replicaRevision', { rev: r.applied_revision })})
                    {err ? `: ${err}` : ''}
                  </li>
                );
              })}
            </ul>
          )}
          {!isUnknown && !isDegraded && clusterSync.replicas.length > 0 && (
            <details style={{ marginTop: 6, fontSize: 12 }}>
              <summary>{t('plugin.cluster.replicasSummary', { count: clusterSync.replicas.length })}</summary>
              <ul style={{ margin: '4px 0 0', paddingLeft: 18 }}>
                {clusterSync.replicas.map((r) => (
                  <li key={r.replica_id} className="mono">
                    {r.replica_id} · {r.sync_phase} · {t('plugin.cluster.replicaRevision', { rev: r.applied_revision })}
                  </li>
                ))}
              </ul>
            </details>
          )}
        </StatusBanner>
      </div>
    </div>
  );
}

export function PluginTaskClusterSyncPill({
  task,
  convergenceTimedOut = false,
}: {
  task: PluginTaskDto;
  convergenceTimedOut?: boolean;
}): React.JSX.Element | null {
  const { t } = useI18n();
  const sync = task.cluster_sync;
  if (!sync || task.status !== 'done') return null;

  if (sync.status === 'unknown' || sync.active_replicas === 0) {
    return (
      <span className="pill warn" data-testid="task-cluster-sync-pill">
        {t('plugin.cluster.taskUnknown')}
      </span>
    );
  }
  if (sync.status === 'degraded' || sync.degraded_replicas > 0) {
    return (
      <span className="pill err" data-testid="task-cluster-sync-pill">
        {t('plugin.cluster.taskDegraded', {
          degraded: sync.degraded_replicas,
          active: sync.active_replicas,
        })}
      </span>
    );
  }

  const active = activeNonDrainingReplicas(sync.replicas);
  const convergedCount =
    task.target_desired_revision != null && active.length > 0
      ? active.filter(
          (r) => r.sync_phase === 'synced' && r.applied_revision >= task.target_desired_revision!,
        ).length
      : sync.synced_replicas;

  if (isClusterGloballySynced(sync, task.target_desired_revision)) {
    return (
      <span className="pill ok" data-testid="task-cluster-sync-pill">
        {t('plugin.cluster.taskSynced', {
          synced: convergedCount,
          active: sync.active_replicas,
        })}
      </span>
    );
  }
  const taskTimedOut =
    convergenceTimedOut ||
    (task.finished_at_ms != null &&
      Date.now() - task.finished_at_ms >= CLUSTER_SYNC_CONVERGENCE_TIMEOUT_MS);
  if (sync.status === 'partially_ready' && taskTimedOut) {
    return (
      <span className="pill warn" data-testid="task-cluster-sync-pill">
        {t('plugin.cluster.taskPartiallyReady', {
          synced: convergedCount,
          active: sync.active_replicas,
        })}
      </span>
    );
  }
  return (
    <span className="pill" data-testid="task-cluster-sync-pill">
      {t('plugin.cluster.taskSyncing', {
        synced: convergedCount,
        active: sync.active_replicas,
      })}
    </span>
  );
}
