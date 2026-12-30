import type React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { Globe, RefreshCw } from 'lucide-react';
import { AutomationControls, useI18n, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { SidecarStatusDto } from '@agistack/plugin-contracts/generated/SidecarStatusDto';
import { translateBrowser, type BrowserI18nKey } from './locale';

export interface BrowserLiveTabProps {
  sdk: PluginUiSdk;
  open?: () => void;
}

export function BrowserLiveTab(props: BrowserLiveTabProps): React.JSX.Element {
  const {capabilityGeneration,sessionId} = usePluginScope(props.sdk);
  return <BrowserStatus key={JSON.stringify([capabilityGeneration,sessionId])} {...props}/>;
}

// A legacy provider can include a snapshot. Never fetch a remote image or
// display a private bridge address, session ID, or full page URL here.
function preview(status: SidecarStatusDto | null) {
  if (status?.connected !== true || !('preview_data_url' in status)) return;
  const url = status.preview_data_url;
  if (typeof url === 'string' && url.length < 8_000_000 &&
      /^data:image\/(png|jpeg|webp);base64,[a-zA-Z0-9+/]+=*$/.test(url)) return url;
}

function BrowserStatus({sdk, open}: BrowserLiveTabProps) {
  const { t, locale: hostLocale } = useI18n();
  const {locale: scopeLocale} = usePluginScope(sdk);
  const locale = scopeLocale || hostLocale;
  const tr = (key: BrowserI18nKey, params?: Record<string,number>) => translateBrowser(key, locale, t, params);
  const [status, setStatus] = useState<SidecarStatusDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [error,setError] = useState(false);
  const [broken,setBroken] = useState(false);
  const serial = useRef(0);
  const inFlight = useRef(false);
  const loadStatus = useCallback(async (silent = false) => {
    if (silent && inFlight.current) return;
    inFlight.current = true;
    const token = ++serial.current;
    if (!silent) {
      setLoading(true);
      setError(false);
      setStatus(null);
    }
    try {
      const data = await sdk.routes.fetch<SidecarStatusDto>('/status', {cache:'no-store'});
      if (token !== serial.current) return;
      if (typeof data?.connected !== 'boolean') throw Error();
      setBroken(false);
      setError(false);
      setStatus(data);
    } catch {
      if (token === serial.current) setError(true);
    } finally {
      if (token === serial.current) {
        inFlight.current = false;
        setLoading(false);
      }
    }
  }, [sdk]);
  useEffect(() => {
    void loadStatus(false);
    const refresh = () => { if (!document.hidden) void loadStatus(false); };
    const timer = setInterval(() => {
      if (!document.hidden) void loadStatus(true);
    }, 10_000);
    window.addEventListener('focus', refresh);
    document.addEventListener('visibilitychange', refresh);
    return () => {
      ++serial.current;
      inFlight.current = false;
      clearInterval(timer);
      window.removeEventListener('focus', refresh);
      document.removeEventListener('visibilitychange', refresh);
    };
  }, [loadStatus]);
  const server = Array.isArray(status?.servers)
    ? status.servers.find(s=>s?.name === status.mcp_server) ?? status.servers[0] : undefined;
  const image = !broken && preview(status);
  return <div data-testid="browser-live-tab" style={{display:'grid',gap:12,padding:12}}>
    <div style={{display:'flex',alignItems:'center',gap:8,flexWrap:'wrap'}}>
      <Globe size={16}/>
      <strong>{tr('browser.live.title')}</strong>
      <span role="status" className={status?.connected ? 'pill ok' : 'pill'}>
        {tr(loading ? 'browser.live.checking' : !status ? 'browser.live.unknown' :
          status.connected ? 'browser.live.connected' : 'browser.live.disconnected')}
      </span>
      <button type="button" className="btn sm" disabled={loading} onClick={()=>void loadStatus()}>
        <RefreshCw size={12}/>{tr('browser.live.refresh')}
      </button>
    </div>
    <AutomationControls sdk={sdk} target="browser" onChange={loadStatus} zh={locale.startsWith('zh')}/>
    {error && <div role="alert">{tr('browser.live.statusUnavailable')}</div>}
    {status?.connected && server?.connected && Number.isSafeInteger(server.tool_count) && server.tool_count >= 0 &&
      <div>{tr('browser.live.tools',{count:server.tool_count})}</div>}
    {status?.connected === false && <div>{tr('browser.live.checkBridge')}</div>}
    {open && (error || status?.connected === false) &&
      <button type="button" className="btn sm" onClick={open}>{tr('browser.live.settings')}</button>}
    {image && <img src={image} alt={tr('browser.live.previewAlt')} onError={()=>setBroken(true)}
      style={{width:'100%',height:'auto',borderRadius:8}}/>}
  </div>;
}
