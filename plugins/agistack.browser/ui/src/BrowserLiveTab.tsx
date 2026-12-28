import React, { useCallback, useEffect, useState } from 'react';
import { Globe, RefreshCw } from 'lucide-react';
import { AutomationControls, useI18n, usePluginScope, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { translateBrowser, type BrowserI18nKey } from './locale';

interface BrowserStatusResponse {
  connected?: boolean;
  mounted?: boolean;
  bridge_url?: string;
  current_url?: string;
  page_title?: string;
  preview_data_url?: string;
  mcp_server?: string;
  error?: string;
}

export interface BrowserLiveTabProps {
  sdk: PluginUiSdk;
}

export function BrowserLiveTab({ sdk }: BrowserLiveTabProps): React.JSX.Element {
  const { t, locale: hostLocale } = useI18n();
  const { sessionId, locale: scopeLocale } = usePluginScope(sdk);
  const locale = scopeLocale || hostLocale;
  const tr = (key: BrowserI18nKey) => translateBrowser(key, locale, t);

  const [status, setStatus] = useState<BrowserStatusResponse | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const loadStatus = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const data = await sdk.routes.fetch<BrowserStatusResponse>('/status');
      setStatus(data ?? null);
    } catch {
      setStatus(null);
      setError(tr('browser.live.statusUnavailable'));
    } finally {
      setLoading(false);
    }
  }, [sdk, locale, t]);

  useEffect(() => {
    void loadStatus();
  }, [loadStatus]);

  const connected = Boolean(status?.connected);

  return (
    <div
      data-testid="browser-live-tab"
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
          <Globe size={16} />
          <strong>{tr('browser.live.title')}</strong>
          <span className={connected ? 'pill ok' : 'pill'}>
            {typeof status?.connected === 'boolean'
              ? connected ? tr('browser.live.connected') : tr('browser.live.disconnected')
              : locale.startsWith('zh') ? '未知' : 'Unknown'}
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
            {tr('browser.live.refresh')}
          </button>
        </div>
      </div>
      <AutomationControls sdk={sdk} target="browser" onChange={loadStatus} zh={locale.startsWith('zh')} />

      {error && (
        <div role="alert" style={{ color: 'var(--danger-text)', fontSize: 12.5 }}>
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
          {tr('browser.live.sidecarStatus')}:{' '}
          <strong>{status?.mcp_server ?? '—'}</strong>
        </div>
        {status?.bridge_url && (
          <div>
            {tr('browser.live.bridgeUrl')}: <span>{status.bridge_url}</span>
          </div>
        )}
        <div>
          {tr('browser.live.sessionLabel')}:{' '}
          <span>{sessionId ?? tr('browser.live.noSession')}</span>
        </div>
        {status?.current_url && (
          <div style={{ color: 'var(--text-secondary)', wordBreak: 'break-all' }}>
            {status.page_title ? `${status.page_title} · ` : ''}
            {status.current_url}
          </div>
        )}
      </div>

      {status?.preview_data_url ? (
        <div
          style={{
            border: '1px solid var(--border-subtle)',
            borderRadius: 8,
            overflow: 'hidden',
            background: 'var(--bg-surface)',
          }}
        >
          <img
            src={status.preview_data_url}
            alt={tr('browser.live.previewAlt')}
            style={{ width: '100%', height: 'auto', display: 'block' }}
          />
        </div>
      ) : null}
    </div>
  );
}
