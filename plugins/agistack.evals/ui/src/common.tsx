import { RefreshCw } from 'lucide-react';
import { Button } from '@agistack/ui-primitives';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import type { EvalTrialDto } from '@agistack/evals-contracts/generated/EvalTrialDto';
import type { EvalSuiteDto } from '@agistack/evals-contracts/generated/EvalSuiteDto';
import { useText, type Message } from './locale';

export function Feedback({ error, refresh, loading }: {
  error?: Message; refresh?: () => void; loading?: boolean;
}) {
  const {t} = useText();
  if (error) return <div className="ev-alert" role="alert">{t(error)}
    {refresh && <Button size="sm" onClick={refresh}><RefreshCw size={13}/>{t('retryRead')}</Button>}
  </div>;
  return loading ? <span className="ev-muted" role="status">{t('loading')}</span> : null;
}

type State = EvalRunDto['status'] | EvalTrialDto['status'] | EvalSuiteDto['status'];
export function Status({ value }: {value: State}) {
  const {t} = useText();
  return <span className="ev-status" data-state={value}>{t(value)}</span>;
}

export function Progress({run}: {run: EvalRunDto}) {
  const {t} = useText();
  return <div className="ev-progress">
    <progress aria-label={t('progress')} value={run.finished} max={Math.max(run.total,1)} />
    <span>{run.finished} / {run.total}</span>
  </div>;
}

export function Stats({ items }: {items: [string, string | number][]}) {
  return <dl className="ev-stats">{items.map(([title, value], index) =>
    <div key={index}><dt>{title}</dt><dd>{value}</dd></div>)}</dl>;
}
