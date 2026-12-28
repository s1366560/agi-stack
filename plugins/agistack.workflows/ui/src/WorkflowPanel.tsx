import React, { useCallback, useEffect, useRef, useState } from 'react';
import { History, Play, Plus, Square, Workflow } from 'lucide-react';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { RegisterWorkflowRequest } from '@agistack/workflows-contracts/generated/RegisterWorkflowRequest';
import type { RunWorkflowRequest } from '@agistack/workflows-contracts/generated/RunWorkflowRequest';
import type { WorkflowRunDto } from '@agistack/workflows-contracts/generated/WorkflowRunDto';
import type { WorkflowSummaryDto } from '@agistack/workflows-contracts/generated/WorkflowSummaryDto';
import { GateSummary, useWorkflowDraft } from './WorkflowDraft';
import { AgentStep, boundStep } from './AgentStep';
import { useWorkflowReport, useWorkflowSdk } from './WorkflowProvider';
import { translateWorkflows } from './locale';
import type { WorkflowsI18nKey } from './locale';

import { useWorkflowRuns, withActiveRuns, cancellable as CANCELLABLE_RUN_STATUSES } from './useWorkflowRuns';

export function WorkflowPanel() {
  const sdk = useWorkflowSdk();
  const report = useWorkflowReport();
  if (!sdk) return null;
  if (report?.snapshot?.revoked) {
    const zh = sdk.scope.getSnapshot().locale.startsWith('zh');
    return (
      <div className="card-title">
        <span role="status">
          {zh
            ? '当前会话的工作流记录不可用。'
            : 'Workflow records are unavailable for this session.'}
        </span>
        <button type="button" className="btn sm" onClick={report.refresh}>
          {zh ? '重新检查' : 'Check again'}
        </button>
      </div>
    );
  }
  return <WorkflowEditor sdk={sdk} />;
}

function statusLabel(status: string, zh: boolean) {
  const states: Record<string, string> = {
    completed: '已完成',
    failed: '失败',
    interrupted: '已中断',
    resumable: '可恢复',
    cancelled: '已取消',
    rejected: '已拒绝',
    approved: '已批准',
    awaiting_approval: '等待批准',
    running: '运行中',
  };
  return Object.hasOwn(states, status) ? (zh ? states[status] : status) : zh ? '状态未知' : 'Unknown';
}

