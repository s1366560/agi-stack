import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { AdminTenantDto } from '@agistack/admin-contracts/generated/AdminTenantDto';
import type { ClusterIsolationMode } from '@agistack/admin-contracts/generated/ClusterIsolationMode';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { ConfirmActionModal, type ConfirmActionSpec } from '@/components/ConfirmActionModal';
import { TenantStatusBadge } from '@/components/StatusIndicators';
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp } from '@/utils/format';

export function TenantsView() {
  const { principal } = useAdminStore(useShallow((s) => ({ principal: s.principal })));
  const canWrite = isPlatformSuperadmin(principal);
  const { pushToast } = useToast();

  const [tenants, setTenants] = useState<AdminTenantDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Create tenant form state
  const [newId, setNewId] = useState('');
  const [newName, setNewName] = useState('');
  const [newTier, setNewTier] = useState('standard');
  const [creating, setCreating] = useState(false);

  // Cluster binding form state
  const [bindTenantId, setBindTenantId] = useState('');
  const [bindNamespace, setBindNamespace] = useState('agistack-alpha');
  const [bindCluster, setBindCluster] = useState('cluster-alpha');
  const [bindMode, setBindMode] = useState<ClusterIsolationMode>('shared');
  const [binding, setBinding] = useState(false);

  // Double-confirm modal state
  const [confirmSpec, setConfirmSpec] = useState<ConfirmActionSpec | null>(null);
  const [confirmTarget, setConfirmTarget] = useState<{
    tenantId: string;
    nextStatus: 'suspended' | 'deprovisioning';
  } | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const items = await adminApi.listTenants();
      setTenants(items);
      if (items.length > 0 && !bindTenantId) {
        setBindTenantId(items[0].id);
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, [bindTenantId]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleCreateTenant = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite) return;
    setCreating(true);
    setError(null);
    try {
      await adminApi.createTenant({
        id: newId.trim(),
        name: newName.trim(),
        tier: newTier.trim() || null,
        cluster_binding: null,
      });
      setNewId('');
      setNewName('');
      pushToast({ tone: 'success', title: 'Tenant created', message: `Created tenant ${newId.trim()}` });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setCreating(false);
    }
  };

  const handleBindCluster = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite || !bindTenantId) return;
    setBinding(true);
    setError(null);
    try {
      await adminApi.upsertClusterBinding(bindTenantId, {
        cluster_namespace: bindNamespace.trim(),
        cluster_name: bindCluster.trim(),
        isolation_mode: bindMode,
      });
      pushToast({
        tone: 'success',
        title: 'Cluster binding updated',
        message: `${bindTenantId} -> ${bindNamespace.trim()}/${bindCluster.trim()} (${bindMode})`,
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBinding(false);
    }
  };

  const handleReactivate = async (tenant: AdminTenantDto) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.updateTenant(tenant.id, {
        name: null,
        tier: null,
        status: 'active',
        confirm_token: null,
        confirm_phrase: null,
        idempotency_key: null,
      });
      pushToast({ tone: 'success', title: 'Tenant reactivated', message: `${tenant.id} is now active` });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const openStatusConfirm = (tenant: AdminTenantDto, nextStatus: 'suspended' | 'deprovisioning') => {
    setConfirmTarget({ tenantId: tenant.id, nextStatus });
    setConfirmSpec({
      title: nextStatus === 'suspended' ? `Suspend tenant ${tenant.id}` : `Deprovision tenant ${tenant.id}`,
      action: nextStatus === 'suspended' ? 'tenant.suspend' : 'tenant.deprovision',
      targetRef: tenant.id,
      payload: { status: nextStatus },
      confirmButtonLabel: nextStatus === 'suspended' ? 'Suspend Tenant' : 'Deprovision Tenant',
    });
  };

  const executeStatusConfirm = async (submission: ConfirmSubmissionDto) => {
    if (!confirmTarget) return;
    await adminApi.updateTenant(confirmTarget.tenantId, {
      name: null,
      tier: null,
      status: confirmTarget.nextStatus,
      confirm_token: submission.confirm_token,
      confirm_phrase: submission.confirm_phrase,
      idempotency_key: submission.idempotency_key,
    });
    pushToast({
      tone: 'warning',
      title: 'Tenant status transitioned',
      message: `${confirmTarget.tenantId} -> ${confirmTarget.nextStatus}`,
    });
    await load();
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">Tenants & Cluster Bindings</h1>
          <p className="admin-page-subtitle">
            Manage logical SaaS tenants, live data-plane suspension, and Shared vs Dedicated AgiStackCluster bindings.
          </p>
        </div>
        <Button type="button" size="sm" onClick={load} disabled={loading}>
          <RefreshCw size={14} aria-hidden="true" />
          <span>{loading ? 'Refreshing...' : 'Refresh'}</span>
        </Button>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Tenant operation failed" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {!canWrite ? (
        <StatusBanner tone="info" title="Read-only tenant access">
          Tenant creation, suspension, and cluster binding mutations require PlatformSuperadmin privileges.
        </StatusBanner>
      ) : (
        <div className="admin-grid-2">
          <Card title="Create Tenant" description="Provision a new isolated SaaS tenant">
            <form onSubmit={handleCreateTenant} className="admin-form-grid">
              <div className="form-row">
                <label htmlFor="create-tenant-id" className="form-label">
                  Tenant ID
                </label>
                <input
                  id="create-tenant-id"
                  name="tenant_id"
                  type="text"
                  className="text-input admin-mono"
                  value={newId}
                  onChange={(e) => setNewId(e.target.value)}
                  required
                  placeholder="tenant-gamma"
                />
              </div>
              <div className="form-row">
                <label htmlFor="create-tenant-name" className="form-label">
                  Display Name
                </label>
                <input
                  id="create-tenant-name"
                  name="tenant_name"
                  type="text"
                  className="text-input"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  required
                  placeholder="Gamma Corp"
                />
              </div>
              <Select
                label="Tier"
                value={newTier}
                onChange={(e) => setNewTier(e.target.value)}
                options={[
                  { value: 'standard', label: 'standard' },
                  { value: 'pro', label: 'pro' },
                  { value: 'enterprise', label: 'enterprise' },
                ]}
              />
              <Button type="submit" variant="primary" disabled={creating}>
                {creating ? 'Creating...' : 'Create Tenant'}
              </Button>
            </form>
          </Card>

          <Card
            title="Bind Tenant to AgiStackCluster"
            description="Assign or switch a tenant between Shared and Dedicated cluster isolation"
          >
            <form onSubmit={handleBindCluster} className="admin-form-grid">
              <Select
                label="Tenant"
                value={bindTenantId}
                onChange={(e) => setBindTenantId(e.target.value)}
                options={tenants.map((t) => ({ value: t.id, label: `${t.id} (${t.name})` }))}
              />
              <div className="form-row">
                <label htmlFor="bind-ns" className="form-label">
                  Cluster Namespace
                </label>
                <input
                  id="bind-ns"
                  type="text"
                  className="text-input admin-mono"
                  value={bindNamespace}
                  onChange={(e) => setBindNamespace(e.target.value)}
                  required
                />
              </div>
              <div className="form-row">
                <label htmlFor="bind-cluster" className="form-label">
                  Cluster Name
                </label>
                <input
                  id="bind-cluster"
                  type="text"
                  className="text-input admin-mono"
                  value={bindCluster}
                  onChange={(e) => setBindCluster(e.target.value)}
                  required
                />
              </div>
              <Select
                label="Isolation Mode"
                value={bindMode}
                onChange={(e) => setBindMode(e.target.value as ClusterIsolationMode)}
                options={[
                  { value: 'shared', label: 'shared' },
                  { value: 'dedicated', label: 'dedicated' },
                ]}
              />
              <Button type="submit" variant="primary" disabled={binding || !bindTenantId}>
                {binding ? 'Saving...' : 'Save Cluster Binding'}
              </Button>
            </form>
          </Card>
        </div>
      )}

      <Card title="Tenant Directory" description={`${tenants.length} tenant(s) registered`}>
        {tenants.length === 0 ? (
          <EmptyState title="No tenants found" />
        ) : (
          <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Tenants table">
            <table className="admin-table">
              <thead>
                <tr>
                  <th>Tenant</th>
                  <th>Tier</th>
                  <th>Status</th>
                  <th>Members / Keys / Sessions</th>
                  <th>Cluster Binding</th>
                  <th>Updated</th>
                  <th>Actions</th>
                </tr>
              </thead>
              <tbody>
                {tenants.map((t) => (
                  <tr key={t.id}>
                    <td>
                      <div className="admin-mono">{t.id}</div>
                      <div className="admin-muted">{t.name}</div>
                    </td>
                    <td>
                      <Badge tone="neutral">{t.tier}</Badge>
                    </td>
                    <td>
                      <TenantStatusBadge status={t.status} />
                    </td>
                    <td className="admin-mono">
                      {t.member_count} / {t.active_api_key_count} / {t.session_count}
                    </td>
                    <td>
                      {t.cluster_binding ? (
                        <div className="admin-badge-group">
                          <span className="admin-mono">
                            {t.cluster_binding.cluster_namespace}/{t.cluster_binding.cluster_name}
                          </span>
                          <Badge tone={t.cluster_binding.isolation_mode === 'dedicated' ? 'violet' : 'neutral'}>
                            {t.cluster_binding.isolation_mode}
                          </Badge>
                        </div>
                      ) : (
                        <span className="admin-muted">Unbound</span>
                      )}
                    </td>
                    <td className="admin-mono">{formatTimestamp(t.updated_at_ms)}</td>
                    <td>
                      <div className="admin-actions-row">
                        {t.status === 'active' ? (
                          <Button
                            type="button"
                            size="sm"
                            variant="danger"
                            disabled={!canWrite}
                            onClick={() => openStatusConfirm(t, 'suspended')}
                          >
                            Suspend
                          </Button>
                        ) : (
                          <Button
                            type="button"
                            size="sm"
                            variant="primary"
                            disabled={!canWrite}
                            onClick={() => void handleReactivate(t)}
                          >
                            Reactivate
                          </Button>
                        )}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Card>

      <ConfirmActionModal
        spec={confirmSpec}
        onClose={() => {
          setConfirmSpec(null);
          setConfirmTarget(null);
        }}
        onExecute={executeStatusConfirm}
      />
    </div>
  );
}
