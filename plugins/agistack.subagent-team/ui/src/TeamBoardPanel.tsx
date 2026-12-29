import React, { useEffect, useMemo, useRef, useState } from 'react';
import { CheckCircle2, Eye, GitBranch, ShieldCheck, X } from 'lucide-react';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';
import { translateTeam } from './locale';
import type { TeamI18nKey } from './locale';
import { AssignmentDraft } from './AssignmentDraft';
import { teamAccess } from './access';
import { TeamControls } from './TeamControls';
import { boardTasks } from './taskState';
import { failureMessage, useTeamStatus } from './TeamProvider';

export interface TeamBoardPanelProps {
  tasks: TeamTaskDto[];
  zh?: boolean;
  blocked?: boolean;
  controls?: { sdk: PluginUiSdk; sid: string };
}

type DagFilter = 'all' | 'scoped' | 'blocked';

const COLUMNS: { key: string; labelKey: TeamI18nKey; dot: string }[] = [
  { key: 'pending', labelKey: 'team.col.pending', dot: '' },
  { key: 'in_progress', labelKey: 'team.col.in_progress', dot: 'warn' },
  { key: 'blocked', labelKey: 'team.col.blocked', dot: 'err' },
  { key: 'completed', labelKey: 'team.col.completed', dot: 'ok' },
];

