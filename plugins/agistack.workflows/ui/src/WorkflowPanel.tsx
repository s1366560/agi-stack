import React, { useCallback, useEffect, useRef, useState } from 'react';
import { History, Play, Plus, Square, Workflow } from 'lucide-react';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { RunWorkflowRequest } from '@agistack/workflows-contracts/generated/RunWorkflowRequest';
import type { WorkflowRunDto } from '@agistack/workflows-contracts/generated/WorkflowRunDto';
import type { WorkflowSummaryDto } from '@agistack/workflows-contracts/generated/WorkflowSummaryDto';
import { GateSummary, registrationStatus, useWorkflowDraft } from './WorkflowDraft';
import { boundStep } from './boundStep';
import { workflowAccess } from './workflowAccess';
import { useWorkflowReport, useWorkflowSdk } from './WorkflowProvider';
import { translateWorkflows } from './locale';
import type { WorkflowsI18nKey, WorkflowsTranslator } from './locale';

import { useWorkflowRuns, withActiveRuns, cancellable as CANCELLABLE_RUN_STATUSES } from './useWorkflowRuns';
import { extractWorkflowInputFields, WorkflowInputFields } from './WorkflowInputFields';

export function WorkflowPanel() {
  const sdk = useWorkflowSdk();
  const report = useWorkflowReport();
  if (!sdk) return null;
  if (workflowAccess(sdk) === 'none') return <RecordsUnavailable sdk={sdk}/>;
  if (report?.snapshot?.revoked) return <RecordsUnavailable sdk={sdk} refresh={report.refresh} />;
  return <WorkflowEditor sdk={sdk} />;
}

function RecordsUnavailable({ sdk, refresh }: { sdk: PluginUiSdk; refresh?: () => void }) {
  const { t } = useI18n();
  const { locale } = usePluginScope(sdk);
  const tr: WorkflowsTranslator = (key, params) => translateWorkflows(key, locale, t, params);
  return (
    <div className="card-title">
      <span role="status">{tr('workflows.recordsUnavailable')}</span>
      {refresh && <button type="button" className="btn sm" onClick={refresh}>
        {tr('workflows.checkAgain')}
      </button>}
    </div>
  );
}

function statusLabel(status: string, tr: WorkflowsTranslator) {
  const states: Record<string, WorkflowsI18nKey> = {
    completed: 'workflows.status.completed',
    failed: 'workflows.status.failed',
    interrupted: 'workflows.status.interrupted',
    resumable: 'workflows.status.resumable',
    cancelled: 'workflows.status.cancelled',
    rejected: 'workflows.status.rejected',
    approved: 'workflows.status.approved',
    awaiting_approval: 'workflows.status.awaiting_approval',
    running: 'workflows.status.running',
  };
  return tr(Object.hasOwn(states, status) ? states[status] : 'workflows.status.unknown');
}

function GateOutput({
  sdk, session, step,
  busy,
  decide,
  tr,
}: {
  sdk:PluginUiSdk;
  session:string;
  step: WorkflowRunDto['steps'][number];
  busy: boolean;
  decide?: (call: string, approve: boolean) => void;
  tr: WorkflowsTranslator;
}) {
  if (!['completed', 'approved', 'awaiting_approval', 'rejected'].includes(step.status)) {
    return <>{tr('workflows.checkStepRecord')}</>;
  }
  if (step.kind !== 'approval_gate') {
    if (step.status === 'completed' && step.output.trimStart().startsWith('{') &&
        sdk.commands?.available('delivery.preview')) {
      try {
        const item = JSON.parse(step.output);
        if (item?.session_id === session && typeof item.title === 'string' && typeof item.kind === 'string' &&
            typeof item.content === 'string' && typeof item.id === 'string' && /^[\w-]{1,128}$/.test(item.id)) {
          return (
            <button className="btn sm" type="button" onClick={() => void sdk.commands
              .execute('delivery.preview', { session, id: item.id })
              .catch(() => sdk.ui.notify(tr('workflows.resultUnavailable')))}>
              {tr('workflows.viewDetails')} · {item.title}
            </button>
          );
        }
      } catch { /* A step may return ordinary, unstructured output. */ }
    }
    return <>{step.output}</>;
  }
  try {
    const data = JSON.parse(step.output);
    const id = data?.approval_call_id;
    if (typeof id !== 'string' || !id || typeof data.prompt !== 'string') {
      return <>{tr('workflows.invalidGate')}</>;
    }
    return (
      <>
        {data.prompt}
        {decide && step.status === 'awaiting_approval' && (
          <>
            <button
              className="btn sm primary"
              type="button"
              disabled={busy}
              onClick={() => decide(id, true)}
            >
              {tr('workflows.approve')}
            </button>
            <button
              className="btn sm"
              type="button"
              disabled={busy}
              onClick={() => decide(id, false)}
            >
              {tr('workflows.reject')}
            </button>
          </>
        )}
      </>
    );
  } catch {
    return <>{tr('workflows.invalidGate')}</>;
  }
}

