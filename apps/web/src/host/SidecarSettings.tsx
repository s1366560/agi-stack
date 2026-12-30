import { useEffect, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { SidecarStatusDto } from '@/generated/SidecarStatusDto';
import type { SidecarServerDto } from '@/generated/SidecarServerDto';
import { useI18n } from '@/i18n/localeRuntime';

export function PresetField({ name, label, options, value, change }: {
  name:string; label:string; options:Record<string,string>; value:string; change:(value:string)=>void;
}) {
  const {t} = useI18n();
  const [editing,setEditing] = useState(false);
  const custom = editing || !Object.hasOwn(options,value);
  return <>
    <select className="select-input" aria-label={label} data-setting={name}
      value={custom ? '__custom__' : value} onChange={e => {
        const next = e.target.value;
        setEditing(next === '__custom__');
        if (next !== '__custom__') change(next);
      }}>
      {Object.entries(options).map(([id,text]) => <option key={id} value={id}>{text}</option>)}
      <option value="__custom__">{t('settings.customChoice')}</option>
    </select>
    {custom && <input className="text-input" value={value} spellCheck={false}
      aria-label={t('settings.customField',{label})} onChange={e => change(e.target.value)}/>}
  </>;
}

// The manifest opts into the standard read-only status route. It can never supply a URL,
// choose another plugin, or use settings values as headers, query parameters or credentials.
export function SidecarStatus({ routes, saving, revision, onNeedsProgram }: {
  onNeedsProgram?: (needed:boolean)=>void;
  routes: Pick<PluginUiSdk['routes'],'fetch'>; saving:boolean; revision?:number;
}) {
  const {t} = useI18n();
  const [server,setServer] = useState<SidecarServerDto | null>();
  const [attempt,retry] = useState(0);
  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    setServer(undefined);
    const read = async (remaining:number) => {
      try {
        const result = await routes.fetch<SidecarStatusDto>('/status',{
          method:'GET',cache:'no-store',signal:controller.signal,
        });
        if (controller.signal.aborted) return;
        const first = result?.mode === 'mcp_sidecar' && Array.isArray(result.servers) ? result.servers[0] : null;
        if (first?.error === 'reconnecting' && remaining > 0) {
          timer=setTimeout(() => void read(remaining-1),350);
        } else setServer(first ?? null);
      } catch { if (!controller.signal.aborted) setServer(null); }
    };
    if (!saving) void read(3);
    return () => {controller.abort(); clearTimeout(timer);};
  },[routes,saving,revision,attempt]);
  const active = server?.program_status;
  const needsProgram = active?.state === 'missing_program' || active?.state === 'command_required';
  useEffect(()=>onNeedsProgram?.(needsProgram),[onNeedsProgram,needsProgram]);
  function summary() {
    if (server === undefined) return t('settings.programChecking');
    if (server?.error === 'indexing') return t('settings.programIndexing');
    if (server?.error === 'reconnecting') return t('settings.sidecarReconnecting');
    if (server?.error === 'workspace_unavailable' || active?.state === 'workspace_unavailable')
      return t('settings.programWorkspace');
    if (server?.error === 'program_override_denied') return t('settings.programOverride');
    const language = typeof active?.language === 'string' ? active.language : '';
    const executable = typeof active?.executable === 'string' ? active.executable : '';
    switch(active?.state) {
      case 'selected': if (server?.connected) return t('settings.programSelected',{language,executable}); break;
      case 'no_project': return t('settings.programProject');
      case 'missing_program': return t('settings.programMissing',{language,executable});
      case 'command_required': return t('settings.programCommand',{language});
      case 'language_required': return t('settings.programLanguage',{executable});
    }
    if (server?.connected === false) return t('settings.sidecarDisconnected');
    if (server?.connected === true && !active && Number.isSafeInteger(server.tool_count) && server.tool_count >= 0)
      return t('settings.sidecarConnected',{count:server.tool_count});
    return t('settings.programUnavailable');
  }
  return <div style={{display:'flex',alignItems:'center',gap:8,flexWrap:'wrap'}}>
    <span role="status">{summary()}</span>
    <button type="button" className="btn ghost sm" disabled={server===undefined}
      onClick={() => retry(value => value+1)}>{t('settings.programCheck')}</button>
  </div>;
}
