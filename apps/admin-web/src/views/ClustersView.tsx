import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import type { ClusterDetailDto } from '@agistack/admin-contracts/generated/ClusterDetailDto';
import type { ClusterOverviewDto } from '@agistack/admin-contracts/generated/ClusterOverviewDto';
import type { ConfirmSubmissionDto } from '@agistack/admin-contracts/generated/ConfirmSubmissionDto';
import type { OperatorStatusDto } from '@agistack/admin-contracts/generated/OperatorStatusDto';
import type { PatchClusterSpecRequest } from '@agistack/admin-contracts/generated/PatchClusterSpecRequest';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { ConfirmActionModal, type ConfirmActionSpec } from '@/components/ConfirmActionModal';
import { FreshnessBadge } from '@/components/StatusIndicators';
import { useAdminI18n } from '@/i18n';
import { canOperateInfra, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatBytes, formatNumber, generateIdempotencyKey } from '@/utils/format';

type PendingClusterConfirm =
  | { kind: 'spec'; ns: string; name: string; req: Omit<PatchClusterSpecRequest, 'confirm'> }
  | { kind: 'maintenance'; ns: string; name: string; paused: boolean; forceToken: string | null }
  | { kind: 'restore'; ns: string; name: string; backupRef: string; restoreS3: boolean; suspend: boolean; migrate: boolean };

