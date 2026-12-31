import type { ComponentProps } from 'react';
import { useAgentRuntime } from '../AgentRuntimeContext';
import { useAgentPorts } from '../ports';
import { ContextMeter } from './ContextMeter';

type Props = ComponentProps<typeof ContextMeter> & { onOpenModelsSettings?: () => void };

export function ComposerModel({onOpenModelsSettings, ...meter}: Props) {
  const { ModelSelector } = useAgentPorts();
  const { execution, modelState } = useAgentRuntime();
  const binding = execution?.binding;
  // Both the selector and the context meter read from this host. Unmount their
  // anchors whenever the session executes elsewhere or its binding is unknown.
  if (execution?.target === 'local' || modelState === undefined) return <>
    <ContextMeter {...meter} />
    <ModelSelector key={JSON.stringify([binding?.provider,binding?.model])}
      onOpenModelsSettings={onOpenModelsSettings} />
  </>;
  if (!execution || !binding || modelState !== 'ready') return null;
  return <span className="composer-execution-model" data-testid="execution-model"
    data-target={execution.target} data-provider={binding.provider}
    title={binding.provider+' / '+binding.model} role="status">{binding.model}</span>;
}
