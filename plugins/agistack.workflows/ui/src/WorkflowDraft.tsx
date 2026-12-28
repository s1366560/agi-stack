import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { WorkflowSummaryDto } from '@agistack/workflows-contracts/generated/WorkflowSummaryDto';

type Gate = 'none' | 'before' | 'after';
type Form = {id:string; name:string; prompt:string; gate:Gate};
const blank:Form = {id:'',name:'',prompt:'',gate:'none'};

function readForm(raw:string):Form {
  if (!raw) return blank;
  try {
    const form = JSON.parse(raw);
    if (typeof form?.id === 'string' && typeof form.name === 'string' && typeof form.prompt === 'string'
        && ['none','before','after'].includes(form.gate)) return form;
  } catch { /* Do not repopulate a malformed draft. */ }
  return blank;
}

export function useWorkflowDraft(sdk:PluginUiSdk, session:string|null) {
  // Registration fields only. Execution inputs may contain private tool parameters.
  const draft = useLocalDraft(sdk,JSON.stringify(['workflow',session]));
  const form = readForm(draft.value);
  const change = (patch:Partial<Form>) => draft.setValue(raw=>JSON.stringify({...readForm(raw),...patch}));
  return {form,change,ready:draft.ready,clear:()=>draft.clear(draft.revision)};
}

export function GateSummary({workflow,zh}:{workflow:WorkflowSummaryDto;zh:boolean}) {
  const gate = workflow.steps?.findIndex(s=>s.kind==='approval_gate') ?? -1;
  if (gate<0) return null;
  return <small className="card-subtitle">
    {gate===0 ? (zh ? '批准后才执行' : 'Approval before execution')
      : (zh ? `第 ${gate + 1} 步审批，拒绝不会撤销之前的操作` :
        `Approval at step ${gate + 1}. Rejection cannot undo earlier steps.`)}
  </small>;
}
