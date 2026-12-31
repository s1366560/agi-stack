import { useCallback, useEffect, useState } from 'react';
import type { AdminOverviewDto } from '@agistack/admin-contracts/generated/AdminOverviewDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, StatusBanner } from '@agistack/ui-primitives';

import { adminApi } from '@/api/adminApi';
import { AuditOutcomeBadge, FreshnessBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { errorMessage, formatNumber, formatTimestamp } from '@/utils/format';

export function OverviewView() {
  const { t } = useAdminI18n();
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
          <h1 className="admin-page-title">{t('overview:title')}</h1>
          <p className="admin-page-subtitle">{t('overview:subtitle')}</p>
        </div>
        <div className="admin-actions-row">
          {overview ? (
            <FreshnessBadge state={overview.freshness} label={t('overview:controlPlaneLabel')} />
          ) : null}
          <Button type="button" variant="default" size="sm" onClick={load} disabled={loading}>
            <RefreshCw size={14} aria-hidden="true" />
            <span>{loading ? t('common:actions.refreshing') : t('common:actions.refresh')}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('overview:loadFailedTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {overview ? (
        <>
          <section className="admin-kpi-grid" aria-label={t('overview:kpiAria')}>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">{t('overview:kpi.tenants')}</span>
              <span className="admin-kpi-value">{formatNumber(overview.total_tenants)}</span>
              <span className="admin-kpi-meta">
                {t('overview:kpi.tenantsMeta', {
                  active: overview.active_tenants,
                  suspended: overview.suspended_tenants,
                })}
              </span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">{t('overview:kpi.users')}</span>
              <span className="admin-kpi-value">{formatNumber(overview.total_users)}</span>
              <span className="admin-kpi-meta">
                {t('overview:kpi.observedAt', { time: formatTimestamp(overview.observed_at_ms) })}
              </span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">{t('overview:kpi.reservations')}</span>
              <span className="admin-kpi-value">{formatNumber(overview.active_reservations)}</span>
              <span className="admin-kpi-meta">{t('overview:kpi.reservationsMeta')}</span>
            </div>
            <div className="admin-kpi-card">
              <span className="admin-kpi-label">{t('overview:kpi.sandboxes')}</span>
              <span className="admin-kpi-value">{formatNumber(overview.active_sandboxes)}</span>
              <span className="admin-kpi-meta">
                {t('overview:kpi.sandboxesMeta', { count: overview.providers.length })}
              </span>
            </div>
          </section>

          <div className="admin-grid-2">
            <Card
              title={t('overview:operator.title')}
              description={t('overview:operator.description')}
              headerAction={
                overview.operator_status ? (
                  <FreshnessBadge
                    state={overview.operator_status.freshness}
                    label={t('overview:operator.label')}
                  />
                ) : (
                  <FreshnessBadge state="unknown" label={t('overview:operator.label')} />
                )
              }
            >
              {overview.operator_status ? (
                <div className="admin-section-stack">
                  <div className="admin-badge-group">
                    <Badge tone={overview.operator_status.reachable ? 'ok' : 'err'}>
                      {overview.operator_status.reachable
                        ? t('overview:operator.reachable')
                        : t('overview:operator.unreachable')}
                    </Badge>
                    <Badge tone={overview.operator_status.ready ? 'ok' : 'warn'}>
                      {overview.operator_status.ready
                        ? t('overview:operator.ready')
                        : t('overview:operator.notReady')}
                    </Badge>
                    <Badge tone={overview.operator_status.is_leader ? 'violet' : 'neutral'}>
                      {overview.operator_status.is_leader
                        ? t('overview:operator.leader')
                        : t('overview:operator.standby')}
                    </Badge>
                    {overview.operator_status.version ? (
                      <Badge tone="neutral">v{overview.operator_status.version}</Badge>
                    ) : null}
                  </div>
                  <div className="admin-muted">
                    {t('overview:operator.metricsLine', {
                      scope:
                        overview.operator_status.watch_namespace ??
                        t('overview:operator.clusterWide'),
                      reconciles: formatNumber(overview.operator_status.reconciles_total ?? 0),
                      errors: formatNumber(overview.operator_status.reconcile_errors_total ?? 0),
                    })}
                  </div>
                  {overview.operator_status.error_detail ? (
                    <StatusBanner tone="warning" title={t('overview:operator.noticeTitle')}>
                      {overview.operator_status.error_detail}
                    </StatusBanner>
                  ) : null}
                </div>
              ) : (
                <EmptyState
                  title={t('overview:operator.unavailableTitle')}
                  description={t('overview:operator.unavailableDesc')}
                />
              )}
            </Card>

            <Card
              title={t('overview:providers.title')}
              description={t('overview:providers.description')}
            >
              {overview.providers.length === 0 ? (
                <EmptyState
                  title={t('overview:providers.emptyTitle')}
                  description={t('overview:providers.emptyDesc')}
                />
              ) : (
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('overview:providers.tableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('overview:providers.colProvider')}</th>
                        <th>{t('overview:providers.colKind')}</th>
                        <th>{t('overview:providers.colHealth')}</th>
                        <th>{t('overview:providers.colFreshness')}</th>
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

          <Card
            title={t('overview:clusters.title')}
            description={t('overview:clusters.description')}
          >
            {overview.clusters.length === 0 ? (
              <EmptyState
                title={t('overview:clusters.emptyTitle')}
                description={t('overview:clusters.emptyDesc')}
              />
            ) : (
              <div
                className="admin-table-wrap"
                tabIndex={0}
                role="region"
                aria-label={t('overview:clusters.tableAria')}
              >
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>{t('overview:clusters.colCluster')}</th>
                      <th>{t('overview:clusters.colPhase')}</th>
                      <th>{t('overview:clusters.colReplicas')}</th>
                      <th>{t('overview:clusters.colBoundTenants')}</th>
                      <th>{t('overview:clusters.colFreshness')}</th>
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

          <Card
            title={t('overview:audit.title')}
            description={t('overview:audit.description')}
          >
            {overview.recent_audit.length === 0 ? (
              <EmptyState title={t('overview:audit.emptyTitle')} />
            ) : (
              <div
                className="admin-table-wrap"
                tabIndex={0}
                role="region"
                aria-label={t('overview:audit.tableAria')}
              >
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>{t('overview:audit.colTime')}</th>
                      <th>{t('overview:audit.colActor')}</th>
                      <th>{t('overview:audit.colAction')}</th>
                      <th>{t('overview:audit.colResource')}</th>
                      <th>{t('overview:audit.colOutcome')}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {overview.recent_audit.map((ev) => (
                      <tr key={ev.event_id}>
                        <td className="admin-mono">{formatTimestamp(ev.occurred_at_ms)}</td>
                        <td className="admin-mono">
                          {ev.actor_user_id} ({ev.actor_role})
                        </td>
                        <td className="admin-mono">
                          <div>{ev.action}</div>
                          {ev.localized_summary ? (
                            <div className="admin-muted">{ev.localized_summary}</div>
                          ) : null}
                        </td>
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
