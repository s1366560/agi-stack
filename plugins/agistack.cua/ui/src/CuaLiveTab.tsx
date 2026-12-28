import React, { useCallback, useEffect, useState } from 'react';
import { Monitor, RefreshCw } from 'lucide-react';
import { AutomationControls, useI18n, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CuaStatusDto } from '@agistack/cua-contracts/generated/CuaStatusDto';
import { fetchCuaStatus } from './cuaApi';
import { translateCua, type CuaI18nKey } from './locale';

export interface CuaLiveTabProps {
  sdk: PluginUiSdk;
}

export function CuaLiveTab({ sdk }: CuaLiveTabProps): React.JSX.Element {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const tr = (key: CuaI18nKey) => translateCua(key, activeLocale, t);

  const [status, setStatus] = useState<CuaStatusDto | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const loadStatus = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const next = await fetchCuaStatus(sdk);
      setStatus(next);
    } catch {
      setStatus(null);
      setError(activeLocale.startsWith('zh') ? '无法读取电脑状态，请刷新。' : 'Could not check the computer. Refresh to try again.');
    } finally {
      setLoading(false);
    }
  }, [sdk, activeLocale]);

  useEffect(() => {
    void loadStatus();
  }, [loadStatus]);

  return (
    <div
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

      <AutomationControls sdk={sdk} target="cua" onChange={loadStatus} zh={activeLocale.startsWith('zh')} />

      {error && (
        <div role="alert" className="cua-error-banner">
          {error}
        </div>
      )}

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
          {tr('cua.live.inputPolicyLabel')}:{' '}
          <strong>
            {typeof status?.system_input_blocked !== 'boolean' ? (activeLocale.startsWith('zh') ? '未知' : 'Unknown') : status.system_input_blocked ? tr('cua.live.inputBlocked') : tr('cua.live.inputAllowed')}
          </strong>
        </div>
        <div>
          {tr('cua.live.activeSessionsLabel')}: <strong>{status?.active_sessions ?? '—'}</strong>
        </div>
      </div>
    </div>
  );
}
