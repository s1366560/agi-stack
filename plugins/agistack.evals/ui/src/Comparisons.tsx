import { Fragment, useState } from 'react';
import { Button } from '@agistack/ui-primitives';
import { ArrowRightLeft } from 'lucide-react';
import type { EvalComparisonDto } from '@agistack/evals-contracts/generated/EvalComparisonDto';
import type { EvalComparisonRequestDto } from '@agistack/evals-contracts/generated/EvalComparisonRequestDto';
import type { EvalPairDto } from '@agistack/evals-contracts/generated/EvalPairDto';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import { post, useAction, useApi } from './api';
import { Feedback, Stats, Status } from './common';
import { useText } from './locale';
import { TrialDetail } from './TrialDetail';

const comparable = ['protocol_version','suite_id','suite_version','profile','model','rounds',
  'max_calls','timeout_s','price_id'] as const;

export function Comparisons({runs, inline=false}: {runs:EvalRunDto[];inline?:boolean}) {
  const {t, date, profile} = useText();
  const sdk = useApi();
  const action = useAction();
  const completed = runs.filter(r => r.status === 'completed');
  const first = completed[0];
  const initial = first?.agent_ids.length > 1 ? first : completed[1];
  const [base, setBase] = useState(initial?.id);
  const [next, setNext] = useState(first?.id);
  const [left, setLeft] = useState(initial?.agent_ids[0]);
  const [right, setRight] = useState(first?.agent_ids[1] ?? first?.agent_ids[0]);
  const [result, setResult] = useState<EvalComparisonDto>();
  if (!initial) return <p className="ev-empty">{t('notEnough')}</p>;
  const baseline = completed.find(r => r.id === base);
  const candidate = completed.find(r => r.id === next);
  const mismatch = baseline && candidate && comparable.some(key => baseline[key] !== candidate[key]);
  const ready = baseline && candidate && baseline.agent_ids.includes(left) && candidate.agent_ids.includes(right)
    && (base !== next || left !== right) && !mismatch;
  function change() { setResult(undefined); action.clear(); }
  function compare() {
    if (!ready) return;
    const body: EvalComparisonRequestDto = {baseline_id:base, candidate_id:next};
    if (baseline.agent_ids.length > 1 || candidate.agent_ids.length > 1) {
      body.baseline_agent_id = left;
      body.candidate_agent_id = right;
    }
    void action.submit(signal => post<EvalComparisonDto>(sdk,'/comparisons',body,signal), setResult);
  }
  return <section className="ev-stack">
    <div><h2>{t(inline ? 'pairHeading' : 'compareRuns')}</h2><p>{t(inline ? 'pairHelp' : 'comparisonHelp')}</p></div>
    <div className="ev-grid">
      {(['baseline','candidate'] as const).map(side => {
        const isBase = side === 'baseline';
        const selected = isBase ? baseline : candidate;
        const agent = isBase ? left : right;
        const setAgent = isBase ? setLeft : setRight;
        return <div className="ev-stack ev-tight" key={side}>
          {!inline && <label>{t(side)}
            <select disabled={action.busy} value={selected?.id ?? ''} onChange={e => {
              change();
              const run = completed.find(r => r.id === e.target.value)!;
              (isBase ? setBase : setNext)(run.id);
              if (!run.agent_ids.includes(agent)) setAgent(run.agent_ids[0]);
            }}>
              {!selected && <option value="" disabled>{t('missing')}</option>}
              {completed.map(r => <option value={r.id} key={r.id}>
                {r.suite_name} · {r.agent_ids.join(', ')} · {r.model} · {profile(r.profile)} · {date(r.created_at)} · {r.id}
              </option>)}
            </select>
          </label>}
          {selected && <label>{t(isBase ? 'baselineAgent' : 'candidateAgent')}
            <select disabled={action.busy || selected.agent_ids.length === 1} value={agent}
              onChange={e => {change(); setAgent(e.target.value);}}>
              {selected.agent_ids.map(id => <option key={id} value={id}>{id}</option>)}
            </select>
          </label>}
          {selected && !inline && <p>{selected.protocol_version} · {selected.suite_version} · {selected.price_id}
            <br/>{t('attemptLimit',{rounds:selected.rounds,calls:selected.max_calls,seconds:selected.timeout_s})}
            {selected.versions?.[agent] && <><br/><code>{selected.versions[agent]}</code></>}</p>}
        </div>;
      })}
    </div>
    {mismatch && <p className="ev-note">{t('incompatible')}</p>}
    <div><Button variant="primary" disabled={action.busy || !ready} onClick={compare}>
      <ArrowRightLeft size={15}/>{t(action.busy ? 'saving':inline ? 'compareAgents':'compareRuns')}</Button></div>
    <Feedback error={action.error === 'conflict' ? 'incompatible' : action.error}/>
    {result && ready && <ComparisonResult result={result} baseline={baseline} candidate={candidate}/>}
  </section>;
}

