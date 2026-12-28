import { usePanel } from '@/host/notifications/panels';
import { useLayoutEffect, useRef, useState } from 'react';
import { Save } from 'lucide-react';
import { useI18n } from '@/i18n/localeRuntime';
import { HttpError } from '@/services/httpBase';
import { hostApiClient } from '@/services/hostApiClient';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { PluginInstalledTabProps } from './PluginInstalledTab';

// Only refine a trailing manifest wildcard. A suffix is a concrete topic or path, never a pattern.
function childGrant(prefix: string, suffix: string) {
  if (!prefix || !suffix || !/^[A-Za-z0-9_-]+(?:[./][A-Za-z0-9_-]+)*$/.test(suffix)) return;
  if (!prefix.startsWith('route:') && suffix.includes('/')) return;
  return prefix + suffix;
}

function explain(grant: string) {
  for (const action of ['event:request','event:subscribe','event:handle','event:publish','event:intercept',
    'route:register','tool:register','ui:view','ui:slot','ui:command','ui:client_module',
    'storage:kv:self','storage:journal:self','secret:self','llm:use','llm:bind','network:public_https',
    'sandbox:exec','sandbox:provider:bind','session:delegate:management','process:acp','sandbox:duplex']) {
    if (grant === action || grant.startsWith(action + ':')) return 'plugin.purpose.' + action;
  }
  return '';
}

function rejection(error: unknown) {
  if (!(error instanceof HttpError)) return;
  let code: unknown;
  let index: unknown;
  try { ({error:code,grant_index:index} = JSON.parse(error.bodyText)); } catch { /* No raw error text in UI. */ }
  if (error.status === 409 && (code === 'plugin_manager/revision_conflict' ||
    error.failure?.code === 'PATCH_REVISION_CONFLICT')) return {kind:'conflict'} as const;
  if (error.status === 400 && code === 'plugin_manager/undeclared_grant') {
    return {kind:'invalid',index:typeof index === 'number' && Number.isInteger(index) ? index : -1} as const;
  }
  if ([400,401,403,404,422].includes(error.status)) return {kind:'denied'} as const;
}

