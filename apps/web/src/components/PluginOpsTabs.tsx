import { usePanelRecords, type PanelIssues } from '@/host/notifications/panels';
import { safeTaskPlugin } from '@/host/notifications/pluginTasks';
import { marketIssueText } from './marketIssues';
import { displayText } from '@/host/notifications/displayText';
import React, { useEffect, useState } from 'react';
import { FileSearch, ListChecks, RefreshCw, ShieldAlert, XCircle } from 'lucide-react';

import { PluginTaskClusterSyncPill } from './PluginClusterSyncBanner';
import { PluginInstallReview, type InstallPlugin } from './PluginInstallReview';
import { PluginRollback, type RollbackAction } from './PluginRollback';
import { compatibilityLabel, pluginKindLabel } from './pluginLabels';
import type { PendingRestartItemDto } from '@/generated/PendingRestartItemDto';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';
import type { UiLeaseBlockingSummaryDto } from '@/generated/UiLeaseBlockingSummaryDto';
import { broadcastHostSignal } from '@/host/crossTab';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';

export function PluginCustomInstallTab({
  onInspect,
  onInstall,
  profile,
  canManageGrants,
  installedPlugins,
  writesPaused = false,
}: {
  profile?: string;
  canManageGrants?: boolean;
  installedPlugins?: readonly InstalledPluginDto[];
  writesPaused?: boolean;
  onInspect: (spec: string) => Promise<PluginInspectDto | null>;
  onInstall: InstallPlugin;
}): React.JSX.Element {
  const { t } = useI18n();
  const [spec, setSpec] = useState('');
  const [preview, setPreview] = useState<PluginInspectDto | null>(null);
  const [busy, setBusy] = useState(false);

  const handlePreview = async (): Promise<void> => {
    if (!spec.trim() || writesPaused) return;
    setPreview(null);
    setBusy(true);
    try {
      const res = await onInspect(spec.trim());
      setPreview(res);
    } finally {
      setBusy(false);
    }
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
        <div className="card-title">{t('plugin.ops.installTitle')}</div>
        <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
          {t('plugin.ops.installHint')}
        </div>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <input
            aria-label={t('plugin.ops.spec')}
            className="text-input mono"
            style={{ flex: '1 1 280px', minWidth: 0 }}
            placeholder={t('plugin.ops.specPlaceholder')}
            value={spec}
            disabled={busy || writesPaused}
            onChange={(e) => {
              setPreview(null);
              setSpec(e.target.value);
            }}
          />
          <button type="button" className="btn" disabled={busy || writesPaused} onClick={() => void handlePreview()}>
            <FileSearch size={13} />
            {t('plugin.ops.inspect')}
          </button>
        </div>
      </div>

      {preview && !writesPaused && (
        <div className="card" data-testid="custom-inspect-preview">
          <div className="card-title">
            <span>
              {t('plugin.ops.report', { name: preview.name, version: preview.version })}
            </span>
            <span className={preview.entries_valid ? 'pill ok' : 'pill err'}>
              {t(preview.entries_valid ? 'plugin.ops.entriesValid' : 'plugin.ops.entryError')}
            </span>
          </div>
          <div style={{ fontSize: 12, color: 'var(--text-muted)', marginBottom: 8 }}>
            {preview.description}
          </div>
          {preview.entry_error && <div className="host-issue" role="alert">{t('notice.reviewAction')}</div>}
          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
            <span className="pill">{pluginKindLabel(t, preview.kind)}</span>
            <span
              className={
                preview.compatibility.state === 'compatible' ? 'pill ok' : 'pill err'
              }
            >
              {t('plugin.ops.compatibility', { state: compatibilityLabel(t, preview.compatibility.state) })}
            </span>
            {preview.declared_tools.map((name) => (
              <span key={name} className="pill ok mono">
                {t('plugin.ops.tool', { name })}
              </span>
            ))}
            {preview.has_skills && <span className="pill">{t('plugin.ops.skills')}</span>}
            {preview.has_workflows && <span className="pill">{t('plugin.ops.workflows')}</span>}
            {preview.has_rules && <span className="pill">{t('plugin.ops.rules')}</span>}
            {preview.has_ui_assets && <span className="pill ok">{t('plugin.ops.uiAssets')}</span>}
            {preview.declared_routes.map((r) => (
              <span key={`${r.method}:${r.path}`} className="pill mono">
                {r.method} {r.path}
              </span>
            ))}
            {preview.permissions_required.map((perm) => (
              <span key={perm} className="pill mono">
                {t('plugin.ops.permission', { name: perm })}
              </span>
            ))}
          </div>
          <PluginInstallReview
            spec={spec.trim()}
            report={preview}
            installedPlugins={installedPlugins}
            profile={profile}
            canManageGrants={canManageGrants}
            writesPaused={writesPaused}
            onInstall={onInstall}
          />
        </div>
      )}
    </div>
  );
}

