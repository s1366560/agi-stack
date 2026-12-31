import { useState } from 'react';
import { Button, ConfirmDialog } from '@agistack/ui-primitives';
import { Archive, ArrowRight, Plus } from 'lucide-react';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalSuiteDto } from '@agistack/evals-contracts/generated/EvalSuiteDto';
import type { EvalImportSuiteDto } from '@agistack/evals-contracts/generated/EvalImportSuiteDto';
import { canManage, canRun, post, useApi, useAction } from './api';
import { Feedback, Status } from './common';
import { SuiteEditor } from './SuiteEditor';
import { useText } from './locale';

type SuiteForm = 'newSuite' | 'import';

export function Suites({catalog, refresh, setup}: {catalog:EvalCatalogDto; refresh:()=>void; setup:(id:string)=>void}) {
  const {t, profile, explain} = useText();
  const sdk = useApi();
  const action = useAction();
  const [form,setForm] = useState<SuiteForm>();
  const [confirmation,setConfirmation] = useState<EvalSuiteDto>();
  const [saved,setSaved] = useState<EvalSuiteDto>();
  const canEdit = canRun(catalog);
  const modifiable = (suite: EvalSuiteDto) => catalog.can_publish && (suite.owned || canManage(catalog)
    || (catalog.role === 'superadmin' && suite.status === 'published'))
    && ['harbor','declarative'].includes(suite.kind) && ['published','draft'].includes(suite.status);
  const target = catalog.suites.find(s => s.id === confirmation?.id && s.version === confirmation.version &&
    s.status === confirmation.status && s.name === confirmation.name && modifiable(s));
  const publish = target?.status === 'draft';
  function changed(suite: EvalSuiteDto) {
    setSaved(suite);
    setForm(undefined);
    refresh();
  }
  function update() {
    if (!target) return;
    setConfirmation(undefined);
    const url = '/suites/'+encodeURIComponent(target.id)+(publish ? '/publish':'/revoke');
    void action.submit(signal => post<EvalSuiteDto>(sdk,url,{},signal),result => changed({...target,...result}));
  }

  if (canEdit && form) {
    const close = () => setForm(undefined);
    return form === 'newSuite' ? <SuiteEditor saved={changed} close={close}/> : <ImportForm saved={changed} close={close}/>;
  }
  const last = catalog.suites.find(s => s.id === saved?.id) ?? saved;
  return <section className="ev-stack">
    <div className="ev-between">
      <div><h2>{t('suites')}</h2><p>{t('suiteHelp')}</p></div>
      {canEdit && <div className="ev-row">
        <Button disabled={action.busy} onClick={() => setForm('import')}><Archive size={14}/>{t('import')}</Button>
        <Button disabled={action.busy} onClick={() => setForm('newSuite')}><Plus size={14}/>{t('newSuite')}</Button>
      </div>}
    </div>
    <Feedback error={action.error} loading={action.busy}/>
    {last && <p role="status">{t('suiteUpdated',{name:last.name,status:t(last.status)})}</p>}
    <div className="ev-list">
      {catalog.suites.map(s => <section key={s.id} className="ev-suite">
        <div className="ev-stack ev-tight">
          <div className="ev-row"><h3>{s.name}</h3><Status value={s.status}/></div>
          <p>{t(s.kind)} · <span title={s.version}>{s.version.slice(0,16)}</span> · {t('caseCount',{count:s.count})} · {s.profiles.map(profile).join(' / ')}</p>
          <p>{s.agents.map(id => catalog.agents.find(item => item.id === id)?.name ?? id).join(' · ')}</p>
          {s.reason && <p>{explain(s.reason)}</p>}
          {s.status === 'published' && !s.agents.length && !s.reason && <p>{t('noAgent')}</p>}
        </div>
        <div className="ev-row">
          {modifiable(s) && <Button disabled={action.busy} onClick={() => setConfirmation(s)}
            aria-label={t(s.status === 'draft' ? 'publish':'revoke')+' · '+s.name+' · '+s.id}
            variant={s.status === 'draft' ? 'default':'danger'}>{t(s.status === 'draft' ? 'publish':'revoke')}</Button>}
          {canEdit && s.status === 'published' && s.agents.length > 0 && <Button onClick={() => setup(s.id)}
            aria-label={t('useSuite')+' · '+s.name+' · '+s.id}>{t('useSuite')}<ArrowRight size={14}/></Button>}
        </div>
      </section>)}
    </div>
    <ConfirmDialog open={!!target} destructive={!publish} title={t(publish ? 'publishTitle':'revokeTitle',{name:target?.name ?? ''})}
      description={<>{t(publish ? 'publishHelp':'revokeHelp')} <code>{target?.id}</code></>}
      confirmLabel={t(publish ? 'publish':'revoke')} cancelLabel={t('cancel')}
      onConfirm={update} onCancel={() => setConfirmation(undefined)}/>
  </section>;
}

async function archive(file: File) {
  const bytes = new Uint8Array(await file.arrayBuffer());
  const pieces: string[] = [];
  for (let i = 0; i < bytes.length; i += 16384) {
    pieces.push(String.fromCharCode(...bytes.subarray(i,i + 16384)));
  }
  return btoa(pieces.join(''));
}

function ImportForm({saved,close}: {saved:(suite:EvalSuiteDto)=>void;close:()=>void}) {
  const {t} = useText();
  const sdk = useApi();
  const [file,setFile] = useState<File>();
  const [name,setName] = useState('');
  const action = useAction();
  const tooLarge = !!file && file.size > 4 * 1024 * 1024;
  return <form className="ev-stack" onSubmit={e => {
    e.preventDefault();
    if (!file || tooLarge || !name.trim()) return;
    void action.submit(async signal => {
      const request: EvalImportSuiteDto = {name:name.trim(), archive:await archive(file)};
      signal.throwIfAborted();
      return post<EvalSuiteDto>(sdk,'/suites/import',request,signal);
    },saved);
  }}>
    <h2>{t('import')}</h2><p>{t('uploadHelp')}</p>
    <label>{t('suiteName')}<input required maxLength={80} value={name} disabled={action.busy} onChange={e => setName(e.target.value)}/></label>
    <label>{t('archive')}<input type="file" required accept=".zip,application/zip" disabled={action.busy}
      onChange={e => { setFile(e.target.files?.[0]); action.clear(); }}/></label>
    <Feedback error={tooLarge ? 'tooLarge':action.error}/>
    <div className="ev-row">
      <Button disabled={action.busy} onClick={close}>{t('cancel')}</Button>
      <Button type="submit" variant="primary" disabled={!file?.size || tooLarge || action.busy || !name.trim()}>
        {t(action.busy ? 'saving':'import')}</Button>
    </div>
  </form>;
}
