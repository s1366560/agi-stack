import type { EvalTrialDetailDto } from '@agistack/evals-contracts/generated/EvalTrialDetailDto';
import { useRead } from './api';
import { Feedback, Stats, Status } from './common';
import { useText } from './locale';

export function TrialDetail({id}: {id:string}) {
  const {t,money,explain} = useText();
  const query = useRead<EvalTrialDetailDto>('/trials/'+encodeURIComponent(id));
  const detail = query.data;
  if (!detail) return <Feedback {...query}/>;
  const trial = detail.trial;
  if (trial.id !== id) return <Feedback error="readError" refresh={query.refresh}/>;
  return <div className="ev-evidence ev-stack">
    {trial.reason && <strong>{explain(trial.reason)}</strong>}
    <Stats items={[[t('input'),trial.input_tokens ?? '—'],[t('output'),trial.output_tokens ?? '—']]}/>
    {['queued','running','verifying'].includes(trial.status) && <p>{t('pendingTrial')}</p>}
    {!!Object.keys(detail.checks).length && <div><h3>{t('checks')}</h3>
      {Object.entries(detail.checks).map(([name, ok]) => <div key={name} className="ev-row">
        <Status value={ok ? 'pass':'fail'}/>{name}
      </div>)}
    </div>}
    {!!Object.keys(detail.evidence).length && <div><h3>{t('evidence')}</h3>
      {Object.entries(detail.evidence).map(([name, value]) => <div key={name}>
        <span>{explain(name)}</span>
        {name === 'hypothesis' && <p>{t('hypothesisNote')}</p>}
        <pre>{name === 'diagnostic_status' ? explain(value) : value}</pre>
      </div>)}
    </div>}
    {!!detail.usage.length && <div><h3>{t('usage')}</h3>
      {detail.usage.map((row,i) => <p key={i}>{explain(row.role)} · {t('calls')} {row.calls} · {money(row.cost_usd)}</p>)}
    </div>}
    {detail.trajectory && <details><summary>{t('trajectory')}</summary>
      <pre>{formatTrajectory(detail.trajectory)}</pre></details>}
  </div>;
}

function formatTrajectory(raw: string) {
  try { return JSON.stringify(JSON.parse(raw),null,2); } catch { return raw; }
}
