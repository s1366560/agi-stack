import { useEffect, useRef, useState } from 'react';
import { AppWindow } from 'lucide-react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CuaApplicationCandidateDto as Candidate } from '@agistack/cua-contracts/generated/CuaApplicationCandidateDto';
import type { CuaApplicationDecision } from '@agistack/cua-contracts/generated/CuaApplicationDecision';
import type { CuaApplicationDecisionRequest } from '@agistack/cua-contracts/generated/CuaApplicationDecisionRequest';
import { translateCua } from './locale';
import type { CuaI18nKey } from './locale';

type Props = {
  sdk: PluginUiSdk;
  locale: string;
  platform: string;
  checked?: number;
  busy: boolean;
  onDecision: (request: CuaApplicationDecisionRequest) => Promise<void>;
};

export function refusal(error: unknown) {
  const response = error as {status?:number;failure?:{code?:string}} | null;
  switch (response?.failure?.code) {
    case 'INVALID_APP_ID': return 'invalid';
    case 'APP_TARGET_FORBIDDEN': return 'forbidden';
    case 'APP_NOT_AVAILABLE': case 'CATALOG_UNAVAILABLE': return 'gone';
    case 'DESKTOP_OWNER_REQUIRED': case 'LISTING_DISABLED': return 'denied';
  }
  if (response?.status === 400) return 'invalid';
  if ([401,403,404,422].includes(response?.status ?? 0)) return 'denied';
}

