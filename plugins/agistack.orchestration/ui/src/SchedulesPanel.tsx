import React, { useCallback, useLayoutEffect, useRef, useState } from 'react';
import { Briefcase, CalendarClock, Target } from 'lucide-react';
import { SlotHost, useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { ScheduleDto } from '@agistack/orchestration-contracts/generated/ScheduleDto';
import { translateOrchestration } from './locale';
import type { OrchestrationI18nKey } from './locale';
import { OccurrenceReview } from './OccurrenceReview';
import { ScheduleIssues } from './SchedulesProvider';

import { SessionRecords } from './SessionRecords';
import { kinds } from './schedulePlan';
import { ScheduleEditor } from './ScheduleEditor';
import type { PlanScheduleRequest } from '@agistack/orchestration-contracts/generated/PlanScheduleRequest';
type OrchestrationTab = 'schedules' | 'jobs' | 'goals';

function canEditSchedules(sdk: PluginUiSdk) {
  const user = sdk.auth.getPrincipal();
  if (!user) return false;
  if (user.role === 'superadmin' || ['local_ipc','system'].includes(user.auth_method)) return true;
  const required = 'agistack.orchestration:write';
  return user.permissions.some(p => p === required || (p.endsWith('*') && required.startsWith(p.slice(0,-1))));
}

export function SchedulesPanel({
  sdk,
  children,
  params,
}: {
  sdk: PluginUiSdk;
  children?: React.ReactNode;
  params?: { scheduleTab?: OrchestrationTab; combinedTabs?: boolean };
}) {
  const { routes } = sdk;
  const { t, locale: i18nLocale } = useI18n();
  const { sessionId, locale: scopeLocale, capabilityGeneration } = usePluginScope(sdk);
  const activeLocale = scopeLocale || i18nLocale;
  const tr = (key: OrchestrationI18nKey, params?: Record<string, string | number>) =>
    translateOrchestration(key, activeLocale, t, params);
  const principal = sdk.auth.getPrincipal();
  const editable = canEditSchedules(sdk);
  const scope = principal?.tenant_id || 'default';
  const owner = JSON.stringify([scope, principal?.project_id, principal?.user_id]);
  const access = JSON.stringify([owner, principal?.role, principal?.permissions, capabilityGeneration]);

  const [busy, setBusy] = useState(false);
  const [feedback, setFeedback] = useState<
    'load' | 'unknown' | 'created' | 'cancelled' | 'unchanged' | null
  >(null);
  const locked = busy || feedback === 'unknown' || feedback === 'load';
  const generation = useRef(0);

  const [localTab, setLocalTab] = useState<OrchestrationTab>('schedules');
  const tab = params?.scheduleTab ?? localTab;
  function setTab(next:OrchestrationTab) {
    if (!params?.scheduleTab) return setLocalTab(next);
    if (next !== tab) sdk.ui.navigate('agistack.orchestration:schedules' + (next === 'schedules' ? '' : '/' + next));
  }
  const listRequested = useRef(false);
  const [schedules, setSchedules] = useState<ScheduleDto[]>([]);
  const [hasList, setHasList] = useState(false);
  const [confirming, setConfirming] = useState<ScheduleDto | null>(null);
  const keepButton = useRef<HTMLButtonElement>(null);
  const returnFocus = useRef<ScheduleDto | null>(null);
  function keepSchedule() {
    returnFocus.current = confirming;
    setConfirming(null);
  }
  useLayoutEffect(() => {
    if (confirming) keepButton.current?.focus();
  }, [confirming]);
  useLayoutEffect(() => { setConfirming(null); }, [tab, access, sessionId, schedules]);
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
        setHasList(true);
        setFeedback(result);
      } catch (error) {
        if (ticket !== generation.current) return;
        if ([401, 403, 404].includes((error as { status?: number })?.status ?? 0)) {
          setSchedules([]);
        }
        setHasList(false);
        setFeedback('load');
      } finally {
        if (ticket === generation.current) setBusy(false);
      }
    },
    [routes, scope, sessionId],
  );

  useLayoutEffect(() => {
    setSchedules([]);
    setHasList(false);
    setFeedback(null);
    setBusy(false);
    listRequested.current = false;
    return () => {
      generation.current++;
    };
  }, [load, access]);

  useLayoutEffect(() => {
    if (tab !== 'schedules' || listRequested.current) return;
    listRequested.current = true;
    void load();
  }, [load, access, tab]);

  const handleCreate = async (payload: PlanScheduleRequest) => {
    if (locked || !canEditSchedules(sdk)) return false;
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
    if (locked || !canEditSchedules(sdk) || !confirming?.active || confirming.id !== id || !schedules.includes(confirming)) return;
    setConfirming(null);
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
      if (typeof result?.cancelled !== 'boolean') throw Error('Stop was not confirmed');
      await load(result.cancelled ? 'cancelled' : 'unchanged');
    } catch {
      if (ticket !== generation.current) return;
      setFeedback('unknown');
      setBusy(false);
    }
  };

  const kindLabel = (value: string) => {
    const kind = kinds.find(option => option === value);
    return kind ? tr(`orchestration.kind.${kind}`) : value;
  };
  const activeScheduleCount = schedules.filter((s) => s.active).length;

  return (
    <div className="panel-stack">
      <ScheduleIssues locale={activeLocale} tr={tr} tab={params?.scheduleTab} />
      {tab === 'schedules' && feedback && (
        <div className="card-title">
          <span role="status">
            {
              {
                load: tr('orchestration.loadSchedulesFailed'),
                unknown: tr('orchestration.changeUnconfirmed'),
                created: tr('orchestration.created'),
                cancelled: tr('orchestration.cancelled'),
                unchanged: tr('orchestration.inactive'),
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
              {tr('orchestration.checkSchedules')}
            </button>
          )}
        </div>
      )}
      {!params?.combinedTabs && <div className="segmented-control" role="tablist">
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
      </div>}

      {editable && <div className={tab === 'schedules' ? 'card' : undefined} hidden={tab !== 'schedules'}>
            {tab === 'schedules' && <div className="card-title">
              <span className="card-title-left">
                <CalendarClock size={15} />
                {tr('orchestration.newSchedule')}
              </span>
              {hasList && <span className="mono" style={{ color: 'var(--text-muted)', fontSize: 11.5 }}>
                {tr('orchestration.summary', {
                  total: schedules.length,
                  active: activeScheduleCount,
                })}
              </span>}
            </div>}
            <ScheduleEditor key={owner} access={access} sdk={sdk} scope={scope} sessionId={sessionId} locale={activeLocale} tr={tr}
              visible={tab === 'schedules'} locked={locked} onCreate={handleCreate}/>
      </div>}
      {tab === 'schedules' && (
        <>
          {!editable && <span className="pill">{tr('orchestration.readOnly')}</span>}
          <OccurrenceReview key={access} sdk={sdk} editable={editable} locale={activeLocale} tr={tr} />

          {!hasList && feedback !== 'load' && <div role="status">{tr('orchestration.loading')}</div>}
          {hasList && (schedules.length === 0 ? (
            <div className="empty-state">{tr('orchestration.emptySchedules')}</div>
          ) : (
            <div className="panel-grid-3">
              {schedules.map((s) => (
                <article key={s.id} className="card">
                  <div className="card-title">
                    <span>{s.title}</span>
                    <span className={s.active ? 'pill ok' : 'pill'}>
                      {s.active ? tr('orchestration.active') : tr('orchestration.inactiveLabel')}
                    </span>
                  </div>
                  <div className="schedule-kv">
                    <div className="schedule-kv-row">
                      <span style={{ color: 'var(--text-muted)' }}>
                        {tr('orchestration.kindLabel')}
                      </span>
                      <span style={{ color: 'var(--text-primary)' }}>
                        {kindLabel(s.kind)}
                      </span>
                    </div>
                    <div className="schedule-kv-row">
                      <span style={{ color: 'var(--text-muted)' }}>
                        {tr('orchestration.nextFireLabel')}
                      </span>
                      <span style={{ color: 'var(--text-primary)' }}>
                        {s.next_fire_at_ms !== null
                          ? new Date(s.next_fire_at_ms).toLocaleString(activeLocale, {timeZoneName:'short'})
                          : '-'}
                      </span>
                    </div>
                  </div>
                  {editable && s.active && (confirming === s ? (
                    <div className="schedule-stop" role="group" aria-label={s.title}
                      onKeyDown={event => {
                        if (event.key === 'Escape') {
                          event.stopPropagation();
                          keepSchedule();
                        }
                      }}>
                      <p>{tr('orchestration.stopEffect', {title:s.title})}</p>
                      <button type="button" className="btn sm" ref={keepButton}
                        onClick={keepSchedule}>{tr('orchestration.keep')}</button>
                      <button type="button" className="btn sm danger" disabled={locked}
                        onClick={() => void handleCancel(s.id)}>{tr('orchestration.confirmStop')}</button>
                    </div>
                  ) : (
                    <button type="button" className="btn sm" disabled={locked}
                      ref={node => {
                        if (node && returnFocus.current === s) {
                          returnFocus.current = null;
                          node.focus();
                        }
                      }}
                      onClick={() => setConfirming(s)}>{tr('orchestration.stop')}</button>
                  ))}
                </article>
              ))}
            </div>
          ))}
        </>
      )}

      {tab !== 'schedules' && (
        <SessionRecords key={JSON.stringify([access, sessionId, tab])} routes={routes}
          sessionId={sessionId} tab={tab} tr={tr} locale={activeLocale} Related={sdk.ui.SessionRecords} />
      )}

      {tab === 'schedules' && !params?.scheduleTab && <>
        <SlotHost name="orchestration.workflows" props={{ sessionId }} />
        {children}
      </>}
    </div>
  );
}
