import { useRef, useState } from 'react';
import { Button, ConfirmDialog } from '@agistack/ui-primitives';
import { ChevronRight, FileOutput, RefreshCw, RotateCcw, Square, X } from 'lucide-react';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalExportDto } from '@agistack/evals-contracts/generated/EvalExportDto';
import type { EvalRetryDto } from '@agistack/evals-contracts/generated/EvalRetryDto';
import type { EvalRunDto } from '@agistack/evals-contracts/generated/EvalRunDto';
import type { EvalTrialDto } from '@agistack/evals-contracts/generated/EvalTrialDto';
import { TrialDetail } from './TrialDetail';
import { active, canManage, canRun, post, useAction, useApi, useRead } from './api';
import { Feedback, Progress, Stats, Status } from './common';
import { Comparisons } from './Comparisons';
import { useText } from './locale';

export function RunDetail({id, catalog, show}: {id:string; catalog:EvalCatalogDto; show: (id:string)=>void}) {
  const {t, money, profile, date, locale} = useText();
  const sdk = useApi();
  const path = '/runs/' + encodeURIComponent(id);
  const query = useRead<EvalRunDto>(path, active);
  const action = useAction();
  const [confirm, setConfirm] = useState<'cancel'|'retry'>();
  const [exporting, setExport] = useState(false);
  const retryId = useRef<string>(undefined);
  const run = query.data;
  if (!run) return <Feedback {...query}/>;
  if (run.id !== id) return <Feedback error="readError" refresh={query.refresh}/>;
  const writable = canRun(catalog) && (run.owned || canManage(catalog));
  const stopping = active(run) && run.status !== 'cancelling';
  const retry = !active(run) && run.failed + run.infra > 0;
  const allowed = writable && (confirm === 'cancel' ? stopping : retry);
  const actionLabel = stopping ? 'stop' : 'retry';

  function perform() {
    if (!confirm || !allowed) return;
    const data = confirm === 'retry'
      ? { request_id: retryId.current ??= crypto.randomUUID() } satisfies EvalRetryDto : {};
    setConfirm(undefined);
    void action.submit(signal => post<EvalRunDto>(sdk,path + '/' + confirm,data,signal), next => {
      if (confirm === 'retry') show(next.id);
      else query.refresh();
    });
  }

  return <section className="ev-stack">
    <header className="ev-between">
      <div>
        <h1>{run.suite_name}</h1>
        <p>{run.model} · {profile(run.profile)} · {date(run.created_at)} · {t(run.shared ? 'shared':'private')}</p>
      </div>
      <div className="ev-row">
        <Button aria-label={t('refresh')} disabled={query.loading} onClick={query.refresh}><RefreshCw size={14}/></Button>
        <Button aria-expanded={exporting} onClick={() => setExport(!exporting)}><FileOutput size={14}/>{t('export')}</Button>
        {writable && (stopping || retry) &&
          <Button variant={stopping ? 'danger':'default'} disabled={action.busy}
            onClick={() => setConfirm(stopping ? 'cancel':'retry')}>
            {stopping ? <Square size={13}/> : <RotateCcw size={14}/>}{t(action.busy ? 'saving':actionLabel)}
          </Button>}
      </div>
    </header>
    <Feedback error={action.error}/>
    <ConfirmDialog open={!!confirm && allowed} title={t(stopping ? 'stopTitle':'retryTitle',{name:run.suite_name})}
      description={<>{t(stopping ? 'stopWarning':'retryHelp')} <code>{id}</code></>}
      destructive={stopping} confirmLabel={t(actionLabel)} cancelLabel={t('cancel')}
      onConfirm={perform} onCancel={() => setConfirm(undefined)}/>
    {exporting && <ExportPanel path={path + '/export'} close={() => setExport(false)}/>}
    <div className="ev-card ev-stack">
      <div className="ev-row"><Status value={run.status}/><Progress run={run}/></div>
      <Stats items={[[t('pass'),run.passed],[t('fail'),run.failed],[t('infra'),run.infra],
        [t('calls'),run.calls],[t('cost'),money(run.cost_usd)]]}/>
      <details><summary>{t('details')}</summary>
        <p>{t('runId')} · <code>{run.id}</code></p>
        <p>{t('suiteId')} · <code>{run.suite_id}</code></p>
        <p>{t('suiteVersion')} · <code>{run.suite_version}</code></p>
        <p>{t('protocolVersion')} · <code>{run.protocol_version}</code></p>
        <p>{t('priceId')} · <code>{run.price_id}</code></p>
        {run.agent_ids.map(agent => <p key={agent}>{t('agentBuild',{agent})} · <code>{run.versions?.[agent] ?? '—'}</code></p>)}
        <Stats items={[[t('input'),run.input_tokens?.toLocaleString(locale) ?? '—'],
          [t('output'),run.output_tokens?.toLocaleString(locale) ?? '—'],[t('rounds'),run.rounds],
          [t('concurrency'),run.concurrency],[t('timeout'),run.timeout_s],[t('callLimit'),run.max_calls]]}/>
      </details>
    </div>
    <AgentTable run={run} catalog={catalog}/>
    {run.status === 'completed' && run.agent_ids.length > 1 && <Comparisons runs={[run]} inline/>}
    <Trials run={run}/>
  </section>;
}

