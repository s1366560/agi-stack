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
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatNumber, formatTimestamp, generateIdempotencyKey } from '@/utils/format';

type LimitKey = keyof TenantQuotaLimitsDto;

const LIMIT_FIELDS: readonly { key: LimitKey; label: string }[] = [
  { key: 'max_members', label: 'Max Members' },
  { key: 'max_api_keys', label: 'Max API Keys' },
  { key: 'max_sessions', label: 'Max Sessions' },
  { key: 'max_ui_leases', label: 'Max UI Leases' },
  { key: 'max_concurrent_turns', label: 'Max Concurrent Turns' },
  { key: 'max_concurrent_sandboxes', label: 'Max Concurrent Sandboxes' },
  { key: 'max_storage_bytes', label: 'Max Storage Bytes' },
  { key: 'max_monthly_model_tokens', label: 'Max Monthly Model Tokens' },
  { key: 'max_sandbox_vcpu_millis', label: 'Max Sandbox vCPU Millis' },
  { key: 'max_sandbox_memory_mb', label: 'Max Sandbox Memory (MB)' },
];

function limitsToDraft(limits: TenantQuotaLimitsDto): Record<LimitKey, string> {
  const draft = {} as Record<LimitKey, string>;
  for (const field of LIMIT_FIELDS) {
    const val = limits[field.key];
    draft[field.key] = val === null ? '' : String(val);
  }
  return draft;
}

export function QuotasView() {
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
      for (const field of LIMIT_FIELDS) {
        const raw = draftLimits[field.key].trim();
        if (raw === '') {
          limits[field.key] = null;
        } else {
          const parsed = Number(raw);
          if (!Number.isInteger(parsed) || parsed < 0) {
            throw new Error(`${field.label} must be a non-negative integer or blank for unbounded`);
          }
          limits[field.key] = parsed;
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
        title: 'Quota policy updated',
        message: `${selectedTenantId} policy revision ${updated.revision}`,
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
          <h1 className="admin-page-title">Quotas, Usage, Reservations & Ledger</h1>
          <p className="admin-page-subtitle">
            10-dimension optimistic-concurrency quota policy with truthful metering disclosure (authoritative / estimated / unsupported).
          </p>
        </div>
        <div className="admin-actions-row">
          <Select
            aria-label="Select tenant for quota inspection"
            value={selectedTenantId ?? ''}
            onChange={(e) => setSelectedTenantId(e.target.value || null)}
            options={tenants.map((t) => ({ value: t.id, label: `${t.id} (${t.name})` }))}
          />
          <Button
            type="button"
            size="sm"
            onClick={() => selectedTenantId && void loadTenantQuota(selectedTenantId)}
            disabled={loading || !selectedTenantId}
          >
            <RefreshCw size={14} aria-hidden="true" />
            <span>Refresh</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Quota operation failed" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {usage ? (
        <Card
          title="Live Usage & Metering Truthfulness"
          description={`Policy revision ${String(usage.policy_revision)} | Observed ${formatTimestamp(usage.observed_at_ms)}`}
        >
          <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Tenant usage breakdown">
            <table className="admin-table">
              <thead>
                <tr>
                  <th>Dimension</th>
                  <th>Metering Support</th>
                  <th>Used</th>
                  <th>Reserved</th>
                  <th>Limit</th>
                  <th>Note</th>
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
                    <td className="admin-mono">{item.used === null ? 'N/A' : formatNumber(item.used)}</td>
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
          title="10-Dimension Quota Policy"
          description={`Revision ${policy.revision} | Updated by ${policy.updated_by} at ${formatTimestamp(policy.updated_at_ms)}`}
        >
          <form onSubmit={handleSaveQuota} className="admin-section-stack">
            <div className="admin-form-grid">
              <Select
                label="Enforcement Mode"
                value={enforcementMode}
                disabled={!canWrite}
                onChange={(e) => setEnforcementMode(e.target.value)}
                options={[
                  { value: 'enforce', label: 'enforce (reject over-quota with 429)' },
                  { value: 'audit_only', label: 'audit_only (record without rejecting)' },
                ]}
              />
              {LIMIT_FIELDS.map((field) => (
                <div key={field.key} className="form-row">
                  <label htmlFor={`quota-${field.key}`} className="form-label">
                    {field.label}
                  </label>
                  <input
                    id={`quota-${field.key}`}
                    name={field.key}
                    type="text"
                    inputMode="numeric"
                    className="text-input admin-mono"
                    disabled={!canWrite}
                    value={draftLimits[field.key]}
                    onChange={(e) =>
                      setDraftLimits((prev) => (prev ? { ...prev, [field.key]: e.target.value } : prev))
                    }
                    placeholder="Unbounded"
                  />
                </div>
              ))}
            </div>
            <div>
              <Button type="submit" variant="primary" disabled={!canWrite || saving}>
                {saving ? 'Saving Policy...' : `Save Policy (expected_revision=${policy.revision})`}
              </Button>
            </div>
          </form>
        </Card>
      ) : null}

      <div className="admin-grid-2">
        <Card
          title="Quota Reservations"
          description="Renewable lease-backed reservations"
          headerAction={
            <label className="admin-checkbox-row">
              <input
                type="checkbox"
                checked={activeOnly}
                onChange={(e) => setActiveOnly(e.target.checked)}
              />
              <span>Active only</span>
            </label>
          }
        >
          {reservations.length === 0 ? (
            <EmptyState title="No reservations" />
          ) : (
            <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Reservations table">
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>Dimension</th>
                    <th>Amount</th>
                    <th>State</th>
                    <th>Resource</th>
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

        <Card title="Usage Ledger Events" description="Append-only authoritative ledger entries">
          {ledger.length === 0 ? (
            <EmptyState title="No usage ledger events yet" />
          ) : (
            <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Usage ledger table">
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>Time</th>
                    <th>Dimension</th>
                    <th>Delta</th>
                    <th>Resource</th>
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