function formatIdleDuration(ms: number | undefined): string {
  if (ms == null || ms < 1000) return '<1s';
  const secs = Math.floor(ms / 1000);
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m`;
  const hours = Math.floor(mins / 60);
  return `${hours}h ${mins % 60}m`;
}

const DEFAULT_IDLE_RECLAIM_MS = 60_000;

function ParallelSlotsBusyHelp({
  task,
  canManage,
  pageNeedsReload,
  onReloadPage,
  onRetryTask,
}: {
  task: PluginTaskDto;
  canManage?: boolean;
  pageNeedsReload: boolean;
  onReloadPage?: () => void;
  onRetryTask?: (task: PluginTaskDto) => Promise<void> | void;
}): React.JSX.Element {
  const { t } = useI18n();
  const pluginId = safeTaskPlugin(task.plugin_id);
  const [summary, setSummary] = useState<UiLeaseBlockingSummaryDto | null>(null);
  const [reclaiming, setReclaiming] = useState(false);
  const [reclaimNotice, setReclaimNotice] = useState<string | null>(null);

  useEffect(() => {
    if (!pluginId) return;
    const controller = new AbortController();
    void hostApiClient
      .getBlockingUiLeases(pluginId, controller.signal)
      .then((rows) => {
        if (!controller.signal.aborted) {
          setSummary(rows.find((row) => row.plugin_id === pluginId) ?? rows[0] ?? null);
        }
      })
      .catch(() => {});
    return () => controller.abort();
  }, [pluginId, task.id]);

  const handleReclaimAndRetry = async (): Promise<void> => {
    if (!pluginId || reclaiming) return;
    setReclaiming(true);
    setReclaimNotice(null);
    try {
      const report = await hostApiClient.reclaimUiLeases({
        plugin_id: pluginId,
        idle_ms: DEFAULT_IDLE_RECLAIM_MS,
      });
      const reclaimed = report.reclaimed_expired + report.reclaimed_idle;
      if (reclaimed > 0) {
        broadcastHostSignal({ type: 'leases:reclaimed', pluginId, at: Date.now() });
        setReclaimNotice(t('plugin.ops.reclaimedSummary', { count: reclaimed }));
        await onRetryTask?.(task);
      } else {
        setReclaimNotice(t('plugin.ops.reclaimNone'));
      }
      const next = await hostApiClient.getBlockingUiLeases(pluginId).catch(() => []);
      setSummary(next.find((row) => row.plugin_id === pluginId) ?? next[0] ?? null);
    } catch {
      setReclaimNotice(t('plugin.ops.reclaimNone'));
    } finally {
      setReclaiming(false);
    }
  };

  return (
    <div
      role="status"
      data-testid={`plugin-task-busy-${task.id}`}
      style={{ display: 'flex', flexDirection: 'column', gap: 6, marginBottom: 6 }}
    >
      <div>
        {t(
          task.error === 'plugin_manager/parallel_slots_busy: workspace layout'
            ? 'plugin.ops.layoutBusy'
            : 'plugin.releaseBusy',
        )}
      </div>
      {summary && (
        <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
          {t('plugin.ops.blockingSummary', {
            previous: summary.previous_artifact_leases,
            current: summary.current_artifact_leases,
            durable: summary.durable_leases,
            renderer: summary.renderer_leases,
            idle: formatIdleDuration(summary.oldest_idle_ms),
          })}
          {summary.has_retired_executions && <> · {t('plugin.ops.blockingRetired')}</>}
        </div>
      )}
      {reclaimNotice && <div style={{ fontSize: 12 }}>{reclaimNotice}</div>}
      {(pageNeedsReload || (canManage && pluginId)) && (
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          {pageNeedsReload && (
            <button
              type="button"
              className="btn sm"
              data-testid={`plugin-task-reload-${task.id}`}
              onClick={() => (onReloadPage ? onReloadPage() : window.location.reload())}
            >
              <RefreshCw size={12} /> {t('plugin.ops.reloadNow')}
            </button>
          )}
          {canManage && pluginId && (
            <button
              type="button"
              className="btn sm"
              disabled={reclaiming}
              data-testid={`plugin-task-reclaim-${task.id}`}
              onClick={() => void handleReclaimAndRetry()}
            >
              {reclaiming ? t('plugin.ops.reclaiming') : t('plugin.ops.reclaimAndRetry')}
            </button>
          )}
        </div>
      )}
    </div>
  );
}

export function PluginTasksTab({
  tasks,
  profile,
  pendingRestarts,
  canManage,
  canInspect,
  canManageGrants,
  plugins,
  patchRevision,
  pageUpdates,
  onReloadPage,
  onRollback,
  onRetryTask,
  onCancelTask,
  panel,
  writesPaused = false,
}: {
  panel?: ReturnType<PanelIssues['for']>;
  profile?: string;
  canManage?: boolean;
  canInspect?: boolean;
  canManageGrants?: boolean;
  plugins?: readonly InstalledPluginDto[];
  patchRevision?: number;
  pageUpdates?: readonly string[];
  tasks: PluginTaskDto[];
  pendingRestarts: PendingRestartItemDto[];
  writesPaused?: boolean;
  onReloadPage?: () => void;
  onRollback?: RollbackAction;
  onRetryTask?: (task: PluginTaskDto) => Promise<void> | void;
  onCancelTask: (taskId: string) => Promise<void>;
}): React.JSX.Element {
  const { t } = useI18n();
  const records = usePanelRecords(panel);
  const [rollingBackId, setRollingBackId] = useState<string | null>(null);
  const pluginsById = new Map((plugins ?? []).map((item) => [item.id, item]));
  // A restart can outlive its original task in the host's bounded history.
  const extraRestarts = pendingRestarts.filter((item) => item.needs_restart &&
    !tasks.some(task => task.needs_restart && task.plugin_id === item.plugin_id));
  const message = (text: string) => marketIssueText(t, text) || displayText(text) || t('notice.pluginIssue');
  const taskLabel = (value: string): string => {
    const key = `plugin.ops.task.${value}`;
    const label = t(key);
    return label === key ? value : label;
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      {tasks.length === 0 && !extraRestarts.length ? (
        <div className="card" style={{ color: 'var(--text-muted)', fontSize: 13 }}>
          <ListChecks size={14} /> {t('plugin.ops.empty')}
        </div>
      ) : (
        tasks.map((task) => {
          const matchedPlugin = safeTaskPlugin(task.plugin_id) ? pluginsById.get(task.plugin_id) : undefined;
          const canQuickRollback =
            task.kind === 'update'
            && ((task.status === 'done' && !task.spec.startsWith('rollback:'))
              || (task.status === 'failed' && task.spec.startsWith('rollback:')))
            && !!canManage
            && !!canInspect
            && !!onRollback
            && !!matchedPlugin?.release?.previous_artifact;
          return (
          <div key={task.id} className="card" tabIndex={-1} data-plugin-task={task.id}
            role="group" aria-label={`${taskLabel(task.kind)} · ${safeTaskPlugin(task.plugin_id) ?? t('notice.plugin')}`}
            data-testid={`plugin-task-${task.id}`}>
            <div className="card-title" style={{ flexWrap: 'wrap' }}>
              <span className="mono" style={{ overflowWrap: 'anywhere' }}>
                {taskLabel(task.kind)} · {safeTaskPlugin(task.plugin_id) ?? t('notice.plugin')}
              </span>
              <div style={{ display: 'flex', gap: 6, alignItems: 'center', flexWrap: 'wrap' }}>
                <span
                  className={
                    task.status === 'done'
                      ? 'pill ok'
                      : task.status === 'failed'
                        ? 'pill err'
                        : 'pill'
                  }
                >
                  {t('plugin.ops.progress', { status: taskLabel(task.status), progress: task.progress })}
                </span>
                <PluginTaskClusterSyncPill task={task} />
                {!writesPaused && (task.status === 'pending' || (task.status === 'running' && task.stage !== 'publishing')) && (
                  <button
                    type="button"
                    className="btn ghost sm"
                    onClick={() => void onCancelTask(task.id)}
                  >
                    <XCircle size={12} /> {t('common.cancel')}
                  </button>
                )}
              </div>
            </div>
            <div
              style={{
                height: 6,
                background: 'var(--bg-track)',
                borderRadius: 99,
                overflow: 'hidden',
                marginBottom: 8,
              }}
            >
              <div
                style={{
                  width: `${task.progress}%`,
                  height: '100%',
                  background: task.status === 'failed' ? 'var(--danger)' : 'var(--accent)',
                  transition: 'width 150ms ease',
                }}
              />
            </div>
            <div style={{ fontSize: 11, color: 'var(--text-muted)', marginBottom: 6, display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              <span>
                {t('plugin.ops.stage', { stage: taskLabel(task.stage) })}
                {task.needs_restart && <> · {t('plugin.ops.restart')}</>}
                {task.status === 'done' && task.needs_reload && <> · {t('plugin.ops.refreshRequested')}</>}
              </span>
              {task.needs_restart && profile === 'desktop' && typeof window !== 'undefined' && window.agistackDesktop?.restartHost && (
                <button
                  type="button"
                  className="btn sm"
                  data-testid={`desktop-restart-host-task-${task.id}`}
                  onClick={() => void window.agistackDesktop?.restartHost?.()}
                >
                  <RefreshCw size={12} /> {t('plugin.ops.restartHost')}
                </button>
              )}
            </div>
            {canQuickRollback && matchedPlugin?.release && (
              <div className="plugin-summary" style={{ marginBottom: 6 }}>
                <PluginRollback
                  pluginId={matchedPlugin.id}
                  version={matchedPlugin.version}
                  release={matchedPlugin.release}
                  canManageGrants={!!canManageGrants}
                  patchRevision={patchRevision}
                  disabled={rollingBackId === matchedPlugin.id}
                  onRollback={(id, ...args) => {
                    setRollingBackId(id);
                    return onRollback(id, ...args).finally(() => setRollingBackId(null));
                  }}
                />
              </div>
            )}
            {records.has('task:'+task.id) && <button type="button" className="btn sm ghost"
              onClick={()=>panel?.resolve('task:'+task.id)}>{t('notice.checked')}</button>}
            {task.error?.startsWith('plugin_manager/parallel_slots_busy:') ? (
              <ParallelSlotsBusyHelp
                task={task}
                canManage={canManage}
                pageNeedsReload={Boolean(pageUpdates?.includes(task.plugin_id))}
                onReloadPage={onReloadPage}
                onRetryTask={onRetryTask}
              />
            ) : task.error && <details>
                <summary className="host-issue">{t('notice.pluginFailure')}</summary>
                <p>{message(task.error)}</p>
              </details>}
            {task.kind === 'update' && task.error === 'parallel release requires additional permissions' && (
              <div>{t('plugin.ops.updatePermissions')}</div>
            )}
            {task.status === 'failed' && task.error === 'cannot change session binding contract or stream interface during replacement' && (
              <div>{t(profile === 'desktop' ? 'plugin.ops.updateDesktop' : 'plugin.ops.updateHost')}</div>
            )}
            {task.kind === 'update' && task.error?.startsWith('parallel mount failed (rolled back):') && (
              <div>{t('plugin.ops.updateRolledBack')}</div>
            )}
            {task.lines.length > 0 && (
              <pre
                className="mono"
                style={{
                  fontSize: 11,
                  padding: 8,
                  background: 'var(--bg-subcard)',
                  borderRadius: 6,
                  maxHeight: 140,
                  overflow: 'auto',
                  margin: 0,
                }}
              >
                {task.lines.map(message).join('\n')}
              </pre>
            )}
          </div>
          );
        })
      )}
      {extraRestarts.map((item) => (
        <div key={item.plugin_id} className="host-issue" role="status" style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <ShieldAlert size={14} aria-hidden />
          <span>{safeTaskPlugin(item.plugin_id) ?? t('notice.plugin')} · {t('notice.pluginRestart')}</span>
          {profile === 'desktop' && typeof window !== 'undefined' && window.agistackDesktop?.restartHost && (
            <button
              type="button"
              className="btn sm"
              data-testid={`desktop-restart-host-${item.plugin_id}`}
              onClick={() => void window.agistackDesktop?.restartHost?.()}
            >
              <RefreshCw size={12} /> {t('plugin.ops.restartHost')}
            </button>
          )}
        </div>
      ))}
    </div>
  );
}
