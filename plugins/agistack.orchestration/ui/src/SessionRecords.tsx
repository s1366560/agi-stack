import { useEffect, useState } from 'react';
import { Briefcase, RefreshCw, Target } from 'lucide-react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { BackgroundJobInfo } from '@agistack/orchestration-contracts/generated/BackgroundJobInfo';
import type { JobStatus } from '@agistack/orchestration-contracts/generated/JobStatus';
import type { SessionGoal } from '@agistack/orchestration-contracts/generated/SessionGoal';
import type { OrchestrationI18nKey, OrchestrationTranslator } from './locale';

type Tab = 'jobs' | 'goals';
type Records =
  | { kind: 'loading' }
  | { kind: 'error'; message: OrchestrationI18nKey }
  | { kind: 'jobs'; rows: BackgroundJobInfo[] }
  | { kind: 'goal'; goal: SessionGoal | null };

const statusKeys: Record<JobStatus, OrchestrationI18nKey> = {
  running: 'orchestration.job.running',
  failed: 'orchestration.job.failed',
  completed: 'orchestration.job.completed',
  cancelled: 'orchestration.job.cancelled',
};

async function readRecords(routes: PluginUiSdk['routes'], sessionId: string, tab: Tab): Promise<Records> {
  const id = encodeURIComponent(sessionId);
  if (tab === 'jobs') {
    const rows = await routes.fetch<BackgroundJobInfo[]>('/jobs?session_id=' + id);
    if (!Array.isArray(rows) || !rows.every(row =>
      row?.session_id === sessionId && typeof row.job_id === 'string' && row.job_id &&
      typeof row.label === 'string' && typeof row.status === 'string' && Object.hasOwn(statusKeys, row.status)
    )) throw Error('Invalid background job list');
    return {kind: 'jobs', rows};
  }
  const goal = await routes.fetch<SessionGoal | null>('/goals/' + id);
  if (goal !== null && (typeof goal?.title !== 'string' || !Array.isArray(goal.acceptance_criteria) ||
      !goal.acceptance_criteria.every(criterion => typeof criterion === 'string'))) {
    throw Error('Invalid session goal');
  }
  return {kind: 'goal', goal};
}

function content(result: Records, tr: OrchestrationTranslator, locale: string) {
  switch (result.kind) {
    case 'loading':
      return <div role="status">{tr('orchestration.loading')}</div>;
    case 'error':
      return <div role="alert">{tr(result.message)}</div>;
    case 'jobs':
      return result.rows.length === 0
        ? <div className="empty-state">{tr('orchestration.jobsEmpty')}</div>
        : result.rows.map(job => (
          <details key={job.job_id}>
            <summary>
              <span>{job.label.trim() || job.job_id}</span>{' '}
              <span className="pill">{tr(statusKeys[job.status])}</span>
            </summary>
            <code>{job.job_id}</code>
            {job.updated_at_ms > 0 && <time> · {new Date(job.updated_at_ms).toLocaleString(locale)}</time>}
          </details>
        ));
    case 'goal': {
      const {goal} = result;
      if (!goal) return <div className="empty-state">{tr('orchestration.goalsEmpty')}</div>;
      return (
        <div className="session-goal">
          <strong>{goal.title.trim() || tr('orchestration.untitledGoal')}</strong>
          {goal.acceptance_criteria.length > 0 && <>
            <div>{tr('orchestration.criteria')}</div>
            <ul>{goal.acceptance_criteria.map((criterion, index) => <li key={index}>{criterion}</li>)}</ul>
          </>}
        </div>
      );
    }
  }
}

// The parent keys this view by principal, grants, session and tab. Never reuse a previous scope's result.
export function SessionRecords({routes, sessionId, tab, tr, Related, locale}: {
  locale: string;
  Related?: PluginUiSdk['ui']['SessionRecords'];
  routes: PluginUiSdk['routes'];
  sessionId: string | null;
  tab: Tab;
  tr: OrchestrationTranslator;
}) {
  const [result, setResult] = useState<Records>({kind: 'loading'});
  const [refresh, setRefresh] = useState(0);
  useEffect(() => {
    if (!sessionId) return;
    let active = true;
    void readRecords(routes, sessionId, tab).then(
      data => { if (active) setResult(data); },
      error => {
        if (!active) return;
        const status = error?.status;
        const message = status === 401 || status === 403 ? 'orchestration.readDenied'
          : status === 404 ? 'orchestration.sessionUnavailable'
          : tab === 'jobs' ? 'orchestration.loadJobsFailed' : 'orchestration.loadGoalFailed';
        setResult({kind: 'error', message});
      },
    );
    return () => { active = false; };
  }, [routes, sessionId, tab, refresh]);

  const jobs = tab === 'jobs';
  const Icon = jobs ? Briefcase : Target;
  return (
    <section className="card">
      <div className="card-title">
        <span className="card-title-left">
          <Icon size={15} />
          {tr(jobs ? 'orchestration.jobsTitle' : 'orchestration.goalsTitle')}
        </span>
        {sessionId && <button type="button" className="btn sm" disabled={result.kind === 'loading'}
          onClick={() => { setResult({kind: 'loading'}); setRefresh(n => n + 1); }}>
          <RefreshCw size={12} />
          {tr(jobs ? 'orchestration.jobsRefresh' : 'orchestration.goalsRefresh')}
        </button>}
      </div>
      {Related && sessionId && ((result.kind === 'jobs' && result.rows.length > 0) || (result.kind === 'goal' && result.goal)) &&
        <Related sessionId={sessionId} />}
      {sessionId ? content(result, tr, locale) : <div className="empty-state">{tr('orchestration.goalsNoSession')}</div>}
    </section>
  );
}
