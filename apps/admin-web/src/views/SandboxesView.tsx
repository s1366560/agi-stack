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
import { canOperateInfra, isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

type SandboxConfirmTarget =
  | { kind: 'delete_deployment'; ns: string; name: string }
  | { kind: 'terminate_instance'; providerId: string; sandboxId: string };

export function SandboxesView() {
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
        title: 'AgiStackCubeSandbox submitted',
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
    try {
      await adminApi.registerProvider({
        provider_id: provId.trim(),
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
      pushToast({ tone: 'success', title: 'External provider registered', message: provId.trim() });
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
        title: 'Templates synchronized',
        message: `${providerId}: ${synced.length} template(s)`,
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
        title: 'Provider reconciled',
        message: `remote=${summary.remote_count}, attributed=${summary.attributed_count}, orphan=${summary.orphan_count}, drift=${summary.drift_marked_count}`,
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
        title: 'CubeSandbox CR deleted',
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
        title: 'Sandbox terminated',
        message: `${confirmTarget.providerId}/${confirmTarget.sandboxId}`,
      });
    }
    await load();
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">External Sandboxes & CubeSandbox Deployments</h1>
          <p className="admin-page-subtitle">
            Manage Decision D-1 CubeSandbox control planes, external provider capability matrices, templates, and instance reconciliation.
          </p>
        </div>
        <Button type="button" size="sm" onClick={load} disabled={loading}>
          <RefreshCw size={14} aria-hidden="true" />
          <span>Refresh</span>
        </Button>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Sandbox operation failed" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      <Tabs
        ariaLabel="Sandbox control sections"
        activeId={tab}
        onChange={(id) => setTab(id as 'deployments' | 'providers' | 'instances')}
        items={[
          { id: 'deployments', label: 'AgiStackCubeSandbox CRs', count: deployments.length },
          { id: 'providers', label: 'External Providers', count: providers.length },
          { id: 'instances', label: 'Instance Ledger', count: instances.length },
        ]}
      />

      {tab === 'deployments' ? (
        <div className="admin-section-stack">
          <Card
            title="Create AgiStackCubeSandbox Deployment"
            description="Decision D-1 boundary: OperatorManaged deploys stateless control-plane workloads only (computeEnabled is strictly false)"
          >
            <StatusBanner tone="info" title="Decision D-1 Stateless Boundary">
              OperatorManaged mode reconciles ONLY stateless control-plane Deployments and ClusterIP Services
              (api, master, proxy) with computeEnabled=false. Privileged KVM/FUSE compute nodes must be deployed
              via infrastructure automation or the upstream CubeSandbox Helm chart.
            </StatusBanner>

            <form onSubmit={handleCreateDeployment} className="admin-form-grid">
              <div className="form-row">
                <label htmlFor="cs-ns" className="form-label">Namespace</label>
                <input id="cs-ns" type="text" className="text-input admin-mono" value={csNamespace} onChange={(e) => setCsNamespace(e.target.value)} disabled={!canOperate} required />
              </div>
              <div className="form-row">
                <label htmlFor="cs-name" className="form-label">CR Name</label>
                <input id="cs-name" type="text" className="text-input admin-mono" value={csName} onChange={(e) => setCsName(e.target.value)} disabled={!canOperate} required placeholder="cubesandbox-cp" />
              </div>
              <Select
                label="Deployment Mode"
                value={csMode}
                disabled={!canOperate}
                onChange={(e) => setCsMode(e.target.value as CubeSandboxDeployMode)}
                options={[
                  { value: 'external', label: 'External (connect to existing endpoint)' },
                  { value: 'operator_managed', label: 'OperatorManaged (stateless control plane only)' },
                ]}
              />
              <div className="form-row">
                <label htmlFor="cs-domain" className="form-label">Sandbox Domain</label>
                <input id="cs-domain" type="text" className="text-input admin-mono" value={csDomain} onChange={(e) => setCsDomain(e.target.value)} disabled={!canOperate} required />
              </div>
              {csMode === 'external' ? (
                <div className="form-row">
                  <label htmlFor="cs-ext-url" className="form-label">External API URL</label>
                  <input id="cs-ext-url" type="url" className="text-input admin-mono" value={csExternalUrl} onChange={(e) => setCsExternalUrl(e.target.value)} disabled={!canOperate} required />
                </div>
              ) : (
                <>
                  <div className="form-row">
                    <label htmlFor="cs-replicas" className="form-label">API Replicas</label>
                    <input id="cs-replicas" type="text" inputMode="numeric" className="text-input admin-mono" value={csApiReplicas} onChange={(e) => setCsApiReplicas(e.target.value)} disabled={!canOperate} />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-api" className="form-label">API Image</label>
                    <input id="cs-img-api" type="text" className="text-input admin-mono" value={csApiImage} onChange={(e) => setCsApiImage(e.target.value)} disabled={!canOperate} required />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-master" className="form-label">Master Image</label>
                    <input id="cs-img-master" type="text" className="text-input admin-mono" value={csMasterImage} onChange={(e) => setCsMasterImage(e.target.value)} disabled={!canOperate} required />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cs-img-proxy" className="form-label">Proxy Image</label>
                    <input id="cs-img-proxy" type="text" className="text-input admin-mono" value={csProxyImage} onChange={(e) => setCsProxyImage(e.target.value)} disabled={!canOperate} required />
                  </div>
                </>
              )}
              <div className="form-row">
                <label htmlFor="cs-secret" className="form-label">API Key Secret Name (key: CUBE_API_KEY)</label>
                <input id="cs-secret" type="text" className="text-input admin-mono" value={csSecretName} onChange={(e) => setCsSecretName(e.target.value)} disabled={!canOperate} placeholder="Optional K8s Secret" />
              </div>
              <Button type="submit" variant="primary" disabled={!canOperate}>
                Submit AgiStackCubeSandbox CR
              </Button>
            </form>
          </Card>

          <Card title="AgiStackCubeSandbox Inventory">
            {deployments.length === 0 ? (
              <EmptyState title="No AgiStackCubeSandbox CRs found" />
            ) : (
              <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="CubeSandbox deployments">
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>Resource</th>
                      <th>Mode</th>
                      <th>Phase / Freshness</th>
                      <th>Control Plane Ready</th>
                      <th>Compute (D-1)</th>
                      <th>Action</th>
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
                            {d.compute_enabled ? 'external/custom' : 'stateless (false)'}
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
                                title: `Delete AgiStackCubeSandbox ${d.namespace}/${d.name}`,
                                action: 'cubesandbox.delete',
                                targetRef: `${d.namespace}/${d.name}`,
                                payload: { namespace: d.namespace, name: d.name },
                                confirmButtonLabel: 'Delete CubeSandbox CR',
                              });
                            }}
                          >
                            Delete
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
            <Card title="Register External Provider" description="Credentials are encrypted at rest via Vault (never echoed back)">
              <form onSubmit={handleRegisterProvider} className="admin-form-grid">
                <div className="form-row">
                  <label htmlFor="prov-id" className="form-label">Provider ID</label>
                  <input id="prov-id" type="text" className="text-input admin-mono" value={provId} onChange={(e) => setProvId(e.target.value)} required placeholder="cubesandbox-prod" />
                </div>
                <Select
                  label="Kind"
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
                  <label htmlFor="prov-display" className="form-label">Display Name</label>
                  <input id="prov-display" type="text" className="text-input" value={provDisplay} onChange={(e) => setProvDisplay(e.target.value)} required />
                </div>
                <div className="form-row">
                  <label htmlFor="prov-url" className="form-label">Endpoint URL</label>
                  <input id="prov-url" type="url" className="text-input admin-mono" value={provUrl} onChange={(e) => setProvUrl(e.target.value)} required />
                </div>
                <div className="form-row">
                  <label htmlFor="prov-key" className="form-label">API Key (Encrypted)</label>
                  <input id="prov-key" type="password" className="text-input" value={provApiKey} onChange={(e) => setProvApiKey(e.target.value)} autoComplete="new-password" />
                </div>
                <Button type="submit" variant="primary">Register Provider</Button>
              </form>
            </Card>
          ) : null}

          {providers.length === 0 ? (
            <EmptyState title="No external providers registered" />
          ) : (
            providers.map((p) => (
              <Card
                key={p.provider_id}
                title={`${p.display_name} (${p.provider_id})`}
                description={`${p.kind} | ${p.endpoint_url}`}
                headerAction={
                  <div className="admin-actions-row">
                    <FreshnessBadge state={p.freshness} />
                    <Button type="button" size="sm" disabled={!canOperate} onClick={() => void handleSyncTemplates(p.provider_id)}>
                      Sync Templates
                    </Button>
                    <Button type="button" size="sm" variant="primary" disabled={!canOperate} onClick={() => void handleReconcile(p.provider_id)}>
                      Reconcile Instances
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
        <Card title="External Sandbox Instance Ledger" description="Attributed, orphan, and drift instances across providers">
          {instances.length === 0 ? (
            <EmptyState title="No external sandbox instances tracked" />
          ) : (
            <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Sandbox instances">
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>Sandbox ID</th>
                    <th>Provider / Template</th>
                    <th>Tenant</th>
                    <th>State</th>
                    <th>Attribution</th>
                    <th>Last Seen</th>
                    <th>Action</th>
                  </tr>
                </thead>
                <tbody>
                  {instances.map((inst) => (
                    <tr key={`${inst.provider_id}/${inst.external_sandbox_id}`}>
                      <td className="admin-mono">{inst.external_sandbox_id}</td>
                      <td className="admin-mono">
                        {inst.provider_id} / {inst.template_id}
                      </td>
                      <td className="admin-mono">{inst.tenant_id ?? 'unattributed'}</td>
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
                              title: `Force-terminate sandbox ${inst.external_sandbox_id}`,
                              action: 'sandbox.terminate',
                              targetRef: `${inst.provider_id}/${inst.external_sandbox_id}`,
                              payload: {
                                provider_id: inst.provider_id,
                                sandbox_id: inst.external_sandbox_id,
                              },
                              confirmButtonLabel: 'Force Terminate Sandbox',
                            });
                          }}
                        >
                          Force Terminate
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