export function TeamBoardPanel({
  tasks: rawTasks,
  zh,
  blocked = false,
  controls,
}: TeamBoardPanelProps): React.JSX.Element {
  const { t, locale: i18nLocale } = useI18n();
  const isZh = zh ?? i18nLocale.startsWith('zh');
  const activeLocale = isZh ? 'zh-CN' : i18nLocale;
  const tr = (key: TeamI18nKey, params?: Record<string, string | number>) =>
    translateTeam(key, activeLocale, t, params);

  const [filter, setFilter] = useState<DagFilter>(blocked ? 'blocked' : 'all');
  const prevBlockedRef = useRef(blocked);
  useEffect(() => {
    if (!prevBlockedRef.current && blocked) {
      setFilter('blocked');
    }
    prevBlockedRef.current = blocked;
  }, [blocked]);
  const [selectedTaskId, setSelectedTaskId] = useState<string | null>(null);
  const tasks = useMemo(() => boardTasks(rawTasks), [rawTasks]);

  const byId = useMemo(() => new Map(tasks.map(task => [task.id, task])), [tasks]);
  function dependency(id: string) {
    const task = byId.get(id);
    if (!task) return '#' + id;
    const owner = task.owner_name || task.owner_id || tr('team.unassigned');
    return task.subject + ' (' + owner + ')';
  }
  function related(id: string, label: string) {
    return byId.has(id)
      ? <button type="button" className="btn sm ghost" key={id} onClick={() => setSelectedTaskId(id)}>{label}</button>
      : <span key={id}>{label}</span>;
  }
  const selectedTask = useMemo(
    () => (selectedTaskId ? (tasks.find((item) => item.id === selectedTaskId) ?? null) : null),
    [selectedTaskId, tasks],
  );

  const downstreamDependents = useMemo(
    () => (selectedTask ? tasks.filter((item) => item.blocked_by.includes(selectedTask.id)) : []),
    [selectedTask, tasks],
  );

  if (tasks.length === 0) {
    return (
      <div className="panel-stack">
        <div className="empty-state">{tr('team.empty')}</div>
      </div>
    );
  }

  const visibleTasks = tasks.filter((item) => {
    if (filter === 'blocked') return item.status === 'blocked';
    if (filter === 'scoped') return item.write_scopes.length > 0;
    return true;
  });

  const activeCount = tasks.filter((item) => item.status === 'in_progress').length;
  const blockedCount = tasks.filter((item) => item.status === 'blocked').length;
  const completed = new Set(tasks.filter((item) => item.status === 'completed').map((item) => item.id));
  const readyCount = tasks.filter(
    (item) => item.status === 'pending' && item.blocked_by.every((id) => completed.has(id)),
  ).length;

  return (
    <div className="panel-stack">
      <div className="dag-toolbar">
        <div className="dag-summary">
          <span>{tr('team.tasksCount', { count: tasks.length })}</span>
          <span>·</span>
          <span>
            {readyCount} {isZh ? '项就绪' : 'ready'}
          </span>
          <span>·</span>
          <span style={{ color: 'var(--warning-text)' }}>
            {tr('team.activeCount', { count: activeCount })}
          </span>
          <span>·</span>
          <span style={{ color: 'var(--danger-text)' }}>
            {tr('team.blockedCount', { count: blockedCount })}
          </span>
          <span>·</span>
          <span style={{ color: 'var(--success-text)' }}>
            {tr('team.completedCount', { count: completed.size })}
          </span>
        </div>
        <div className="dag-filters" role="group" aria-label={tr('team.filterAria')}>
          <button
            type="button"
            className={`mode-switch-btn ${filter === 'all' ? 'execute-active' : ''}`}
            aria-pressed={filter === 'all'}
            onClick={() => setFilter('all')}
          >
            {tr('team.filter.all')}
          </button>
          <button
            type="button"
            className={`mode-switch-btn ${filter === 'scoped' ? 'execute-active' : ''}`}
            aria-pressed={filter === 'scoped'}
            onClick={() => setFilter('scoped')}
          >
            {tr('team.filter.scoped')}
          </button>
          <button
            type="button"
            className={`mode-switch-btn ${filter === 'blocked' ? 'plan-active' : ''}`}
            aria-pressed={filter === 'blocked'}
            onClick={() => setFilter('blocked')}
          >
            {isZh ? '受阻' : tr('team.filter.blocked')}
          </button>
        </div>
      </div>

      {selectedTask && (
        <section className="card" data-testid={`team-task-detail-${selectedTask.id}`}>
          <div className="card-title">
            <span className="card-title-left">
              <Eye size={14} />
              {tr('team.detailTitle')} · #{selectedTask.id}
            </span>
            <button
              type="button"
              className="btn sm ghost"
              onClick={() => setSelectedTaskId(null)}
            >
              <X size={12} />
              {tr('team.closeDetail')}
            </button>
          </div>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <strong>{selectedTask.subject}</strong>
            {selectedTask.description && (
              <p style={{ margin: 0, color: 'var(--text-secondary)', fontSize: 12.5 }}>
                {selectedTask.description}
              </p>
            )}
            <div
              className="mono"
              style={{ display: 'flex', flexWrap: 'wrap', gap: 12, fontSize: 12 }}
            >
              <span>
                {tr('team.status')}: {tr(COLUMNS.find(col => col.key === selectedTask.status)?.labelKey ?? 'team.none')}
              </span>
              <span>
                {tr('team.owner')}:{' '}
                {selectedTask.owner_name ?? selectedTask.owner_id ?? tr('team.unassigned')}
              </span>
            </div>
            <div style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}>
              <strong>{tr('team.lineage')}</strong>
              <span style={{ color: 'var(--text-secondary)' }}>
                {tr('team.upstream')}:{' '}
                {selectedTask.blocked_by.length > 0
                  ? selectedTask.blocked_by.map(id => related(id, dependency(id)))
                  : tr('team.noDependencies')}
              </span>
              <span style={{ color: 'var(--text-secondary)' }}>
                {tr('team.downstream')}:{' '}
                {downstreamDependents.length > 0
                  ? downstreamDependents.map(d => related(d.id, '#' + d.id + ' ' + d.subject))
                  : tr('team.noDependencies')}
              </span>
            </div>
            {controls?.sdk.ui?.SessionRecords && <controls.sdk.ui.SessionRecords sessionId={controls.sid} />}
            {controls && selectedTask.status !== 'in_progress' && <TeamControls
              key={JSON.stringify([selectedTask.id, selectedTask.revision, selectedTask.owner_id])}
              sdk={controls.sdk} sid={controls.sid} task={selectedTask} zh={isZh} />}
          </div>
        </section>
      )}

      <div className="dag-board">
        {COLUMNS.map((col) => {
          const items = visibleTasks.filter((item) => item.status === col.key);
          return (
            <section key={col.key} className="dag-column">
              <div className="dag-column-header">
                <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
                  <span className={`status-dot ${col.dot}`} />
                  <span>{tr(col.labelKey)}</span>
                </span>
                <span className="count-badge">{items.length}</span>
              </div>

              {items.length === 0 ? (
                <div style={{ color: 'var(--text-muted)', fontSize: 12, padding: '4px 2px' }}>
                  {tr('team.none')}
                </div>
              ) : (
                items.map((task) => (
                  <article
                    key={task.id}
                    className={`dag-task-card ${col.key === 'blocked' ? 'blocked' : ''}`}
                  >
                    <div
                      style={{
                        display: 'flex',
                        justifyContent: 'space-between',
                        alignItems: 'flex-start',
                        gap: 8,
                      }}
                    >
                      <strong style={{ fontSize: 13.5, lineHeight: 1.35 }}>{task.subject}</strong>
                      {col.key === 'completed' && (
                        <span className="pill ok">
                          <CheckCircle2 size={10} />
                          {tr('team.done')}
                        </span>
                      )}
                      {col.key === 'in_progress' && <span className="status-dot warn" />}
                    </div>

                    <span style={{ color:'var(--text-secondary)',fontSize:12 }}>
                      {task.owner_name || task.owner_id
                        ? tr('team.assigned', {name:task.owner_name || task.owner_id!})
                        : tr('team.unassigned')}
                    </span>
                    {task.description && (
                      <div style={{ color: 'var(--text-secondary)', fontSize: 12 }}>
                        {task.description}
                      </div>
                    )}

                    {task.status === 'blocked' && task.blocked_by.length > 0 && (
                      <div className="dag-blocked-callout">
                        <GitBranch size={12} style={{ flexShrink: 0 }} />
                        <span>{tr('team.blockedBy', { deps: task.blocked_by.map(dependency).join(isZh ? '、' : ', ') })}</span>
                      </div>
                    )}

                    {task.write_scopes.length > 0 && (
                      <div className="dag-scope-callout">
                        <ShieldCheck size={12} style={{ flexShrink: 0 }} />
                        <span>{tr('team.scopes', { scopes: task.write_scopes.join(', ') })}</span>
                      </div>
                    )}

                    <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                      <button type="button" className="btn sm ghost"
                        aria-expanded={selectedTaskId === task.id}
                        onClick={() => setSelectedTaskId(prev => prev === task.id ? null : task.id)}>
                        {tr(selectedTaskId === task.id ? 'team.closeDetail' : 'team.inspect')}
                      </button>
                      {controls && task.status === 'in_progress' && (
                        <TeamControls
                          key={JSON.stringify(['card', task.id, task.revision, task.owner_id])}
                          sdk={controls.sdk}
                          sid={controls.sid}
                          task={task}
                          zh={isZh}
                        />
                      )}
                    </div>
                  </article>
                ))
              )}
            </section>
          );
        })}
      </div>
    </div>
  );
}

