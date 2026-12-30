import { useRef, useState } from 'react';
import { Trash2 } from 'lucide-react';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';
import type { OpenskyI18nKey } from './locale';

type Props = {
  workflow: OpenskyWorkflowDto;
  running: boolean;
  disabled: boolean;
  deleting: boolean;
  onDelete: () => void;
  tr: (key: OpenskyI18nKey, params?: Record<string, string | number>) => string;
};

export function WorkflowActions({ workflow, running, disabled, deleting, onDelete, tr }: Props) {
  const [stage, setStage] = useState<'closed' | 'open' | 'confirm'>('closed');
  const trigger = useRef<HTMLButtonElement>(null);
  const close = () => {
    setStage('closed');
    trigger.current?.focus();
  };
  const { id, name, steps } = workflow;
  return (
    <div className="opensky-inline-controls" onKeyDown={(event) => {
      if (event.key === 'Escape' && stage !== 'closed' && !deleting) close();
    }}>
      <button
        type="button" className="btn ghost sm" ref={trigger} disabled={deleting}
        data-testid={`opensky-more-workflow-${id}`}
        aria-expanded={stage !== 'closed'} aria-label={tr('opensky.workflow.actions', { name })}
        onClick={() => stage === 'closed' ? setStage('open') : close()}
      >
        {tr('opensky.workflow.more')}
      </button>
      {stage === 'open' && (
        <>
          {running && <span role="status">{tr('opensky.workflow.running', { name })}</span>}
          <button
            type="button" className="btn ghost sm"
            data-testid={`opensky-delete-workflow-${id}`}
            disabled={disabled || running} onClick={() => setStage('confirm')}
          >
            <Trash2 size={12} />
            {tr('opensky.workbench.deleteWorkflow')}
          </button>
        </>
      )}
      {stage === 'confirm' && (
        <div role="group" aria-label={tr('opensky.workflow.actions', { name })} className="opensky-inline-controls">
          <span role="status">{running
            ? tr('opensky.workflow.running', { name })
            : tr('opensky.workflow.confirmDelete', { name, id, count: steps.length })}</span>
          <button
            type="button" className="btn sm" disabled={deleting}
            data-testid={`opensky-keep-workflow-${id}`} onClick={close}
          >
            {tr('opensky.workbench.cancelLearning')}
          </button>
          <button
            type="button" className="btn danger sm" disabled={disabled || running}
            data-testid={`opensky-confirm-delete-${id}`} onClick={onDelete}
          >
            {tr(deleting ? 'opensky.workflow.deleting' : 'opensky.workbench.deleteWorkflow')}
          </button>
        </div>
      )}
    </div>
  );
}
