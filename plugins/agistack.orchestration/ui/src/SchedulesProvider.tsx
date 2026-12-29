import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { createSessionContext, useI18n, usePluginScope, type ClientPluginProviderProps } from '@agistack/plugin-ui-sdk';
import type { JobIssueDto } from '@agistack/orchestration-contracts/generated/JobIssueDto';
import type { ScheduleDeliveryNoticeDto } from '@agistack/orchestration-contracts/generated/ScheduleDeliveryNoticeDto';
import { translateOrchestration, type OrchestrationTranslator } from './locale';

const viewId = 'agistack.orchestration:schedules';
type Source = 'job-failed' | 'schedule-unconfirmed';
type Row = { key: string; time: number; failed?: boolean };
type Snapshot = { path: string; rows: Row[]; unavailable: boolean };
type Report = { rows: Row[]; unavailable: boolean; refresh: () => void; focused: number; clearFocus: () => void };
type Context = { jobs: Report; deliveries: Report };
const Local = createContext<Context | null>(null);
const session = createSessionContext<Context>();

function description(id: Source, count: number, tr: OrchestrationTranslator, failed: number) {
  if (id === 'job-failed') {
    return tr(count === 1 ? 'orchestration.failedJob.one' : 'orchestration.failedJob.many', { count });
  }
  if (failed === count) {
    return tr(count === 1 ? 'orchestration.failedDelivery.one' : 'orchestration.failedDelivery.many', { count });
  }
  if (failed) return tr('orchestration.mixedDeliveries', { failed, unconfirmed: count - failed });
  return tr(count === 1 ? 'orchestration.unconfirmedDelivery.one' : 'orchestration.unconfirmedDelivery.many', { count });
}

function useReport({ sdk, hostRuntime }: ClientPluginProviderProps, id: Source, tr: OrchestrationTranslator, sid?: string | null): Report {
  const jobPage = viewId + '/jobs';
  const destination = id === 'job-failed' && hostRuntime.isViewAvailable?.(jobPage) ? jobPage : viewId;
  const path = id === 'schedule-unconfirmed' ? '/schedules?unconfirmed=1&view=attention' :
    sid ? '/jobs?' + new URLSearchParams({ session_id: sid, view: 'attention' }) : '';
  const [data, setData] = useState<Snapshot>();
  const [focused, focus] = useState(0);
  const onReconnect = hostRuntime.onReconnect;
  const check = useMemo(() => {
    let pending: AbortController | undefined;
    let denied = false;
    async function refresh() {
      if (!path || !sdk.ui.publishNotice) return;
      const principal = sdk.auth.getPrincipal();
      if (principal && !principal.permissions.some(p => p === '*' || p === 'agistack.orchestration:*' || p === 'agistack.orchestration:read')) {
        denied = true;
        pending?.abort();
        setData(undefined);
        return;
      }
      const current = () => !sid || sdk.scope.getSnapshot().sessionId === sid;
      if (!current()) return;
      pending?.abort();
      pending = new AbortController();
      const { signal } = pending;
      try {
        const rows: Row[] = sid
          ? (await sdk.routes.fetch<JobIssueDto[]>(path, { signal }))
            .filter(j => j.session_id === sid && j.status === 'failed')
            .map(j => ({ key: j.job_id, time: j.created_at_ms }))
          : (await sdk.routes.fetch<ScheduleDeliveryNoticeDto[]>(path, { signal }))
            .map(d => ({ key: JSON.stringify([d.schedule_id, d.session_id, d.due_ms]), time: d.due_ms, failed: d.failed }));
        if (!current() || signal.aborted) return;
        denied = false;
        setData({ path, rows, unavailable: false });
        return rows.length;
      } catch (error) {
        if (!current() || signal.aborted) return;
        if ([401, 403, 404, 409].includes((error as { status?: number })?.status ?? 0)) {
          // Legacy schedules are visible to administrators only.
          denied = true;
          setData(undefined);
        } else {
          setData(prev => ({ path, rows: prev?.path === path ? prev.rows : [], unavailable: true }));
        }
      } finally {
        if (!signal.aborted) pending = undefined;
      }
    }
    return { refresh, poll: () => { if (!denied && !pending) void refresh(); }, cancel: () => pending?.abort() };
  }, [sdk, path, sid]);

  useEffect(() => {
    setData(undefined);
    focus(0);
    void check.refresh();
    const off = onReconnect?.(check.refresh);
    const timer = path ? setInterval(check.poll, 30000) : undefined;
    return () => {
      check.cancel();
      clearInterval(timer);
      off?.();
      sdk.ui.withdrawNotice?.(id, 'removed');
    };
  }, [sdk, check, id, path, onReconnect]);

  const snapshot = data?.path === path ? data : undefined;
  const count = snapshot?.rows.length;
  const failed = snapshot?.rows.filter(r => r.failed).length ?? 0;
  const unavailable = !!snapshot?.unavailable;
  useEffect(() => {
    if (!count) {
      sdk.ui.withdrawNotice?.(id, count === 0 && !unavailable ? 'resolved' : 'removed');
      return;
    }
    let active = true;
    const jobs = id === 'job-failed';
    const detail = jobs ? tr('orchestration.checkJobRecord')
      : failed === count ? tr('orchestration.checkDeliveryRecord')
        : tr('orchestration.verifyOutcome');
    sdk.ui.publishNotice?.({
      id, viewId:destination, sessionId: sid ?? undefined, suppressWhenVisible: true,
      title: description(id, count, tr, failed),
      detail,
      action: { id: 'open_record',
        label: jobs ? tr('orchestration.viewJobs') : tr('orchestration.viewSchedules'),
        run: async () => {
          if (!active || !await check.refresh() || !active) return;
          focus(n => n + 1);
          sdk.ui.navigate(destination);
        },
      },
    });
    return () => { active = false; };
  }, [sdk, check, id, sid, count, unavailable, tr, failed, destination]);
  return useMemo(() => ({ rows: snapshot?.rows ?? [], unavailable, focused, refresh: check.refresh, clearFocus: () => focus(0) }), [snapshot, unavailable, focused, check]);
}