function ComparisonResult({result,baseline,candidate}: {
  result:EvalComparisonDto; baseline:EvalRunDto; candidate:EvalRunDto;
}) {
  const {t, rate, locale, explain} = useText();
  const hasPairs = Array.isArray(result.pairs);
  return <div className="ev-card ev-stack">
    <div role="status">
      <Stats items={[[t('baseline'),rate(hasPairs ? result.baseline_pass_at_1 : baseline.pass_at_1)],
        [t('candidate'),rate(hasPairs ? result.candidate_pass_at_1 : candidate.pass_at_1)],
        [t('delta'),result.delta == null ? '—' : t('pp',{value:(result.delta*100).toLocaleString(locale,
          {maximumFractionDigits:2, signDisplay:'exceptZero'})})]]}/>
    </div>
    {hasPairs && <>
      <Stats items={[[t('paired'),result.paired],[t('excluded'),result.excluded],
        [t('baseline_only'),result.baseline_only],[t('candidate_only'),result.candidate_only],
        [t('both_passed'),result.both_passed],[t('both_failed'),result.both_failed]]}/>
      <p>{t('pairRates')}</p>
    </>}
    {result.warnings.map((w,i) => <p className="ev-note" key={i}>{explain(w)}</p>)}
    <div className="ev-grid">
      {(['improvements','regressions'] as const).map(key => <div key={key}>
        <h3>{t(key)} · {result[key].length}</h3>
        {result[key].length ? <ul>{result[key].map((name,i) => <li key={i}>{name}</li>)}</ul> : <p>{t('none')}</p>}
      </div>)}
    </div>
    {hasPairs && <PairTable pairs={result.pairs}/>}
  </div>;
}

const outcomes = ['baseline_only','candidate_only','both_passed','both_failed','excluded'] as const;
function outcome(pair:EvalPairDto) {
  const a = pair.baseline_status, b = pair.candidate_status;
  if ((a !== 'pass' && a !== 'fail') || (b !== 'pass' && b !== 'fail')) return 'excluded';
  if (a === b) return a === 'pass' ? 'both_passed' : 'both_failed';
  return a === 'pass' ? 'baseline_only' : 'candidate_only';
}

function PairTable({pairs}: {pairs:EvalPairDto[]}) {
  const {t, explain} = useText();
  const [filter, setFilter] = useState('');
  const [search, setSearch] = useState('');
  const [limit, setLimit] = useState(50);
  const [expanded, setExpanded] = useState('');
  function reset() {setLimit(50); setExpanded('');}
  const term = search.trim().toLowerCase();
  const rows = pairs.filter(p => (!filter || outcome(p) === filter) && p.case_id.toLowerCase().includes(term));
  return <section className="ev-stack ev-tight">
    <div className="ev-between">
      <h3>{t('trialPairs')} · {rows.length}</h3>
      <div className="ev-row">
        <input type="search" value={search} aria-label={t('taskId')} placeholder={t('taskId')}
          onChange={e => {setSearch(e.target.value); reset();}}/>
        <select aria-label={t('pairOutcome')} value={filter} onChange={e => {setFilter(e.target.value); reset();}}>
          <option value="">{t('all')}</option>
          {outcomes.map(key => <option key={key} value={key}>{t(key)}</option>)}
        </select>
      </div>
    </div>
    {!rows.length ? <p role="status">{t('noMatching')}</p> : <div className="ev-scroll">
      <table className="ev-pairs" aria-label={t('trialPairs')}>
        <thead><tr><th>{t('case')}</th><th>{t('attempt')}</th><th>{t('baseline')}</th><th>{t('candidate')}</th></tr></thead>
        <tbody>{rows.slice(0,limit).map(pair =>
          <Fragment key={pair.baseline_trial_id ?? pair.candidate_trial_id ?? JSON.stringify([pair.case_id,pair.attempt])}>
          <tr>
            <th scope="row">{pair.case_id}</th><td>{pair.attempt}</td>
            {(['baseline','candidate'] as const).map(side => {
              const status = pair[`${side}_status`], reason = pair[`${side}_reason`];
              const tid = pair[`${side}_trial_id`], agent = pair[`${side}_agent_id`];
              return <td key={side}>
                {status && tid ? <Button variant="ghost" size="sm" aria-expanded={expanded === tid}
                  aria-label={t('pairLink',{side:t(side),id:pair.case_id,agent:agent ?? '',attempt:pair.attempt})}
                  onClick={() => setExpanded(expanded === tid ? '' : tid)}>
                  {agent} · <Status value={status}/>
                </Button> : status ? <Status value={status}/> : t('noTrial')}
                {reason && status !== 'pass' && <p>{explain(reason)}</p>}
              </td>;
            })}
          </tr>
          {expanded && (pair.baseline_trial_id === expanded || pair.candidate_trial_id === expanded) &&
            <tr><td className="ev-pair-detail" colSpan={4}><TrialDetail id={expanded} key={expanded}/></td></tr>}
          </Fragment>)}</tbody>
      </table>
    </div>}
    {rows.length > limit && <Button onClick={() => setLimit(limit + 50)}>{t('showMore')}</Button>}
  </section>;
}
