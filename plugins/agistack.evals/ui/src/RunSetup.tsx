import { useState } from 'react';
import { Button } from '@agistack/ui-primitives';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalCreateRunDto } from '@agistack/evals-contracts/generated/EvalCreateRunDto';
import type { EvalEstimateDto } from '@agistack/evals-contracts/generated/EvalEstimateDto';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import { Calculator, Play } from 'lucide-react';
import { canBind, post, useAction, useApi } from './api';
import { Feedback, Stats } from './common';
import { useText } from './locale';

function budget(kind: string | undefined, limit: number) {
  const coding = kind === 'swe' || kind === 'terminal';
  return {
    seconds: kind === 'tau' ? '1800' : coding ? '1200' : '300',
    calls: String(Math.min(kind === 'tau' ? 60 : coding ? 40 : 10, limit)),
  };
}

export function RunSetup({catalog, initialSuite, show, showKeys}: {
  catalog: EvalCatalogDto; initialSuite: string; show: (id:string)=>void; showKeys: ()=>void;
}) {
  const {t, money, profile, explain} = useText();
  const sdk = useApi();
  const action = useAction();
  const suites = catalog.suites.filter(s => s.status === 'published' && s.agents.length > 0);
  const initial = suites.find(s => s.id === initialSuite) ?? suites[0];
  const models = catalog.models;
  const [suiteId, setSuite] = useState(initial?.id);
  const [mode, setMode] = useState(initial?.profiles[0]);
  const [selected, select] = useState<string[]>(initial?.agents.slice(0,1) ?? []);
  const [model, setModel] = useState((models.find(m => m.configured) ?? models[0])?.id);
  const [rounds, setRounds] = useState('3');
  const [concurrency, setConcurrency] = useState('1');
  const defaults = budget(initial?.kind, catalog.max_calls);
  const [timeout, setTimeoutSeconds] = useState(defaults.seconds);
  const [maxCalls, setMaxCalls] = useState(defaults.calls);
  const [shared, setShared] = useState(false);
  const [review, setReview] = useState<{request: EvalCreateRunDto; estimate: EvalEstimateDto}>();
  const suite = suites.find(s => s.id === suiteId);
  if (!suite) return <p role="alert">{t(suiteId ? 'configChanged':'noSuite')}</p>;
  const agents = catalog.agents.filter(a => suite.agents.includes(a.id));
  const toolNames = (tools:string[]) => {
    if (suite.kind === 'bfcl' || suite.kind === 'tau') return 'eval_*';
    if ((suite.kind === 'swe' || suite.kind === 'terminal') && tools.includes('eval_*')) return 'eval_bash';
    return tools.filter(name => name !== 'eval_*').join(' · ');
  };
  const chosen = models.find(m => m.id === model);
  const needsOpenAi = suite.kind === 'tau' && mode === 'official';
  const configured = chosen?.configured && (!needsOpenAi || catalog.providers.includes('openai'));
  const valid = !!configured && suite.profiles.includes(mode) && selected.length > 0 &&
    selected.every(id => agents.some(agent => agent.id === id));
  const changeSuite = (id: string) => {
    const next = suites.find(s => s.id === id)!;
    const before = budget(suite.kind, catalog.max_calls);
    const after = budget(next.kind, catalog.max_calls);
    if (timeout === before.seconds) setTimeoutSeconds(after.seconds);
    if (maxCalls === before.calls) setMaxCalls(after.calls);
    setSuite(id);
    setMode(next.profiles[0]);
    const compatible = selected.filter(agent => next.agents.includes(agent));
    select(compatible.length ? compatible : next.agents.slice(0,1));
  };
  const estimate = () => {
    if (!valid) return;
    const request: EvalCreateRunDto = {
      suite_id: suite.id, profile:mode, agent_ids:selected, model, rounds:Number(rounds),
      concurrency:Number(concurrency), timeout_s:Number(timeout), max_calls:Number(maxCalls),
      shared, request_id:crypto.randomUUID(),
    };
    void action.submit(signal => post<EvalEstimateDto>(sdk,'/runs/estimate',request,signal),
      estimate => setReview({request,estimate}));
  };
  const start = () => {
    if (!review || !valid) return;
    void action.submit(signal => post<EvalRunDto>(sdk,'/runs',review.request,signal), run => show(run.id));
  };
  return <form className="ev-stack" onSubmit={event => { event.preventDefault(); if (!review) estimate(); }}
    onChange={() => { setReview(undefined); action.clear(); }}>
    <h1>{t('newRun')}</h1>
    <fieldset disabled={action.busy} className="ev-stack">
      <legend>{t('configure')}</legend>
      <div className="ev-grid">
        <label>{t('suite')}
          <select value={suiteId} onChange={e => changeSuite(e.target.value)}>
            {suites.map(s => <option value={s.id} key={s.id}>{s.name} · {s.version.slice(0,16)} · {t('caseCount',{count:s.count})}</option>)}
          </select>
        </label>
        <label>{t('profile')}
          <select value={mode} onChange={e => setMode(e.target.value)}>
            {suite.profiles.map(p => <option key={p} value={p}>{profile(p)}</option>)}
          </select>
        </label>
        <label>{t('model')}
          <select value={model} onChange={e => setModel(e.target.value)}>
            {models.map(m => <option key={m.id} value={m.id} disabled={!m.configured}>
              {m.id}{m.configured ? '' : ' · ' + t('needsKey')}
            </option>)}
          </select>
        </label>
      </div>
      {suite.profiles.length > 1 && <p>{t('profileHelp')}</p>}
      {needsOpenAi && <p>{t('officialHelp')}</p>}
      {!configured && <div className="ev-note ev-between"><span>{t('noModel')}</span>
        {canBind(catalog) && <Button onClick={showKeys}>{t('manageKeys')}</Button>}</div>}
      <div className="ev-grid" role="group" aria-label={t('agents')}>
        {agents.map(agent => <label className="ev-choice" key={agent.id}>
          <input type="checkbox" checked={selected.includes(agent.id)}
            onChange={e => select(e.target.checked ? [...selected,agent.id] : selected.filter(id => id !== agent.id))}/>
          <span><strong>{agent.name}</strong> · {agent.version}<small>{toolNames(agent.tools)}</small></span>
        </label>)}
        {!agents.length && <p>{t('noAgent')}</p>}
      </div>
      {agents.length === 2 && <p>{selected.length === 2 ?
        t('pairCount',{count:suite.count * Number(rounds), trials:2 * suite.count * Number(rounds)}) : t('selectBoth')}</p>}
    </fieldset>
    <fieldset className="ev-stack" disabled={action.busy}>
      <legend>{t('limits')}</legend>
      <div className="ev-grid ev-limits">
        <label>{t('rounds')}<input type="number" required min="1" max="10" value={rounds}
          onChange={e => setRounds(e.target.value)}/></label>
        <label>{t('concurrency')}<input type="number" required min="1" max={catalog.max_concurrency}
          value={concurrency} onChange={e => setConcurrency(e.target.value)}/></label>
        <label>{t('timeout')}<input type="number" required min="10" max="3600" value={timeout}
          onChange={e => setTimeoutSeconds(e.target.value)}/></label>
        <label>{t('callLimit')}<input type="number" required min="1" max={catalog.max_calls} value={maxCalls}
          onChange={e => setMaxCalls(e.target.value)}/></label>
      </div>
      <label className="ev-check"><input type="checkbox" checked={shared}
        onChange={e => setShared(e.target.checked)}/>{t('share')}</label>
    </fieldset>
    {review && <section className="ev-note ev-stack" role="status">
      <h2>{t('review')}</h2>
      <Stats items={[[t('trials'),review.estimate.trials],[t('maxCalls'),review.estimate.max_calls],
        [t('cost'),money(review.estimate.cost_usd)]]}/>
      <p>{t(review.estimate.cost_usd == null ? 'missingEstimate':'estimateHelp')}</p>
      {review.estimate.warnings.map((w,i) => <p key={i}>{explain(w)}</p>)}
    </section>}
    <Feedback error={action.error}/>
    <div className="ev-row">
      {!review ? <Button key="estimate" type="submit" variant="primary" disabled={!valid || action.busy}>
        <Calculator size={14}/>{t(action.busy ? 'saving':'estimate')}</Button> :
        <Button key="start" variant="primary" disabled={!valid || action.busy} onClick={start}>
          <Play size={14}/>{t(action.busy ? 'saving':'start')}</Button>}
    </div>
  </form>;
}
