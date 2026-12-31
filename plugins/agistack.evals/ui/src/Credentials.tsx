import { useRef, useState } from 'react';
import { Button, ConfirmDialog } from '@agistack/ui-primitives';
import { KeyRound } from 'lucide-react';
import type { EvalCatalogDto } from '@agistack/evals-contracts/generated/EvalCatalogDto';
import type { EvalCredentialDto } from '@agistack/evals-contracts/generated/EvalCredentialDto';
import type { EvalProvidersDto } from '@agistack/evals-contracts/generated/EvalProvidersDto';
import { post, useApi, useAction } from './api';
import { Feedback } from './common';
import { useText } from './locale';

export function Credentials({catalog, refresh}: {catalog: EvalCatalogDto; refresh: ()=>void}) {
  const {t} = useText();
  const [updated,setUpdated] = useState<string>();
  return <section className="ev-stack">
    <div><h2>{t('keys')}</h2><p>{t('providerHelp')}</p></div>
    {(['deepseek','openai'] as const).map(provider =>
      <KeyForm key={provider + String(catalog.providers.includes(provider))} provider={provider}
        bound={catalog.providers.includes(provider)} saved={updated === provider}
        onEdit={() => setUpdated(undefined)} refresh={() => {setUpdated(provider); refresh();}}/>)}
  </section>;
}

function KeyForm({provider, bound, refresh, saved, onEdit}: {
  saved:boolean; onEdit:()=>void;
  provider:'deepseek'|'openai'; bound:boolean; refresh:()=>void;
}) {
  const {t} = useText();
  const sdk = useApi();
  const name = t(provider);
  const input = useRef<HTMLInputElement>(null);
  const action = useAction();
  const [confirm,setConfirm] = useState<'remove'|'replace'>();
  const remove = confirm === 'remove';


  function update(api_key: string | null) {
    if (input.current) input.current.value = '';
    setConfirm(undefined);
    onEdit();
    void action.submit(signal => post<EvalProvidersDto>(sdk,'/credentials',
      {provider, api_key} satisfies EvalCredentialDto,signal), result => {
      if (result.providers.includes(provider) !== (api_key !== null)) throw Error();
      refresh();
    });
  }

  return <form className="ev-card ev-stack" autoComplete="off" onSubmit={event => {
    event.preventDefault();
    if (!input.current?.value) return;
    if (bound) setConfirm('replace');
    else update(input.current.value);
  }}>
    <div className="ev-between"><h3 className="ev-row"><KeyRound size={15}/>{name}</h3>
      <span className="ev-muted">{t(bound ? 'bound':'needsKey')}</span></div>
    <div className="ev-row">
      <input ref={input} className="ev-fill" type="password" aria-label={t('apiKey',{name})}
        placeholder={t('apiKey',{name})} required minLength={8} maxLength={1024} pattern="[!-~]{8,1024}" title={t('invalidKey')}
        autoComplete="off" disabled={action.busy} onChange={() => { onEdit(); action.clear(); }}/>
      <Button type="submit" disabled={action.busy} aria-label={t(bound?'replace':'bind')+' · '+name}>
        {t(action.busy ? 'saving' : bound ? 'replace' : 'bind')}
      </Button>
      {bound && <Button variant="danger" disabled={action.busy} aria-label={t('remove')+' · '+name}
        onClick={() => setConfirm('remove')}>{t('remove')}</Button>}
    </div>
    <Feedback error={action.error}/>
    {saved && <span role="status">{t('updated')}</span>}
    <ConfirmDialog open={!!confirm && bound} destructive title={t(remove ? 'removeTitle':'replaceTitle',{name})}
      description={t(remove ? 'removeWarning':'replaceWarning')}
      confirmLabel={t(remove ? 'remove':'replace')} cancelLabel={t('cancel')}
      onConfirm={() => {
        if (remove) update(null);
        else if (input.current?.value) update(input.current.value);
      }} onCancel={() => setConfirm(undefined)}/>
  </form>;
}
