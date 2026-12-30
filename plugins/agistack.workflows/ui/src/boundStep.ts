import type { WorkflowAgentStep } from '@agistack/workflows-contracts/generated/WorkflowAgentStep';

export function boundStep(output: string): WorkflowAgentStep | undefined {
  try {
    const value: WorkflowAgentStep = JSON.parse(output);
    if (typeof value?.operation_id === 'string' && value.operation_id &&
        typeof value.status === 'string' && Array.isArray(value.actions)) return value;
  } catch { /* Older checkpoints do not carry a verifiable binding. */ }
}
