import { AlertTriangle, RefreshCw } from 'lucide-react';
import { useI18n, type I18nKey } from '@/i18n/localeRuntime';
import { usePanelRecords, type PanelIssues } from './panels';

export function InlineIssues({
  panel,
  reload,
  busy,
  action,
}: {
  panel: ReturnType<PanelIssues['for']>;
  reload?: () => void;
  busy?: boolean;
  action?: (issue: {key: I18nKey; detail?: string}) => React.ReactNode;
}) {
  const { t } = useI18n();
  const records = usePanelRecords(panel);
  if (!records.size) return null;
  return (
    <div className="host-issue-list">
      {Array.from(records, ([id, issue]) => {
        if (id.startsWith('task:')) return null;
        const read = ['read', 'market', 'task-read', 'members', 'packs', 'diagnostics'].includes(id);
        return (
          <div key={id} role="alert" className="host-issue">
            <AlertTriangle size={14} aria-hidden />
            <span>
              {t(issue.key)}
              {issue.detail && ' · ' + issue.detail}
            </span>
            {action?.(issue)}
            {read && reload ? (
              <button className="btn sm ghost" type="button" disabled={busy} onClick={reload}>
                <RefreshCw size={13} aria-hidden />
                {t('auth.retry')}
              </button>
            ) : (
              <button className="btn sm ghost" type="button" onClick={() => panel.resolve(id)}>
                {t('notice.checked')}
              </button>
            )}
          </div>
        );
      })}
    </div>
  );
}
