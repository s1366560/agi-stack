import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { AdminTenantDto } from '@agistack/admin-contracts/generated/AdminTenantDto';
import type { QuotaReservationDto } from '@agistack/admin-contracts/generated/QuotaReservationDto';
import type { TenantQuotaLimitsDto } from '@agistack/admin-contracts/generated/TenantQuotaLimitsDto';
import type { TenantQuotaPolicyDto } from '@agistack/admin-contracts/generated/TenantQuotaPolicyDto';
import type { TenantUsageSummaryDto } from '@agistack/admin-contracts/generated/TenantUsageSummaryDto';
import type { UsageLedgerEventDto } from '@agistack/admin-contracts/generated/UsageLedgerEventDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { MeteringSupportBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatNumber, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

type LimitKey = keyof TenantQuotaLimitsDto;

const LIMIT_FIELD_KEYS: readonly LimitKey[] = [
  'max_members',
  'max_api_keys',
  'max_sessions',
  'max_ui_leases',
  'max_concurrent_turns',
  'max_concurrent_sandboxes',
  'max_storage_bytes',
  'max_monthly_model_tokens',
  'max_sandbox_vcpu_millis',
  'max_sandbox_memory_mb',
];

function limitsToDraft(limits: TenantQuotaLimitsDto): Record<LimitKey, string> {
  const draft = {} as Record<LimitKey, string>;
  for (const key of LIMIT_FIELD_KEYS) {
    const val = limits[key];
    draft[key] = val === null ? '' : String(val);
  }
  return draft;
}