export function ApplicationDecisionEditor({ sdk, locale, platform, checked, busy, onDecision }: Props) {
  const { t } = useI18n();
  const zh = locale.startsWith('zh');
  const tr = (key: CuaI18nKey) => translateCua(key, locale, t);
  const [manual,setManual] = useState(false);
  const [query,setQuery] = useState('');
  const [open,setOpen] = useState(false);
  const [rows,setRows] = useState<Candidate[]>();
  const [chosen,setChosen] = useState<Candidate>();
  const [decision,setDecision] = useState<CuaApplicationDecision>();
  const [error,setError] = useState<ReturnType<typeof refusal> | 'unknown'>();
  const [restricted,setRestricted] = useState(false);
  const saving = useRef(false);
  const id = manual ? query.trim() : chosen?.id ?? '';
  const malformed = !!id && (id.length > 255 || !/^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/i.test(id));
  const disabled = busy || !id || malformed || error === 'unknown';
  const confirm = zh ? '确认决定' : 'Confirm decision';
  const processBound = platform === 'linux' || platform === 'windows';
  const idLabel = tr(processBound ? 'cua.applicationIdLabel' : 'cua.bundleIdLabel');
  const search = zh ? '搜索运行中的应用' : 'Search running apps';
  const messages = {
    invalid: zh ? '应用标识格式不正确，请输入完整的应用 ID。' : 'Invalid application ID. Enter the full application ID.',
    forbidden: zh ? '此应用不允许电脑操作，未更改授权。' : 'Computer Use cannot control this app. Permission unchanged.',
    denied: zh ? '无权更改应用授权，请在本机桌面客户端检查管理权限。' : 'Permission unchanged. Check management access on this desktop.',
    gone: zh ? '无法确认该应用仍在运行，未更改授权。请重新搜索。' : 'Cannot verify the running app. Permission unchanged. Search again.',
    unknown: zh ? '尚未确认应用授权结果，请刷新列表后再决定。' : 'Application permission unconfirmed. Refresh the list before deciding again.',
  };
  function edit(value:string) {
    setQuery(value);
    setOpen(!manual);
    setChosen(undefined);
    setDecision(undefined);
    setError(undefined);
    setRows(undefined);
  }
  useEffect(() => {
    setError(previous => previous === 'unknown' ? undefined : previous);
  },[checked]);
  useEffect(() => {
    if (!open || manual || chosen) return;
    let current = true;
    setRestricted(false);
    const timer = setTimeout(() => {
      void sdk.routes.fetch<Candidate[]>('/access/catalog?q=' + encodeURIComponent(query.trim()))
        .then(options => { if (current) setRows(options); },
          () => { if (current) setRestricted(true); });
    },query ? 180 : 0);
    return () => { current = false; clearTimeout(timer); };
  },[sdk,manual,query,open,chosen]);

  async function save() {
    if (disabled || saving.current || !decision) return;
    saving.current = true;
    setDecision(undefined);
    setError(undefined);
    try {
      await onDecision({id,decision,...(chosen ? {from_catalog:true} : {})});
      edit('');
      setOpen(false);
    } catch (error) {
      setError(refusal(error) ?? 'unknown');
    } finally { saving.current = false; }
  }
  const reason = malformed ? 'invalid' : error;
  return <div className="cua-decision-editor">
    <div className="cua-decision-actions">
      <label>{manual ? idLabel : search}
        <input type={manual ? 'text':'search'} autoComplete="off" autoCapitalize="off" spellCheck={false}
          placeholder={manual ? (processBound ? idLabel : 'com.example.Editor') : zh ? '名称或应用 ID' : 'Name or application ID'}
          value={query} maxLength={255} disabled={busy} onFocus={() => {if (!manual && !chosen) setOpen(true);}}
          onChange={e => edit(e.target.value)} onKeyDown={e => {if(e.key==='Escape')setOpen(false);}}/>
      </label>
      <button type="button" disabled={busy} onClick={() => {edit('');setOpen(false);setManual(!manual);}}>
        {manual ? search : zh ? '手动输入 ID' : 'Enter ID manually'}
      </button>
    </div>
    {open && !manual && !chosen && <div className="cua-app-picker" aria-live="polite">
      {restricted ? <span>{zh ? '无法查询应用，请检查本机桌面访问权限和助手状态，或手动输入 ID。' :
        'App search requires local desktop access and a running helper. You can enter an ID manually.'}</span>
        : !rows ? (zh ? '正在查找应用…' : 'Finding apps…')
        : !rows.length ? (zh ? '没有可选应用。请先打开应用，再重新搜索。' : 'No eligible app. Open the app and search again.')
        : rows.map(row => <button type="button" key={row.id} onClick={() => {
          setChosen(row);setOpen(false);setError(undefined);setQuery(row.app_name);
        }}>
          {row.icon_data_url ? <img src={row.icon_data_url} alt="" width={20} height={20}/> : <AppWindow size={18}/>}
          {row.app_name} <code>{row.id}</code>
        </button>)}
      {rows?.length === 16 && <small>{zh ? '请补充名称或 ID 缩小范围。' : 'Refine the name or ID for more results.'}</small>}
    </div>}
    {chosen && !decision && <div className="cua-decision-actions">
      <span>{chosen.app_name} · <code>{chosen.id}</code></span>
      <button type="button" disabled={busy} onClick={() => edit(query)}>{zh ? '更换应用' : 'Change app'}</button>
    </div>}
    {decision ? <div role="group" aria-label={confirm}>
      <p>{tr(decision === 'always_allow' ? 'cua.alwaysAllow' : 'cua.alwaysDeny')} · {chosen?.app_name} <code>{id}</code></p>
      <p>{tr('cua.decisionHint')}</p>
      <div className="cua-decision-actions">
        <button type="button" onClick={() => setDecision(undefined)}>{zh ? '取消' : 'Cancel'}</button>
        <button type="button" disabled={disabled} onClick={() => void save()}>{confirm}</button>
      </div>
    </div> : (manual || chosen) && <div className="cua-decision-actions">
      <button type="button" disabled={disabled} onClick={() => setDecision('always_allow')}>{tr('cua.alwaysAllow')}</button>
      <button type="button" disabled={disabled} onClick={() => setDecision('always_deny')}>{tr('cua.alwaysDeny')}</button>
    </div>}
    {reason && <div role="alert" className="cua-error-banner">{messages[reason]}</div>}
  </div>;
}