function AgentTable({run,catalog}: {run:EvalRunDto;catalog:EvalCatalogDto}) {
  const {t, rate, money} = useText();
  const rows = [...run.by_agent, {...run, agent_id:''}];
  const k = run.rounds;
  return <section className="ev-stack ev-tight">
    <div className="ev-scroll">
      <table aria-label={t('agents')}>
        <thead><tr><th>{t('agent')}</th><th>{t('pass1')}</th>
          {k > 1 && <><th>{t('passK',{k})}</th><th>{t('passAll',{k})}</th></>}
          <th>{t('pass')}</th><th>{t('fail')}</th><th>{t('infra')}</th><th>{t('calls')}</th><th>{t('cost')}</th>
        </tr></thead>
        <tbody>{rows.map(a => <tr key={a.agent_id}>
          <th scope="row">{a.agent_id ? catalog.agents.find(agent => agent.id === a.agent_id)?.name ?? a.agent_id : t('overall')}</th>
          <td>{rate(a.pass_at_1)}</td>
          {k > 1 && <><td>{rate(a.pass_at_k)}</td><td>{rate(a.pass_all)}</td></>}
          <td>{a.passed}</td><td>{a.failed}</td><td>{a.infra}</td><td>{a.calls}</td><td>{money(a.cost_usd)}</td>
        </tr>)}</tbody>
      </table>
    </div>
    <p>{t('rates')} {t('usageHelp')}</p>
  </section>;
}

function Trials({run}: {run: EvalRunDto}) {
  const {t, money} = useText();
  const [status, setStatus] = useState('');
  const [agent, setAgent] = useState('');
  const [expanded, setExpanded] = useState('');
  const [limit, setLimit] = useState(50);
  const statuses: EvalTrialDto['status'][] = ['pass','fail','infra','running','queued','verifying','cancelled'];
  const items = run.trials.filter(item => (!agent || item.agent_id === agent) && (!status || item.status === status));
  function reset() { setExpanded(''); setLimit(50); }
  return <section className="ev-stack">
    <div className="ev-between">
      <div><h2>{t('trials')}</h2><p>{t('trialHelp')}</p></div>
      <div role="group" aria-label={t('filters')} className="ev-row">
        {run.agent_ids.length > 1 && <select aria-label={t('agent')} value={agent}
          onChange={e => {setAgent(e.target.value); reset();}}>
          <option value="">{t('agents')}</option>
          {run.agent_ids.map(id => <option key={id}>{id}</option>)}
        </select>}
        <select aria-label={t('status')} value={status} onChange={e => {setStatus(e.target.value); reset();}}>
          <option value="">{t('all')}</option>
          {statuses.map(s => <option value={s} key={s}>{t(s)}</option>)}
        </select>
      </div>
    </div>
    {!items.length && <p role="status">{t('noMatching')}</p>}
    <div className="ev-list">
      {items.slice(0,limit).map(item => {
        const open = expanded === item.id;
        const label = t('trialLink',{id:item.case_id, agent:item.agent_id, attempt:item.attempt});
        return <div key={item.id}>
          <button type="button" aria-expanded={open} aria-label={label} className="ev-trial"
            onClick={() => setExpanded(open ? '' : item.id)}>
            <span className="ev-name"><strong>{item.case_id}</strong>
              <span>{item.agent_id} · {t('attempt')} {item.attempt}</span>
            </span>
            <Status value={item.status}/>
            <span>{item.calls} · {t('calls')}</span>
            <span>{item.elapsed_s == null ? '—' : t('seconds',{value:item.elapsed_s.toFixed(1)})}</span>
            <span>{money(item.cost_usd)}</span>
            <ChevronRight size={16} aria-hidden/>
          </button>
          {open && <TrialDetail key={item.status} id={item.id}/>}
        </div>;
      })}
    </div>
    {items.length > limit && <Button onClick={() => setLimit(limit + 50)}>{t('showMore')}</Button>}
  </section>;
}

function ExportPanel({path, close}: {path:string; close:()=>void}) {
  const {t} = useText();
  const query = useRead<EvalExportDto>(path);
  const [format, setFormat] = useState<keyof EvalExportDto>('csv');
  const output = useRef<HTMLTextAreaElement>(null);
  return <section className="ev-card ev-stack">
    <div className="ev-between"><h2>{t('export')}</h2>
      <Button aria-label={t('close')} onClick={close}><X size={14}/></Button></div>
    <Feedback {...query} error={query.error === 'tooLarge' ? 'exportLimit':query.error}/>
    {query.data && <>
      <p>{t('exportHelp')}</p>
      <div className="ev-row">
        <select aria-label={t('format')} value={format} onChange={e => setFormat(e.target.value as keyof EvalExportDto)}>
          {(['csv','jsonl','atif'] as const).map(key => <option key={key} value={key}>{t(key)}</option>)}
        </select>
        <Button onClick={() => {output.current?.focus(); output.current?.select();}}>{t('selectAll')}</Button>
      </div>
      <textarea readOnly rows={8} aria-label={t(format)} ref={output} value={query.data[format]}/>
    </>}
  </section>;
}