export function PluginGrantsEditor({ plugin, revision, onSave, close }: {
  plugin: InstalledPluginDto;
  revision: number;
  onSave: PluginInstalledTabProps['onUpdatePermissions'];
  close: () => void;
}) {
  const { t } = useI18n();
  // Background task polling must never advance the base of an open authorization draft.
  const [base, setBase] = useState({grants: plugin.permissions_granted, revision});
  const [draft, setDraft] = useState(base.grants);
  const [custom, setCustom] = useState('');
  const [busy, setBusy] = useState(false);
  const panel = usePanel('plugins:installed',false);
  const issue = 'grants:' + plugin.id;
  const [verify, setVerify] = useState<'unknown'|'conflict'>();
  const [invalid,setInvalid] = useState<string[]>([]);
  const [denied,setDenied] = useState(false);
  const posting = useRef(false);
  const verifying = useRef(false);
  const mounted = useRef(false);
  // While open, only the editor can merge this draft. On dismissal retain
  // just the target and a safe label, never the changed permissions.
  useLayoutEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      if (verifying.current) panel.report(issue,'notice.checkChange',plugin.name);
    };
  },[panel,issue,plugin.name]);
  const [review, setReview] = useState(false);
  const removed = base.grants.filter(p => !draft.includes(p));
  const added = draft.filter(p => !base.grants.includes(p));
  const known = [...new Set([...plugin.permissions_required, ...(plugin.permissions_optional ?? []), ...base.grants, ...draft])];

  const prefixes = [...new Set([...plugin.permissions_required, ...(plugin.permissions_optional ?? [])]
    .filter(p => p.length > 1 && p.endsWith('*') && p.indexOf('*') === p.length - 1)
    .map(p => p.slice(0,-1)))];
  const [chosen, setChosen] = useState('');
  const prefix = prefixes.includes(chosen) ? chosen : prefixes[0] ?? '';
  const child = childGrant(prefix,custom);

  async function save() {
    if (verify || busy || posting.current || invalid.length) return;
    posting.current = true;
    setDenied(false);
    setBusy(true);
    try {
      await onSave(plugin.id, draft, base.revision);
      verifying.current = false;
      panel.resolve(issue);
      if (mounted.current) close();
    } catch (error) {
      const rejected = rejection(error);
      setReview(false);
      if (rejected?.kind === 'invalid') {
        const grant = draft[rejected.index];
        setInvalid(grant ? [grant] : added.length ? added : draft);
      } else if (rejected?.kind === 'denied') setDenied(true);
      else if (rejected?.kind === 'conflict') setVerify('conflict');
      else {
        verifying.current = true;
        if (!mounted.current) panel.report(issue,'notice.checkChange',plugin.name);
        setVerify('unknown');
        if (mounted.current) await reload(false,true);
      }
    } finally { posting.current = false; setBusy(false); }
  }

  const [observed,setObserved] = useState<string[]>();
  const [readFailed,setReadFailed] = useState(false);
  async function reload(merge: boolean, checking = verify === 'unknown') {
    setBusy(true);
    setReadFailed(false);
    try {
      const next = await hostApiClient.getPluginsOverview();
      const grants = next.plugins.find(p => p.id === plugin.id)?.permissions_granted;
      if (!mounted.current) return;
      if (!grants || next.patchRevision == null) { setReadFailed(true); return; }
      if (checking) {
        const saved = grants.length === draft.length && grants.every(grant => draft.includes(grant));
        if (saved) {
          verifying.current = false;
          panel.resolve(issue);
          panel.remember('common.saved',plugin.name);
          close();
          return;
        }
        // Preserve the draft while the current permissions differ. Never resubmit automatically.
        setObserved(grants);
        return;
      }
      setBase({grants, revision:next.patchRevision});
      setDraft(merge ? [...new Set([...grants.filter(p => !removed.includes(p)), ...added])] : grants);
      verifying.current = false;
      panel.resolve(issue);
      setVerify(undefined);
      setReview(merge);
      setCustom('');
    } catch { setReadFailed(true); }
    finally { setBusy(false); }
  }

  return <fieldset className="plugin-grants" disabled={busy} data-testid={'perms-editor-' + plugin.id}>
    <legend>{t('settings.permissions')}</legend>
    <div className="plugin-summary">
      {known.map(p => <label className="mono" key={p}>
        <input type="checkbox" checked={draft.includes(p)} aria-invalid={invalid.includes(p)} disabled={!!verify}
          onChange={() => {
            setInvalid(invalid.filter(grant => grant !== p));
            setDenied(false);
            setDraft(draft.includes(p) ? draft.filter(grant => grant !== p) : [...draft, p]);
          }} />
        {p === 'ui:notify' ? t('notice.grant') : explain(p) ? t(explain(p)) + ' · ' + p : p}
      </label>)}
    </div>
    {!!prefix && !verify && <div className="plugin-summary">
      {prefixes.length > 1 ? <select className="select-input" aria-label={t('plugin.prefix')}
        value={prefix} onChange={e => {setChosen(e.target.value); setCustom('');}}>
        {prefixes.map(p => <option key={p} value={p}>{p}</option>)}
      </select> : <code>{prefix}</code>}
      <input aria-label={t('plugin.installedTab.addGrant', { id: plugin.id })} className="text-input mono"
        aria-invalid={!!custom && !child} placeholder={t('plugin.suffix')}
        value={custom} onChange={e => setCustom(e.target.value)} />
      <button type="button" className="btn ghost sm" disabled={!child || draft.includes(child)} onClick={() => {
        if (child && !draft.includes(child)) {
          // Narrowing an enabled parent must actually remove its broad authority.
          setDraft([...draft.filter(p => p !== prefix + '*'), child]);
          setInvalid(invalid.filter(p => p !== prefix + '*'));
          setCustom('');
        }
      }}>{t('plugin.add')}</button>
      {custom && !child && <span role="alert">{t('plugin.badSuffix')}</span>}
      {child && <span>{t(draft.includes(prefix + '*') ? 'plugin.narrowGrant' : 'plugin.scopeGrant',{grant:child})}</span>}
    </div>}
    {!!invalid.length && <p role="alert">{t('plugin.undeclared',{grant:invalid.join(', ')})}</p>}
    {denied && <p role="alert">{t('plugin.grantsDenied')}</p>}
    {!!removed.length && <span>{t('plugin.revoking')} {removed.join(', ')}</span>}
    {verify && <div className="host-issue" role="alert">
      <p>{t(verify === 'conflict' ? 'settings.conflict' : 'settings.checkSave')}</p>
      {verify === 'conflict' ? <>
        <button className="btn sm" onClick={() => void reload(true)}>{t('settings.merge')}</button>
        <button className="btn sm" onClick={() => void reload(false)}>{t('settings.discard')}</button>
      </> : <>
        {observed && <p>{t('plugin.currentGrants',{grants:observed.join(', ') || '–'})}</p>}
        <button className="btn sm" onClick={() => void reload(false)}>{t('plugin.checkGrants')}</button>
      </>}
      {readFailed && <p>{t('plugin.grantsReadFailed')}</p>}
    </div>}
    {review && <p>{t('settings.review')}</p>}
    <div className="plugin-summary">
      <button type="button" className="btn primary sm" disabled={!!verify || !!custom || !!invalid.length} onClick={() => void save()}>
        <Save size={12} />{t('plugin.savePermissions')}
      </button>
      <button className="btn ghost sm" onClick={close}>{t('common.cancel')}</button>
    </div>
  </fieldset>;
}
