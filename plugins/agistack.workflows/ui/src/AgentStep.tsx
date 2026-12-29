import { useState } from 'react';
import type { WorkflowsTranslator } from './locale';
import type { WorkflowAgentStep } from '@agistack/workflows-contracts/generated/WorkflowAgentStep';
import type { WorkflowIntervention } from '@agistack/workflows-contracts/generated/WorkflowIntervention';
import type { AgentSupervisionRequest } from '@agistack/plugin-contracts/generated/AgentSupervisionRequest';

export function boundStep(output: string): WorkflowAgentStep | undefined {
  try {
    const value: WorkflowAgentStep = JSON.parse(output);
    if (typeof value?.operation_id === 'string' && value.operation_id &&
        typeof value.status === 'string' && Array.isArray(value.actions)) return value;
  } catch { /* Older checkpoints do not carry a verifiable binding. */ }
}

export function AgentStep({data,session,busy,submit,tr}: {
  tr:WorkflowsTranslator;
  data:WorkflowAgentStep;
  session:string;
  busy:boolean;
  submit?:(request:WorkflowIntervention)=>void;
}) {
  const [guide,setGuide] = useState('');
  const [confirmed,setConfirmed] = useState(false);
  const reserved=data.reserved_supervision_action;
  const target=reserved ? undefined : data.supervision_target;
  const restrictions: Record<string, string> = {
    binding: tr('workflows.restriction.binding'),
    history: tr('workflows.restriction.history'),
    access: tr('workflows.restriction.access'),
    approval: tr('workflows.restriction.approval'),
    effects: tr('workflows.restriction.effects'),
    budget: tr('workflows.restriction.budget'),
  };
  const reason = data.supervision_restriction;
  const labels:Record<AgentSupervisionRequest['action'],string>={
    reassess:tr('workflows.reassess'),
    guide:tr('workflows.sendGuidance'),
    skip_once:tr('workflows.skipOnce'),
    end_task:tr('workflows.endRun'),
  };
  const actions=(Object.keys(labels) as AgentSupervisionRequest['action'][]).filter(
    action=>!!submit && data.status==='awaiting_user' && data.revision!=null && data.actions.includes(action) &&
      (!reserved || action===reserved));
  return <>
    <span role="status">{data.code || data.status} · {tr('workflows.laterSteps')}</span>
    {reason && Object.hasOwn(restrictions, reason) && <span role="status">{restrictions[reason]}</span>}
    {submit && target && <label>
      <input type="checkbox" disabled={busy} checked={confirmed} onChange={e=>setConfirmed(e.target.checked)}/>
      {tr('workflows.confirmModel')} {target.provider} / {target.model}
    </label>}
    {!reserved && actions.includes('guide') && <input className="text-input" aria-label={tr('workflows.stepGuidance')}
      disabled={busy} value={guide} onChange={e=>setGuide(e.target.value)}/>}
    {actions.map(action=><button key={action} className="btn sm" type="button"
      disabled={busy || (!reserved && action==='guide' && !guide.trim()) ||
        (action!=='end_task' && !!target && (!confirmed || !target.binding))}
      onClick={()=>submit?.({operation_id:data.current_operation_id ?? data.operation_id,supervision:{
        action,session_id:session,expected_revision:data.revision!,request_id:crypto.randomUUID(),
        ...(!reserved && action==='guide'?{guidance:guide.trim()}:{}),
        ...(action!=='end_task' && target?{confirmed_binding:target.binding}:{}),
      } satisfies AgentSupervisionRequest})}>{reserved ? tr('workflows.resumeDecision') : labels[action]}</button>)}
  </>;
}