export function TeamBoardView({ sdk }: { sdk: PluginUiSdk }) {
  const { projections, sessionId, locale } = usePluginScope(sdk);
  const tasks = sessionId ? projections.team_tasks : undefined;
  const state = useTeamStatus(sessionId);
  const blocked = !!state?.blocked;
  const zh = locale.startsWith('zh');
  const tr = (key: TeamI18nKey) => translateTeam(key, locale);
  if (!teamAccess(sdk,'read')) return <p role="status">{tr('team.denied')}</p>;
  return (
    <div className="panel-stack">
      {!sessionId && <p role="status">{tr('team.noSession')}</p>}
      {sessionId && teamAccess(sdk,'write') &&
        <AssignmentDraft key={sessionId} sdk={sdk} sid={sessionId} locale={locale} />}
      {state && (state.failures > 0 || state.unavailable) && (
        <div className="dag-toolbar">
          <span role="status">
            {state.unavailable
              ? tr('team.statusUnavailable')
              : failureMessage(state.failures, locale)}
          </span>
          <button className="btn sm" type="button" onClick={state.refresh}>
            {tr('team.checkAgain')}
          </button>
        </div>
      )}
      <TeamBoardPanel
        key={`board:${sessionId ?? 'none'}`}
        blocked={blocked}
        controls={sessionId ? { sdk, sid:sessionId } : undefined}
        zh={zh}
        tasks={Array.isArray(tasks) ? tasks : []}
      />
    </div>
  );
}
