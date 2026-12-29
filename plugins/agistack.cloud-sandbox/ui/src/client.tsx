import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  Box,
  CheckCircle2,
  Pause,
  Play,
  RefreshCw,
  Trash2,
  XCircle,
} from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';
import { useI18n, useLocalDraft, usePluginScope } from '@agistack/plugin-ui-sdk';
import type { ClientUiContributions, PluginSettingsViewProps } from '@agistack/plugin-ui-sdk';
import type { CloudSandboxInstanceDto } from '@agistack/cloud-sandbox-contracts/generated/CloudSandboxInstanceDto';
import type { CloudSandboxStatusDto } from '@agistack/cloud-sandbox-contracts/generated/CloudSandboxStatusDto';
import type { SandboxProviderSummaryDto } from '@agistack/cloud-sandbox-contracts/generated/SandboxProviderSummaryDto';
import type { ConfigureCloudSandboxRequest } from '@agistack/cloud-sandbox-contracts/generated/ConfigureCloudSandboxRequest';
import type { TestCloudSandboxResponse } from '@agistack/cloud-sandbox-contracts/generated/TestCloudSandboxResponse';
import { en, translateCloudSandbox, zhCN } from './locale';
import { configurationBase, draftLabels, ordinary, readDraft } from './configurationDraft';
import type { Draft, DraftField } from './configurationDraft';
import type { CloudSandboxI18nKey } from './locale';

export function CloudSandboxSettingsView(props: PluginSettingsViewProps) {
  const principal = props.sdk.auth?.getPrincipal?.();
  const owner = JSON.stringify([principal?.tenant_id, principal?.project_id, principal?.user_id,
    principal?.role, principal?.permissions, principal?.auth_method]);
  return <CloudSandboxEditor key={owner} {...props} />;
}

