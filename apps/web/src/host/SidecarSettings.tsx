import { useEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { SidecarStatusDto } from '@/generated/SidecarStatusDto';
import type { SidecarServerDto } from '@/generated/SidecarServerDto';
import { PLUGIN_IDS } from '@/services/httpBase';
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

export type SidecarRoutes = Pick<PluginUiSdk['routes'],'fetch'>;
type Diagnosis = {
  state: 'checking' | 'setup' | 'error' | 'ready';
  detail: string;
};

function diagnose(t: ReturnType<typeof useI18n>['t'], pluginId:string,
  server: SidecarServerDto | null | undefined): Diagnosis {
  const active = server?.program_status;
  const setup = (detail:string):Diagnosis => ({state:'setup',detail});
  const error = (detail:string):Diagnosis => ({state:'error',detail});
  if (server === undefined) return {state:'checking',detail:t('settings.programChecking')};
  if (!server) return error(t('settings.programUnavailable'));
  if (server.error === 'reconnecting') return {state:'checking',detail:t('settings.sidecarReconnecting')};
  if (server.error === 'indexing') return {state:'checking',detail:t('settings.programIndexing')};
  if (server.error === 'permission_denied') return error(t('settings.sidecarDenied'));
  if (server.error === 'workspace_unavailable' || active?.state === 'workspace_unavailable')
    return setup(t('settings.programWorkspace'));
  if (server.error === 'program_override_denied') return setup(t('settings.programOverride'));
  if (server.error === 'browser_unavailable') return setup(t('settings.sidecarChrome'));
  const language = typeof active?.language === 'string' ? active.language : '';
  const executable = typeof active?.executable === 'string' ? active.executable : '';
  switch (active?.state) {
    case 'no_project': return setup(t('settings.programProject'));
    case 'missing_program': return setup(t('settings.programMissing',{language,executable}));
    case 'command_required': return setup(t('settings.programCommand',{language}));
    case 'language_required': return setup(t('settings.programLanguage',{executable}));
  }
  if (server.error === 'no_tools' || (server.connected && !server.error && server.tool_count === 0))
    return setup(t('settings.sidecarNoTools'));
  if (server.connected === false || server.error) {
    return error(t(pluginId === PLUGIN_IDS.BROWSER ? 'settings.sidecarBridge' : 'settings.sidecarDisconnected'));
  }
  if (server.connected !== true || !Number.isSafeInteger(server.tool_count) || server.tool_count <= 0 ||
      (active && active.state !== 'selected')) return error(t('settings.programUnavailable'));
  const count = server.tool_count;
  const tools = t(count === 1 ? 'settings.sidecarConnectedOne' : 'settings.sidecarConnected', {count});
  return {state:'ready', detail:active ? tools + ' · ' + t('settings.programSelected',{language,executable}) : tools};
}

// Always read the live status after a reconnect. Never infer tool availability
// from an enabled plugin, a successful POST or a selected language server.
export function SidecarStatus({ pluginId, routes, saving, revision, canReconnect, onConfigure, onNeedsProgram }: {
  pluginId:string; routes:SidecarRoutes; saving:boolean; revision?:number; canReconnect?:boolean;
  onConfigure?: () => void; onNeedsProgram?: (needed:boolean) => void;
}) {
  const {t} = useI18n();
  const [server,setServer] = useState<SidecarServerDto | null>();
  const [failed,setFailed] = useState(false);
  const check = useRef<(repair:boolean) => void>(undefined);
  useEffect(() => {
    const controller = new AbortController();
    const {signal} = controller;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let busy = false;
    const read = async (remaining:number) => {
      try {
        const result = await routes.fetch<SidecarStatusDto>('/status',{method:'GET',cache:'no-store',signal});
        if (signal.aborted) return;
        const first = result?.mode === 'mcp_sidecar' && result.mounted !== false && Array.isArray(result.servers)
          ? result.servers[0] : null;
        if (first?.error === 'reconnecting' && remaining > 0) {
          timer = setTimeout(() => void read(remaining-1),350);
          return;
        }
        setServer(first?.connected && result.connected === false ? null : first ?? null);
      } catch { if (!signal.aborted) setServer(null); }
      busy = false;
    };
    const run = async (repair:boolean) => {
      if (busy || signal.aborted) return;
      busy = true;
      setServer(undefined);
      setFailed(false);
      if (repair) {
        try {
          await routes.fetch('/reconnect',{method:'POST',headers:{'Content-Type':'application/json'},body:'{}',signal});
        } catch {
          if (!signal.aborted) setFailed(true);
        }
      }
      if (!signal.aborted) await read(3);
    };
    if (saving) setServer(undefined);
    else {
      check.current = run;
      void run(false);
    }
    return () => { controller.abort(); clearTimeout(timer); check.current=undefined; };
  }, [routes,saving,revision]);
  const state = server?.program_status?.state;
  const needsProgram = state === 'missing_program' || state === 'command_required';
  useEffect(()=>onNeedsProgram?.(needsProgram),[onNeedsProgram,needsProgram]);
  const result = diagnose(t,pluginId,server);
  const ready = result.state === 'ready';
  const repair = !!canReconnect && !ready && result.state !== 'checking' && !!server &&
    server.retryable === true && server.error !== 'permission_denied';
  const tone = ready ? 'ok' : result.state === 'setup' ? 'warn' : 'err';
  const action = t(repair ? 'settings.sidecarReconnect' : 'settings.programCheck');
  return <div className="plugin-summary" style={{marginBlock:8,fontSize:12}}
    data-testid={'sidecar-status-' + pluginId} data-state={result.state}>
    <span role="status" style={{flex:'1 1 220px'}}>
      {result.state !== 'checking' && <span className={'pill '+tone} style={{marginInlineEnd:6}}>
        {t(ready ? 'settings.sidecarReady' : result.state === 'setup' ? 'settings.sidecarSetup' : 'settings.sidecarError')}
      </span>}
      <span>{result.detail}</span>
      {failed && server !== undefined && !ready && <span> {t('settings.sidecarRepairFailed')}</span>}
    </span>
    <button type="button" className="btn ghost sm" disabled={server===undefined || saving}
      onClick={() => check.current?.(repair)}>{action}</button>
    {!ready && server !== undefined && onConfigure && <button type="button" className="btn sm"
      onClick={onConfigure}>{t('settings.configure')}</button>}
  </div>;
}
