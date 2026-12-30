import { useCallback, useEffect, useState } from 'react';
import type { AdminOverviewDto } from '@agistack/admin-contracts/generated/AdminOverviewDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, StatusBanner } from '@agistack/ui-primitives';

import { adminApi } from '@/api/adminApi';
import { AuditOutcomeBadge, FreshnessBadge } from '@/components/StatusIndicators';
import { errorMessage, formatNumber, formatTimestamp } from '@/utils/format';

export function OverviewView() {
  const [overview, setOverview] = useState<AdminOverviewDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setOverview(await adminApi.getOverview());
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">Platform Overview</h1>
          <p className="admin-page-subtitle">
            Global multi-tenant posture, operator health, sandbox providers, and recent audit trail.
          </p>
        </div>
        <div className="admin-actions-row">
          {overview ? <FreshnessBadge state={overview.freshness} label="Control Plane" /> : null}
          <Button type="button" variant="default" size="sm" onClick={load} disabled={loading}>
            <RefreshCw size={14} aria-hidden="true" />
            <span>{loading ? 'Refreshing...' : 'Refresh'}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Failed to load overview" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {overview ? (
        <>
          <section className="admin-kpi-grid" aria-label="Platform key metrics">
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">Tenants</span>
              <span className="admin-kpi-value">{formatNumber(overview.total_tenants)}</span>
              <span className="admin-kpi-meta">
                {overview.active_tenants} active / {overview.suspended_tenants} suspended
              </span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">Users</span>
              <span className="admin-kpi-value">{formatNumber(overview.total_users)}</span>
              <span className="admin-kpi-meta">Observed {formatTimestamp(overview.observed_at_ms)}</span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">Active Quota Reservations</span>
              <span className="admin-kpi-value">{formatNumber(overview.active_reservations)}</span>
              <span className="admin-kpi-meta">Cross-replica leased reservations</span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">Active External Sandboxes</span>
              <span className="admin-kpi-value">{formatNumber(overview.active_sandboxes)}</span>
              <span className="admin-kpi-meta">{overview.providers.length} registered provider(s)</span>
            </div>
          </section>

          <div className="admin-grid-2">
            <Card
              title="Kubernetes Operator Posture"
              description="Declarative CR controller health and reconciliation freshness"
              headerAction={
                overview.operator_status ? (
                  <FreshnessBadge state={overview.operator_status.freshness} label="Operator" />
                ) : (
                  <FreshnessBadge state="unknown" label="Operator" />
                )
              }
            >
              {overview.operator_status ? (
                <div className="admin-section-stack">
                  <div className="admin-badge-group">
                    <Badge tone={overview.operator_status.reachable ? 'ok' : 'err'}>
                      {overview.operator_status.reachable ? 'Reachable' : 'Unreachable'}
                    </Badge>
                    <Badge tone={overview.operator_status.ready ? 'ok' : 'warn'}>
                      {overview.operator_status.ready ? 'Ready' : 'Not Ready'}
                    </Badge>
                    <Badge tone={overview.operator_status.is_leader ? 'violet' : 'neutral'}>
                      {overview.operator_status.is_leader ? 'Leader' : 'Standby'}
                    </Badge>
                    {overview.operator_status.version ? (
                      <Badge tone="neutral">v{overview.operator_status.version}</Badge>
                    ) : null}
                  </div>
                  <div className="admin-muted">
                    Watch scope: {overview.operator_status.watch_namespace ?? 'Cluster-wide'} | Reconciles:{' '}
                    {formatNumber(overview.operator_status.reconciles_total ?? 0)} | Errors:{' '}
                    {formatNumber(overview.operator_status.reconcile_errors_total ?? 0)}
                  </div>
                  {overview.operator_status.error_detail ? (
                    <StatusBanner tone="warning" title="Operator notice">
                      {overview.operator_status.error_detail}
                    </StatusBanner>
                  ) : null}
                </div>
              ) : (
                <EmptyState
                  title="Operator telemetry unavailable"
                  description="Enable AGISTACK_OPERATOR_CONTROL_ENABLED to connect to the Kubernetes Operator."
                />
              )}
            </Card>

            <Card
              title="External Sandbox Providers"
              description="Freshness and health state per configured sandbox backend"
            >
              {overview.providers.length === 0 ? (
                <EmptyState
                  title="No providers registered"
                  description="Register CubeSandbox or E2B-compatible endpoints under Sandboxes."
                />
              ) : (
                <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Providers summary">
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>Provider</th>
                        <th>Kind</th>
                        <th>Health</th>
                        <th>Freshness</th>
                      </tr>
                    </thead>
                    <tbody>
                      {overview.providers.map((p) => (
                        <tr key={p.provider_id}>
                          <td className="admin-mono">{p.provider_id}</td>
                          <td>{p.kind}</td>
                          <td>
                            <Badge tone={p.health_status === 'healthy' ? 'ok' : 'warn'}>
                              {p.health_status}
                            </Badge>
                          </td>
                          <td>
                            <FreshnessBadge state={p.freshness} />
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </Card>
          </div>

          <Card title="AgiStackCluster Fleet" description="Bound tenant counts and desired vs ready replicas">
            {overview.clusters.length === 0 ? (
              <EmptyState
                title="No clusters discovered"
                description="No AgiStackCluster resources are visible in your authorized namespace scope."
              />
            ) : (
              <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Clusters summary">
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>Cluster</th>
                      <th>Phase</th>
                      <th>Replicas</th>
                      <th>Bound Tenants</th>
                      <th>Freshness</th>
                    </tr>
                  </thead>
                  <tbody>
                    {overview.clusters.map((c) => (
                      <tr key={`${c.namespace}/${c.name}`}>
                        <td className="admin-mono">
                          {c.namespace}/{c.name}
                        </td>
                        <td>
                          <Badge tone={c.phase === 'Ready' ? 'ok' : 'warn'}>{c.phase}</Badge>
                        </td>
                        <td>
                          {c.ready_replicas}/{c.desired_replicas}
                        </td>
                        <td>{c.bound_tenant_count}</td>
                        <td>
                          <FreshnessBadge state={c.freshness} />
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Card>

          <Card title="Recent Platform Audit Activity" description="Latest 20 redacted governance events">
            {overview.recent_audit.length === 0 ? (
              <EmptyState title="No audit events yet" />
            ) : (
              <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Recent audit events">
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>Time</th>
                      <th>Actor</th>
                      <th>Action</th>
                      <th>Resource</th>
                      <th>Outcome</th>
                    </tr>
                  </thead>
                  <tbody>
                    {overview.recent_audit.map((ev) => (
                      <tr key={ev.event_id}>
                        <td className="admin-mono">{formatTimestamp(ev.occurred_at_ms)}</td>
                        <td className="admin-mono">
                          {ev.actor_user_id} ({ev.actor_role})
                        </td>
                        <td className="admin-mono">{ev.action}</td>
                        <td className="admin-mono">
                          {ev.resource_type}:{ev.resource_id}
                        </td>
                        <td>
                          <AuditOutcomeBadge outcome={ev.outcome} />
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Card>
        </>
      ) : null}
    </div>
  );
}
