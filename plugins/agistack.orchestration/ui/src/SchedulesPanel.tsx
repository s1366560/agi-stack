import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Briefcase, CalendarClock, RefreshCw, Target, Trash2 } from 'lucide-react';
import { SlotHost, useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { ScheduleDto } from '@agistack/orchestration-contracts/generated/ScheduleDto';
import { translateOrchestration } from './locale';
import type { OrchestrationI18nKey } from './locale';
import { OccurrenceReview } from './OccurrenceReview';
import { ScheduleIssues } from './SchedulesProvider';

import { ScheduleEditor } from './ScheduleEditor';
import type { PlanScheduleRequest } from '@agistack/orchestration-contracts/generated/PlanScheduleRequest';
type OrchestrationTab = 'schedules' | 'jobs' | 'goals';

interface BackgroundJobItem {
  id?: string;
  job_id?: string;
  name?: string;
  title?: string;
  status?: string;
  updated_at_ms?: number;
}

interface SessionGoalItem {
  summary?: string;
  goal?: string;
  status?: string;
  updated_at_ms?: number;
}

export function SchedulesPanel({
  sdk,
  children,
}: {
  sdk: PluginUiSdk;
  children?: React.ReactNode;
}) {
  const { routes } = sdk;
  const { t, locale: i18nLocale } = useI18n();
  const { sessionId, locale: scopeLocale, capabilityGeneration } = usePluginScope(sdk);
  const activeLocale = scopeLocale || i18nLocale;
  const zh = activeLocale.startsWith('zh');
  const tr = (key: OrchestrationI18nKey, params?: Record<string, string | number>) =>
    translateOrchestration(key, activeLocale, t, params);
  const principal = sdk.auth.getPrincipal();
  const scope = principal?.tenant_id || 'default';
  const owner = JSON.stringify([scope, principal?.project_id, principal?.user_id]);
  const access = JSON.stringify([owner, principal?.role, principal?.permissions, capabilityGeneration]);

  const [busy, setBusy] = useState(false);
  const [feedback, setFeedback] = useState<
    'load' | 'unknown' | 'created' | 'cancelled' | 'unchanged' | null
  >(null);
  const locked = busy || feedback === 'unknown' || feedback === 'load';
  const generation = useRef(0);

  const [tab, setTab] = useState<OrchestrationTab>('schedules');
  const [schedules, setSchedules] = useState<ScheduleDto[]>([]);
  const [jobs, setJobs] = useState<BackgroundJobItem[]>([]);
  const [goal, setGoal] = useState<SessionGoalItem | null>(null);
  const [loadingAux, setLoadingAux] = useState(false);
  const [auxError, setAuxError] = useState<string | null>(null);
  const load = useCallback(
    async (result: 'created' | 'cancelled' | 'unchanged' | null = null) => {
      const ticket = ++generation.current;
      try {
        // The administrator's tenant list excludes session schedules. A member
        // may already see them there, so merge by the server-assigned ID.
        const list = (id: string) => routes.fetch<ScheduleDto[]>('/schedules?scope=' + encodeURIComponent(id));
        const current = sessionId && sessionId !== scope
          ? list(sessionId).catch(error => {
              if ([403, 404].includes(error?.status)) return [];
              throw error;
            })
          : [];
        const [tenant, session] = await Promise.all([list(scope), current]);
        if (ticket !== generation.current) return;
        setSchedules([...new Map([...tenant, ...session].map(row => [row.id, row])).values()]);
        setFeedback(result);
      } catch (error) {
        if (ticket !== generation.current) return;
        if ([401, 403, 404].includes((error as { status?: number })?.status ?? 0)) {
          setSchedules([]);
        }
        setFeedback('load');
      } finally {
        if (ticket === generation.current) setBusy(false);
      }
    },
    [routes, scope, sessionId],
  );

  const auxRequest = useRef(0);
  const loadJobs = useCallback(async () => {
    const ticket = ++auxRequest.current;
    setLoadingAux(true);
    setAuxError(null);
    try {
      const qs = sessionId ? `?session_id=${encodeURIComponent(sessionId)}` : '';
      const rows = await routes.fetch<BackgroundJobItem[]>(`/jobs${qs}`);
      if (ticket === auxRequest.current) setJobs(Array.isArray(rows) ? rows : []);
    } catch {
      if (ticket !== auxRequest.current) return;
      setJobs([]);
      setAuxError(zh ? '无法读取后台任务列表。' : 'Could not load background jobs.');
    } finally {
      if (ticket === auxRequest.current) setLoadingAux(false);
    }
  }, [routes, sessionId, zh]);

  const loadGoal = useCallback(async () => {
    const ticket = ++auxRequest.current;
    if (!sessionId) {
      setGoal(null);
      return;
    }
    setLoadingAux(true);
    setAuxError(null);
    try {
      const data = await routes.fetch<SessionGoalItem | null>(
        `/goals/${encodeURIComponent(sessionId)}`,
      );
      if (ticket === auxRequest.current) setGoal(data ?? null);
    } catch {
      if (ticket !== auxRequest.current) return;
      setGoal(null);
      setAuxError(zh ? '无法读取当前会话目标。' : 'Could not load the active session goal.');
    } finally {
      if (ticket === auxRequest.current) setLoadingAux(false);
    }
  }, [routes, sessionId, zh]);

  useLayoutEffect(() => {
    setLoadingAux(false);
    setJobs([]);
    setGoal(null);
    setAuxError(null);
    if (tab === 'jobs') void loadJobs();
    if (tab === 'goals') void loadGoal();
    return () => { auxRequest.current++; };
  }, [access, tab, loadJobs, loadGoal]);

  useEffect(() => {
    setSchedules([]);
    setFeedback(null);
    setAuxError(null);
    setBusy(false);
    void load();
    return () => {
      generation.current++;
    };
  }, [load, access]);

  const handleCreate = async (payload: PlanScheduleRequest) => {
    if (locked) return false;
    const ticket = ++generation.current;
    setBusy(true);
    setFeedback(null);
    try {
      const created = await routes.fetch<ScheduleDto>('/schedules?action=create', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      if (ticket !== generation.current) return false;
      if (!created?.id) throw Error('Creation was not confirmed');
      await load('created');
      return true;
    } catch (error) {
      if (ticket !== generation.current) return false;
      setBusy(false);
      if ([400, 403, 404, 409].includes((error as {status?: number})?.status ?? 0)) throw error;
      setFeedback('unknown');
      return false;
    }
  };

  const handleCancel = async (id: string): Promise<void> => {
    if (locked) return;
    const ticket = ++generation.current;
    setBusy(true);
    setFeedback(null);
    try {
      const result = await routes.fetch<{ cancelled: boolean }>(
        `/schedules/${encodeURIComponent(id)}`,
        {
          method: 'DELETE',
        },
      );
      if (ticket !== generation.current) return;
      await load(result.cancelled ? 'cancelled' : 'unchanged');
    } catch {
      if (ticket !== generation.current) return;
      setFeedback('unknown');
      setBusy(false);
    }
  };

  const activeScheduleCount = schedules.filter((s) => s.active).length;

  return (
    <div className="panel-stack">
      <ScheduleIssues zh={zh} />
      {feedback && (
        <div className="card-title">
          <span role="status">
            {
              {
                load: zh ? '无法读取调度列表。' : 'Could not load schedules.',
                unknown: zh
                  ? '操作结果待核实，请先检查调度列表。'
                  : 'The change was not confirmed. Check schedules before trying again.',
                created: zh ? '已创建调度。' : 'Schedule created.',
                cancelled: zh ? '已取消调度。' : 'Schedule cancelled.',
                unchanged: zh ? '该调度已不再生效。' : 'This schedule is no longer active.',
              }[feedback]
            }
          </span>
          {locked && (
            <button
              type="button"
              className="btn sm"
              disabled={busy}
              onClick={() => {
                setBusy(true);
                void load();
              }}
            >
              {zh ? '检查调度列表' : 'Check schedules'}
            </button>
          )}
        </div>
      )}
      {auxError && (
        <div role="alert">
          <span className="pill err">{auxError}</span>
        </div>
      )}

      <div className="segmented-control" role="tablist">
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'schedules'}
          className={tab === 'schedules' ? 'active' : ''}
          onClick={() => setTab('schedules')}
        >
          <CalendarClock size={13} />
          {tr('orchestration.tab.schedules')}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'jobs'}
          className={tab === 'jobs' ? 'active' : ''}
          onClick={() => setTab('jobs')}
        >
          <Briefcase size={13} />
          {tr('orchestration.tab.jobs')}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={tab === 'goals'}
          className={tab === 'goals' ? 'active' : ''}
          onClick={() => setTab('goals')}
        >
          <Target size={13} />
          {tr('orchestration.tab.goals')}
        </button>
      </div>

      <div hidden={tab !== 'schedules'}>
          <section className="card">
            <div className="card-title">
              <span className="card-title-left">
                <CalendarClock size={15} />
                {tr('orchestration.newSchedule')}
              </span>
              <span className="mono" style={{ color: 'var(--text-muted)', fontSize: 11.5 }}>
                {tr('orchestration.summary', {
                  total: schedules.length,
                  active: activeScheduleCount,
                })}
              </span>
            </div>
            <ScheduleEditor key={owner} access={access} sdk={sdk} scope={scope} sessionId={sessionId} zh={zh} tr={tr}
              visible={tab === 'schedules'} locked={locked} onCreate={handleCreate}/>
          </section>
      </div>
      {tab === 'schedules' && (
        <>
          <OccurrenceReview sdk={sdk} />

          {schedules.length === 0 ? (
            <div className="empty-state">{tr('orchestration.emptySchedules')}</div>
          ) : (
            <div className="panel-grid-3">
              {schedules.map((s) => (
                <article key={s.id} className="card">
                  <div className="card-title">
                    <span>{s.title}</span>
                    <span className={s.active ? 'pill ok' : 'pill'}>
                      {s.active ? tr('orchestration.active') : tr('orchestration.paused')}
                    </span>
                  </div>
                  <div className="schedule-kv">
                    <div className="schedule-kv-row">
                      <span style={{ color: 'var(--text-muted)' }}>
                        {tr('orchestration.kindLabel')}
                      </span>
                      <span style={{ color: 'var(--text-primary)' }}>{s.kind}</span>
                    </div>
                    <div className="schedule-kv-row">
                      <span style={{ color: 'var(--text-muted)' }}>
                        {tr('orchestration.nextFireLabel')}
                      </span>
                      <span style={{ color: 'var(--text-primary)' }}>
                        {s.next_fire_at_ms !== null
                          ? new Date(s.next_fire_at_ms).toLocaleString(zh ? 'zh-CN' : 'en', {timeZoneName:'short'})
                          : '-'}
                      </span>
                    </div>
                  </div>
                  <div style={{ display: 'flex', justifyContent: 'flex-end' }}>
                    <button
                      type="button"
                      className="btn sm danger"
                      disabled={locked}
                      onClick={() => void handleCancel(s.id)}
                    >
                      <Trash2 size={12} />
                      {tr('orchestration.cancel')}
                    </button>
                  </div>
                </article>
              ))}
            </div>
          )}
        </>
      )}

      {tab === 'jobs' && (
        <section className="card">
          <div className="card-title">
            <span className="card-title-left">
              <Briefcase size={15} />
              {tr('orchestration.jobsTitle')}
            </span>
            <button
              type="button"
              className="btn sm"
              disabled={loadingAux}
              onClick={() => void loadJobs()}
            >
              <RefreshCw size={12} />
              {loadingAux ? tr('orchestration.loading') : tr('orchestration.jobsRefresh')}
            </button>
          </div>
          {jobs.length === 0 ? (
            <div className="empty-state">{tr('orchestration.jobsEmpty')}</div>
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
              {jobs.map((job, idx) => (
                <div key={job.id ?? job.job_id ?? idx} className="schedule-kv-row">
                  <span className="mono">{job.title ?? job.name ?? job.id ?? job.job_id}</span>
                  <span className="pill">{job.status ?? 'running'}</span>
                </div>
              ))}
            </div>
          )}
        </section>
      )}

      {tab === 'goals' && (
        <section className="card">
          <div className="card-title">
            <span className="card-title-left">
              <Target size={15} />
              {tr('orchestration.goalsTitle')}
            </span>
            {sessionId && (
              <button
                type="button"
                className="btn sm"
                disabled={loadingAux}
                onClick={() => void loadGoal()}
              >
                <RefreshCw size={12} />
                {loadingAux ? tr('orchestration.loading') : tr('orchestration.goalsRefresh')}
              </button>
            )}
          </div>
          {!sessionId ? (
            <div className="empty-state">{tr('orchestration.goalsNoSession')}</div>
          ) : !goal || (!goal.summary && !goal.goal) ? (
            <div className="empty-state">{tr('orchestration.goalsEmpty')}</div>
          ) : (
            <div className="schedule-kv">
              <p style={{ margin: 0, color: 'var(--text-primary)' }}>
                {goal.summary ?? goal.goal}
              </p>
              {goal.status && <span className="pill ok">{goal.status}</span>}
            </div>
          )}
        </section>
      )}

      <SlotHost name="orchestration.workflows" props={{ sessionId }} />
      {children}
    </div>
  );
}
