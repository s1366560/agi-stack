import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { AdminTenantDto } from '@agistack/admin-contracts/generated/AdminTenantDto';
import type { ClusterIsolationMode } from '@agistack/admin-contracts/generated/ClusterIsolationMode';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import { RefreshCw } from 'lucide-react';
import { COMMON_TIMEZONES } from '@agistack/i18n';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { ConfirmActionModal, type ConfirmActionSpec } from '@/components/ConfirmActionModal';
import { TenantStatusBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp } from '@/utils/format';

export function TenantsView() {
  const { locales, t } = useAdminI18n();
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
  const [newLocale, setNewLocale] = useState('');
  const [newTimezone, setNewTimezone] = useState('');
  const [creating, setCreating] = useState(false);

  // Cluster binding form state
  const [bindTenantId, setBindTenantId] = useState('');
  const [bindNamespace, setBindNamespace] = useState('agistack-alpha');
  const [bindCluster, setBindCluster] = useState('cluster-alpha');
  const [bindMode, setBindMode] = useState<ClusterIsolationMode>('shared');
  const [binding, setBinding] = useState(false);

  // Tenant regional defaults form state
  const [prefTenantId, setPrefTenantId] = useState('');
  const [prefLocale, setPrefLocale] = useState('');
  const [prefTimezone, setPrefTimezone] = useState('');
  const [savingPrefs, setSavingPrefs] = useState(false);

  // Double-confirm modal state
  const [confirmSpec, setConfirmSpec] = useState<ConfirmActionSpec | null>(null);
  const [confirmTarget, setConfirmTarget] = useState<{
    tenantId: string;
    nextStatus: 'suspended' | 'deprovisioning';
  } | null>(null);

  const localeOptions = [
    { value: '', label: t('tenants:inheritDefault') },
    ...locales.map((item) => ({ value: item.id, label: `${item.label} (${item.id})` })),
  ];
  const timezoneOptions = [
    { value: '', label: t('tenants:inheritDefault') },
    ...COMMON_TIMEZONES.map((tz) => ({ value: tz, label: tz })),
  ];

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const items = await adminApi.listTenants();
      setTenants(items);
      if (items.length > 0) {
        setBindTenantId((prev) => prev || items[0].id);
        setPrefTenantId((prev) => {
          const selected = items.find((item) => item.id === prev) ?? items[0];
          setPrefLocale(selected.default_locale ?? '');
          setPrefTimezone(selected.default_timezone ?? '');
          return selected.id;
        });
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

  const handleSelectPrefTenant = (tenantId: string) => {
    setPrefTenantId(tenantId);
    const match = tenants.find((item) => item.id === tenantId);
    setPrefLocale(match?.default_locale ?? '');
    setPrefTimezone(match?.default_timezone ?? '');
  };

  const handleCreateTenant = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite) return;
    setCreating(true);
    setError(null);
    const createdId = newId.trim();
    try {
      await adminApi.createTenant({
        id: createdId,
        name: newName.trim(),
        tier: newTier.trim() || null,
        default_locale: newLocale || undefined,
        default_timezone: newTimezone || undefined,
        cluster_binding: null,
      });
      setNewId('');
      setNewName('');
      setNewLocale('');
      setNewTimezone('');
      pushToast({
        tone: 'success',
        title: t('tenants:toastCreatedTitle'),
        message: t('tenants:toastCreatedMsg', { tenantId: createdId }),
      });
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
        title: t('tenants:toastBindingTitle'),
        message: t('tenants:toastBindingMsg', {
          tenantId: bindTenantId,
          namespace: bindNamespace.trim(),
          cluster: bindCluster.trim(),
          mode: bindMode,
        }),
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setBinding(false);
    }
  };

  const handleSaveTenantDefaults = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite || !prefTenantId) return;
    setSavingPrefs(true);
    setError(null);
    try {
      const updated = await adminApi.updateTenant(prefTenantId, {
        name: null,
        tier: null,
        status: null,
        default_locale: prefLocale || null,
        default_timezone: prefTimezone || null,
        confirm_token: null,
        confirm_phrase: null,
        idempotency_key: null,
      });
      pushToast({
        tone: 'success',
        title: t('tenants:toastDefaultsTitle'),
        message: t('tenants:toastDefaultsMsg', {
          tenantId: updated.id,
          locale: updated.default_locale ?? t('tenants:inheritDefault'),
          timezone: updated.default_timezone ?? t('tenants:inheritDefault'),
        }),
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSavingPrefs(false);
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
      pushToast({
        tone: 'success',
        title: t('tenants:toastReactivatedTitle'),
        message: t('tenants:toastReactivatedMsg', { tenantId: tenant.id }),
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const openStatusConfirm = (tenant: AdminTenantDto, nextStatus: 'suspended' | 'deprovisioning') => {
    setConfirmTarget({ tenantId: tenant.id, nextStatus });
    setConfirmSpec({
      title:
        nextStatus === 'suspended'
          ? t('tenants:suspendConfirmTitle', { tenantId: tenant.id })
          : t('tenants:deprovisionConfirmTitle', { tenantId: tenant.id }),
      action: nextStatus === 'suspended' ? 'tenant.suspend' : 'tenant.deprovision',
      targetRef: tenant.id,
      payload: { status: nextStatus },
      confirmButtonLabel:
        nextStatus === 'suspended'
          ? t('tenants:suspendConfirmBtn')
          : t('tenants:deprovisionConfirmBtn'),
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
      title: t('tenants:toastStatusTitle'),
      message: t('tenants:toastStatusMsg', {
        tenantId: confirmTarget.tenantId,
        status: t(`common:tenantStatus.${confirmTarget.nextStatus}`),
      }),
    });
    await load();
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">{t('tenants:title')}</h1>
          <p className="admin-page-subtitle">{t('tenants:subtitle')}</p>
        </div>
        <Button type="button" size="sm" onClick={load} disabled={loading}>
          <RefreshCw size={14} aria-hidden="true" />
          <span>{loading ? t('common:actions.refreshing') : t('common:actions.refresh')}</span>
        </Button>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('tenants:operationFailedTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {!canWrite ? (
        <StatusBanner tone="info" title={t('tenants:readOnlyTitle')}>
          {t('tenants:readOnlyBody')}
        </StatusBanner>
      ) : (
        <>
          <div className="admin-grid-2">
            <Card title={t('tenants:createTitle')} description={t('tenants:createDesc')}>
              <form onSubmit={handleCreateTenant} className="admin-form-grid">
                <div className="form-row">
                  <label htmlFor="create-tenant-id" className="form-label">
                    {t('tenants:tenantIdLabel')}
                  </label>
                  <input
                    id="create-tenant-id"
                    name="tenant_id"
                    type="text"
                    className="text-input admin-mono"
                    value={newId}
                    onChange={(e) => setNewId(e.target.value)}
                    required
                    placeholder={t('tenants:tenantIdPlaceholder')}
                  />
                </div>
                <div className="form-row">
                  <label htmlFor="create-tenant-name" className="form-label">
                    {t('tenants:displayNameLabel')}
                  </label>
                  <input
                    id="create-tenant-name"
                    name="tenant_name"
                    type="text"
                    className="text-input"
                    value={newName}
                    onChange={(e) => setNewName(e.target.value)}
                    required
                    placeholder={t('tenants:displayNamePlaceholder')}
                  />
                </div>
                <Select
                  label={t('tenants:tierLabel')}
                  value={newTier}
                  onChange={(e) => setNewTier(e.target.value)}
                  options={[
                    { value: 'standard', label: 'standard' },
                    { value: 'pro', label: 'pro' },
                    { value: 'enterprise', label: 'enterprise' },
                  ]}
                />
                <Select
                  label={t('tenants:defaultLocaleLabel')}
                  value={newLocale}
                  onChange={(e) => setNewLocale(e.target.value)}
                  options={localeOptions}
                />
                <Select
                  label={t('tenants:defaultTimezoneLabel')}
                  value={newTimezone}
                  onChange={(e) => setNewTimezone(e.target.value)}
                  options={timezoneOptions}
                />
                <Button type="submit" variant="primary" disabled={creating}>
                  {creating ? t('tenants:creating') : t('tenants:createButton')}
                </Button>
              </form>
            </Card>

            <Card title={t('tenants:bindTitle')} description={t('tenants:bindDesc')}>
              <form onSubmit={handleBindCluster} className="admin-form-grid">
                <Select
                  label={t('tenants:tenantSelectLabel')}
                  value={bindTenantId}
                  onChange={(e) => setBindTenantId(e.target.value)}
                  options={tenants.map((item) => ({ value: item.id, label: `${item.id} (${item.name})` }))}
                />
                <div className="form-row">
                  <label htmlFor="bind-ns" className="form-label">
                    {t('tenants:clusterNamespaceLabel')}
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
                    {t('tenants:clusterNameLabel')}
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
                  label={t('tenants:isolationModeLabel')}
                  value={bindMode}
                  onChange={(e) => setBindMode(e.target.value as ClusterIsolationMode)}
                  options={[
                    { value: 'shared', label: 'shared' },
                    { value: 'dedicated', label: 'dedicated' },
                  ]}
                />
                <Button type="submit" variant="primary" disabled={binding || !bindTenantId}>
                  {binding ? t('common:actions.saving') : t('tenants:saveBinding')}
                </Button>
              </form>
            </Card>
          </div>

          {tenants.length > 0 ? (
            <Card title={t('tenants:defaultsTitle')} description={t('tenants:defaultsDesc')}>
              <form onSubmit={handleSaveTenantDefaults} className="admin-form-grid">
                <Select
                  label={t('tenants:tenantSelectLabel')}
                  value={prefTenantId}
                  onChange={(e) => handleSelectPrefTenant(e.target.value)}
                  options={tenants.map((item) => ({ value: item.id, label: `${item.id} (${item.name})` }))}
                />
                <Select
                  label={t('tenants:defaultLocaleLabel')}
                  value={prefLocale}
                  onChange={(e) => setPrefLocale(e.target.value)}
                  options={localeOptions}
                />
                <Select
                  label={t('tenants:defaultTimezoneLabel')}
                  value={prefTimezone}
                  onChange={(e) => setPrefTimezone(e.target.value)}
                  options={timezoneOptions}
                />
                <Button type="submit" variant="primary" disabled={savingPrefs || !prefTenantId}>
                  {savingPrefs ? t('common:actions.saving') : t('tenants:saveDefaults')}
                </Button>
              </form>
            </Card>
          ) : null}
        </>
      )}

      <Card
        title={t('tenants:directoryTitle')}
        description={t('tenants:directoryDesc', { count: tenants.length })}
      >
        {tenants.length === 0 ? (
          <EmptyState title={t('tenants:emptyTitle')} />
        ) : (
          <div className="admin-table-wrap" tabIndex={0} role="region" aria-label={t('tenants:tableAria')}>
            <table className="admin-table">
              <thead>
                <tr>
                  <th>{t('tenants:colTenant')}</th>
                  <th>{t('tenants:colTier')}</th>
                  <th>{t('tenants:colStatus')}</th>
                  <th>{t('tenants:colLocaleTz')}</th>
                  <th>{t('tenants:colCounts')}</th>
                  <th>{t('tenants:colBinding')}</th>
                  <th>{t('tenants:colUpdated')}</th>
                  <th>{t('tenants:colActions')}</th>
                </tr>
              </thead>
              <tbody>
                {tenants.map((item) => (
                  <tr key={item.id}>
                    <td>
                      <div className="admin-mono">{item.id}</div>
                      <div className="admin-muted">{item.name}</div>
                    </td>
                    <td>
                      <Badge tone="neutral">{item.tier}</Badge>
                    </td>
                    <td>
                      <TenantStatusBadge status={item.status} />
                    </td>
                    <td className="admin-mono">
                      <div>{item.default_locale ?? '-'}</div>
                      <div className="admin-muted">{item.default_timezone ?? '-'}</div>
                    </td>
                    <td className="admin-mono">
                      {item.member_count} / {item.active_api_key_count} / {item.session_count}
                    </td>
                    <td>
                      {item.cluster_binding ? (
                        <div className="admin-badge-group">
                          <span className="admin-mono">
                            {item.cluster_binding.cluster_namespace}/{item.cluster_binding.cluster_name}
                          </span>
                          <Badge tone={item.cluster_binding.isolation_mode === 'dedicated' ? 'violet' : 'neutral'}>
                            {item.cluster_binding.isolation_mode}
                          </Badge>
                        </div>
                      ) : (
                        <span className="admin-muted">{t('tenants:unbound')}</span>
                      )}
                    </td>
                    <td className="admin-mono">{formatTimestamp(item.updated_at_ms)}</td>
                    <td>
                      <div className="admin-actions-row">
                        {item.status === 'active' ? (
                          <Button
                            type="button"
                            size="sm"
                            variant="danger"
                            disabled={!canWrite}
                            onClick={() => openStatusConfirm(item, 'suspended')}
                          >
                            {t('tenants:suspend')}
                          </Button>
                        ) : (
                          <Button
                            type="button"
                            size="sm"
                            variant="primary"
                            disabled={!canWrite}
                            onClick={() => void handleReactivate(item)}
                          >
                            {t('tenants:reactivate')}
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
