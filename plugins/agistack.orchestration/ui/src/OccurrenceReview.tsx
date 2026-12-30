import { useCallback, useEffect, useRef, useState } from 'react';
import { usePluginScope } from '@agistack/plugin-ui-sdk';
import type { OrchestrationTranslator } from './locale';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AgentSupervisionRequest } from '@agistack/plugin-contracts/generated/AgentSupervisionRequest';
import type { ScheduleOccurrence } from '@agistack/orchestration-contracts/generated/ScheduleOccurrence';

type Localization = { locale: string; tr: OrchestrationTranslator };

function Occurrence({ row, busy, submit, locale, tr }: Localization & {
  row: ScheduleOccurrence;
  busy: boolean;
  submit?: (request: AgentSupervisionRequest) => void;
}) {
  const [guidance, setGuidance] = useState('');
  const [confirmed, setConfirmed] = useState(false);
  const reserved = row.reserved_supervision_action;
  const target = !submit || reserved ? undefined : row.supervision_target;
  const restrictions: Record<string, string> = {
    binding: tr('orchestration.restriction.binding'),
    history: tr('orchestration.restriction.history'),
    access: tr('orchestration.restriction.access'),
    approval: tr('orchestration.restriction.approval'),
    effects: tr('orchestration.restriction.effects'),
    budget: tr('orchestration.restriction.budget'),
  };
  const reason = row.supervision_restriction;
  const labels: Record<AgentSupervisionRequest['action'], string> = {
    reassess: tr('orchestration.reassess'),
    skip_once: tr('orchestration.skipOnce'),
    guide: tr('orchestration.sendGuidance'),
    end_task: tr('orchestration.endOccurrence'),
  };
  const actions = (Object.keys(labels) as AgentSupervisionRequest['action'][])
    .filter(action => submit && row.status === 'awaiting_user' && !!row.operation_id && row.revision != null &&
      row.actions?.includes(action) && (!reserved || action===reserved));
  return <article className="sub-card">
    <strong>{row.schedule_id} · {new Date(row.due_ms).toLocaleString(locale)}</strong>
    <p>{row.session_id} · {row.code || row.status || tr('orchestration.missingOperation')}</p>
    {reason && Object.hasOwn(restrictions, reason) && <p role="status">{restrictions[reason]}</p>}
    {!!actions.length && <p>{tr('orchestration.nextUnchanged')}</p>}
    {target && <label><input type="checkbox" disabled={busy} checked={confirmed}
      onChange={e => setConfirmed(e.target.checked)} />
      {tr('orchestration.confirmModel')} {target.provider} / {target.model}
    </label>}
    {!reserved && actions.includes('guide') && <input aria-label={tr('orchestration.occurrenceGuidance')}
      className="text-input" value={guidance} disabled={busy} onChange={e => setGuidance(e.target.value)} />}
    {actions.map(action => <button key={action} type="button" className="btn sm"
      disabled={busy || (!reserved && action === 'guide' && !guidance.trim()) ||
        (action !== 'end_task' && !!target && (!confirmed || !target.binding))}
      onClick={() => submit?.({
        action, session_id:row.session_id, expected_revision:row.revision!, request_id:crypto.randomUUID(),
        ...(!reserved && action === 'guide' ? {guidance:guidance.trim()} : {}),
        ...(action !== 'end_task' && target ? {confirmed_binding:target.binding} : {}),
      })}>{reserved ? tr('orchestration.resumeDecision') : labels[action]}</button>)}
  </article>;
}

export function OccurrenceReview({ sdk, editable, locale, tr }: Localization & { sdk: PluginUiSdk; editable: boolean }) {
  const {sessionId,workspaceRevision,workspaceGeneration} = usePluginScope(sdk);
  const [rows,setRows] = useState<ScheduleOccurrence[]>([]);
  const [error,setError] = useState(false);
  const [busy,setBusy] = useState(false);
  const generation = useRef(0);
  const sending = useRef(false);
  const refresh = useCallback(async () => {
    const ticket = ++generation.current;
    setError(false);
    try {
      const result = await sdk.routes.fetch<ScheduleOccurrence[]>('/schedules?review=1');
      if (ticket === generation.current) setRows(result);
    } catch {
      if (ticket === generation.current) setError(true);
    }
  },[sdk.routes]);
  useEffect(() => {
    setRows([]);
    sending.current=false;
    setBusy(false);
    void refresh();
    return () => { generation.current++; };
  },[refresh,sessionId,workspaceRevision,workspaceGeneration]);
  async function handle(row:ScheduleOccurrence,supervision:AgentSupervisionRequest) {
    if (!editable || sending.current) return;
    const ticket = ++generation.current;
    sending.current=true;
    setBusy(true);
    try {
      const answer = await sdk.routes.fetch<ScheduleOccurrence>('/schedules?action=supervision',{
        method:'POST',body:JSON.stringify({schedule_id:row.schedule_id,due_ms:row.due_ms,
          operation_id:row.operation_id,current_operation_id:row.current_operation_id,supervision}),
      });
      if (answer.operation_id!==row.operation_id || answer.session_id!==row.session_id ||
          answer.schedule_id!==row.schedule_id || answer.due_ms!==row.due_ms) throw new Error();
      if(ticket===generation.current) {
        setRows(current=>current.map(value=>value===row?answer:value));
        sending.current=false;
        setBusy(false);
        void refresh();
      }
    } catch {
      if (ticket===generation.current) {
        setError(true);
        setRows([]);
        sending.current=false;
        setBusy(false);
      }
    }
  }
  if (rows.length === 0 && !error) {
    return (
      <div style={{ display: 'flex', justifyContent: 'flex-end' }} data-testid="occurrence-review-idle">
        <button className="btn ghost sm" type="button" disabled={busy} onClick={() => void refresh()}>
          {tr('orchestration.checkPending')}
        </button>
      </div>
    );
  }
  return <section className="card" data-testid="occurrence-review-card">
    <button className="btn sm" type="button" disabled={busy} onClick={()=>void refresh()}>
      {tr('orchestration.checkPending')}
    </button>
    {error && <p role="alert">{tr('orchestration.checkOriginal')}</p>}
    {sdk.ui.SessionRecords && sessionId && rows.some(row => row.session_id === sessionId) &&
      <sdk.ui.SessionRecords sessionId={sessionId} />}
    {rows.map(row=><Occurrence key={JSON.stringify([row.schedule_id,row.due_ms,row.operation_id,row.current_operation_id,
      row.revision,row.supervision_target,row.reserved_supervision_action])}
      row={row} busy={busy} locale={locale} tr={tr} submit={editable ? request=>void handle(row,request) : undefined}/>)}
  </section>;
}