export function QuotasView() {
  const { t } = useAdminI18n();
  const { principal, selectedTenantId, setSelectedTenantId } = useAdminStore(
    useShallow((s) => ({
      principal: s.principal,
      selectedTenantId: s.selectedTenantId,
      setSelectedTenantId: s.setSelectedTenantId,
    })),
  );
  const canWrite = isPlatformSuperadmin(principal);
  const { pushToast } = useToast();

  const [tenants, setTenants] = useState<AdminTenantDto[]>([]);
  const [policy, setPolicy] = useState<TenantQuotaPolicyDto | null>(null);
  const [usage, setUsage] = useState<TenantUsageSummaryDto | null>(null);
  const [reservations, setReservations] = useState<QuotaReservationDto[]>([]);
  const [ledger, setLedger] = useState<UsageLedgerEventDto[]>([]);
  const [draftLimits, setDraftLimits] = useState<Record<LimitKey, string> | null>(null);
  const [enforcementMode, setEnforcementMode] = useState('enforce');
  const [activeOnly, setActiveOnly] = useState(false);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const loadTenants = useCallback(async () => {
    const list = await adminApi.listTenants();
    setTenants(list);
    if (!selectedTenantId && list.length > 0) {
      setSelectedTenantId(list[0].id);
    }
    return list;
  }, [selectedTenantId, setSelectedTenantId]);

  const loadTenantQuota = useCallback(
    async (tenantId: string) => {
      setLoading(true);
      setError(null);
      try {
        const [pol, usg, res, led] = await Promise.all([
          adminApi.getQuota(tenantId),
          adminApi.getUsage(tenantId),
          adminApi.listReservations(tenantId, activeOnly),
          adminApi.listLedger(tenantId, 100),
        ]);
        setPolicy(pol);
        setUsage(usg);
        setReservations(res);
        setLedger(led);
        setDraftLimits(limitsToDraft(pol.limits));
        setEnforcementMode(pol.enforcement_mode);
      } catch (err) {
        setError(errorMessage(err));
      } finally {
        setLoading(false);
      }
    },
    [activeOnly],
  );

  useEffect(() => {
    void loadTenants().catch((err) => setError(errorMessage(err)));
  }, [loadTenants]);

  useEffect(() => {
    if (selectedTenantId) {
      void loadTenantQuota(selectedTenantId);
    }
  }, [selectedTenantId, loadTenantQuota]);

  const handleSaveQuota = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite || !selectedTenantId || !policy || !draftLimits) return;
    setSaving(true);
    setError(null);
    try {
      const limits = {} as TenantQuotaLimitsDto;
      for (const key of LIMIT_FIELD_KEYS) {
        const raw = draftLimits[key].trim();
        if (raw === '') {
          limits[key] = null;
        } else {
          const parsed = Number(raw);
          if (!Number.isInteger(parsed) || parsed < 0) {
            throw new Error(
              t('quotas:invalidLimitError', { label: t(`quotas:fields.${key}`) }),
            );
          }
          limits[key] = parsed;
        }
      }
      const updated = await adminApi.updateQuota(selectedTenantId, {
        expected_revision: policy.revision,
        enforcement_mode: enforcementMode,
        limits,
        idempotency_key: generateIdempotencyKey('quota-update'),
      });
      setPolicy(updated);
      setDraftLimits(limitsToDraft(updated.limits));
      pushToast({
        tone: 'success',
        title: t('quotas:toastUpdatedTitle'),
        message: t('quotas:toastUpdatedMsg', {
          tenantId: selectedTenantId,
          revision: updated.revision,
        }),
      });
      await loadTenantQuota(selectedTenantId);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">{t('quotas:title')}</h1>
          <p className="admin-page-subtitle">{t('quotas:subtitle')}</p>
        </div>
        <div className="admin-actions-row">
          <Select
            aria-label={t('quotas:selectTenantAria')}
            value={selectedTenantId ?? ''}
            onChange={(e) => setSelectedTenantId(e.target.value || null)}
            options={tenants.map((item) => ({ value: item.id, label: `${item.id} (${item.name})` }))}
          />
          <Button
            type="button"
            size="sm"
            onClick={() => selectedTenantId && void loadTenantQuota(selectedTenantId)}
            disabled={loading || !selectedTenantId}
          >
            <RefreshCw size={14} aria-hidden="true" />
            <span>{t('common:actions.refresh')}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('quotas:operationFailedTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {usage ? (
        <Card
          title={t('quotas:usageTitle')}
          description={t('quotas:usageDesc', {
            revision: String(usage.policy_revision),
            time: formatTimestamp(usage.observed_at_ms),
          })}
        >
          <div
            className="admin-table-wrap"
            tabIndex={0}
            role="region"
            aria-label={t('quotas:usageTableAria')}
          >
            <table className="admin-table">
              <thead>
                <tr>
                  <th>{t('quotas:colDimension')}</th>
                  <th>{t('quotas:colSupport')}</th>
                  <th>{t('quotas:colUsed')}</th>
                  <th>{t('quotas:colReserved')}</th>
                  <th>{t('quotas:colLimit')}</th>
                  <th>{t('quotas:colNote')}</th>
                </tr>
              </thead>
              <tbody>
                {usage.items.map((item) => (
                  <tr key={item.dimension}>
                    <td className="admin-mono">
                      {item.dimension} ({item.unit})
                    </td>
                    <td>
                      <MeteringSupportBadge support={item.support} />
                    </td>
                    <td className="admin-mono">
                      {item.used === null ? t('common:values.notAvailable') : formatNumber(item.used)}
                    </td>
                    <td className="admin-mono">{formatNumber(item.reserved)}</td>
                    <td className="admin-mono">{formatNumber(item.limit)}</td>
                    <td className="admin-muted">{item.note}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      ) : null}

      {policy && draftLimits ? (
        <Card
          title={t('quotas:policyTitle')}
          description={t('quotas:policyDesc', {
            revision: policy.revision,
            updatedBy: policy.updated_by,
            time: formatTimestamp(policy.updated_at_ms),
          })}
        >
          <form onSubmit={handleSaveQuota} className="admin-section-stack">
            <div className="admin-form-grid">
              <Select
                label={t('quotas:enforcementMode')}
                value={enforcementMode}
                disabled={!canWrite}
                onChange={(e) => setEnforcementMode(e.target.value)}
                options={[
                  { value: 'enforce', label: t('quotas:modeEnforce') },
                  { value: 'audit_only', label: t('quotas:modeAuditOnly') },
                ]}
              />
              {LIMIT_FIELD_KEYS.map((key) => (
                <div key={key} className="form-row">
                  <label htmlFor={`quota-${key}`} className="form-label">
                    {t(`quotas:fields.${key}`)}
                  </label>
                  <input
                    id={`quota-${key}`}
                    name={key}
                    type="text"
                    inputMode="numeric"
                    className="text-input admin-mono"
                    disabled={!canWrite}
                    value={draftLimits[key]}
                    onChange={(e) =>
                      setDraftLimits((prev) => (prev ? { ...prev, [key]: e.target.value } : prev))
                    }
                    placeholder={t('common:values.unbounded')}
                  />
                </div>
              ))}
            </div>
            <div>
              <Button type="submit" variant="primary" disabled={!canWrite || saving}>
                {saving
                  ? t('quotas:savingPolicy')
                  : t('quotas:savePolicy', { revision: policy.revision })}
              </Button>
            </div>
          </form>
        </Card>
      ) : null}

      <div className="admin-grid-2">
        <Card
          title={t('quotas:reservationsTitle')}
          description={t('quotas:reservationsDesc')}
          headerAction={
            <label className="admin-checkbox-row">
              <input
                type="checkbox"
                checked={activeOnly}
                onChange={(e) => setActiveOnly(e.target.checked)}
              />
              <span>{t('quotas:activeOnly')}</span>
            </label>
          }
        >
          {reservations.length === 0 ? (
            <EmptyState title={t('quotas:noReservations')} />
          ) : (
            <div
              className="admin-table-wrap"
              tabIndex={0}
              role="region"
              aria-label={t('quotas:reservationsTableAria')}
            >
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>{t('quotas:colDimension')}</th>
                    <th>{t('quotas:colAmount')}</th>
                    <th>{t('quotas:colState')}</th>
                    <th>{t('quotas:colResource')}</th>
                  </tr>
                </thead>
                <tbody>
                  {reservations.map((r) => (
                    <tr key={r.reservation_id}>
                      <td className="admin-mono">{r.dimension}</td>
                      <td className="admin-mono">{r.amount}</td>
                      <td>
                        <Badge tone={r.state === 'active' ? 'warn' : r.state === 'committed' ? 'ok' : 'neutral'}>
                          {r.state}
                        </Badge>
                      </td>
                      <td className="admin-mono">{r.resource_ref}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>

        <Card title={t('quotas:ledgerTitle')} description={t('quotas:ledgerDesc')}>
          {ledger.length === 0 ? (
            <EmptyState title={t('quotas:noLedger')} />
          ) : (
            <div
              className="admin-table-wrap"
              tabIndex={0}
              role="region"
              aria-label={t('quotas:ledgerTableAria')}
            >
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>{t('quotas:colTime')}</th>
                    <th>{t('quotas:colDimension')}</th>
                    <th>{t('quotas:colDelta')}</th>
                    <th>{t('quotas:colResource')}</th>
                  </tr>
                </thead>
                <tbody>
                  {ledger.map((e) => (
                    <tr key={e.event_id}>
                      <td className="admin-mono">{formatTimestamp(e.recorded_at_ms)}</td>
                      <td className="admin-mono">{e.dimension}</td>
                      <td className="admin-mono">
                        {e.delta > 0 ? `+${e.delta}` : e.delta} {e.unit}
                      </td>
                      <td className="admin-mono">{e.resource_ref}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>
      </div>
    </div>
  );
}