export function SchedulesProvider(props: ClientPluginProviderProps) {
  const { locale, sessionId } = usePluginScope(props.sdk);
  const { t } = useI18n();
  const tr = useCallback<OrchestrationTranslator>(
    (key, params) => translateOrchestration(key, locale, t, params),
    [locale, t],
  );
  const jobs = useReport(props, 'job-failed', tr, sessionId);
  const deliveries = useReport(props, 'schedule-unconfirmed', tr);
  const value = useMemo(() => ({ jobs, deliveries }), [jobs, deliveries]);
  return <Local.Provider value={value}><session.Publish value={value} />{props.children}</Local.Provider>;
}

type Localization = { locale: string; tr: OrchestrationTranslator };

function ReportSection({ id, report, locale, tr }: Localization & { id: Source; report: Report }) {
  const ref = useRef<HTMLElement>(null);
  useEffect(() => {
    if (report.focused) {
      ref.current?.focus();
      report.clearFocus();
    }
  }, [report.focused]);
  if (!report.rows.length && !report.unavailable) return null;
  const jobs = id === 'job-failed';
  return <section className="card" tabIndex={-1} ref={ref}>
    <div className="card-title">
      <span role="status">{report.unavailable
        ? jobs ? tr('orchestration.checkJobsFailed')
          : tr('orchestration.checkDeliveriesFailed')
        : description(id, report.rows.length, tr, report.rows.filter(r => r.failed).length)}</span>
      <button type="button" className="btn sm" onClick={report.refresh}>{tr('orchestration.checkAgain')}</button>
    </div>
    {report.rows.length > 0 && <>
      <span className="card-subtitle">{jobs
        ? tr('orchestration.verifyJobs')
        : tr('orchestration.verifyDeliveries')}</span>
      <div className="schedule-kv schedule-issues">
        {report.rows.map(({ key, time, failed }, index) => <div key={key} className="schedule-kv-row">
          <span>{jobs ? tr('orchestration.job') : tr('orchestration.delivery')} {index + 1}</span>
          {!jobs && <span>{failed ? tr('orchestration.failed') : tr('orchestration.unconfirmed')}</span>}
          <span>{new Date(time).toLocaleString(locale)}</span>
        </div>)}
      </div>
    </>}
  </section>;
}

export function ScheduleIssues({ locale, tr, tab }: Localization & {tab?:'schedules'|'jobs'|'goals'}) {
  const local = useContext(Local);
  const published = session.useValue();
  const reports = local ?? published;
  return reports ? <>
    {(!tab || tab === 'jobs') && <ReportSection id="job-failed" report={reports.jobs} locale={locale} tr={tr} />}
    {(!tab || tab === 'schedules') && <ReportSection id="schedule-unconfirmed" report={reports.deliveries} locale={locale} tr={tr} />}
  </> : null;
}
