import { useState } from 'react';
import { usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { Button, Tabs } from '@agistack/ui-primitives';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalRunsDto } from '@agistack/evals-contracts/generated/EvalRunsDto';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import { ArrowLeft, ChevronRight, ChartNoAxesColumn, Plus, RefreshCw, Search } from 'lucide-react';
import { active, Api, canBind, canRun, useRead } from './api';
import { Feedback, Progress, Status } from './common';
import { Locale, useText } from './locale';
import { RunSetup } from './RunSetup';
import { RunDetail } from './RunDetail';
import { Comparisons } from './Comparisons';
import { Suites } from './Suites';
import { Credentials } from './Credentials';
import './styles.css';

export function Evaluations({sdk}: {sdk: PluginUiSdk}) {
  const {locale, capabilityGeneration} = usePluginScope(sdk);
  const principal = sdk.auth.getPrincipal();
  const identity = JSON.stringify([principal?.tenant_id, principal?.project_id, principal?.user_id,
    principal?.role, principal?.permissions, sdk.execution, capabilityGeneration]);
  return <Api.Provider value={sdk}><Locale.Provider value={locale || 'en'}>
    <Center key={identity}/>
  </Locale.Provider></Api.Provider>;
}

type Page = 'runs' | 'compare' | 'suites' | 'keys' | 'newRun' | 'details';
function Center() {
  const {t} = useText();
  const [page, setPage] = useState<Page>('runs');
  const [runId, setRunId] = useState('');
  const [suiteId, setSuiteId] = useState('');
  const catalog = useRead<EvalCatalogDto>('/catalog', c => c.suites.some(s => s.status === 'validating'));
  const list = useRead<EvalRunsDto>('/runs', data => page === 'runs' && data.runs.some(active));
  const [query, setQuery] = useState('');
  const [filter, setFilter] = useState('');
  function showRun(id: string) {
    setRunId(id);
    setPage('details');
  }
  function setup(id = '') {
    setSuiteId(id);
    setPage('newRun');
  }
  const data = catalog.data;
  const allowed = !!data && canRun(data);
  const admin = !!data && canBind(data);
  const back = () => { list.refresh(); setPage('runs'); };
  const subpage = page === 'newRun' || page === 'details';
  const tabs = (admin ? ['runs','compare','suites','keys'] as const : ['runs','compare','suites'] as const);
  return <main className="ev-center">
    <div className="ev-content">
      {subpage ? <Button variant="ghost" onClick={back}><ArrowLeft size={15}/>{t('back')}</Button> :
        <>
          <header className="ev-between">
            <div><h1>{t('title')}</h1><p>{t('intro')}</p></div>
            <div className="ev-row">
              <Button aria-label={t('refresh')} title={t('refresh')}
                disabled={catalog.loading || list.loading}
                onClick={() => { catalog.refresh(); list.refresh(); }}><RefreshCw size={15}/></Button>
              {allowed && <Button variant="primary" onClick={() => setup()}><Plus size={15}/>{t('newRun')}</Button>}
            </div>
          </header>
          <Tabs items={tabs.map(id => ({id, label:t(id)}))} activeId={page}
            ariaLabel={t('title')} onChange={id => setPage(id as Page)} />
        </>}
      <Feedback error={catalog.error} loading={!data && catalog.loading} refresh={catalog.refresh}/>
      {data && <>
        {(page === 'runs' || page === 'compare') &&
          <Feedback error={list.error} loading={!list.data && list.loading} refresh={list.refresh}/>}
        {page === 'runs' && list.data && <>
          {allowed && !data.models.some(model => model.configured) &&
            <div className="ev-note ev-between"><span>{t('noModel')}</span>
              {admin && <Button onClick={() => setPage('keys')}>{t('manageKeys')}</Button>}</div>}
          {list.data.runs.length ? <RunList catalog={data} runs={list.data.runs}
            query={query} setQuery={setQuery} filter={filter} setFilter={setFilter} show={showRun}/> :
            <section className="ev-empty">
              <ChartNoAxesColumn size={32} strokeWidth={1.6} aria-hidden/>
              <h2>{t('empty')}</h2>
              {allowed && <p>{t('emptyHelp')}</p>}
              <Button onClick={() => setPage('suites')}>{t('viewSuites')}</Button>
            </section>}
        </>}
        {page === 'newRun' && allowed &&
          <RunSetup catalog={data} initialSuite={suiteId} show={showRun} showKeys={() => setPage('keys')}/>}
        {page === 'details' && <RunDetail key={runId} id={runId} catalog={data} show={showRun}/>}
        {page === 'keys' && admin && <Credentials catalog={data} refresh={catalog.refresh}/>}
        {page === 'suites' && <Suites catalog={data} refresh={catalog.refresh} setup={setup}/>}
        {page === 'compare' && list.data && <Comparisons runs={list.data.runs}/>}
      </>}
    </div>
  </main>;
}

function RunList({runs, catalog, query, setQuery, filter, setFilter, show}: {
  runs: EvalRunDto[]; catalog: EvalCatalogDto; query: string; setQuery: (v:string)=>void;
  filter: string; setFilter: (v:string)=>void; show: (id:string)=>void;
}) {
  const {t, date, rate, money, profile} = useText();
  const names = new Map(catalog.agents.map(item => [item.id, item.name]));
  const agents = (run: EvalRunDto) => run.agent_ids.map(id => names.get(id) || id).join(', ');
  const search = query.trim().toLowerCase();
  const results = runs.filter(run => (!filter || run.status === filter) &&
    [run.suite_name,run.id,run.model,agents(run),...run.agent_ids].some(v => v.toLowerCase().includes(search)));
  const statuses = Array.from(new Set(runs.map(r => r.status)));
  return <section className="ev-stack">
    <div className="ev-row">
      <label className="ev-search"><Search size={16} aria-hidden/>
        <input type="search" aria-label={t('search')} placeholder={t('search')} value={query}
          onChange={e => setQuery(e.target.value)}/></label>
      <select aria-label={t('status')} value={filter} onChange={e => setFilter(e.target.value)}>
        <option value="">{t('all')}</option>
        {filter && !statuses.includes(filter as EvalRunDto['status']) && <option value={filter}>{t(filter as EvalRunDto['status'])}</option>}
        {statuses.map(s => <option key={s} value={s}>{t(s)}</option>)}
      </select>
    </div>
    {runs.length >= 100 && <p>{t('historyLimit')}</p>}
    {!results.length && <p role="status">{t('noMatching')}</p>}
    <div className="ev-list">{results.map(r =>
      <button key={r.id} type="button" className="ev-run" onClick={() => show(r.id)}
        aria-label={t('openRun',{name:r.suite_name,id:r.id})}>
        <span className="ev-name">
          <strong>{r.suite_name}</strong>
          <span>{agents(r)} · {r.model} · {profile(r.profile)}</span>
          <span>{date(r.created_at)} · {t(r.shared ? 'shared':'private')}</span>
        </span>
        <span className="ev-state"><Status value={r.status}/><Progress run={r}/></span>
        <span className="ev-score"><span>{t('pass1')}</span><strong>{rate(r.pass_at_1)}</strong></span>
        <span className="ev-score"><span>{t('cost')}</span><strong>{money(r.cost_usd)}</strong></span>
        <ChevronRight size={16} aria-hidden/>
      </button>)}</div>
  </section>;
}
