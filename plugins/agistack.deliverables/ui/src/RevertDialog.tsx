import type { WorkspaceChangeDto } from '@agistack/dev-workspace-contracts/generated/WorkspaceChangeDto';
import { ConfirmDialog } from '@agistack/ui-primitives';
import type { DeliverablesMessageKey } from './locale';

export function RevertDialog({ file, tr, busy, onCancel, onConfirm }: {
  file: WorkspaceChangeDto;
  tr: (key: DeliverablesMessageKey, vars?: Record<string, string | number>) => string;
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const remove = file.status === 'untracked';
  const folder = file.folder_root || file.folder_name;
  const path = folder ? `${folder.replace(/[\\/]$/, '')}/${file.path}` : file.path;
  return (
    <ConfirmDialog open destructive busy={busy}
      title={tr(remove ? 'deliverables.deleteNewTitle' : 'deliverables.confirmRevertTitle')}
      description={<span style={{overflowWrap:'anywhere', whiteSpace:'pre-wrap'}}>
        {tr(remove ? 'deliverables.deleteNewDescription' : 'deliverables.confirmRevertDescription', { path })}
      </span>}
      confirmLabel={tr(remove ? 'deliverables.deleteNewAction' : 'deliverables.confirmRevertAction')}
      cancelLabel={tr('deliverables.cancel')}
      onConfirm={onConfirm}
      onCancel={onCancel}
    />
  );
}
