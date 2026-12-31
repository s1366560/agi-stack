import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { ClusterOverviewDto } from '@agistack/admin-contracts/generated/ClusterOverviewDto';
import type { ClusterPluginSyncOverviewDto } from '@agistack/admin-contracts/generated/ClusterPluginSyncOverviewDto';
import type { ClusterWorkspacesOverviewDto } from '@agistack/admin-contracts/generated/ClusterWorkspacesOverviewDto';
import type { HostForwardResponseDto } from '@agistack/admin-contracts/generated/HostForwardResponseDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { FreshnessBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

export function ClusterPostureView() {
  const { t } = useAdminI18n();
  const { principal, selectedClusterKey, setSelectedClusterKey } = useAdminStore(
    useShallow((s) => ({
      principal: s.principal,
      selectedClusterKey: s.selectedClusterKey,
      setSelectedClusterKey: s.setSelectedClusterKey,
    })),
  );
  const canForwardHost = isPlatformSuperadmin(principal);
  const { pushToast } = useToast();

  const [clusters, setClusters] = useState<ClusterOverviewDto[]>([]);
  const [plugins, setPlugins] = useState<ClusterPluginSyncOverviewDto | null>(null);
  const [workspaces, setWorkspaces] = useState<ClusterWorkspacesOverviewDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // D-2 Superadmin-only Host plugin forward form
  const [fwdMethod, setFwdMethod] = useState('POST');
  const [fwdPath, setFwdPath] = useState('/api/v1/plugins/agistack.cloud-sandbox/toggle');
  const [fwdBody, setFwdBody] = useState('{}');
  const [fwdResult, setFwdResult] = useState<HostForwardResponseDto | null>(null);

  // D-2 Superadmin-only workspace recover form
  const [recoverWorkspaceId, setRecoverWorkspaceId] = useState('');
  const [recoverTenantId, setRecoverTenantId] = useState('tenant-alpha');
  const [recoverReason, setRecoverReason] = useState(() => t('posture:defaultRecoverReason'));
  const [confirmCubeChecked, setConfirmCubeChecked] = useState(false);

  const loadClusters = useCallback(async () => {
    const list = await adminApi.listClusters();
    setClusters(list);
    const currentKey = useAdminStore.getState().selectedClusterKey;
    if (list.length > 0) {
      const firstKey = `${list[0].namespace}/${list[0].name}`;
      if (!currentKey || !list.some((c) => `${c.namespace}/${c.name}` === currentKey)) {
        setSelectedClusterKey(firstKey);
      }
    } else if (currentKey) {
      setSelectedClusterKey(null);
    }
  }, [setSelectedClusterKey]);

  const loadPosture = useCallback(async (clusterKey: string) => {
    const [ns, name] = clusterKey.split('/');
    if (!ns || !name) return;
    setLoading(true);
    setError(null);
    try {
      const [plug, ws] = await Promise.all([
        adminApi.getClusterPlugins(ns, name),
        adminApi.getClusterWorkspaces(ns, name),
      ]);
      setPlugins(plug);
      setWorkspaces(ws);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void loadClusters().catch((err) => setError(errorMessage(err)));
  }, [loadClusters]);

  useEffect(() => {
    if (selectedClusterKey) {
      void loadPosture(selectedClusterKey);
    } else {
      setLoading(false);
    }
  }, [selectedClusterKey, loadPosture]);

  const handleForwardPluginWrite = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canForwardHost || !selectedClusterKey) return;
    const [ns, name] = selectedClusterKey.split('/');
    setError(null);
    try {
      const parsedBody = fwdBody.trim() ? (JSON.parse(fwdBody) as Record<string, unknown>) : null;
      const resp = await adminApi.forwardPluginWrite(ns, name, {
        method: fwdMethod,
        path: fwdPath.trim(),
        body: parsedBody,
        idempotency_key: generateIdempotencyKey('host-plugin-fwd'),
      });
      setFwdResult(resp);
      pushToast({
        tone: resp.upstream_status < 400 ? 'success' : 'warning',
        title: t('posture:toastPluginWriteTitle'),
        message: t('posture:toastPluginWriteMsg', {
          status: resp.upstream_status,
          cluster: resp.target_cluster,
        }),
      });
      await loadPosture(selectedClusterKey);
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleForwardRecover = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canForwardHost || !selectedClusterKey || !recoverWorkspaceId.trim()) return;
    const [ns, name] = selectedClusterKey.split('/');
    setError(null);
    try {
      const resp = await adminApi.forwardWorkspaceRecover(ns, name, recoverWorkspaceId.trim(), {
        tenant_id: recoverTenantId.trim(),
        reason: recoverReason.trim(),
        confirm_cube_master_checked: confirmCubeChecked,
        idempotency_key: generateIdempotencyKey('ws-recover'),
      });
      setFwdResult(resp);
      pushToast({
        tone: resp.upstream_status < 400 ? 'success' : 'warning',
        title: t('posture:toastRecoveryTitle'),
        message: t('posture:toastRecoveryMsg', {
          status: resp.upstream_status,
          workspaceId: recoverWorkspaceId.trim(),
        }),
      });
      await loadPosture(selectedClusterKey);
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">{t('posture:title')}</h1>
          <p className="admin-page-subtitle">{t('posture:subtitle')}</p>
        </div>
        <div className="admin-actions-row">
          <Select
            aria-label={t('posture:targetClusterAria')}
            value={selectedClusterKey ?? ''}
            onChange={(e) => setSelectedClusterKey(e.target.value || null)}
            options={clusters.map((c) => ({
              value: `${c.namespace}/${c.name}`,
              label: `${c.namespace}/${c.name}`,
            }))}
          />
          <Button
            type="button"
            size="sm"
            onClick={() => selectedClusterKey && void loadPosture(selectedClusterKey)}
            disabled={loading || !selectedClusterKey}
          >
            <RefreshCw size={14} aria-hidden="true" />
            <span>{t('common:actions.refresh')}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('posture:errorTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {plugins ? (
        <Card
          title={t('posture:pluginSyncTitle')}
          description={t('posture:pluginSyncDesc', {
            desired: plugins.desired_revision,
            synced: plugins.synced_replicas,
            active: plugins.active_replicas,
            degraded: plugins.degraded_replicas,
          })}
          headerAction={
            <div className="admin-badge-group">
              <Badge tone={plugins.sync_status === 'synced' ? 'ok' : 'warn'}>{plugins.sync_status}</Badge>
              <Badge tone="neutral">
                {t('posture:bootstrapBadge', { status: plugins.bootstrap_status })}
              </Badge>
              <FreshnessBadge state={plugins.freshness} />
            </div>
          }
        >
          <div className="admin-grid-2">
            <div>
              <h3>{t('posture:desiredPackagesHeading', { count: plugins.packages.length })}</h3>
              {plugins.packages.length === 0 ? (
                <EmptyState title={t('posture:noPlugins')} />
              ) : (
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('posture:packagesTableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('posture:colPlugin')}</th>
                        <th>{t('posture:colVersion')}</th>
                        <th>{t('posture:colEnabled')}</th>
                        <th>{t('posture:colRev')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {plugins.packages.map((pkg) => (
                        <tr key={pkg.installation_id}>
                          <td className="admin-mono">{pkg.plugin_id}</td>
                          <td className="admin-mono">{pkg.current_version}</td>
                          <td>
                            <Badge tone={pkg.enabled ? 'ok' : 'neutral'}>
                              {pkg.enabled ? t('posture:enabled') : t('posture:disabled')}
                            </Badge>
                          </td>
                          <td className="admin-mono">{pkg.parallel_revision}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>

            <div>
              <h3>{t('posture:replicaMatrixHeading', { count: plugins.replicas.length })}</h3>
              {plugins.replicas.length === 0 ? (
                <EmptyState title={t('posture:noReplicas')} />
              ) : (
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('posture:replicasTableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('posture:colReplica')}</th>
                        <th>{t('posture:colPhase')}</th>
                        <th>{t('posture:colAppliedRev')}</th>
                        <th>{t('posture:colHeartbeat')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {plugins.replicas.map((r) => (
                        <tr key={r.replica_id}>
                          <td className="admin-mono">{r.replica_id}</td>
                          <td>
                            <Badge tone={r.sync_phase === 'synced' ? 'ok' : 'warn'}>{r.sync_phase}</Badge>
                          </td>
                          <td className="admin-mono">{r.applied_revision}</td>
                          <td className="admin-mono">{formatTimestamp(r.heartbeat_at_ms)}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          </div>
          <div className="admin-muted">
            {t('posture:tasksPinsSummary', {
              tasks: plugins.tasks.length,
              pins: plugins.artifact_pins.length,
            })}
          </div>
        </Card>
      ) : null}

      {workspaces ? (
        <Card
          title={t('posture:workspacesTitle')}
          description={t('posture:workspacesDesc', {
            total: workspaces.total_workspaces,
            reconciling: workspaces.reconciling_count,
            pendingGc: workspaces.pending_gc_count,
          })}
          headerAction={<FreshnessBadge state={workspaces.freshness} />}
        >
          <div className="admin-grid-2">
            <div>
              <h3>{t('posture:workspacesHeading', { count: workspaces.workspaces.length })}</h3>
              {workspaces.workspaces.length === 0 ? (
                <EmptyState title={t('posture:noWorkspaces')} />
              ) : (
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('posture:workspacesTableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('posture:colWorkspace')}</th>
                        <th>{t('posture:colTenant')}</th>
                        <th>{t('posture:colState')}</th>
                        <th>{t('posture:colPersistence')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {workspaces.workspaces.map((ws) => (
                        <tr key={ws.workspace_id}>
                          <td className="admin-mono">
                            <div>{ws.workspace_id}</div>
                            <div className="admin-muted">{ws.name}</div>
                          </td>
                          <td className="admin-mono">{ws.tenant_id}</td>
                          <td>
                            <Badge tone={ws.lifecycle_state === 'reconciling' ? 'warn' : 'ok'}>
                              {ws.lifecycle_state}
                            </Badge>
                          </td>
                          <td className="admin-mono">
                            {ws.persistence_mode} / {ws.persistence_status}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>

            <div>
              <h3>{t('posture:gcQueueHeading', { count: workspaces.volume_gc_queue.length })}</h3>
              {workspaces.volume_gc_queue.length === 0 ? (
                <EmptyState title={t('posture:gcQueueEmpty')} />
              ) : (
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('posture:gcTableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('posture:colVolume')}</th>
                        <th>{t('posture:colWorkspace')}</th>
                        <th>{t('posture:colReason')}</th>
                        <th>{t('posture:colAttempts')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {workspaces.volume_gc_queue.map((gc) => (
                        <tr key={`${gc.workspace_id}:${gc.cube_volume_id}`}>
                          <td className="admin-mono">{gc.cube_volume_id}</td>
                          <td className="admin-mono">{gc.workspace_id}</td>
                          <td>{gc.reason}</td>
                          <td className="admin-mono">{gc.attempt_count}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </div>
          </div>
        </Card>
      ) : null}

      <Card title={t('posture:forwardingTitle')} description={t('posture:forwardingDesc')}>
        {!canForwardHost ? (
          <StatusBanner tone="warning" title={t('posture:superadminRequiredTitle')}>
            {t('posture:superadminRequiredBody')}
          </StatusBanner>
        ) : (
          <div className="admin-grid-2">
            <form onSubmit={handleForwardPluginWrite} className="admin-section-stack">
              <h3>{t('posture:forwardPluginHeading')}</h3>
              <Select
                label={t('posture:httpMethodLabel')}
                value={fwdMethod}
                onChange={(e) => setFwdMethod(e.target.value)}
                options={[
                  { value: 'POST', label: 'POST' },
                  { value: 'PUT', label: 'PUT' },
                  { value: 'PATCH', label: 'PATCH' },
                  { value: 'DELETE', label: 'DELETE' },
                ]}
              />
              <div className="form-row">
                <label htmlFor="fwd-path" className="form-label">
                  {t('posture:pathLabel')}
                </label>
                <input
                  id="fwd-path"
                  type="text"
                  className="text-input admin-mono"
                  value={fwdPath}
                  onChange={(e) => setFwdPath(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <label htmlFor="fwd-body" className="form-label">
                  {t('posture:jsonBodyLabel')}
                </label>
                <textarea
                  id="fwd-body"
                  className="text-area"
                  value={fwdBody}
                  onChange={(e) => setFwdBody(e.target.value)}
                />
              </div>
              <div>
                <Button type="submit" variant="primary" disabled={!selectedClusterKey}>
                  {t('posture:forwardPluginWriteBtn')}
                </Button>
              </div>
            </form>

            <form onSubmit={handleForwardRecover} className="admin-section-stack">
              <h3>{t('posture:recoverWorkspaceHeading')}</h3>
              <div className="form-row">
                <label htmlFor="recover-ws-id" className="form-label">
                  {t('posture:workspaceIdLabel')}
                </label>
                <input
                  id="recover-ws-id"
                  type="text"
                  className="text-input admin-mono"
                  value={recoverWorkspaceId}
                  onChange={(e) => setRecoverWorkspaceId(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <label htmlFor="recover-tenant" className="form-label">
                  {t('posture:tenantIdLabel')}
                </label>
                <input
                  id="recover-tenant"
                  type="text"
                  className="text-input admin-mono"
                  value={recoverTenantId}
                  onChange={(e) => setRecoverTenantId(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <label htmlFor="recover-reason" className="form-label">
                  {t('posture:operatorReasonLabel')}
                </label>
                <input
                  id="recover-reason"
                  type="text"
                  className="text-input"
                  value={recoverReason}
                  onChange={(e) => setRecoverReason(e.target.value)}
                  required
                />
              </div>
              <label className="admin-checkbox-row">
                <input
                  type="checkbox"
                  checked={confirmCubeChecked}
                  onChange={(e) => setConfirmCubeChecked(e.target.checked)}
                />
                <span>{t('posture:confirmCubeChecked')}</span>
              </label>
              <div>
                <Button
                  type="submit"
                  variant="danger"
                  disabled={!selectedClusterKey || !confirmCubeChecked}
                >
                  {t('posture:forwardRecoveryBtn')}
                </Button>
              </div>
            </form>
          </div>
        )}

        {fwdResult ? (
          <div className="admin-section-stack">
            <div className="admin-badge-group">
              <Badge tone={fwdResult.upstream_status < 400 ? 'ok' : 'warn'}>
                {t('posture:upstreamHttpBadge', { status: fwdResult.upstream_status })}
              </Badge>
              <span className="admin-mono">
                {fwdResult.target_cluster}
                {fwdResult.forwarded_path}
              </span>
            </div>
            <pre className="admin-code-block">{JSON.stringify(fwdResult.body, null, 2)}</pre>
          </div>
        ) : null}
      </Card>
    </div>
  );
}
