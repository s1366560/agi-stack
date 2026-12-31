import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import type { CubeSandboxDeployMode } from '@agistack/admin-contracts/generated/CubeSandboxDeployMode';
import type { CubeSandboxDeploymentDto } from '@agistack/admin-contracts/generated/CubeSandboxDeploymentDto';
import type { ExternalProviderDto } from '@agistack/admin-contracts/generated/ExternalProviderDto';
import type { ExternalProviderKind } from '@agistack/admin-contracts/generated/ExternalProviderKind';
import type { ExternalSandboxInstanceDto } from '@agistack/admin-contracts/generated/ExternalSandboxInstanceDto';
import type { ExternalTemplateDto } from '@agistack/admin-contracts/generated/ExternalTemplateDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, Tabs, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { ConfirmActionModal, type ConfirmActionSpec } from '@/components/ConfirmActionModal';
import { AttributionBadge, FreshnessBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { canOperateInfra, isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

type SandboxConfirmTarget =
  | { kind: 'delete_deployment'; ns: string; name: string }
  | { kind: 'terminate_instance'; providerId: string; sandboxId: string };

export function SandboxesView() {
  const { t } = useAdminI18n();
  const { principal } = useAdminStore(useShallow((s) => ({ principal: s.principal })));
  const canOperate = canOperateInfra(principal);
  const canRegisterProvider = isPlatformSuperadmin(principal);
  const { pushToast } = useToast();

  const [tab, setTab] = useState<'deployments' | 'providers' | 'instances'>('deployments');
  const [deployments, setDeployments] = useState<CubeSandboxDeploymentDto[]>([]);
  const [providers, setProviders] = useState<ExternalProviderDto[]>([]);
  const [templates, setTemplates] = useState<Record<string, ExternalTemplateDto[]>>({});
  const [instances, setInstances] = useState<ExternalSandboxInstanceDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Create AgiStackCubeSandbox form (strictly enforces Decision D-1)
  const [csNamespace, setCsNamespace] = useState('agistack-alpha');
  const [csName, setCsName] = useState('');
  const [csMode, setCsMode] = useState<CubeSandboxDeployMode>('external');
  const [csDomain, setCsDomain] = useState('cube.internal');
  const [csExternalUrl, setCsExternalUrl] = useState('https://cubesandbox.internal.example.com');
  const [csApiReplicas, setCsApiReplicas] = useState('2');
  const [csApiImage, setCsApiImage] = useState('ghcr.io/cubesandbox/cube-api:v0.9.1');
  const [csMasterImage, setCsMasterImage] = useState('ghcr.io/cubesandbox/cube-master:v0.9.1');
  const [csProxyImage, setCsProxyImage] = useState('ghcr.io/cubesandbox/cube-proxy:v0.9.1');
  const [csSecretName, setCsSecretName] = useState('');

  // Register provider form (PlatformSuperadmin only)
  const [provId, setProvId] = useState('');
  const [provKind, setProvKind] = useState<ExternalProviderKind>('cube_sandbox');
  const [provDisplay, setProvDisplay] = useState('');
  const [provUrl, setProvUrl] = useState('');
  const [provApiKey, setProvApiKey] = useState('');

  const [confirmSpec, setConfirmSpec] = useState<ConfirmActionSpec | null>(null);
  const [confirmTarget, setConfirmTarget] = useState<SandboxConfirmTarget | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const [deps, provs, insts] = await Promise.all([
        adminApi.listCubeSandboxes(),
        adminApi.listProviders(),
        adminApi.listSandboxes(),
      ]);
      setDeployments(deps);
      setProviders(provs);
      setInstances(insts);
      if (provs.length > 0) {
        const templateEntries = await Promise.allSettled(
          provs.map(async (p) => [p.provider_id, await adminApi.listProviderTemplates(p.provider_id)] as const),
        );
        const nextTemplates: Record<string, ExternalTemplateDto[]> = {};
        for (const entry of templateEntries) {
          if (entry.status === 'fulfilled') {
            nextTemplates[entry.value[0]] = entry.value[1];
          }
        }
        setTemplates(nextTemplates);
      } else {
        setTemplates({});
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const handleCreateDeployment = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canOperate) return;
    setError(null);
    try {
      const replicasNum = Number(csApiReplicas);
      // Decision D-1: OperatorManaged NEVER enables privileged compute nodes.
      const receipt = await adminApi.createCubeSandbox({
        namespace: csNamespace.trim(),
        name: csName.trim(),
        mode: csMode,
        domain: csDomain.trim(),
        external_api_url: csMode === 'external' ? csExternalUrl.trim() : null,
        api_replicas: Number.isInteger(replicasNum) ? replicasNum : 1,
        compute_enabled: false,
        control_plane_images:
          csMode === 'operator_managed'
            ? {
                api: csApiImage.trim(),
                master: csMasterImage.trim(),
                proxy: csProxyImage.trim(),
              }
            : undefined,
        api_key_secret_name: csSecretName.trim() || null,
        webhook_receiver_url: null,
        idempotency_key: generateIdempotencyKey('cubesandbox-create'),
      });
      setCsName('');
      pushToast({
        tone: 'success',
        title: t('sandboxes:toastCrSubmittedTitle'),
        message: `${receipt.namespace}/${receipt.name} (${receipt.status})`,
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleRegisterProvider = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canRegisterProvider) return;
    setError(null);
    const createdProviderId = provId.trim();
    try {
      await adminApi.registerProvider({
        provider_id: createdProviderId,
        kind: provKind,
        display_name: provDisplay.trim(),
        endpoint_url: provUrl.trim(),
        domain: null,
        api_key: provApiKey.trim() || null,
        operator_cr_ref: null,
        enabled: true,
      });
      setProvId('');
      setProvDisplay('');
      setProvUrl('');
      setProvApiKey('');
      pushToast({
        tone: 'success',
        title: t('sandboxes:toastProviderRegisteredTitle'),
        message: createdProviderId,
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleSyncTemplates = async (providerId: string) => {
    if (!canOperate) return;
    setError(null);
    try {
      const synced = await adminApi.syncProviderTemplates(providerId);
      setTemplates((prev) => ({ ...prev, [providerId]: synced }));
      pushToast({
        tone: 'success',
        title: t('sandboxes:toastTemplatesSyncedTitle'),
        message: t('sandboxes:toastTemplatesSyncedMsg', { providerId, count: synced.length }),
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleReconcile = async (providerId: string) => {
    if (!canOperate) return;
    setError(null);
    try {
      const summary = await adminApi.reconcileProvider(providerId);
      pushToast({
        tone: 'info',
        title: t('sandboxes:toastReconciledTitle'),
        message: t('sandboxes:toastReconciledMsg', {
          remote: summary.remote_count,
          attributed: summary.attributed_count,
          orphan: summary.orphan_count,
          drift: summary.drift_marked_count,
        }),
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const executeConfirmed = async (submission: ConfirmSubmissionDto) => {
    if (!confirmTarget) return;
    if (confirmTarget.kind === 'delete_deployment') {
      await adminApi.deleteCubeSandbox(confirmTarget.ns, confirmTarget.name, submission);
      pushToast({
        tone: 'warning',
        title: t('sandboxes:toastCrDeletedTitle'),
        message: `${confirmTarget.ns}/${confirmTarget.name}`,
      });
    } else {
      await adminApi.terminateSandbox(
        confirmTarget.providerId,
        confirmTarget.sandboxId,
        submission,
      );
      pushToast({
        tone: 'warning',
        title: t('sandboxes:toastTerminatedTitle'),
        message: `${confirmTarget.providerId}/${confirmTarget.sandboxId}`,
      });
    }
    await load();
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">{t('sandboxes:title')}</h1>
          <p className="admin-page-subtitle">{t('sandboxes:subtitle')}</p>
        </div>
        <Button type="button" size="sm" onClick={load} disabled={loading}>
          <RefreshCw size={14} aria-hidden="true" />
          <span>{t('common:actions.refresh')}</span>
        </Button>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('sandboxes:operationFailedTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      <Tabs
        ariaLabel={t('sandboxes:tabsAria')}
        activeId={tab}
        onChange={(id) => setTab(id as 'deployments' | 'providers' | 'instances')}
        items={[
          { id: 'deployments', label: t('sandboxes:tabs.deployments'), count: deployments.length },
          { id: 'providers', label: t('sandboxes:tabs.providers'), count: providers.length },
          { id: 'instances', label: t('sandboxes:tabs.instances'), count: instances.length },
        ]}
      />

      {tab === 'deployments' ? (
        <div className="admin-section-stack">
          <Card title={t('sandboxes:createTitle')} description={t('sandboxes:createDesc')}>
            <StatusBanner tone="info" title={t('sandboxes:d1BannerTitle')}>
              {t('sandboxes:d1BannerBody')}
            </StatusBanner>

            <form onSubmit={handleCreateDeployment} className="admin-form-grid">
              <div className="form-row">
                <label htmlFor="cs-ns" className="form-label">
                  {t('sandboxes:namespaceLabel')}
                </label>
                <input
                  id="cs-ns"
                  type="text"
                  className="text-input admin-mono"
                  value={csNamespace}
                  onChange={(e) => setCsNamespace(e.target.value)}
                  disabled={!canOperate}
                  required
                />
              </div>
              <div className="form-row">
                <label htmlFor="cs-name" className="form-label">
                  {t('sandboxes:crName')}
                </label>
                <input
                  id="cs-name"
                  type="text"
                  className="text-input admin-mono"
                  value={csName}
                  onChange={(e) => setCsName(e.target.value)}
                  disabled={!canOperate}
                  required
                  placeholder="cubesandbox-cp"
                />
              </div>
              <Select
                label={t('sandboxes:deployMode')}
                value={csMode}
                disabled={!canOperate}
                onChange={(e) => setCsMode(e.target.value as CubeSandboxDeployMode)}
                options={[
                  { value: 'external', label: t('sandboxes:modeExternal') },
                  { value: 'operator_managed', label: t('sandboxes:modeOperatorManaged') },
                ]}
              />
              <div className="form-row">
                <label htmlFor="cs-domain" className="form-label">
                  {t('sandboxes:sandboxDomain')}
                </label>
                <input
                  id="cs-domain"
                  type="text"
                  className="text-input admin-mono"
                  value={csDomain}
                  onChange={(e) => setCsDomain(e.target.value)}
                  disabled={!canOperate}
                  required
                />
              </div>
              {csMode === 'external' ? (
                <div className="form-row">
                  <label htmlFor="cs-ext-url" className="form-label">
                    {t('sandboxes:externalApiUrl')}
                  </label>
                  <input
                    id="cs-ext-url"
                    type="url"
                    className="text-input admin-mono"
                    value={csExternalUrl}
                    onChange={(e) => setCsExternalUrl(e.target.value)}
                    disabled={!canOperate}
                    required
                  />
                </div>
              ) : (
                <>
                  <div className="form-row">
                    <label htmlFor="cs-replicas" className="form-label">
                      {t('sandboxes:apiReplicas')}
                    </label>
                    <input
                      id="cs-replicas"
                      type="text"
                      inputMode="numeric"
                      className="text-input admin-mono"
                      value={csApiReplicas}
                      onChange={(e) => setCsApiReplicas(e.target.value)}
                      disabled={!canOperate}
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-api" className="form-label">
                      {t('sandboxes:apiImage')}
                    </label>
                    <input
                      id="cs-img-api"
                      type="text"
                      className="text-input admin-mono"
                      value={csApiImage}
                      onChange={(e) => setCsApiImage(e.target.value)}
                      disabled={!canOperate}
                      required
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-master" className="form-label">
                      {t('sandboxes:masterImage')}
                    </label>
                    <input
                      id="cs-img-master"
                      type="text"
                      className="text-input admin-mono"
                      value={csMasterImage}
                      onChange={(e) => setCsMasterImage(e.target.value)}
                      disabled={!canOperate}
                      required
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-proxy" className="form-label">
                      {t('sandboxes:proxyImage')}
                    </label>
                    <input
                      id="cs-img-proxy"
                      type="text"
                      className="text-input admin-mono"
                      value={csProxyImage}
                      onChange={(e) => setCsProxyImage(e.target.value)}
                      disabled={!canOperate}
                      required
                    />
                  </div>
                </>
              )}
              <div className="form-row">
                <label htmlFor="cs-secret" className="form-label">
                  {t('sandboxes:secretNameLabel')}
                </label>
                <input
                  id="cs-secret"
                  type="text"
                  className="text-input admin-mono"
                  value={csSecretName}
                  onChange={(e) => setCsSecretName(e.target.value)}
                  disabled={!canOperate}
                  placeholder={t('sandboxes:secretNamePlaceholder')}
                />
              </div>
              <Button type="submit" variant="primary" disabled={!canOperate}>
                {t('sandboxes:submitCr')}
              </Button>
            </form>
          </Card>

          <Card title={t('sandboxes:inventoryTitle')}>
            {deployments.length === 0 ? (
              <EmptyState title={t('sandboxes:noDeployments')} />
            ) : (
              <div
                className="admin-table-wrap"
                tabIndex={0}
                role="region"
                aria-label={t('sandboxes:deploymentsTableAria')}
              >
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>{t('sandboxes:colResource')}</th>
                      <th>{t('sandboxes:colMode')}</th>
                      <th>{t('sandboxes:colPhaseFreshness')}</th>
                      <th>{t('sandboxes:colCpReady')}</th>
                      <th>{t('sandboxes:colComputeD1')}</th>
                      <th>{t('sandboxes:colAction')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {deployments.map((d) => (
                      <tr key={`${d.namespace}/${d.name}`}>
                        <td className="admin-mono">
                          <div>{d.namespace}/{d.name}</div>
                          <div className="admin-muted">{d.domain}</div>
                        </td>
                        <td><Badge tone="neutral">{d.mode}</Badge></td>
                        <td>
                          <div className="admin-badge-group">
                            <Badge tone={d.phase === 'Ready' ? 'ok' : 'warn'}>{d.phase}</Badge>
                            <FreshnessBadge state={d.freshness} />
                          </div>
                        </td>
                        <td className="admin-mono">
                          api {d.api_replicas_ready}/{d.api_replicas_desired} | master {d.master_replicas_ready} | proxy {d.proxy_replicas_ready}
                        </td>
                        <td>
                          <Badge tone={d.compute_enabled ? 'warn' : 'ok'}>
                            {d.compute_enabled
                              ? t('sandboxes:computeExternal')
                              : t('sandboxes:computeStateless')}
                          </Badge>
                        </td>
                        <td>
                          <Button
                            type="button"
                            size="sm"
                            variant="danger"
                            disabled={!canOperate}
                            onClick={() => {
                              setConfirmTarget({ kind: 'delete_deployment', ns: d.namespace, name: d.name });
                              setConfirmSpec({
                                title: t('sandboxes:deleteConfirmTitle', {
                                  namespace: d.namespace,
                                  name: d.name,
                                }),
                                action: 'cubesandbox.delete',
                                targetRef: `${d.namespace}/${d.name}`,
                                payload: { namespace: d.namespace, name: d.name },
                                confirmButtonLabel: t('sandboxes:deleteConfirmBtn'),
                              });
                            }}
                          >
                            {t('common:actions.delete')}
                          </Button>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Card>
        </div>
      ) : null}

      {tab === 'providers' ? (
        <div className="admin-section-stack">
          {canRegisterProvider ? (
            <Card
              title={t('sandboxes:registerProviderTitle')}
              description={t('sandboxes:registerProviderDesc')}
            >
              <form onSubmit={handleRegisterProvider} className="admin-form-grid">
                <div className="form-row">
                  <label htmlFor="prov-id" className="form-label">
                    {t('sandboxes:providerIdLabel')}
                  </label>
                  <input
                    id="prov-id"
                    type="text"
                    className="text-input admin-mono"
                    value={provId}
                    onChange={(e) => setProvId(e.target.value)}
                    required
                    placeholder="cubesandbox-prod"
                  />
                </div>
                <Select
                  label={t('sandboxes:kindLabel')}
                  value={provKind}
                  onChange={(e) => setProvKind(e.target.value as ExternalProviderKind)}
                  options={[
                    { value: 'cube_sandbox', label: 'cube_sandbox' },
                    { value: 'e2b_compat', label: 'e2b_compat' },
                    { value: 'docker', label: 'docker' },
                    { value: 'custom', label: 'custom' },
                  ]}
                />
                <div className="form-row">
                  <label htmlFor="prov-display" className="form-label">
                    {t('sandboxes:displayNameLabel')}
                  </label>
                  <input
                    id="prov-display"
                    type="text"
                    className="text-input"
                    value={provDisplay}
                    onChange={(e) => setProvDisplay(e.target.value)}
                    required
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="prov-url" className="form-label">
                    {t('sandboxes:endpointUrlLabel')}
                  </label>
                  <input
                    id="prov-url"
                    type="url"
                    className="text-input admin-mono"
                    value={provUrl}
                    onChange={(e) => setProvUrl(e.target.value)}
                    required
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="prov-key" className="form-label">
                    {t('sandboxes:apiKeyLabel')}
                  </label>
                  <input
                    id="prov-key"
                    type="password"
                    className="text-input"
                    value={provApiKey}
                    onChange={(e) => setProvApiKey(e.target.value)}
                    autoComplete="new-password"
                  />
                </div>
                <Button type="submit" variant="primary">
                  {t('sandboxes:registerProviderBtn')}
                </Button>
              </form>
            </Card>
          ) : null}

          {providers.length === 0 ? (
            <EmptyState title={t('sandboxes:noProviders')} />
          ) : (
            providers.map((p) => (
              <Card
                key={p.provider_id}
                title={`${p.display_name} (${p.provider_id})`}
                description={`${p.kind} | ${p.endpoint_url}`}
                headerAction={
                  <div className="admin-actions-row">
                    <FreshnessBadge state={p.freshness} />
                    <Button
                      type="button"
                      size="sm"
                      disabled={!canOperate}
                      onClick={() => void handleSyncTemplates(p.provider_id)}
                    >
                      {t('sandboxes:syncTemplatesBtn')}
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="primary"
                      disabled={!canOperate}
                      onClick={() => void handleReconcile(p.provider_id)}
                    >
                      {t('sandboxes:reconcileBtn')}
                    </Button>
                  </div>
                }
              >
                <div className="admin-badge-group">
                  <Badge tone={p.capabilities.hardware_isolated ? 'ok' : 'neutral'}>
                    hardware_isolated: {String(p.capabilities.hardware_isolated)}
                  </Badge>
                  <Badge tone={p.capabilities.volumes ? 'ok' : 'neutral'}>
                    volumes: {String(p.capabilities.volumes)}
                  </Badge>
                  <Badge tone={p.capabilities.snapshots ? 'ok' : 'neutral'}>
                    snapshots: {String(p.capabilities.snapshots)}
                  </Badge>
                  <Badge tone={p.capabilities.lifecycle_webhooks ? 'ok' : 'neutral'}>
                    webhooks: {String(p.capabilities.lifecycle_webhooks)}
                  </Badge>
                  <Badge tone={p.capabilities.native_multi_tenancy ? 'ok' : 'warn'}>
                    native_multi_tenancy: {String(p.capabilities.native_multi_tenancy)}
                  </Badge>
                </div>
                <p className="admin-muted">{p.limitations_note}</p>
                {templates[p.provider_id] && templates[p.provider_id].length > 0 ? (
                  <div className="admin-badge-group">
                    {templates[p.provider_id].map((tpl) => (
                      <Badge key={tpl.template_id} tone="neutral">
                        {tpl.alias ?? tpl.template_id} ({tpl.status})
                      </Badge>
                    ))}
                  </div>
                ) : null}
              </Card>
            ))
          )}
        </div>
      ) : null}

      {tab === 'instances' ? (
        <Card title={t('sandboxes:ledgerTitle')} description={t('sandboxes:ledgerDesc')}>
          {instances.length === 0 ? (
            <EmptyState title={t('sandboxes:noInstances')} />
          ) : (
            <div
              className="admin-table-wrap"
              tabIndex={0}
              role="region"
              aria-label={t('sandboxes:instancesTableAria')}
            >
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>{t('sandboxes:colSandboxId')}</th>
                    <th>{t('sandboxes:colProviderTemplate')}</th>
                    <th>{t('sandboxes:colTenant')}</th>
                    <th>{t('sandboxes:colState')}</th>
                    <th>{t('sandboxes:colAttribution')}</th>
                    <th>{t('sandboxes:colLastSeen')}</th>
                    <th>{t('sandboxes:colAction')}</th>
                  </tr>
                </thead>
                <tbody>
                  {instances.map((inst) => (
                    <tr key={`${inst.provider_id}/${inst.external_sandbox_id}`}>
                      <td className="admin-mono">{inst.external_sandbox_id}</td>
                      <td className="admin-mono">
                        {inst.provider_id} / {inst.template_id}
                      </td>
                      <td className="admin-mono">
                        {inst.tenant_id ?? t('sandboxes:unattributed')}
                      </td>
                      <td>
                        <Badge tone={inst.state === 'running' ? 'ok' : 'neutral'}>{inst.state}</Badge>
                      </td>
                      <td>
                        <AttributionBadge status={inst.attribution} />
                      </td>
                      <td className="admin-mono">{formatTimestamp(inst.last_seen_at_ms)}</td>
                      <td>
                        <Button
                          type="button"
                          size="sm"
                          variant="danger"
                          disabled={!canOperate || inst.state === 'terminated'}
                          onClick={() => {
                            setConfirmTarget({
                              kind: 'terminate_instance',
                              providerId: inst.provider_id,
                              sandboxId: inst.external_sandbox_id,
                            });
                            setConfirmSpec({
                              title: t('sandboxes:terminateConfirmTitle', {
                                sandboxId: inst.external_sandbox_id,
                              }),
                              action: 'sandbox.terminate',
                              targetRef: `${inst.provider_id}/${inst.external_sandbox_id}`,
                              payload: {
                                provider_id: inst.provider_id,
                                sandbox_id: inst.external_sandbox_id,
                              },
                              confirmButtonLabel: t('sandboxes:terminateConfirmBtn'),
                            });
                          }}
                        >
                          {t('sandboxes:forceTerminate')}
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>
      ) : null}

      <ConfirmActionModal
        spec={confirmSpec}
        onClose={() => {
          setConfirmSpec(null);
          setConfirmTarget(null);
        }}
        onExecute={executeConfirmed}
      />
    </div>
  );
}
