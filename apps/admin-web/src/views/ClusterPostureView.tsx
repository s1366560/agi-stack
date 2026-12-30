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
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

export function ClusterPostureView() {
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
  const [recoverReason, setRecoverReason] = useState('Verified CubeMaster volume state');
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
        title: 'Host plugin write forwarded',
        message: `HTTP ${resp.upstream_status} from ${resp.target_cluster}`,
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
        title: 'Workspace recovery forwarded',
        message: `HTTP ${resp.upstream_status} on ${recoverWorkspaceId.trim()}`,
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
          <h1 className="admin-page-title">Cluster Plugins & Workspaces Posture (Decision D-2)</h1>
          <p className="admin-page-subtitle">
            Shared-PG read-only aggregation for RFC 0001 plugin sync & RFC 0002 workspace/volume GC, plus PlatformSuperadmin-only Host write forwarding.
          </p>
        </div>
        <div className="admin-actions-row">
          <Select
            aria-label="Target cluster"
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
            <span>Refresh</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Cluster posture error" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {plugins ? (
        <Card
          title="RFC 0001 Multi-Replica Plugin Sync"
          description={`Desired revision ${plugins.desired_revision} | Synced ${plugins.synced_replicas}/${plugins.active_replicas} replicas | Degraded ${plugins.degraded_replicas}`}
          headerAction={
            <div className="admin-badge-group">
              <Badge tone={plugins.sync_status === 'synced' ? 'ok' : 'warn'}>{plugins.sync_status}</Badge>
              <Badge tone="neutral">bootstrap: {plugins.bootstrap_status}</Badge>
              <FreshnessBadge state={plugins.freshness} />
            </div>
          }
        >
          <div className="admin-grid-2">
            <div>
              <h3>Desired Packages ({plugins.packages.length})</h3>
              {plugins.packages.length === 0 ? (
                <EmptyState title="No cluster plugins recorded" />
              ) : (
                <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Cluster plugin packages">
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>Plugin</th>
                        <th>Version</th>
                        <th>Enabled</th>
                        <th>Rev</th>
                      </tr>
                    </thead>
                    <tbody>
                      {plugins.packages.map((pkg) => (
                        <tr key={pkg.installation_id}>
                          <td className="admin-mono">{pkg.plugin_id}</td>
                          <td className="admin-mono">{pkg.current_version}</td>
                          <td>
                            <Badge tone={pkg.enabled ? 'ok' : 'neutral'}>{pkg.enabled ? 'enabled' : 'disabled'}</Badge>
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
              <h3>Replica Sync Matrix ({plugins.replicas.length})</h3>
              {plugins.replicas.length === 0 ? (
                <EmptyState title="No active replica heartbeats" />
              ) : (
                <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Replica sync matrix">
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>Replica</th>
                        <th>Phase</th>
                        <th>Applied Rev</th>
                        <th>Heartbeat</th>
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
            Active Tasks: {plugins.tasks.length} | Artifact Pins: {plugins.artifact_pins.length}
          </div>
        </Card>
      ) : null}

      {workspaces ? (
        <Card
          title="RFC 0002 Workspaces & Volume GC Queue"
          description={`Total ${workspaces.total_workspaces} | Reconciling ${workspaces.reconciling_count} | Pending GC ${workspaces.pending_gc_count}`}
          headerAction={<FreshnessBadge state={workspaces.freshness} />}
        >
          <div className="admin-grid-2">
            <div>
              <h3>Workspaces ({workspaces.workspaces.length})</h3>
              {workspaces.workspaces.length === 0 ? (
                <EmptyState title="No workspaces in cluster" />
              ) : (
                <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Cluster workspaces">
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>Workspace</th>
                        <th>Tenant</th>
                        <th>State</th>
                        <th>Persistence</th>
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
              <h3>Volume GC Queue ({workspaces.volume_gc_queue.length})</h3>
              {workspaces.volume_gc_queue.length === 0 ? (
                <EmptyState title="Volume GC queue empty" />
              ) : (
                <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Volume GC queue">
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>Volume</th>
                        <th>Workspace</th>
                        <th>Reason</th>
                        <th>Attempts</th>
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

      <Card
        title="PlatformSuperadmin-Only Host Write Forwarding (Decision D-2)"
        description="Forwards strictly the caller's own verified bearer token to the target cluster Host (zero static service tokens)"
      >
        {!canForwardHost ? (
          <StatusBanner tone="warning" title="PlatformSuperadmin required">
            Host plugin writes and workspace recovery forwarding are strictly restricted to PlatformSuperadmin.
            PlatformOperator and PlatformAuditor have read-only posture access here.
          </StatusBanner>
        ) : (
          <div className="admin-grid-2">
            <form onSubmit={handleForwardPluginWrite} className="admin-section-stack">
              <h3>Forward RFC 0001 Plugin Write</h3>
              <Select
                label="HTTP Method"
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
                <label htmlFor="fwd-path" className="form-label">Path (must start with /api/v1/plugins/)</label>
                <input id="fwd-path" type="text" className="text-input admin-mono" value={fwdPath} onChange={(e) => setFwdPath(e.target.value)} required />
              </div>
              <div className="form-row">
                <label htmlFor="fwd-body" className="form-label">JSON Body</label>
                <textarea id="fwd-body" className="text-area" value={fwdBody} onChange={(e) => setFwdBody(e.target.value)} />
              </div>
              <div>
                <Button type="submit" variant="primary" disabled={!selectedClusterKey}>
                  Forward Plugin Write
                </Button>
              </div>
            </form>

            <form onSubmit={handleForwardRecover} className="admin-section-stack">
              <h3>Recover Reconciling Workspace</h3>
              <div className="form-row">
                <label htmlFor="recover-ws-id" className="form-label">Workspace ID</label>
                <input id="recover-ws-id" type="text" className="text-input admin-mono" value={recoverWorkspaceId} onChange={(e) => setRecoverWorkspaceId(e.target.value)} required />
              </div>
              <div className="form-row">
                <label htmlFor="recover-tenant" className="form-label">Tenant ID</label>
                <input id="recover-tenant" type="text" className="text-input admin-mono" value={recoverTenantId} onChange={(e) => setRecoverTenantId(e.target.value)} required />
              </div>
              <div className="form-row">
                <label htmlFor="recover-reason" className="form-label">Operator Reason</label>
                <input id="recover-reason" type="text" className="text-input" value={recoverReason} onChange={(e) => setRecoverReason(e.target.value)} required />
              </div>
              <label className="admin-checkbox-row">
                <input
                  type="checkbox"
                  checked={confirmCubeChecked}
                  onChange={(e) => setConfirmCubeChecked(e.target.checked)}
                />
                <span>I verified CubeMaster sandbox/volume state before recovery</span>
              </label>
              <div>
                <Button type="submit" variant="danger" disabled={!selectedClusterKey || !confirmCubeChecked}>
                  Forward Workspace Recovery
                </Button>
              </div>
            </form>
          </div>
        )}

        {fwdResult ? (
          <div className="admin-section-stack">
            <div className="admin-badge-group">
              <Badge tone={fwdResult.upstream_status < 400 ? 'ok' : 'warn'}>
                Upstream HTTP {fwdResult.upstream_status}
              </Badge>
              <span className="admin-mono">{fwdResult.target_cluster}{fwdResult.forwarded_path}</span>
            </div>
            <pre className="admin-code-block">{JSON.stringify(fwdResult.body, null, 2)}</pre>
          </div>
        ) : null}
      </Card>
    </div>
  );
}