function GateOutput({
  step,
  busy,
  decide,
  zh,
  tr,
}: {
  step: WorkflowRunDto['steps'][number];
  busy: boolean;
  decide?: (call: string, approve: boolean) => void;
  zh: boolean;
  tr: (key: WorkflowsI18nKey) => string;
}) {
  if (!['completed', 'approved', 'awaiting_approval', 'rejected'].includes(step.status)) {
    return <>{zh ? '请检查此步骤的执行记录。' : 'Check the execution record for this step.'}</>;
  }
  if (step.kind !== 'approval_gate') return <>{step.output}</>;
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
  const zh = activeLocale.startsWith('zh');
  const tr = useCallback(
    (key: WorkflowsI18nKey, params?: Record<string, string | number>) =>
      translateWorkflows(key, activeLocale, t, params),
    [activeLocale, t],
  );
  const report = useWorkflowReport();
  const target = report?.snapshot?.target;
  const trace = useRef<HTMLDivElement>(null);
  const workflowRoutes = sdk.routes;
  const generation = useRef(0);

  const [registered, setRegistered] = useState(false);
  const [registering, setRegistering] = useState(false);
  const [workflows, setWorkflows] = useState<WorkflowSummaryDto[]>([]);
  const registration = useWorkflowDraft(sdk, activeSessionId);
  const {id:wfId,name:wfName,prompt:wfPrompt,gate:wfGate} = registration.form;
  const [input, setInput] = useState('');
  const [runId, setRunId] = useState('');
  const [restoring, setRestoring] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const runs = useWorkflowRuns(sdk, activeSessionId, generation, zh, setError, tr('workflows.cancelFailed'));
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
      const wfs = await workflowRoutes.fetch<WorkflowSummaryDto[]>('/workflows' + query);
      if (ticket !== generation.current || order !== loadOrder.current) return;
      setWorkflows(wfs);
    } catch {
      if (ticket === generation.current) {
        const chinese = sdk.scope.getSnapshot().locale.startsWith('zh');
        setError(chinese ? '无法读取工作流列表。' : 'Could not load workflows.');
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
    runs.reset();
    void load();
    return () => {
      generation.current++;
    };
  }, [load, revision, workspaceGeneration]);

  const handleRegisterWorkflow = async (e: React.FormEvent): Promise<void> => {
    e.preventDefault();
    const ticket = generation.current;
    if (busy || !registration.ready || !workflowRoutes || !wfId.trim() || !wfName.trim() || !wfPrompt.trim()) return;
    try {
      setError(null);
      setRegistering(true);
      setRegistered(false);
      const steps: Array<Record<string, unknown>> = [
        {
          kind: 'agent_prompt',
          id: 'step-1',
          prompt: wfPrompt.trim(),
        },
      ];
      if (wfGate !== 'none') {
        const before = wfGate === 'before';
        const gate = {
          kind: 'approval_gate',
          id: 'gate-1',
          prompt: before
            ? (zh ? `批准执行“${wfName.trim()}”？` : `Approve running "${wfName.trim()}"?`)
            : (zh ? '验收已执行的结果？拒绝不会撤销之前的操作。' :
              'Accept the result? Rejection cannot undo earlier steps.'),
        };
        if (before) steps.unshift(gate);
        else steps.push(gate);
      }
      const req: RegisterWorkflowRequest = {
        id: wfId.trim(),
        name: wfName.trim(),
        description: wfPrompt.trim().slice(0, 120),
        steps,
      };
      await workflowRoutes.fetch<WorkflowSummaryDto>('/workflows', {
        method: 'POST',
        body: JSON.stringify(req),
      });
      if (ticket !== generation.current) return;
      registration.clear();
      setRegistered(true);
      setRegistering(false);
      await load();
    } catch {
      if (ticket === generation.current) {
        setRegistering(false);
        setError(
          zh
            ? '注册结果待核实，请先检查工作流列表。'
            : 'Registration was not confirmed. Check the workflow list before trying again.',
        );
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
        setError(tr('workflows.loadRunFailed'));
      }
    } finally {
      if (ticket === generation.current) setRestoring(false);
    }
  };

  useEffect(() => {
    if (!target || restoring) return;
    report?.clearTarget();
    void restore(target);
  }, [target, restoring]);

  useEffect(() => {
    if (lastRun) trace.current?.focus();
  }, [lastRun?.run_id]);

  const handleRunWorkflow = async (id: string, request?: RunWorkflowRequest): Promise<void> => {
    if (!workflowRoutes) return;
    const ticket = generation.current;
    const sid = activeSessionId ?? undefined;
    let payload: RunWorkflowRequest;
    try {
      payload = request ?? { session_id: sid, input: readInput(input, tr('workflows.inputInvalid')) };
    } catch {
      setError(tr('workflows.inputInvalid'));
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
              ? tr('workflows.resumeUnconfirmed')
              : tr('workflows.decisionUnconfirmed'),
          );
        } else {
          setError(
            zh
              ? '运行结果待核实，重新执行前请检查运行记录。'
              : 'The run was not confirmed. Check its execution record before starting another run.',
          );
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

  return (
    <section className="card">
      {error ? (
        <div className="card-title">
          <span role="status">{error}</span>
          <button type="button" className="btn sm" disabled={busy} onClick={() => void load()}>
            {zh ? '检查工作流列表' : 'Check workflows'}
          </button>
        </div>
      ) : (
        registered && <span role="status">{zh ? '工作流已注册。' : 'Workflow registered.'}</span>
      )}
      {report?.snapshot && (report.snapshot.unavailable || remaining.length > 0) && (
        <div className="workflow-issues">
          <div className="card-title">
            <span role="status">
              {report.snapshot.unavailable
                ? zh
                  ? '暂时无法检查运行记录。'
                  : 'Could not check workflow runs.'
                : zh
                  ? '近期失败或中断的运行'
                  : 'Recent failed or interrupted runs'}
            </span>
            <button className="btn sm" type="button" disabled={busy} onClick={report.refresh}>
              {zh ? '重新检查' : 'Check again'}
            </button>
          </div>
          {remaining.map((row) => (
            <div className="worktree-row" key={row.run_id}>
              <span className="mono">
                {row.run_id} · {statusLabel(row.status, zh)}
              </span>
              <button
                type="button"
                className="btn sm"
                disabled={busy}
                onClick={() => void restore(row.run_id)}
              >
                {zh ? '查看详情' : 'View details'}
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
          <span className="count-badge">{workflows.length}</span>
        </div>
      </div>

      <form onSubmit={(e) => void handleRegisterWorkflow(e)} className="plugin-form-grid">
        <input
          aria-label={tr('workflows.idLabel')}
          className="text-input mono"
          placeholder={tr('workflows.idPlaceholder')}
          value={wfId}
          onChange={(e) => registration.change({id:e.target.value})}
          required
        />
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
          {zh ? '引用嵌套输入字段，例如' : 'Reference nested input values with'}{' '}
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
          {zh ? '审批顺序' : 'Approval order'}
          <select className="select-input" value={wfGate} onChange={e=>
            registration.change({gate:e.target.value === 'after' ? 'after' : 'before'})}>
            <option value="before">{zh ? '先批准，再执行' : 'Approve before running'}</option>
            <option value="after">{zh ? '先执行，再验收结果' : 'Review results after running'}</option>
          </select>
          {wfGate==='after' && <small>{zh ? '拒绝不会撤销已执行操作' : 'Rejection cannot undo earlier steps.'}</small>}
        </label>}
        <button type="submit" className="btn primary" disabled={busy || !registration.ready}>
          <Plus size={14} />
          {tr('workflows.register')}
        </button>
      </form>

      {activeSessionId && (
        <form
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
        </form>
      )}
      {workflows.length > 0 && (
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
      )}

      {workflows.length === 0 ? (
        <div className="empty-state">{tr('workflows.empty')}</div>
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
              <GateSummary workflow={wf} zh={zh}/>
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
                <button
                  type="button"
                  className="btn sm primary"
                  disabled={runs.pending.has('start:'+wf.id)}
                  onClick={() => void handleRunWorkflow(wf.id)}
                >
                  <Play size={11} />
                  {runs.pending.has('start:'+wf.id) ? tr('workflows.running') : tr('workflows.run')}
                </button>
              </div>
            </article>
          ))}
        </div>
      )}

      {lastRun && (
        <div className="workflow-trace" tabIndex={-1} ref={trace}>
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
              {CANCELLABLE_RUN_STATUSES.has(lastRun.status) && (
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={runs.pending.has('stop:'+lastRun.run_id)}
                  onClick={() => void runs.cancel(lastRun)}
                >
                  <Square size={11} />
                  {runs.pending.has('stop:'+lastRun.run_id)
                    ? tr('workflows.cancelling')
                    : tr('workflows.cancelRun')}
                </button>
              )}
              <span className={lastRun.status === 'completed' ? 'pill ok' : 'pill warn'}>
                {statusLabel(lastRun.status, zh)}
              </span>
            </div>
          </div>
          {lastRun.status === 'cancelled' && <p role="status">
            {zh ? '后续步骤已停止。已发出的操作可能仍在执行，请核对原会话。'
              : 'Further steps stopped. Check the original session for operations already dispatched.'}
          </p>}
          {lastRun.status === 'resumable' && !bound && (
            <p role="status">
              {zh
                ? '旧步骤没有可核对的操作编号，请先检查原会话的执行结果。'
                : 'This step has no verified operation ID. Check the original session before proceeding.'}
            </p>
          )}
          {bound && ['running', 'resumable'].includes(lastRun.status) && (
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
              {retry ? (zh ? '继续' : 'Resume') : zh ? '核对原步骤' : 'Check original step'}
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
                [{statusLabel(st.status, zh)}]
              </span>{' '}
              <span style={{ color: 'var(--text-primary)' }}>{st.step_id}</span>{' '}
              <span style={{ color: 'var(--text-muted)' }}>({st.kind}):</span>{' '}
              <span style={{ color: 'var(--text-secondary)' }}>
                {steps[idx] && ['running', 'resumable'].includes(lastRun.status) ? (
                  <AgentStep
                    key={JSON.stringify([lastRun.run_id, steps[idx]])}
                    data={steps[idx]}
                    session={lastRun.session_id}
                    busy={deciding}
                    submit={(intervention) =>
                      void handleRunWorkflow(lastRun.workflow_id, {
                        session_id: lastRun.session_id,
                        resume_run_id: lastRun.run_id,
                        intervention,
                      })
                    }
                  />
                ) : (
                  <GateOutput
                    step={st}
                    busy={deciding}
                    zh={zh}
                    tr={tr}
                    decide={
                      lastRun.status === 'awaiting_approval'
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

      {history.length > 0 && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="form-label">{tr('workflows.recentRuns', { count: history.length })}</div>
          {withActiveRuns(history,8).map((run) => (
            <div key={run.run_id} className="worktree-row">
              <span className="mono">
                {run.workflow_id} · {run.run_id} · {run.session_id} ·{' '}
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
              {CANCELLABLE_RUN_STATUSES.has(run.status) && (
                <button
                  type="button"
                  className="btn sm danger"
                  disabled={runs.pending.has('stop:'+run.run_id)}
                  onClick={() => void runs.cancel(run)}
                >
                  {runs.pending.has('stop:'+run.run_id)
                    ? tr('workflows.cancelling')
                    : tr('workflows.cancelRun')}
                </button>
              )}
              <span className={run.status === 'completed' ? 'pill ok' : 'pill warn'}>
                {statusLabel(run.status, zh)}
              </span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