function readInput(raw: string, invalidMessage: string): RunWorkflowRequest['input'] {
  if (!raw.trim()) return undefined;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
      return parsed as Record<string, unknown>;
    }
  } catch {
    /* invalid JSON is handled like a non-object input */
  }
  throw new Error(invalidMessage);
}

function WorkflowEditor({ sdk }: { sdk: PluginUiSdk }) {
  const {
    sessionId: activeSessionId,
    workspaceRevision: revision,
    workspaceGeneration,
    locale: scopeLocale,
  } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale;
  const tr = useCallback(
    (key: WorkflowsI18nKey, params?: Record<string, string | number>) =>
      translateWorkflows(key, activeLocale, t, params),
    [activeLocale, t],
  );
  const report = useWorkflowReport();
  const target = report?.snapshot?.target;
  const trace = useRef<HTMLDivElement>(null);
  const workflowRoutes = sdk.routes;
  const access = workflowAccess(sdk);
  const canRegister = access === 'register';
  const canRun = canRegister || access === 'run';
  const generation = useRef(0);

  const [registered, setRegistered] = useState(false);
  const [registering, setRegistering] = useState(false);
  const [workflows, setWorkflows] = useState<WorkflowSummaryDto[]>([]);
  const [listState, setListState] = useState<'loading' | 'ready' | 'failed'>('loading');
  const registration = useWorkflowDraft(canRegister ? sdk : undefined, activeSessionId);
  const {id:wfId,name:wfName,prompt:wfPrompt,gate:wfGate} = registration.form;
  const [input, setInput] = useState('');
  const [runId, setRunId] = useState('');
  const [restoring, setRestoring] = useState(false);
  const [error, setError] = useState<WorkflowsI18nKey | null>(null);
  const [pendingCancelRun, setPendingCancelRun] = useState<WorkflowRunDto | null>(null);

  const runs = useWorkflowRuns(sdk, activeSessionId, generation, setError);
  const {recent:recentRuns,selected:lastRun,setSelected:setLastRun,loading:loadingRuns,load:loadRunsHistory} = runs;
  const busy = registering;
  const deciding = lastRun ? runs.pending.has('run:'+lastRun.run_id) || runs.pending.has('stop:'+lastRun.run_id) : false;
  const loadOrder = useRef(0);

  const load = useCallback(async () => {
    const ticket = generation.current;
    const order = ++loadOrder.current;
    const query = activeSessionId
      ? '?' + new URLSearchParams({ session_id: activeSessionId })
      : '';
    try {
      setError(null);
      setListState('loading');
      const wfs = await workflowRoutes.fetch<WorkflowSummaryDto[]>('/workflows' + query);
      if (ticket !== generation.current || order !== loadOrder.current) return;
      if (!Array.isArray(wfs)) throw Error('Invalid workflow list');
      setWorkflows(wfs);
      setListState('ready');
    } catch {
      if (ticket === generation.current && order === loadOrder.current) {
        setListState('failed');
      }
    }
  }, [workflowRoutes, activeSessionId, sdk]);

  useEffect(() => {
    setWorkflows([]);
    setRegistered(false);
    setRegistering(false);
    setInput('');
    setRunId('');
    setRestoring(false);
    setPendingCancelRun(null);
    runs.reset();
    void load();
    if (sdk.ui.SessionRecords && activeSessionId) void loadRunsHistory(false);
    else void loadRunsHistory(true);
    return () => {
      generation.current++;
    };
  }, [load, revision, workspaceGeneration]);

  const handleRegisterWorkflow = async (e: React.FormEvent): Promise<void> => {
    e.preventDefault();
    const ticket = generation.current;
    if (!canRegister || busy || !workflowRoutes || !wfName.trim() || !wfPrompt.trim()) return;
    const req = registration.begin(tr);
    if (!req) return;
    try {
      setError(null);
      setRegistering(true);
      setRegistered(false);
      const created = await workflowRoutes.fetch<WorkflowSummaryDto>('/workflows', {
        method: 'POST',
        body: JSON.stringify(req),
      });
      if (ticket !== generation.current) return;
      if (!created?.id || (req.custom_id && created.id !== req.custom_id) ||
          created.name !== req.name || created.step_count !== req.steps.length) {
        throw Error('Unconfirmed workflow');
      }
      registration.settle(true);
      setRegistered(true);
      setRegistering(false);
      await load();
    } catch (err) {
      if (ticket === generation.current) {
        setRegistering(false);
        const status = (err as { status?: number })?.status;
        if (status === 400 || status === 403 || status === 409) {
          registration.settle(false);
          setError(req.custom_id && status === 409 ? 'workflows.idConflict' : 'workflows.registrationRejected');
        } else {
          void load();
        }
      }
    }
  };

  const showRun = (result: WorkflowRunDto, order = runs.order.current) => {
    const current = order===runs.order.current;
    if (current) {
      setRegistered(false);
      setRunId(result.run_id);
    }
    runs.observe(result,current);
  };

  // Execution input and approval payloads stay out of drafts. The authorized
  // session and run ID suffice even when the old definition no longer exists.
  const restore = async (id: string) => {
    if (restoring || !activeSessionId || !id.trim()) return;
    const order = ++runs.order.current;
    const ticket = generation.current;
    const expected = id.trim();
    const query = new URLSearchParams({ session_id: activeSessionId, run_id: expected });
    setRestoring(true);
    setLastRun(null);
    setError(null);
    try {
      const result = await workflowRoutes.fetch<WorkflowRunDto>('/workflows?' + query);
      if (ticket !== generation.current) return;
      if (result.session_id !== activeSessionId || result.run_id !== expected) {
        throw new Error(tr('workflows.runUnavailable'));
      }
      showRun(result, order);
    } catch {
      if (ticket === generation.current) {
        void report?.refresh();
        setError('workflows.loadRunFailed');
      }
    } finally {
      if (ticket === generation.current) setRestoring(false);
    }
  };

  // A related-record link can be clicked before the previous read's effects
  // flush. Consume its locator on re-entry, never as that read finishes.
  const firstVisit = useRef(true);
  useEffect(() => {
    if (restoring || (!firstVisit.current && !target)) return;
    firstVisit.current = false;
    const previous = report?.takeReturn();
    const id = target || previous;
    if (target) report?.clearTarget();
    if (id) void restore(id);
  }, [target, restoring]);

  useEffect(() => {
    if (lastRun) trace.current?.focus();
  }, [lastRun?.run_id]);

  const handleRunWorkflow = async (id: string, request?: RunWorkflowRequest): Promise<void> => {
    if (!canRun || !workflowRoutes) return;
    const ticket = generation.current;
    const sid = activeSessionId ?? undefined;
    let payload: RunWorkflowRequest;
    try {
      payload = request ?? { session_id: sid, input: readInput(input, tr('workflows.inputInvalid')) };
    } catch {
      setError('workflows.inputInvalid');
      return;
    }
    const continued = request?.decision?.run_id ?? request?.resume_run_id;
    const key = continued ? 'run:'+continued : 'start:'+id;
    if ((continued && runs.pending.has('stop:'+continued)) || !runs.claim(key)) return;
    const order = ++runs.order.current;
    setRegistered(false);
    try {
      setError(null);
      const res = await workflowRoutes.fetch<WorkflowRunDto>(
        `/workflows/${encodeURIComponent(id)}/run` + (continued ? '' : '?background=1'),
        {
          method: 'POST',
          body: JSON.stringify(payload),
        },
      );
      if (
        (sid && res.session_id !== sid) ||
        res.workflow_id !== id ||
        (request?.resume_run_id && res.run_id !== request.resume_run_id) ||
        (request?.decision && res.run_id !== request.decision.run_id)
      ) {
        throw new Error(tr('workflows.runUnavailable'));
      }
      if (ticket === generation.current) showRun(res,order);
      else report?.observe(res);
    } catch {
      void report?.refresh();
      if (ticket === generation.current) {
        if (request?.decision || request?.resume_run_id) {
          if (order === runs.order.current) setLastRun(prev=>prev?.status==='cancelled' ? prev : null);
          setError(
            request.resume_run_id
              ? 'workflows.resumeUnconfirmed'
              : 'workflows.decisionUnconfirmed',
          );
        } else {
          setError('workflows.runUnconfirmed');
        }
      }
    } finally {
      if (ticket === generation.current) runs.release(key);
    }
  };

  const steps =
    lastRun?.steps.map((s) =>
      s.kind === 'agent_prompt' && s.status === 'resumable' ? boundStep(s.output) : undefined,
    ) ?? [];
  const bound = steps.some(Boolean);
  const retry = steps.some((s) => s?.status === 'failed' && s.actions.includes('resume'));
  const remaining = report?.snapshot?.rows.filter(row => row.run_id !== lastRun?.run_id &&
    !recentRuns.some(run => run.run_id === row.run_id && CANCELLABLE_RUN_STATUSES.has(run.status))) ?? [];
  const history = recentRuns.filter(
    (row) => row.run_id !== lastRun?.run_id && !remaining.some((r) => r.run_id === row.run_id),
  );
  const pending = canRegister && !busy ? registration.unconfirmed : undefined;
  const checkStatus = listState === 'failed' ? tr('workflows.loadFailed')
    : pending && (listState === 'loading'
      ? tr('workflows.checkingRegistration')
      : registrationStatus(workflows, pending, tr));

  return (
    <section className="card">
      {error || checkStatus ? (
        <div className="card-title">
          {error && <span role="status">{tr(error)}</span>}
          {checkStatus && <span role="status">{checkStatus}</span>}
          <button type="button" className="btn sm" disabled={busy || listState === 'loading'} onClick={() => void load()}>
            {tr('workflows.checkWorkflows')}
          </button>
        </div>
      ) : (
        registered && <span role="status">{tr('workflows.registered')}</span>
      )}
      {report?.snapshot && (report.snapshot.unavailable || remaining.length > 0) && (
        <div className="workflow-issues">
          <div className="card-title">
            <span role="status">
              {report.snapshot.unavailable
                ? tr('workflows.checkRunsFailed')
                : tr('workflows.recentFailures')}
            </span>
            <button className="btn sm" type="button" disabled={busy} onClick={report.refresh}>
              {tr('workflows.checkAgain')}
            </button>
          </div>
          {remaining.map((row) => (
            <div className="worktree-row" key={row.run_id}>
              <span className="mono">
                {row.run_id} · {statusLabel(row.status, tr)}
              </span>
              <button
                type="button"
                className="btn sm"
                disabled={busy}
                onClick={() => void restore(row.run_id)}
              >
                {tr('workflows.viewDetails')}
              </button>
            </div>
          ))}
        </div>
      )}
      <div className="card-title">
        <span className="card-title-left">
          <Workflow size={15} />
          {tr('workflows.title')}
        </span>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <button
            type="button"
            className="btn sm"
            disabled={loadingRuns}
            onClick={() => void loadRunsHistory()}
          >
            <History size={12} />
            {loadingRuns ? tr('workflows.loading') : tr('workflows.loadHistory')}
          </button>
          {listState === 'ready' && <span className="count-badge">{workflows.length}</span>}
        </div>
      </div>

      {history.length > 0 && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="form-label">{tr('workflows.recentRuns', { count: history.length })}</div>
          {withActiveRuns(history,8).map((run) => (
            <div key={run.run_id} className="worktree-row">
              <span className="mono">
                {workflows.find(wf => wf.id === run.workflow_id)?.name || run.workflow_id} · {run.run_id} ·{' '}
                {!activeSessionId && run.session_id + ' · '}
                {tr('workflows.stepsCount', { count: run.steps.length })}
              </span>
              {run.run_id !== lastRun?.run_id && (
                  <button
                    type="button"
                    className="btn sm"
                    disabled={restoring}
                    onClick={() => (activeSessionId ? void restore(run.run_id) : showRun(run))}
                  >
                    {tr('workflows.review')}
                  </button>
                )}
              {canRun && CANCELLABLE_RUN_STATUSES.has(run.status) && (
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={runs.pending.has('stop:'+run.run_id)}
                  onClick={() => setPendingCancelRun(run)}
                >
                  {runs.pending.has('stop:'+run.run_id)
                    ? tr('workflows.cancelling')
                    : tr('workflows.cancelRun')}
                </button>
              )}
              <span className={run.status === 'completed' ? 'pill ok' : 'pill warn'}>
                {statusLabel(run.status, tr)}
              </span>
            </div>
          ))}
        </div>
      )}

      {canRegister && <form onSubmit={(e) => void handleRegisterWorkflow(e)} className="plugin-form-grid">
        <small className="card-subtitle">{tr('workflows.globalScope')}</small>
        <input
          aria-label={tr('workflows.nameLabel')}
          className="text-input"
          placeholder={tr('workflows.namePlaceholder')}
          value={wfName}
          onChange={(e) => registration.change({name:e.target.value})}
          required
        />
        <input
          aria-label={tr('workflows.promptLabel')}
          className="text-input"
          placeholder={tr('workflows.promptPlaceholder')}
          value={wfPrompt}
          onChange={(e) => registration.change({prompt:e.target.value})}
          required
        />
        <small className="card-subtitle">
          {tr('workflows.inputReference')}{' '}
          <code>{'{{input.project.name}}'}</code>.
        </small>
        <label
          className="toggle-switch toggle-switch-labeled"
          style={{ height: 32, justifyContent: 'flex-start' }}
        >
          <input
            type="checkbox"
            checked={wfGate !== 'none'}
            onChange={(e) => registration.change({gate:e.target.checked ? 'before':'none'})}
          />
          <span className="toggle-track" aria-hidden="true">
            <span className="toggle-thumb" />
          </span>
          <span>{tr('workflows.addGate')}</span>
        </label>
        {wfGate !== 'none' && <label>
          {tr('workflows.approvalOrder')}
          <select className="select-input" value={wfGate} onChange={e=>
            registration.change({gate:e.target.value === 'after' ? 'after' : 'before'})}>
            <option value="before">{tr('workflows.approveBefore')}</option>
            <option value="after">{tr('workflows.reviewAfter')}</option>
          </select>
          {wfGate==='after' && <small>{tr('workflows.rejectHint')}</small>}
        </label>}
        <details open={wfId ? true : undefined}>
          <summary>{tr('workflows.customId')}</summary>
          <input
            aria-label={tr('workflows.idLabel')}
            className="text-input mono"
            placeholder={tr('workflows.idPlaceholder')}
            value={wfId}
            onChange={(e) => {
              if (error === 'workflows.idConflict') setError(null);
              registration.change({id:e.target.value});
            }}
          />
        </details>
        <button type="submit" className="btn primary"
          disabled={busy || !registration.ready || !!registration.unconfirmed}>
          <Plus size={14} />
          {busy ? tr('workflows.loading') : tr('workflows.register')}
        </button>
      </form>}

      {(activeSessionId || canRegister) && <details>
        <summary>{tr('workflows.advanced')}</summary>
        {canRegister && <p className="card-subtitle">{tr('workflows.yaml')}</p>}
        {activeSessionId && <form
          className="plugin-form-grid"
          onSubmit={(event) => {
            event.preventDefault();
            void restore(runId);
          }}
        >
          <input
            className="text-input mono"
            aria-label={tr('workflows.runIdLabel')}
            placeholder={tr('workflows.runIdPlaceholder')}
            disabled={restoring}
            value={runId}
            onChange={(event) => setRunId(event.target.value)}
          />
          <button type="submit" className="btn sm" disabled={restoring || !runId.trim()}>
            {restoring ? tr('workflows.loading') : tr('workflows.loadRun')}
          </button>
        </form>}
      </details>}
      {canRun && workflows.length > 0 && (
        <>
          <WorkflowInputFields
            fields={extractWorkflowInputFields(workflows)}
            rawJson={input}
            disabled={busy}
            heading={tr('workflows.structuredInputs')}
            onChangeJson={setInput}
          />
          <label className="form-label">
            {tr('workflows.inputLabel')}
            <input
              className="text-input mono"
              aria-label={tr('workflows.inputLabel')}
              placeholder={tr('workflows.inputPlaceholder')}
              value={input}
              disabled={busy}
              onChange={(event) => setInput(event.target.value)}
            />
          </label>
        </>
      )}

      {workflows.length === 0 ? listState === 'ready' && (
        <div className="empty-state">{tr(canRegister ? 'workflows.empty' : 'workflows.noDefinitions')}</div>
      ) : (
        <div className="panel-grid-3">
          {workflows.map((wf) => (
            <article key={wf.id} className="sub-card">
              <div
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                  gap: 8,
                }}
              >
                <strong>{wf.name}</strong>
                <span className="pill">{tr('workflows.stepsCount', { count: wf.step_count })}</span>
              </div>
              <div className="card-subtitle">{wf.description}</div>
              <GateSummary workflow={wf} tr={tr}/>
              <div
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                  gap: 8,
                  marginTop: 'auto',
                  paddingTop: 6,
                  borderTop: '1px solid var(--border-hairline)',
                }}
              >
                <span className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                  {wf.id}
                </span>
                {canRun && <button
                  type="button"
                  className="btn sm primary"
                  disabled={runs.pending.has('start:'+wf.id)}
                  onClick={() => void handleRunWorkflow(wf.id)}
                >
                  <Play size={11} />
                  {runs.pending.has('start:'+wf.id) ? tr('workflows.running') : tr('workflows.run')}
                </button>}
              </div>
            </article>
          ))}
        </div>
      )}

      {lastRun && (
        <div className="workflow-trace" tabIndex={-1} ref={trace}>
          {sdk.ui.SessionRecords && activeSessionId && lastRun.session_id === activeSessionId &&
            <sdk.ui.SessionRecords sessionId={activeSessionId} onOpen={() => report?.remember(lastRun.run_id)} />}
          <div
            style={{
              display: 'flex',
              justifyContent: 'space-between',
              alignItems: 'center',
              gap: 8,
              paddingBottom: 6,
              borderBottom: '1px solid var(--border-hairline)',
            }}
          >
            <span className="mono" style={{ color: 'var(--text-primary)' }}>
              {tr('workflows.lastRun', {
                runId: lastRun.run_id,
                workflowId: lastRun.workflow_id,
              })}
            </span>
            <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
              {canRun && CANCELLABLE_RUN_STATUSES.has(lastRun.status) && (
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={runs.pending.has('stop:'+lastRun.run_id)}
                  onClick={() => setPendingCancelRun(lastRun)}
                >
                  <Square size={11} />
                  {runs.pending.has('stop:'+lastRun.run_id)
                    ? tr('workflows.cancelling')
                    : tr('workflows.cancelRun')}
                </button>
              )}
              <span className={lastRun.status === 'completed' ? 'pill ok' : 'pill warn'}>
                {statusLabel(lastRun.status, tr)}
              </span>
            </div>
          </div>
          {lastRun.status === 'cancelled' && <p role="status">
            {tr('workflows.cancelledHint')}
          </p>}
          {lastRun.status === 'resumable' && !bound && (
            <p role="status">
              {tr('workflows.missingOperation')}
            </p>
          )}
          {canRun && bound && ['running', 'resumable'].includes(lastRun.status) && (
            <button
              type="button"
              className="btn sm"
              disabled={deciding}
              onClick={() =>
                void handleRunWorkflow(lastRun.workflow_id, {
                  session_id: lastRun.session_id,
                  resume_run_id: lastRun.run_id,
                })
              }
            >
              {retry ? tr('workflows.resumeStep') : tr('workflows.checkOriginalStep')}
            </button>
          )}
          {lastRun.status === 'interrupted' && (
            <p role="status">{tr('workflows.interruptedHint')}</p>
          )}
          {lastRun.steps.map((st, idx) => (
            <div key={`${st.step_id}-${idx}`} className="mono" style={{ fontSize: 12 }}>
              <span
                style={{
                  color:
                    st.status === 'completed' || st.status === 'approved'
                      ? 'var(--success-text)'
                      : 'var(--warning-text)',
                }}
              >
                [{statusLabel(st.status, tr)}]
              </span>{' '}
              <span style={{ color: 'var(--text-primary)' }}>{st.step_id}</span>{' '}
              <span style={{ color: 'var(--text-muted)' }}>({st.kind}):</span>{' '}
              <span style={{ color: 'var(--text-secondary)' }}>
                {steps[idx] && ['running', 'resumable'].includes(lastRun.status) ? (
                  <span role="status">
                    {steps[idx].status === 'awaiting_user'
                      ? tr('workflows.checkStepRecord')
                      : steps[idx].code || steps[idx].status} · {tr('workflows.laterSteps')}
                  </span>
                ) : (
                  <GateOutput sdk={sdk} session={lastRun.session_id}
                    step={st}
                    busy={deciding}
                    tr={tr}
                    decide={
                      canRun && lastRun.status === 'awaiting_approval'
                        ? (call, approve) => {
                            void handleRunWorkflow(lastRun.workflow_id, {
                              session_id: lastRun.session_id,
                              decision: {
                                run_id: lastRun.run_id,
                                approval_call_id: call,
                                approve,
                              },
                            });
                          }
                        : undefined
                    }
                  />
                )}
              </span>
            </div>
          ))}
        </div>
      )}

      {pendingCancelRun && (
        <div
          role="alertdialog"
          aria-modal="false"
          className="sub-card"
          style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10, flexWrap: 'wrap' }}
          onKeyDown={(e) => {
            if (e.key === 'Escape') setPendingCancelRun(null);
          }}
        >
          <span>{tr('workflows.confirmCancelRun', { runId: pendingCancelRun.run_id })}</span>
          <div style={{ display: 'inline-flex', gap: 6 }}>
            <button
              type="button"
              className="btn sm"
              onClick={() => setPendingCancelRun(null)}
            >
              {tr('workflows.keepRunning')}
            </button>
            <button
              type="button"
              className="btn sm danger"
              onClick={() => {
                const target = pendingCancelRun;
                setPendingCancelRun(null);
                void runs.cancel(target);
              }}
            >
              {tr('workflows.confirmCancelBtn')}
            </button>
          </div>
        </div>
      )}

    </section>
  );
}
