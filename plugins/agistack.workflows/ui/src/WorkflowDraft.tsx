import { useLocalDraft, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CreateWorkflowRequest } from '@agistack/workflows-contracts/generated/CreateWorkflowRequest';
import type { WorkflowSummaryDto } from '@agistack/workflows-contracts/generated/WorkflowSummaryDto';
import type { WorkflowsTranslator } from './locale';

type Gate = 'none' | 'before' | 'after';
type Form = {id:string; name:string; prompt:string; gate:Gate};
type Draft = Form & { pending?: { editedFrom?: Form; gatePrompt?: string } };
const blank:Form = {id:'',name:'',prompt:'',gate:'none'};

function isForm(value: unknown): value is Form {
  const form = value as Partial<Form> | null;
  return typeof form?.id === 'string' && typeof form.name === 'string' &&
    typeof form.prompt === 'string' && ['none', 'before', 'after'].includes(form.gate ?? '');
}

function readForm(raw:string):Draft {
  if (!raw) return blank;
  try {
    const form: Draft = JSON.parse(raw);
    if (isForm(form)) {
      const {id, name, prompt, gate, pending} = form;
      return {id, name, prompt, gate, pending: pending && {
        editedFrom: isForm(pending.editedFrom) ? pending.editedFrom : undefined,
        gatePrompt: typeof pending.gatePrompt === 'string' ? pending.gatePrompt : undefined,
      }};
    }
  } catch { /* Do not repopulate a malformed draft. */ }
  return blank;
}

function sameForm(a: Form, b: Form) {
  return a.id.trim() === b.id.trim() && a.name.trim() === b.name.trim() &&
    a.prompt.trim() === b.prompt.trim() && a.gate === b.gate;
}

function request(form: Form, gatePrompt?: string): CreateWorkflowRequest {
  const steps: CreateWorkflowRequest['steps'] = [
    { kind: 'agent_prompt', id: 'step-1', prompt: form.prompt.trim() },
  ];
  if (form.gate !== 'none') {
    const gate = { kind: 'approval_gate', id: 'gate-1', prompt: gatePrompt };
    if (form.gate === 'before') steps.unshift(gate);
    else steps.push(gate);
  }
  return {
    ...(form.id.trim() ? { custom_id: form.id.trim() } : {}),
    name: form.name.trim(), description: form.prompt.trim().slice(0, 120), steps,
  };
}

// Identical content is a candidate, not proof that this request created it.
export function registrationStatus(rows: WorkflowSummaryDto[], req: CreateWorkflowRequest, tr: WorkflowsTranslator) {
  const match = rows.find(row => row.id && (!req.custom_id || row.id === req.custom_id) &&
    row.name === req.name && row.description === req.description && row.step_count === req.steps.length &&
    row.steps?.length === req.steps.length && req.steps.every((step, i) => {
      const actual = row.steps[i];
      return actual?.kind === step.kind && actual.id === step.id && actual.prompt === step.prompt &&
        actual.preset_id == null;
    }));
  if (match) return tr('workflows.matchingRegistration', {id:match.id});
  if (req.custom_id && rows.some(row => row.id === req.custom_id)) return tr('workflows.idConflict');
  return tr('workflows.registrationUnconfirmed');
}

export function useWorkflowDraft(sdk:PluginUiSdk|undefined, session:string|null) {
  // Registration fields only. Execution inputs may contain private tool parameters.
  const draft = useLocalDraft(sdk,JSON.stringify(['workflow',session]));
  const {pending, ...form} = readForm(draft.value);
  const unconfirmed = pending && (!pending.editedFrom || sameForm(form, pending.editedFrom))
    ? request(form, pending.gatePrompt) : undefined;
  const change = (patch:Partial<Form>) => draft.setValue(raw => {
    const { pending, ...fields } = readForm(raw);
    // Keep the original only if the user actually edits the submitted form.
    const marker = pending && { ...pending, editedFrom: pending.editedFrom ?? fields };
    return JSON.stringify({ ...fields, ...patch, pending: marker });
  });
  function begin(tr: WorkflowsTranslator) {
    if (!draft.ready || unconfirmed || !draft.isCurrent(draft.revision)) return;
    const gatePrompt = form.gate === 'none' ? undefined : form.gate === 'before'
      ? tr('workflows.approveRunning', { name: form.name.trim() }) : tr('workflows.acceptResult');
    // A remount during POST also loses the receipt. Save the marker first.
    draft.setValue(JSON.stringify({ ...form, pending: { gatePrompt } }));
    return request(form, gatePrompt);
  }
  function settle(accepted: boolean) {
    draft.setValue(raw => {
      const { pending, ...current } = readForm(raw);
      return accepted && pending && !pending.editedFrom ? '' : JSON.stringify(current);
    });
  }
  return {form,change,ready:draft.ready,unconfirmed,begin,settle};
}

export function GateSummary({workflow,tr}:{workflow:WorkflowSummaryDto;tr:WorkflowsTranslator}) {
  const gate = workflow.steps?.findIndex(s=>s.kind==='approval_gate') ?? -1;
  if (gate<0) return null;
  return <small className="card-subtitle">
    {gate === 0 ? tr('workflows.approvalBeforeExecution')
      : tr('workflows.approvalAtStep', { step: gate + 1 })}
  </small>;
}