function CloudSandboxEditor({
  sdk,
  registerCloseGuard,
  reportIssue,
}: PluginSettingsViewProps) {
  const { t, locale } = useI18n();
  const { locale: scopeLocale, capabilityGeneration } = usePluginScope(sdk);
  const effectiveLocale = scopeLocale || locale;
  const tr = (key: CloudSandboxI18nKey, params?: Record<string, string | number>) =>
    translateCloudSandbox(key, effectiveLocale, t, params);

  const [status, setStatus] = useState<CloudSandboxStatusDto | null>(null);
  const [providers, setProviders] = useState<SandboxProviderSummaryDto[]>([]);
  const [sandboxes, setSandboxes] = useState<CloudSandboxInstanceDto[]>([]);
  const form = useLocalDraft(sdk,'sandbox:configuration');
  const [comparison, setComparison] = useState<Draft | null>(null);
  const [startFresh, setStartFresh] = useState(false);
  const reviewing = !!comparison && !startFresh;
  const excluded = useRef(new Set<DraftField>());
  const edited = useRef(0);
  const keyVersion = useRef(0);
  const [activeProvider, setActiveProvider] = useState('cubesandbox');
  const [lifecycle, setLifecycle] = useState('per_session');
  const [allowTemporary, setAllowTemporary] = useState(false);
  const [persistenceMode, setPersistenceMode] = useState('ephemeral_local_dev');
  const [idleTimeout, setIdleTimeout] = useState(600);
  const [allowInternet, setAllowInternet] = useState(false);
  const [cubeApiUrl, setCubeApiUrl] = useState('http://127.0.0.1:3000');
  const [cubeDomain, setCubeDomain] = useState('cube.app');
  const [cubeProxyIp, setCubeProxyIp] = useState('');
  const [cubeProxyPort, setCubeProxyPort] = useState(80);
  const [cubeTemplate, setCubeTemplate] = useState('base');
  const [cubeApiKey, setCubeApiKey] = useState('');
  const [dockerImage, setDockerImage] = useState('agistack/execd:latest');
  const [saving, setSaving] = useState(false);
  const [testing, setTesting] = useState<'current'|'draft'|null>(null);
  const probeVersion = useRef(0);
  const [clearKey, setClearKey] = useState(false);
  const [testResult, setTestResult] = useState<TestCloudSandboxResponse | null>(null);
  const [pendingDestroy, setPendingDestroy] = useState<CloudSandboxInstanceDto | null>(null);
  const [error, setError] = useState<'read' | 'write' | 'test' | null>(null);
  const [loading, setLoading] = useState(true);
  const busy = loading || saving || testing !== null;
  const locked = !form.ready || !status || busy || error === 'write' || error === 'read';

  const request = useRef(0);
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  const unsaved = !!status && ((form.edited && !form.saved) || !!cubeApiKey || clearKey || excluded.current.size > 0);
  useLayoutEffect(() => {
    const register = registerCloseGuard as ((guard: () => boolean | string) => () => void) | undefined;
    return register?.(() => saving ? false : unsaved ? t('settings.leave') : true);
  }, [registerCloseGuard, saving, unsaved, t]);

  const loadAll = useCallback(async (version=0) => {
    const token = ++request.current;
    probeVersion.current++;
    setTesting(null);
    setTestResult(null);
    try {
      setLoading(true);
      const [st, provData, sbxData] = await Promise.all([
        sdk.routes.fetch<CloudSandboxStatusDto>('/status'),
        sdk.routes.fetch<{ providers?: SandboxProviderSummaryDto[] }>('/providers'),
        sdk.routes.fetch<{ sandboxes?: CloudSandboxInstanceDto[] }>('/sandboxes'),
      ]);
      if (token !== request.current) return;
      if (
        !st?.active_provider ||
        !Array.isArray(provData?.providers) ||
        !Array.isArray(sbxData?.sandboxes)
      ) {
        throw new Error('Incomplete sandbox status');
      }
      reportIssue?.('read', false);
      reportIssue?.('write', false);
      setError(null);
      setStatus(st);
      setAllowTemporary(false);
      if (edited.current === version) {
        setActiveProvider(st.active_provider);
        setLifecycle(st.lifecycle);
        setPersistenceMode(st.persistence_mode || 'ephemeral_local_dev');
        setIdleTimeout(Number(st.idle_timeout_secs));
        setAllowInternet(st.allow_internet_access);
        setCubeApiUrl(st.cubesandbox_api_url);
        setCubeDomain(st.cubesandbox_domain);
        setCubeProxyIp(st.cubesandbox_proxy_node_ip);
        setCubeProxyPort(st.cubesandbox_proxy_port);
        setCubeTemplate(st.cubesandbox_template_id);
        setDockerImage(st.docker_image);
      }
      setProviders(provData.providers);
      setSandboxes(sbxData.sandboxes);
      return st;
    } catch (error) {
      if (token !== request.current) return;
      if (error && typeof error === 'object' && 'status' in error &&
          (error.status === 401 || error.status === 403)) {
        setStatus(null);
        setProviders([]);
        setSandboxes([]);
        setPendingDestroy(null);
        keyVersion.current++;
        setCubeApiKey('');
        setClearKey(false);
      }
      reportIssue?.('read', true);
      setError((previous) => (previous === 'write' ? previous : 'read'));
    } finally {
      if (token === request.current) setLoading(false);
    }
  }, [sdk, reportIssue]);

  useEffect(() => {
    setPendingDestroy(null);
    void loadAll();
    return () => {
      request.current++;
      probeVersion.current++;
    };
  }, [loadAll, capabilityGeneration]);

  const restored = useRef(false);
  useLayoutEffect(() => {
    if (!status || !form.ready || restored.current) return;
    restored.current = true;
    if (!form.value || edited.current) return;
    const data = readDraft(form.value);
    if (!Object.keys(data).some(key => key in draftLabels)) return;
    // Older drafts did not include a baseline. Stamp them on their next edit.
    if (data.base !== undefined && (!data.base || data.base !== configurationBase(status))) {
      setComparison(data);
      return;
    }
    edited.current++;
    if (typeof data.activeProvider === 'string') setActiveProvider(data.activeProvider);
    if (typeof data.lifecycle === 'string') setLifecycle(data.lifecycle);
    if (typeof data.persistenceMode === 'string') setPersistenceMode(data.persistenceMode);
    if (typeof data.idleTimeout === 'number') setIdleTimeout(data.idleTimeout);
    if (typeof data.allowInternet === 'boolean') setAllowInternet(data.allowInternet);
    if (typeof data.cubeApiUrl === 'string') setCubeApiUrl(data.cubeApiUrl);
    if (typeof data.cubeDomain === 'string') setCubeDomain(data.cubeDomain);
    if (typeof data.cubeProxyIp === 'string') setCubeProxyIp(data.cubeProxyIp);
    if (typeof data.cubeProxyPort === 'number') setCubeProxyPort(data.cubeProxyPort);
    if (typeof data.cubeTemplate === 'string') setCubeTemplate(data.cubeTemplate);
    if (typeof data.dockerImage === 'string') setDockerImage(data.dockerImage);
  }, [status,form.ready,form.value]);

  function invalidateTest() {
    probeVersion.current++;
    setTesting(null);
    setTestResult(null);
    setError(error => error === 'test' ? null : error);
  }

  // Persist only edited, ordinary fields. The API key never enters the local draft.
  function change(field:DraftField,value:string|number|boolean) {
    if (!status || reviewing) return;
    edited.current++;
    invalidateTest();
    if (field === 'activeProvider' || field === 'persistenceMode') setAllowTemporary(false);
    if (field === 'cubeApiUrl' || field === 'activeProvider') {
      keyVersion.current++;
      setCubeApiKey('');
      setClearKey(false);
    }
    if (ordinary(value)) excluded.current.delete(field);
    else excluded.current.add(field);
    form.setValue(previous => {
      const values = comparison ? {} : readDraft(previous);
      return JSON.stringify({...values, base: values.base ?? configurationBase(status),
        [field]: ordinary(value) ? value : undefined});
    });
    setComparison(null);
  }
  const changedEndpoint = !!status?.cubesandbox_has_api_key &&
    status.cubesandbox_api_url.trim().replace(/\/+$/, '') !== cubeApiUrl.trim().replace(/\/+$/, '');
  const needsKey = changedEndpoint && !cubeApiKey.trim() && !clearKey;
  const invalidNumbers = !Number.isInteger(cubeProxyPort) || cubeProxyPort < 1 || cubeProxyPort > 65535
    || !Number.isInteger(idleTimeout) || idleTimeout < 30 || idleTimeout > 86400;
  // /status describes the current mode. Only /providers describes the selected draft target.
  const capabilities = providers.find((p) => p.provider_id === activeProvider)?.capabilities;
  const supportsDurable = capabilities?.supports_durable_workspace === true && capabilities.supports_volumes === true;
  const durable = persistenceMode === 'durable_volume';
  const storageConflict = durable && !supportsDurable;
  const downgrade = status?.persistence_mode === 'durable_volume' && !durable;
  const invalidDraft = reviewing || needsKey || invalidNumbers || storageConflict ||
    (downgrade && !allowTemporary) || (!durable && persistenceMode !== 'ephemeral_local_dev');
  const hasEdits = edited.current > 0 || !!cubeApiKey.trim();
  const configuration = (): ConfigureCloudSandboxRequest => ({
    active_provider: activeProvider,
    lifecycle: persistenceMode === 'durable_volume' ? 'per_session' : lifecycle,
    persistence_mode: persistenceMode,
    idle_timeout_secs: idleTimeout,
    allow_internet_access: allowInternet,
    cubesandbox_api_url: cubeApiUrl,
    cubesandbox_domain: cubeDomain,
    cubesandbox_proxy_node_ip: cubeProxyIp,
    cubesandbox_proxy_port: cubeProxyPort,
    cubesandbox_template_id: cubeTemplate,
    docker_image: dockerImage,
    cubesandbox_api_key: changedEndpoint && clearKey ? '' : cubeApiKey.trim() || null,
    fallback_enabled: null,
    fallback_provider: null,
  });

  const handleSave = async () => {
    if (locked || invalidDraft) return;
    const submitted=edited.current;
    const secret=keyVersion.current;
    setSaving(true);
    setTestResult(null);
    setError(null);
    try {
      const payload = configuration();
      await sdk.routes.fetch('/configure', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload),
      });
      if (!mounted.current) return;
      if (keyVersion.current === secret) {
        setCubeApiKey('');
        setClearKey(false);
      }
      // Retain the draft until the live provider confirms the requested file lifetime.
      const observed = await loadAll();
      if (!observed || !mounted.current) return;
      if ((durable || downgrade) && (
        observed.active_provider !== activeProvider || observed.persistence_mode !== persistenceMode ||
        observed.durable_workspace_supported !== durable || (durable && (observed.degraded || observed.fallback_enabled))
      )) throw new Error('Storage change unconfirmed');
      if (submitted===edited.current) {
        excluded.current.clear();
        setComparison(null);
        form.clear(form.revision);
        edited.current=0;
      }
    } catch {
      if (!mounted.current) return;
      reportIssue?.('write', true);
      setError('write');
    } finally {
      setSaving(false);
    }
  };

  const handleTest = async (draft: boolean) => {
    if (locked || (draft && invalidDraft)) return;
    const ticket = ++probeVersion.current;
    setTesting(draft ? 'draft' : 'current');
    setError(null);
    setTestResult(null);
    try {
      const data = await sdk.routes.fetch<TestCloudSandboxResponse>('/test', {
        method: 'POST',
        ...(draft && {
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify(configuration()),
        }),
      });
      if (ticket !== probeVersion.current) return;
      const expected = draft ? activeProvider : status?.active_provider;
      if (data.draft !== draft || data.provider_id !== expected || !data.target || typeof data.healthy !== 'boolean') {
        setError('test');
        return;
      }
      setTestResult(data);
    } catch {
      if (ticket === probeVersion.current) setError('test');
    } finally {
      if (ticket === probeVersion.current) setTesting(null);
    }
  };

  const handleSandboxAction = async (sandboxId: string, action: 'pause' | 'resume' | 'delete') => {
    if (locked) return;
    const base = `/sandboxes/${encodeURIComponent(sandboxId)}`;
    const path = action === 'delete' ? base : `${base}/${action}`;
    setSaving(true);
    setTestResult(null);
    try {
      await sdk.routes.fetch(path, { method: action === 'delete' ? 'DELETE' : 'POST' });
      if (mounted.current) await loadAll();
    } catch {
      if (!mounted.current) return;
      reportIssue?.('write', true);
      setError('write');
    } finally {
      setSaving(false);
    }
  };

  const latencyMs = testResult ? Number(testResult.latency_ms) : NaN;

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 16, padding: 16 }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <Box size={18} />
          <h3 style={{ margin: 0 }}>{tr('cloudSandbox.title')}</h3>
        </div>
        <button
          type="button"
          className="btn sm"
          disabled={busy}
          onClick={() => void loadAll()}
          style={{ display: 'flex', alignItems: 'center', gap: 6 }}
        >
          <RefreshCw size={14} />
          {tr('cloudSandbox.refresh')}
        </button>
      </div>

      {error && (
        <div role="alert" className="pill err">
          {error === 'write'
            ? tr('cloudSandbox.changeUnconfirmed')
            : error === 'test'
              ? tr('cloudSandbox.checkFailed')
              : tr('cloudSandbox.loadFailed')}
        </div>
      )}

      {(!status || !form.ready) && !error && <span role="status">
        {tr('cloudSandbox.loading')}
      </span>}
      {status && form.ready && <>
        <section
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 8,
            padding: 12,
            border: '1px solid var(--border-subtle)',
            borderRadius: 8,
          }}
        >
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 6 }}>
            <strong>{tr('cloudSandbox.healthCardTitle')}</strong>
            <span className={status.degraded ? 'pill warn' : 'pill ok'}>
              {status.degraded
                ? (status.effective_provider ?? status.active_provider)
                : tr('cloudSandbox.healthyStatus')}
            </span>
          </div>
          <div
            className="mono"
            style={{ display: 'flex', flexWrap: 'wrap', gap: 16, fontSize: 12 }}
          >
            <span>
              {tr('cloudSandbox.configuredProvider')}: <strong>{status.active_provider}</strong>
            </span>
            <span>
              {tr('cloudSandbox.effectiveProvider')}:{' '}
              <strong>{status.effective_provider ?? status.active_provider}</strong>
            </span>
            <span>
              {tr('cloudSandbox.fallbackProvider')}:{' '}
              <strong>
                {status.fallback_enabled && status.fallback_provider
                  ? status.fallback_provider
                  : tr('cloudSandbox.fallbackDisabled')}
              </strong>
            </span>
            <span>
              {tr('cloudSandbox.persistenceStatusLabel')}:{' '}
              <strong>
                {status.durable_workspace_supported
                  ? tr('cloudSandbox.persistenceDurableBadge')
                  : tr('cloudSandbox.persistenceEphemeralBadge')}
              </strong>
            </span>
          </div>
          {status.degraded && (
            <div
              role="status"
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: 8,
                color: 'var(--warning-text)',
                fontSize: 12.5,
              }}
            >
              <AlertTriangle size={14} />
              <span>
                {tr('cloudSandbox.degradedBanner', {
                  effective: status.effective_provider ?? status.active_provider,
                  configured: status.active_provider,
                })}
                {status.fallback_reason ? ` ${status.fallback_reason}` : ''}
              </span>
            </div>
          )}
        </section>
      {comparison && <div role="alert" style={{overflowWrap:'anywhere'}}>
        <strong>{tr('cloudSandbox.draftReadOnly')}</strong>
        <dl>
          {(Object.keys(draftLabels) as DraftField[]).map(field => {
            const value = comparison[field];
            if (value === undefined) return null;
            const display = typeof value === 'boolean' ? value ? tr('cloudSandbox.yes') : tr('cloudSandbox.no') : value;
            return <div key={field}><dt>{tr(draftLabels[field])}</dt><dd>{display === '' ? tr('cloudSandbox.blank') : display}</dd></div>;
          })}
        </dl>
        <p>{tr('cloudSandbox.draftReplaced')}</p>
        {reviewing && <button type="button" className="btn" disabled={locked} onClick={()=>setStartFresh(true)}>
          {tr('cloudSandbox.editCurrent')}
        </button>}
      </div>}

      <fieldset disabled={reviewing} style={{display:'contents'}}>
      <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 12 }}>
        <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
          <span>{tr('cloudSandbox.activeProviderLabel')}</span>
          <select
            className="select-input"
            value={activeProvider}
            onChange={(e) => { change('activeProvider',e.target.value); setActiveProvider(e.target.value); }}
          >
            {providers.length > 0 && !providers.some((p) => p.provider_id === activeProvider) && (
              <option disabled value={activeProvider}>{activeProvider}</option>
            )}
            {providers.length > 0 ? (
              providers.map((p) => (
                <option key={p.provider_id} value={p.provider_id}>
                  {p.display_name} ({p.provider_id})
                </option>
              ))
            ) : (
              <>
                <option value="cubesandbox">{tr('cloudSandbox.cubeOption')}</option>
                <option value="docker">{tr('cloudSandbox.dockerOption')}</option>
              </>
            )}
          </select>
        </label>

        <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
          <span>{tr('cloudSandbox.lifecycleLabel')}</span>
          <select
            className="select-input"
            value={persistenceMode === 'durable_volume' ? 'per_session' : lifecycle}
            disabled={persistenceMode === 'durable_volume'}
            onChange={(e) => { change('lifecycle', e.target.value); setLifecycle(e.target.value); }}
          >
            <option value="per_session">{tr('cloudSandbox.lifecyclePerSession')}</option>
            <option value="ephemeral">{tr('cloudSandbox.lifecycleEphemeral')}</option>
          </select>
        </label>

        <label style={{ display: 'flex', flexDirection: 'column', gap: 4, gridColumn: '1 / -1' }}>
          <span>{tr('cloudSandbox.persistenceModeLabel')}</span>
          <select
            className="select-input"
            value={persistenceMode}
            onChange={(e) => {
              const nextMode = e.target.value;
              change('persistenceMode', nextMode);
              setPersistenceMode(nextMode);
              if (nextMode === 'durable_volume') {
                setLifecycle('per_session');
              }
            }}
          >
            <option value="ephemeral_local_dev">{tr('cloudSandbox.persistenceEphemeral')}</option>
            {(supportsDurable || durable) && (
              <option value="durable_volume" disabled={!supportsDurable}>{tr('cloudSandbox.persistenceDurable')}</option>
            )}
          </select>
        </label>
      </div>

      {activeProvider === 'cubesandbox' && (
        <div
          style={{
            display: 'grid',
            gridTemplateColumns: '1fr 1fr',
            gap: 12,
            padding: 12,
            border: '1px solid var(--border-subtle)',
            borderRadius: 8,
          }}
        >
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.cubeUrlLabel')}</span>
            <input
              className="text-input"
              value={cubeApiUrl}
              onChange={(e) => { change('cubeApiUrl',e.target.value); setCubeApiUrl(e.target.value); }}
              placeholder="http://127.0.0.1:3000"
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.cubeTemplateLabel')}</span>
            <input
              className="text-input"
              value={cubeTemplate}
              onChange={(e) => { change('cubeTemplate',e.target.value); setCubeTemplate(e.target.value); }}
              placeholder="base"
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.cubeDomainLabel')}</span>
            <input
              className="text-input"
              value={cubeDomain}
              onChange={(e) => { change('cubeDomain',e.target.value); setCubeDomain(e.target.value); }}
              placeholder="cube.app"
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>
              {status?.cubesandbox_has_api_key
                ? tr('cloudSandbox.cubeApiKeyConfigured')
                : tr('cloudSandbox.cubeApiKeyOptional')}
            </span>
            <input
              type="password"
              className="text-input"
              value={cubeApiKey}
              onChange={(e) => { keyVersion.current++; invalidateTest(); setClearKey(false); setCubeApiKey(e.target.value); }}
              placeholder={changedEndpoint ? tr('cloudSandbox.newEndpointKey') : tr('cloudSandbox.cubeApiKeyPlaceholder')}
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.cubeProxyIpLabel')}</span>
            <input
              className="text-input"
              value={cubeProxyIp}
              onChange={(e) => { change('cubeProxyIp',e.target.value); setCubeProxyIp(e.target.value); }}
              placeholder="10.0.0.12"
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.cubeProxyPortLabel')}</span>
            <input
              type="number"
              className="text-input"
              value={cubeProxyPort}
              onChange={(e) => { change('cubeProxyPort',Number(e.target.value)); setCubeProxyPort(Number(e.target.value)); }}
            />
          </label>
        </div>
      )}

      {activeProvider === 'docker' && (
        <div
          style={{
            display: 'grid',
            gridTemplateColumns: '1fr 1fr',
            gap: 12,
            padding: 12,
            border: '1px solid var(--border-subtle)',
            borderRadius: 8,
          }}
        >
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.dockerImageLabel')}</span>
            <input
              className="text-input"
              value={dockerImage}
              onChange={(e) => { change('dockerImage',e.target.value); setDockerImage(e.target.value); }}
            />
          </label>
          <label style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <span>{tr('cloudSandbox.idleTimeoutLabel')}</span>
            <input
              type="number"
              className="text-input"
              value={idleTimeout}
              onChange={(e) => { change('idleTimeout',Number(e.target.value)); setIdleTimeout(Number(e.target.value)); }}
            />
          </label>
        </div>
      )}

      <label style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
        <input
          type="checkbox"
          checked={allowInternet}
          onChange={(e) => { change('allowInternet',e.target.checked); setAllowInternet(e.target.checked); }}
        />
        <span>{tr('cloudSandbox.allowInternet')}</span>
      </label>

      </fieldset>
      {storageConflict && <span role="alert">
        {tr('cloudSandbox.storageConflict', { provider: activeProvider })}
      </span>}
      {downgrade && <label>
        <input type="checkbox" checked={allowTemporary} disabled={locked || reviewing}
          onChange={e => setAllowTemporary(e.target.checked)} />
        {tr('cloudSandbox.confirmTemporary')}
      </label>}
      {invalidNumbers && <span role="alert">
        {tr('cloudSandbox.invalidLimits')}
      </span>}
      {changedEndpoint && !cubeApiKey.trim() && <div>
        <span>{tr('cloudSandbox.endpointChanged')}</span>
        <label style={{display:'block'}}>
          <input type="checkbox" checked={clearKey} onChange={e => {
            keyVersion.current++;
            invalidateTest();
            setClearKey(e.target.checked);
          }}/>
          {tr('cloudSandbox.removeOldKey')}
        </label>
      </div>}
      <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
        <button
          type="button"
          className="btn primary"
          disabled={locked || invalidDraft}
          onClick={() => void handleSave()}
        >
          {saving ? tr('cloudSandbox.applying') : tr('cloudSandbox.applySwitch')}
        </button>
        <button
          type="button"
          className="btn"
          disabled={locked}
          onClick={() => void handleTest(false)}
        >
          {testing === 'current' ? tr('cloudSandbox.testing') : tr('cloudSandbox.testConnection')}
        </button>
        {hasEdits && <button type="button" className="btn" disabled={locked || invalidDraft}
          onClick={() => void handleTest(true)}>
          {testing === 'draft' ? tr('cloudSandbox.testing') : tr('cloudSandbox.testDraft')}
        </button>}
        {testResult && (
          <span
            role="status"
            style={{ display: 'inline-flex', alignItems: 'center', gap: 4, fontSize: 13 }}
          >
            {testResult.healthy ? (
              <CheckCircle2 size={14} style={{ color: 'var(--success-text)' }} />
            ) : (
              <XCircle size={14} style={{ color: 'var(--danger-text)' }} />
            )}
            {testResult.draft ? tr('cloudSandbox.draft') : tr('cloudSandbox.current')}
            {' · '}{testResult.provider_id}{' · '}{testResult.target}{' · '}
            {testResult.healthy
              ? tr('cloudSandbox.connected')
              : tr('cloudSandbox.connectionFailed')}
            {testResult.provider_id === 'docker' && tr('cloudSandbox.daemonOnly')}
            {Number.isFinite(latencyMs) && ` (${latencyMs}ms)`}
          </span>
        )}
      </div>

      <div>
        <h4 style={{ margin: '8px 0' }}>
          {tr('cloudSandbox.activeSandboxes', { count: sandboxes.length })}
        </h4>
        {sandboxes.length === 0 ? (
          <div style={{ opacity: 0.7, fontSize: 13 }}>{tr('cloudSandbox.noSandboxes')}</div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            {sandboxes.map((s) => (
              <div
                key={s.sandbox_id}
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                  padding: 8,
                  border: '1px solid var(--border-subtle)',
                  borderRadius: 6,
                }}
              >
                <div>
                  <div style={{ fontWeight: 600 }}>
                    {s.sandbox_id} ({s.provider_id})
                  </div>
                  <div style={{ fontSize: 12, opacity: 0.75 }}>
                    {tr('cloudSandbox.sandboxMeta', {
                      session: s.session_id,
                      template: s.template_id,
                      state: s.state,
                    })}
                  </div>
                </div>
                <div style={{ display: 'flex', gap: 6 }}>
                  {s.state === 'running' && (
                    <button
                      type="button"
                      className="btn sm"
                      disabled={locked}
                      title={tr('cloudSandbox.pause')}
                      onClick={() => void handleSandboxAction(s.sandbox_id, 'pause')}
                    >
                      <Pause size={13} />
                    </button>
                  )}
                  {s.state === 'paused' && (
                    <button
                      type="button"
                      className="btn sm"
                      disabled={locked}
                      title={tr('cloudSandbox.resume')}
                      onClick={() => void handleSandboxAction(s.sandbox_id, 'resume')}
                    >
                      <Play size={13} />
                    </button>
                  )}
                  <button
                    type="button"
                    className="btn sm danger"
                    disabled={locked}
                    title={tr('cloudSandbox.destroy')}
                    aria-label={tr('cloudSandbox.destroy')}
                    onClick={() => setPendingDestroy(s)}
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}
      </div>

      <ConfirmDialog
        open={pendingDestroy !== null}
        destructive
        title={tr('cloudSandbox.destroyTitle')}
        description={
          pendingDestroy
            ? tr('cloudSandbox.destroyDesc', {
                id: pendingDestroy.sandbox_id,
                provider: pendingDestroy.provider_id,
              })
            : ''
        }
        confirmLabel={tr('cloudSandbox.confirm')}
        cancelLabel={tr('cloudSandbox.cancel')}
        onCancel={() => setPendingDestroy(null)}
        onConfirm={() => {
          const target = pendingDestroy;
          setPendingDestroy(null);
          if (target) void handleSandboxAction(target.sandbox_id, 'delete');
        }}
      />
      </>}
    </div>
  );
}

export const agistackUi = {
  sdkVersion: 1,
  translations: { en, 'zh-CN': zhCN },
  settings: {
    'cloud-sandbox-settings': CloudSandboxSettingsView,
  },
} satisfies ClientUiContributions;