export function ClustersView() {
  const { t } = useAdminI18n();
  const { principal, selectedClusterKey, setSelectedClusterKey } = useAdminStore(
    useShallow((s) => ({
      principal: s.principal,
      selectedClusterKey: s.selectedClusterKey,
      setSelectedClusterKey: s.setSelectedClusterKey,
    })),
  );
  const canOperate = canOperateInfra(principal);
  const { pushToast } = useToast();

  const [opStatus, setOpStatus] = useState<OperatorStatusDto | null>(null);
  const [clusters, setClusters] = useState<ClusterOverviewDto[]>([]);
  const [detail, setDetail] = useState<ClusterDetailDto | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Allowlisted spec patch inputs
  const [replicas, setReplicas] = useState('2');
  const [imageTag, setImageTag] = useState('');
  const [imageDigest, setImageDigest] = useState('');

  // Maintenance & DR inputs
  const [forceResumeToken, setForceResumeToken] = useState('');
  const [backupIncludeS3, setBackupIncludeS3] = useState(true);
  const [restoreBackupRef, setRestoreBackupRef] = useState('');
  const [restoreS3, setRestoreS3] = useState(true);
  const [suspendDuringRestore, setSuspendDuringRestore] = useState(true);
  const [postRestoreMigrate, setPostRestoreMigrate] = useState(true);

  const [confirmSpec, setConfirmSpec] = useState<ConfirmActionSpec | null>(null);
  const [pendingConfirm, setPendingConfirm] = useState<PendingClusterConfirm | null>(null);
  const lastClusterKeyRef = useRef<string | null>(null);

  const loadList = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const [status, list] = await Promise.all([
        adminApi.getOperatorStatus(),
        adminApi.listClusters(),
      ]);
      setOpStatus(status);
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
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, [setSelectedClusterKey]);

  const loadDetail = useCallback(async (key: string) => {
    const [ns, name] = key.split('/');
    if (!ns || !name) return;
    setError(null);
    try {
      const d = await adminApi.getCluster(ns, name);
      setDetail(d);
      setReplicas(String(d.overview.desired_replicas));
      const defaultBackup = d.backups[0]?.name ?? '';
      if (lastClusterKeyRef.current !== key) {
        lastClusterKeyRef.current = key;
        setRestoreBackupRef(defaultBackup);
      } else if (defaultBackup) {
        setRestoreBackupRef((prev) => prev || defaultBackup);
      }
    } catch (err) {
      setError(errorMessage(err));
    }
  }, []);

  useEffect(() => {
    void loadList();
  }, [loadList]);

  useEffect(() => {
    if (selectedClusterKey) {
      void loadDetail(selectedClusterKey);
    }
  }, [selectedClusterKey, loadDetail]);

  const activeCluster = detail?.overview ?? null;

  const handlePatchSpec = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canOperate || !activeCluster) return;
    setError(null);
    const parsedReplicas = replicas.trim() === '' ? null : Number(replicas.trim());
    if (parsedReplicas !== null && (!Number.isInteger(parsedReplicas) || parsedReplicas < 0)) {
      setError(t('clusters:invalidReplicasError'));
      return;
    }
    const cleanTag = imageTag.trim() || null;
    const cleanDigest = imageDigest.trim() || null;
    const baseReq: Omit<PatchClusterSpecRequest, 'confirm'> = {
      replicas: parsedReplicas,
      autoscaling_enabled: null,
      min_replicas: null,
      max_replicas: null,
      image_tag: cleanTag,
      image_digest: cleanDigest,
      idempotency_key: generateIdempotencyKey('cluster-spec'),
    };
    const highRisk = cleanTag !== null || cleanDigest !== null || parsedReplicas === 0;
    if (highRisk) {
      setPendingConfirm({
        kind: 'spec',
        ns: activeCluster.namespace,
        name: activeCluster.name,
        req: baseReq,
      });
      setConfirmSpec({
        title: t('clusters:confirmSpecTitle', {
          namespace: activeCluster.namespace,
          name: activeCluster.name,
        }),
        action: 'cluster.spec_update',
        targetRef: `${activeCluster.namespace}/${activeCluster.name}`,
        payload: {
          replicas: baseReq.replicas,
          autoscaling_enabled: baseReq.autoscaling_enabled,
          min_replicas: baseReq.min_replicas,
          max_replicas: baseReq.max_replicas,
          image_tag: baseReq.image_tag,
          image_digest: baseReq.image_digest,
        },
        confirmButtonLabel: t('clusters:confirmSpecBtn'),
      });
      return;
    }

    try {
      const receipt = await adminApi.patchClusterSpec(activeCluster.namespace, activeCluster.name, {
        ...baseReq,
        confirm: null,
      });
      pushToast({
        tone: 'success',
        title: t('clusters:toastSpecAcceptedTitle'),
        message: t('clusters:toastSpecAcceptedMsg', { requestId: receipt.request_id }),
      });
      await loadDetail(`${activeCluster.namespace}/${activeCluster.name}`);
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const openMaintenanceConfirm = (paused: boolean) => {
    if (!activeCluster) return;
    const forceToken = !paused && forceResumeToken.trim() ? forceResumeToken.trim() : null;
    setPendingConfirm({
      kind: 'maintenance',
      ns: activeCluster.namespace,
      name: activeCluster.name,
      paused,
      forceToken,
    });
    setConfirmSpec({
      title: paused
        ? t('clusters:confirmPauseTitle', {
            namespace: activeCluster.namespace,
            name: activeCluster.name,
          })
        : t('clusters:confirmResumeTitle', {
            namespace: activeCluster.namespace,
            name: activeCluster.name,
          }),
      action: 'cluster.maintenance',
      targetRef: `${activeCluster.namespace}/${activeCluster.name}`,
      payload: { paused, force_resume_token: forceToken },
      confirmButtonLabel: paused ? t('clusters:confirmPauseBtn') : t('clusters:confirmResumeBtn'),
    });
  };

  const handleBackup = async () => {
    if (!canOperate || !activeCluster) return;
    setError(null);
    try {
      const receipt = await adminApi.triggerBackup(activeCluster.namespace, activeCluster.name, {
        name: null,
        include_s3_artifacts: backupIncludeS3,
        delete_remote_on_delete: false,
        idempotency_key: generateIdempotencyKey('backup'),
      });
      pushToast({
        tone: 'success',
        title: t('clusters:toastBackupTitle'),
        message: `${receipt.name} (${receipt.status})`,
      });
      await loadDetail(`${activeCluster.namespace}/${activeCluster.name}`);
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleOpenRestore = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canOperate || !activeCluster || !restoreBackupRef.trim()) return;
    const refName = restoreBackupRef.trim();
    setPendingConfirm({
      kind: 'restore',
      ns: activeCluster.namespace,
      name: activeCluster.name,
      backupRef: refName,
      restoreS3,
      suspend: suspendDuringRestore,
      migrate: postRestoreMigrate,
    });
    setConfirmSpec({
      title: t('clusters:confirmRestoreTitle', {
        namespace: activeCluster.namespace,
        name: activeCluster.name,
        backupRef: refName,
      }),
      action: 'cluster.restore',
      targetRef: `${activeCluster.namespace}/${activeCluster.name}`,
      payload: {
        backup_ref: refName,
        restore_s3_artifacts: restoreS3,
        suspend_cluster_during_restore: suspendDuringRestore,
        run_post_restore_migration: postRestoreMigrate,
      },
      confirmButtonLabel: t('clusters:confirmRestoreBtn'),
    });
  };

  const executeConfirmed = async (submission: ConfirmSubmissionDto) => {
    if (!pendingConfirm) return;
    if (pendingConfirm.kind === 'spec') {
      const receipt = await adminApi.patchClusterSpec(pendingConfirm.ns, pendingConfirm.name, {
        ...pendingConfirm.req,
        confirm: submission,
      });
      pushToast({
        tone: 'success',
        title: t('clusters:toastSpecUpdatedTitle'),
        message: receipt.request_id,
      });
    } else if (pendingConfirm.kind === 'maintenance') {
      const receipt = await adminApi.clusterMaintenance(pendingConfirm.ns, pendingConfirm.name, {
        paused: pendingConfirm.paused,
        force_resume_token: pendingConfirm.forceToken,
        confirm: submission,
      });
      pushToast({
        tone: 'warning',
        title: pendingConfirm.paused
          ? t('clusters:toastMaintPausedTitle')
          : t('clusters:toastMaintResumedTitle'),
        message: receipt.request_id,
      });
    } else if (pendingConfirm.kind === 'restore') {
      const receipt = await adminApi.triggerRestore(pendingConfirm.ns, pendingConfirm.name, {
        name: null,
        backup_ref: pendingConfirm.backupRef,
        restore_s3_artifacts: pendingConfirm.restoreS3,
        suspend_cluster_during_restore: pendingConfirm.suspend,
        run_post_restore_migration: pendingConfirm.migrate,
        confirm: submission,
      });
      pushToast({
        tone: 'warning',
        title: t('clusters:toastRestoreTitle'),
        message: receipt.name,
      });
    }
    await loadDetail(`${pendingConfirm.ns}/${pendingConfirm.name}`);
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">{t('clusters:title')}</h1>
          <p className="admin-page-subtitle">{t('clusters:subtitle')}</p>
        </div>
        <div className="admin-actions-row">
          {opStatus ? (
            <FreshnessBadge state={opStatus.freshness} label={t('clusters:operatorLabel')} />
          ) : null}
          <Button type="button" size="sm" onClick={loadList} disabled={loading}>
            <RefreshCw size={14} aria-hidden="true" />
            <span>{t('common:actions.refresh')}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title={t('clusters:operationErrorTitle')} role="alert">
          {error}
        </StatusBanner>
      ) : null}

      {opStatus && !opStatus.reachable ? (
        <StatusBanner tone="warning" title={t('clusters:operatorUnavailableTitle')}>
          {opStatus.error_detail ?? t('clusters:operatorUnavailableFallback')}
        </StatusBanner>
      ) : null}

      <Card
        title={t('clusters:managedTitle')}
        headerAction={
          clusters.length > 0 ? (
            <Select
              aria-label={t('clusters:inspectClusterAria')}
              value={selectedClusterKey ?? ''}
              onChange={(e) => setSelectedClusterKey(e.target.value || null)}
              options={clusters.map((c) => ({
                value: `${c.namespace}/${c.name}`,
                label: `${c.namespace}/${c.name} (${c.phase})`,
              }))}
            />
          ) : null
        }
      >
        {clusters.length === 0 ? (
          <EmptyState
            title={t('clusters:noClustersTitle')}
            description={t('clusters:noClustersDesc')}
          />
        ) : (
          <div
            className="admin-table-wrap"
            tabIndex={0}
            role="region"
            aria-label={t('clusters:fleetTableAria')}
          >
            <table className="admin-table">
              <thead>
                <tr>
                  <th>{t('clusters:colCluster')}</th>
                  <th>{t('clusters:colPhaseUpgrade')}</th>
                  <th>{t('clusters:colImages')}</th>
                  <th>{t('clusters:colReplicas')}</th>
                  <th>{t('clusters:colMaintenance')}</th>
                  <th>{t('clusters:colFreshness')}</th>
                </tr>
              </thead>
              <tbody>
                {clusters.map((c) => (
                  <tr key={`${c.namespace}/${c.name}`}>
                    <td className="admin-mono">
                      {c.namespace}/{c.name}
                    </td>
                    <td>
                      <Badge tone={c.phase === 'Ready' ? 'ok' : 'warn'}>{c.phase}</Badge>{' '}
                      <Badge tone="neutral">{c.upgrade_phase}</Badge>
                    </td>
                    <td className="admin-mono">
                      <div>{t('clusters:desiredPrefix', { image: c.desired_image })}</div>
                      <div className="admin-muted">
                        {t('clusters:actualPrefix', {
                          image: c.actual_image ?? t('clusters:pending'),
                        })}
                      </div>
                    </td>
                    <td className="admin-mono">
                      {c.ready_replicas}/{c.desired_replicas}
                    </td>
                    <td>
                      {c.maintenance_paused ? (
                        <Badge tone="warn" caps>
                          {t('clusters:pausedBadge', {
                            owner: c.maintenance_owner ?? t('clusters:manual'),
                          })}
                        </Badge>
                      ) : (
                        <Badge tone="ok" caps>
                          {t('clusters:serving')}
                        </Badge>
                      )}
                      {c.active_restore_owner ? (
                        <div className="admin-muted admin-mono">
                          {t('clusters:restorePrefix', { owner: c.active_restore_owner })}
                        </div>
                      ) : null}
                    </td>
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

      {detail && activeCluster ? (
        <>
          <div className="admin-grid-2">
            <Card
              title={t('clusters:telemetryTitle', {
                namespace: activeCluster.namespace,
                name: activeCluster.name,
              })}
              headerAction={
                <FreshnessBadge
                  state={detail.host_metrics_freshness}
                  label={t('clusters:hostMetricsLabel')}
                />
              }
            >
              <div className="admin-badge-group">
                <Badge tone="neutral">
                  {t('clusters:badgeWs', { count: formatNumber(detail.active_ws_connections) })}
                </Badge>
                <Badge tone="neutral">
                  {t('clusters:badgeSse', { count: formatNumber(detail.active_sse_connections) })}
                </Badge>
                <Badge tone="neutral">
                  {t('clusters:badgeActivePlugins', { count: formatNumber(detail.active_plugins) })}
                </Badge>
                <Badge tone="violet">
                  {t('clusters:badgeBoundTenants', { count: detail.bound_tenant_ids.length })}
                </Badge>
              </div>
              {detail.host_metrics_error ? (
                <StatusBanner tone="warning" title={t('clusters:metricsScrapeNotice')}>
                  {detail.host_metrics_error}
                </StatusBanner>
              ) : null}
              <div className="admin-muted">
                {t('clusters:generationLine', {
                  generation: activeCluster.generation,
                  observed: activeCluster.observed_generation ?? t('common:values.none'),
                  restoreOwner: activeCluster.active_restore_owner ?? t('common:values.none'),
                })}
              </div>
            </Card>

            <Card title={t('clusters:specCardTitle')} description={t('clusters:specCardDesc')}>
              <div className="admin-section-stack">
                <form onSubmit={handlePatchSpec} className="admin-form-grid">
                  <div className="form-row">
                    <label htmlFor="cluster-replicas" className="form-label">
                      {t('clusters:replicasLabel')}
                    </label>
                    <input
                      id="cluster-replicas"
                      type="text"
                      inputMode="numeric"
                      className="text-input admin-mono"
                      value={replicas}
                      onChange={(e) => setReplicas(e.target.value)}
                      disabled={!canOperate}
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cluster-tag" className="form-label">
                      {t('clusters:imageTagLabel')}
                    </label>
                    <input
                      id="cluster-tag"
                      type="text"
                      className="text-input admin-mono"
                      value={imageTag}
                      onChange={(e) => setImageTag(e.target.value)}
                      disabled={!canOperate}
                      placeholder="0.3.0"
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="cluster-digest" className="form-label">
                      {t('clusters:imageDigestLabel')}
                    </label>
                    <input
                      id="cluster-digest"
                      type="text"
                      className="text-input admin-mono"
                      value={imageDigest}
                      onChange={(e) => setImageDigest(e.target.value)}
                      disabled={!canOperate}
                      placeholder="sha256:..."
                    />
                  </div>
                  <Button type="submit" variant="primary" disabled={!canOperate}>
                    {t('clusters:patchSpecBtn')}
                  </Button>
                </form>

                <div className="admin-form-grid">
                  <div className="form-row">
                    <label htmlFor="force-resume-token" className="form-label">
                      {t('clusters:forceResumeLabel')}
                    </label>
                    <input
                      id="force-resume-token"
                      type="text"
                      className="text-input admin-mono"
                      value={forceResumeToken}
                      onChange={(e) => setForceResumeToken(e.target.value)}
                      disabled={!canOperate}
                      placeholder={t('clusters:forceResumePlaceholder')}
                    />
                  </div>
                  <div className="admin-actions-row">
                    <Button
                      type="button"
                      variant="danger"
                      size="sm"
                      disabled={!canOperate}
                      onClick={() => openMaintenanceConfirm(true)}
                    >
                      {t('clusters:pauseMaintBtn')}
                    </Button>
                    <Button
                      type="button"
                      variant="primary"
                      size="sm"
                      disabled={!canOperate}
                      onClick={() => openMaintenanceConfirm(false)}
                    >
                      {t('clusters:resumeServingBtn')}
                    </Button>
                  </div>
                </div>
              </div>
            </Card>
          </div>

          <div className="admin-grid-2">
            <Card title={t('clusters:drCardTitle')} description={t('clusters:drCardDesc')}>
              <div className="admin-section-stack">
                <div className="admin-actions-row">
                  <label className="admin-checkbox-row">
                    <input
                      type="checkbox"
                      checked={backupIncludeS3}
                      onChange={(e) => setBackupIncludeS3(e.target.checked)}
                      disabled={!canOperate}
                    />
                    <span>{t('clusters:includeS3')}</span>
                  </label>
                  <Button
                    type="button"
                    variant="primary"
                    size="sm"
                    disabled={!canOperate}
                    onClick={() => void handleBackup()}
                  >
                    {t('clusters:triggerBackupBtn')}
                  </Button>
                </div>

                <form onSubmit={handleOpenRestore} className="admin-section-stack">
                  <div className="form-row">
                    <label htmlFor="restore-backup-ref" className="form-label">
                      {t('clusters:restoreBackupRefLabel')}
                    </label>
                    <input
                      id="restore-backup-ref"
                      type="text"
                      className="text-input admin-mono"
                      value={restoreBackupRef}
                      onChange={(e) => setRestoreBackupRef(e.target.value)}
                      disabled={!canOperate}
                      required
                      placeholder="cluster-alpha-backup-..."
                    />
                  </div>
                  <div className="admin-actions-row">
                    <label className="admin-checkbox-row">
                      <input
                        type="checkbox"
                        checked={restoreS3}
                        onChange={(e) => setRestoreS3(e.target.checked)}
                        disabled={!canOperate}
                      />
                      <span>{t('clusters:restoreS3')}</span>
                    </label>
                    <label className="admin-checkbox-row">
                      <input
                        type="checkbox"
                        checked={suspendDuringRestore}
                        onChange={(e) => setSuspendDuringRestore(e.target.checked)}
                        disabled={!canOperate}
                      />
                      <span>{t('clusters:suspendCluster')}</span>
                    </label>
                    <label className="admin-checkbox-row">
                      <input
                        type="checkbox"
                        checked={postRestoreMigrate}
                        onChange={(e) => setPostRestoreMigrate(e.target.checked)}
                        disabled={!canOperate}
                      />
                      <span>{t('clusters:postRestoreMigrate')}</span>
                    </label>
                  </div>
                  <div>
                    <Button
                      type="submit"
                      variant="danger"
                      size="sm"
                      disabled={!canOperate || !restoreBackupRef.trim()}
                    >
                      {t('clusters:triggerRestoreBtn')}
                    </Button>
                  </div>
                </form>
              </div>
            </Card>

            <Card title={t('clusters:podsBackupsTitle')}>
              <div className="admin-section-stack">
                <div
                  className="admin-table-wrap"
                  tabIndex={0}
                  role="region"
                  aria-label={t('clusters:podsTableAria')}
                >
                  <table className="admin-table">
                    <thead>
                      <tr>
                        <th>{t('clusters:colPod')}</th>
                        <th>{t('clusters:colPhase')}</th>
                        <th>{t('clusters:colReady')}</th>
                        <th>{t('clusters:colRestarts')}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {detail.pods.map((p) => (
                        <tr key={p.name}>
                          <td className="admin-mono">{p.name}</td>
                          <td>{p.phase}</td>
                          <td>
                            <Badge tone={p.ready ? 'ok' : 'warn'}>
                              {p.ready ? t('clusters:podReady') : t('clusters:podNotReady')}
                            </Badge>
                          </td>
                          <td className="admin-mono">{p.restart_count}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>

                {detail.backups.length > 0 ? (
                  <div
                    className="admin-table-wrap"
                    tabIndex={0}
                    role="region"
                    aria-label={t('clusters:backupsTableAria')}
                  >
                    <table className="admin-table">
                      <thead>
                        <tr>
                          <th>{t('clusters:colBackup')}</th>
                          <th>{t('clusters:colPhase')}</th>
                          <th>{t('clusters:colPgDump')}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {detail.backups.map((b) => (
                          <tr key={b.name}>
                            <td className="admin-mono">{b.name}</td>
                            <td>
                              <Badge tone={b.phase === 'Completed' ? 'ok' : 'neutral'}>{b.phase}</Badge>
                            </td>
                            <td className="admin-mono">{formatBytes(b.postgres_dump_bytes)}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                ) : null}

                {detail.restores.length > 0 ? (
                  <div
                    className="admin-table-wrap"
                    tabIndex={0}
                    role="region"
                    aria-label={t('clusters:restoresTableAria')}
                  >
                    <table className="admin-table">
                      <thead>
                        <tr>
                          <th>{t('clusters:colRestore')}</th>
                          <th>{t('clusters:colBackupRef')}</th>
                          <th>{t('clusters:colPhase')}</th>
                          <th>{t('clusters:colDetail')}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {detail.restores.map((r) => (
                          <tr key={r.name}>
                            <td className="admin-mono">{r.name}</td>
                            <td className="admin-mono">{r.backup_ref ?? '-'}</td>
                            <td>
                              <Badge
                                tone={
                                  r.phase === 'Completed'
                                    ? 'ok'
                                    : r.phase === 'Failed'
                                      ? 'err'
                                      : 'neutral'
                                }
                              >
                                {r.phase}
                              </Badge>
                            </td>
                            <td className="admin-muted">{r.completed_at ?? r.message ?? '-'}</td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                ) : null}
              </div>
            </Card>
          </div>
        </>
      ) : null}

      <ConfirmActionModal
        spec={confirmSpec}
        onClose={() => {
          setConfirmSpec(null);
          setPendingConfirm(null);
        }}
        onExecute={executeConfirmed}
      />
    </div>
  );
}
