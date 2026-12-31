import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Monitor, MousePointer2, RefreshCw } from 'lucide-react';
import { AutomationControls, useI18n, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CuaStatusDto } from '@agistack/cua-contracts/generated/CuaStatusDto';
import type { CuaSystemPermissionStateDto } from '@agistack/cua-contracts/generated/CuaSystemPermissionStateDto';
import { fetchCuaStatus, fetchSystemPermissions, resetCuaInput } from './cuaApi';
import { translateCua, type CuaI18nKey } from './locale';

export interface CuaLiveTabProps {
  sdk: PluginUiSdk;
}

export function CuaLiveTab({ sdk }: CuaLiveTabProps): React.JSX.Element {
  const { capabilityGeneration, sessionId } = usePluginScope(sdk);
  return <DeviceStatus key={JSON.stringify([capabilityGeneration,sessionId])} sdk={sdk}/>;
}

function DeviceStatus({sdk}: CuaLiveTabProps) {
  const { locale: scopeLocale, sessionId } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const tr = (key: CuaI18nKey) => translateCua(key, activeLocale, t);

  const [status, setStatus] = useState<CuaStatusDto | null>(null);
  const [grants, setGrants] = useState<CuaSystemPermissionStateDto | null>();
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(false);

  const [resetting, setResetting] = useState(false);
  const [failedReset, setFailedReset] = useState<string | null>(null);
  const generation = useRef(0);
  const permissionGeneration = useRef(0);
  const [loadedSession, setLoadedSession] = useState<string | null>(null);
  const panel = useRef<HTMLDivElement>(null);
  const loadStatus = useCallback(async (quiet = false) => {
    const request = ++generation.current;
    // Poll only session input. Inspect system grants on entry or an explicit refresh.
    if (!quiet) {
      setLoading(true);
      const permission = ++permissionGeneration.current;
      void fetchSystemPermissions(sdk).then(next => {
        if (permission === permissionGeneration.current) {
          setGrants(typeof next?.platform === 'string' ? next : null);
        }
      }).catch(() => {
        if (permission === permissionGeneration.current) setGrants(null);
      });
    }
    try {
      const next = await fetchCuaStatus(sdk, sessionId);
      if (request !== generation.current) return;
      if (typeof next?.connected !== 'boolean') throw Error();
      setLoadedSession(sessionId ?? null);
      setStatus(next);
      setError(false);
    } catch {
      if (request !== generation.current) return;
      setStatus(null);
      setError(true);
    } finally {
      if (request === generation.current) setLoading(false);
    }
  }, [sdk, sessionId]);

  useEffect(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const update = async (initial = false) => {
      if (initial || (!document.hidden && panel.current?.getClientRects().length)) {
        await loadStatus(!initial);
      }
      if (!stopped && sessionId) timer = setTimeout(() => void update(), 1000);
    };
    void update(true);
    const refresh = () => { if (!document.hidden) void loadStatus(); };
    window.addEventListener('focus',refresh);
    document.addEventListener('visibilitychange',refresh);
    return () => {
      window.removeEventListener('focus',refresh);
      document.removeEventListener('visibilitychange',refresh);
      permissionGeneration.current++;
      stopped = true;
      clearTimeout(timer);
      generation.current++;
    };
  }, [loadStatus, sessionId]);

  const reset = async () => {
    if (!sessionId || resetting) return;
    setResetting(true);
    setFailedReset(null);
    try {
      await resetCuaInput(sdk, sessionId);
      if (sdk.scope.getSnapshot().sessionId === sessionId) await loadStatus();
    } catch {
      setFailedReset(sessionId);
    } finally {
      setResetting(false);
    }
  };

  const input = sessionId && loadedSession === sessionId ? status?.input : undefined;
  const point = input?.pointer;
  const effect = input?.effect === 'matched' ? 'cua.live.matched'
    : input?.effect === 'unchanged' ? 'cua.live.unchanged' : 'cua.live.unverified';

  const missing: string[] = [];
  if (grants === null) missing.push(tr('cua.systemLoadFailed'));
  if (grants?.platform === 'unsupported') missing.push(tr('cua.unsupportedDesktopHint'));
  else if (grants?.helper_available === false) missing.push(tr('cua.helperConnectionFailed'));
  else if (grants) {
    if (grants.desktop_locked) missing.push(tr('cua.live.unlock'));
    if (grants.capture_available === false) missing.push(tr('cua.live.captureUnavailable'));
    if (grants.supports_system_input === false) missing.push(tr('cua.live.noInput'));
    if (grants.platform === 'darwin') {
      for (const key of ['accessibility','screen_recording'] as const) {
        const permission = grants[key];
        if (permission === 'granted') continue;
        const state = permission === 'denied' || permission === 'not_determined' ? permission : 'unknown';
        missing.push(tr(`cua.perm.${key}`) + ' · ' + tr(`cua.status.${state}`));
      }
    }
  }
  const canInspect = (missing.length > 0 || status?.system_input_blocked === true) &&
    grants?.platform !== 'unsupported' && typeof sdk.ui?.navigate === 'function';

  return (
    <div
      ref={panel}
      data-testid="cua-live-tab"
      style={{ display: 'flex', flexDirection: 'column', gap: 12, padding: 12 }}
    >
      <div
        style={{
          display: 'flex',
          justifyContent: 'space-between',
          alignItems: 'center',
          gap: 8,
          flexWrap: 'wrap',
        }}
      >
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
          <Monitor size={16} />
          <strong>{tr('cua.live.title')}</strong>
          <span className={status?.connected ? 'pill ok' : 'pill'}>
            {typeof status?.connected === 'boolean'
              ? status.connected ? tr('cua.live.connected') : tr('cua.live.disconnected')
              : tr('cua.status.unknown')}
          </span>
        </div>

        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
          <button
            type="button"
            className="btn sm"
            disabled={loading}
            onClick={() => void loadStatus()}
          >
            <RefreshCw size={12} />
            {tr('cua.refresh')}
          </button>
        </div>
      </div>

      <AutomationControls sdk={sdk} target="cua" onChange={() => void loadStatus()} zh={activeLocale.startsWith('zh')} />

      <div className="cua-muted">{tr('cua.live.backgroundHint')}</div>
      {sessionId && status?.connected && (
        <button type="button" className="btn sm" disabled={resetting} onClick={() => void reset()}>
          {tr('cua.live.reset')}
        </button>
      )}
      {sessionId && failedReset === sessionId && (
        <div role="alert" className="cua-error-banner">{tr('cua.live.resetFailed')}</div>
      )}
      {input && (
        <section className="cua-last-input" data-testid="cua-last-input">
          <div className="cua-live-heading">
            <MousePointer2 size={15} aria-hidden />
            <strong>{tr('cua.live.action')}</strong>
            <span className="pill">{tr(input.system ? 'cua.live.system' : 'cua.live.background')}</span>
          </div>
          <strong>{input.application}</strong>
          <div><code>{input.method}</code> · {tr(effect)}</div>
          {point && (
            <div>
              {tr('cua.live.pointer')} ({point.x}, {point.y}) · {point.width} × {point.height}
              {input.overlay && <span> · {tr('cua.live.overlay')}</span>}
            </div>
          )}
          <div>{tr('cua.live.held')} · {input.held}</div>
          {input.uncertain && <div role="alert">{tr('cua.live.uncertain')}</div>}
        </section>
      )}

      {error && (
        <div role="alert" className="cua-error-banner">
          {tr('cua.live.readFailed')}
        </div>
      )}

      {missing.length > 0 && <section role="status">
        <strong>{tr('cua.systemPermissions')}</strong>
        {missing.map(item=><div key={item}>{item}</div>)}
      </section>}
      {canInspect && <button className="btn sm" type="button"
        onClick={()=>sdk.ui.navigate('agistack.cua:computer-use')}>{tr('cua.checkPermissions')}</button>}
      {status && <>
      <div>
        {tr('cua.live.inputPolicyLabel')} · <strong>
          {typeof status.system_input_blocked !== 'boolean' ? tr('cua.status.unknown')
            : status.system_input_blocked ? tr('cua.live.inputBlocked') : tr('cua.live.inputAllowed')}
        </strong>
      </div>
      <details><summary>{tr('cua.live.details')}</summary>
      <div
        className="mono"
        style={{
          display: 'flex',
          flexDirection: 'column',
          gap: 4,
          fontSize: 12,
          padding: 10,
          border: '1px solid var(--border-subtle)',
          borderRadius: 6,
          background: 'var(--bg-subcard)',
        }}
      >
        <div>
          {tr('cua.live.providerLabel')}:{' '}
          <strong>{status?.provider_name ?? tr('cua.providerNone')}</strong>
        </div>
        <div>
          {tr('cua.live.platformLabel')}: <strong>{status?.platform ?? 'unknown'}</strong>
        </div>
        <div>
          {tr('cua.live.activeSessionsLabel')}: <strong>{status?.active_sessions ?? '—'}</strong>
        </div>
      </div></details>
      </>}
    </div>
  );
}
