import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { PlatformAuditAccessKind } from '@agistack/admin-contracts/generated/PlatformAuditAccessKind';
import type { PlatformAuditEventDto } from '@agistack/admin-contracts/generated/PlatformAuditEventDto';
import type { PlatformAuditOutcome } from '@agistack/admin-contracts/generated/PlatformAuditOutcome';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner } from '@agistack/ui-primitives';

import { adminApi } from '@/api/adminApi';
import { AuditOutcomeBadge } from '@/components/StatusIndicators';
import { errorMessage, formatTimestamp } from '@/utils/format';

const PAGE_SIZE = 50;

interface AuditFilters {
  tenant: string;
  actor: string;
  action: string;
  accessKind: '' | PlatformAuditAccessKind;
  outcome: '' | PlatformAuditOutcome;
}

const EMPTY_FILTERS: AuditFilters = {
  tenant: '',
  actor: '',
  action: '',
  accessKind: '',
  outcome: '',
};

export function AuditView() {
  const [events, setEvents] = useState<PlatformAuditEventDto[]>([]);
  const [total, setTotal] = useState(0);
  const [offset, setOffset] = useState(0);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [expandedId, setExpandedId] = useState<string | null>(null);

  // Draft filter inputs (committed only on Apply Filters submit)
  const [tenantFilter, setTenantFilter] = useState('');
  const [actorFilter, setActorFilter] = useState('');
  const [actionFilter, setActionFilter] = useState('');
  const [accessKind, setAccessKind] = useState<'' | PlatformAuditAccessKind>('');
  const [outcome, setOutcome] = useState<'' | PlatformAuditOutcome>('');
  const [appliedFilters, setAppliedFilters] = useState<AuditFilters>(EMPTY_FILTERS);

  const load = useCallback(async (nextOffset: number, filters: AuditFilters) => {
    setLoading(true);
    setError(null);
    try {
      const res = await adminApi.queryAudit({
        target_tenant_id: filters.tenant.trim() || undefined,
        actor_user_id: filters.actor.trim() || undefined,
        action: filters.action.trim() || undefined,
        access_kind: filters.accessKind || undefined,
        outcome: filters.outcome || undefined,
        limit: PAGE_SIZE,
        offset: nextOffset,
      });
      setEvents(res.events);
      setTotal(res.total);
      setOffset(nextOffset);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load(0, appliedFilters);
  }, [appliedFilters, load]);

  const handleFilterSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setAppliedFilters({
      tenant: tenantFilter,
      actor: actorFilter,
      action: actionFilter,
      accessKind,
      outcome,
    });
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">Immutable Platform Audit Trail</h1>
          <p className="admin-page-subtitle">
            Trace-correlated, recursively redacted governance events across Admin API and Host data plane.
          </p>
        </div>
        <Button type="button" size="sm" onClick={() => void load(offset, appliedFilters)} disabled={loading}>
          <RefreshCw size={14} aria-hidden="true" />
          <span>Refresh</span>
        </Button>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Audit query failed" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      <Card title="Filter Audit Events">
        <div role="search">
          <form onSubmit={handleFilterSubmit} className="admin-filter-bar">
            <div className="form-row admin-filter-field">
              <label htmlFor="audit-tenant" className="form-label">Target Tenant</label>
              <input id="audit-tenant" type="text" className="text-input admin-mono" value={tenantFilter} onChange={(e) => setTenantFilter(e.target.value)} placeholder="tenant-alpha" />
            </div>
            <div className="form-row admin-filter-field">
              <label htmlFor="audit-actor" className="form-label">Actor User ID</label>
              <input id="audit-actor" type="text" className="text-input admin-mono" value={actorFilter} onChange={(e) => setActorFilter(e.target.value)} />
            </div>
            <div className="form-row admin-filter-field">
              <label htmlFor="audit-action" className="form-label">Action</label>
              <input id="audit-action" type="text" className="text-input admin-mono" value={actionFilter} onChange={(e) => setActionFilter(e.target.value)} placeholder="tenant.suspend" />
            </div>
            <div className="admin-filter-field">
              <Select
                label="Access Kind"
                value={accessKind}
                onChange={(e) => setAccessKind(e.target.value as '' | PlatformAuditAccessKind)}
                options={[
                  { value: '', label: 'All' },
                  { value: 'read', label: 'read' },
                  { value: 'write', label: 'write' },
                ]}
              />
            </div>
            <div className="admin-filter-field">
              <Select
                label="Outcome"
                value={outcome}
                onChange={(e) => setOutcome(e.target.value as '' | PlatformAuditOutcome)}
                options={[
                  { value: '', label: 'All' },
                  { value: 'allowed', label: 'allowed' },
                  { value: 'denied', label: 'denied' },
                  { value: 'failed', label: 'failed' },
                ]}
              />
            </div>
            <Button type="submit" variant="primary">Apply Filters</Button>
          </form>
        </div>
      </Card>

      <Card
        title="Audit Events"
        description={`Showing ${events.length} of ${total} matching event(s)`}
        headerAction={
          <div className="admin-actions-row">
            <Button
              type="button"
              size="sm"
              disabled={offset === 0 || loading}
              onClick={() => void load(Math.max(0, offset - PAGE_SIZE), appliedFilters)}
            >
              Previous
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={offset + PAGE_SIZE >= total || loading}
              onClick={() => void load(offset + PAGE_SIZE, appliedFilters)}
            >
              Next
            </Button>
          </div>
        }
      >
        {events.length === 0 ? (
          <EmptyState title="No matching audit events" />
        ) : (
          <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Audit trail table">
            <table className="admin-table">
              <thead>
                <tr>
                  <th>Time</th>
                  <th>Actor</th>
                  <th>Target Tenant</th>
                  <th>Action & Resource</th>
                  <th>Kind / Outcome</th>
                  <th>Summary</th>
                </tr>
              </thead>
              <tbody>
                {events.map((ev) => {
                  const isOpen = expandedId === ev.event_id;
                  return (
                    <tr key={ev.event_id}>
                      <td className="admin-mono">{formatTimestamp(ev.occurred_at_ms)}</td>
                      <td className="admin-mono">
                        <div>{ev.actor_user_id}</div>
                        <div className="admin-muted">{ev.actor_role}</div>
                      </td>
                      <td className="admin-mono">{ev.target_tenant_id ?? '-'}</td>
                      <td className="admin-mono">
                        <div>{ev.action}</div>
                        <div className="admin-muted">
                          {ev.resource_type}:{ev.resource_id}
                        </div>
                        {ev.reason ? <div className="admin-muted">reason: {ev.reason}</div> : null}
                      </td>
                      <td>
                        <div className="admin-badge-group">
                          <Badge tone="neutral" caps>{ev.access_kind}</Badge>
                          <AuditOutcomeBadge outcome={ev.outcome} />
                        </div>
                      </td>
                      <td>
                        <Button
                          type="button"
                          size="sm"
                          variant="ghost"
                          aria-expanded={isOpen}
                          onClick={() => setExpandedId(isOpen ? null : ev.event_id)}
                        >
                          {isOpen ? 'Hide JSON' : 'Inspect JSON'}
                        </Button>
                        {isOpen ? (
                          <pre className="admin-code-block">{JSON.stringify(ev.summary, null, 2)}</pre>
                        ) : null}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </Card>
    </div>
  );
}
