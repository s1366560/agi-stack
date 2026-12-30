import { useCallback, useEffect, useId, useRef, useState } from 'react';
import {
  AlertTriangle,
  ChevronDown,
  ChevronRight,
  HardDrive,
  Layers,
  ShieldAlert,
  Trash2,
} from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CloudWorkspaceDetailDto } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceDetailDto';
import type { CloudWorkspaceDto } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceDto';
import type { CloudWorkspaceListResponse } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceListResponse';
import type { CloudWorkspaceVmSnapshotDto } from '@agistack/cloud-sandbox-contracts/generated/CloudWorkspaceVmSnapshotDto';
import type { DeleteWorkspaceResponse } from '@agistack/cloud-sandbox-contracts/generated/DeleteWorkspaceResponse';
import type { RecoverWorkspaceRequest } from '@agistack/cloud-sandbox-contracts/generated/RecoverWorkspaceRequest';
import type { CloudSandboxI18nKey } from './locale';

interface WorkspacesSectionProps {
  sdk: PluginUiSdk;
  tr: (key: CloudSandboxI18nKey, params?: Record<string, string | number>) => string;
  locked: boolean;
  refreshToken: number;
  currentUserId?: string;
  isTenantAdmin?: boolean;
  isPlatformSuperadmin: boolean;
}

function badgeStyle(tone: 'neutral' | 'success' | 'warning' | 'danger') {
  const palette = {
    neutral: {
      border: 'var(--border-subtle)',
      color: 'var(--text-secondary, inherit)',
    },
    success: {
      border: 'var(--success-text)',
      color: 'var(--success-text)',
    },
    warning: {
      border: 'var(--warning-text, #b45309)',
      color: 'var(--warning-text, #b45309)',
    },
    danger: {
      border: 'var(--danger-text)',
      color: 'var(--danger-text)',
    },
  }[tone];
  return {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 4,
    padding: '1px 6px',
    fontSize: 11,
    fontWeight: 600,
    borderRadius: 4,
    border: `1px solid ${palette.border}`,
    color: palette.color,
  } as const;
}

function lifecycleTone(state: string): 'neutral' | 'success' | 'warning' | 'danger' {
  if (state === 'reconciling' || state === 'failed') return 'danger';
  if (state === 'deleting' || state === 'provisioning') return 'warning';
  if (state === 'attached' || state === 'ready') return 'success';
  return 'neutral';
}

function persistenceStatusTone(status: string): 'neutral' | 'success' | 'warning' | 'danger' {
  if (status === 'durable_confirmed') return 'success';
  if (status === 'buffered_pending_flush' || status === 'remote_uploading') return 'warning';
  if (status === 'interrupted' || status === 'unavailable') return 'danger';
  return 'neutral';
}

function snapshotReadinessLabel(
  snap: CloudWorkspaceVmSnapshotDto,
  tr: WorkspacesSectionProps['tr'],
): { text: string; tone: 'success' | 'warning' | 'neutral' | 'danger' } {
  if (snap.cross_node_ready && snap.remote_status === 'ready') {
    return { text: tr('cloudSandbox.vmSnapshotCrossNodeReady'), tone: 'success' };
  }
  if (snap.remote_status === 'local_only' || snap.backend === 'xfs') {
    return { text: tr('cloudSandbox.vmSnapshotLocalOnly'), tone: 'warning' };
  }
  if (snap.remote_status === 'inprogress' || snap.remote_status === 'pending') {
    return { text: tr('cloudSandbox.vmSnapshotUploading'), tone: 'warning' };
  }
  if (snap.remote_status === 'failed') {
    return { text: tr('cloudSandbox.vmSnapshotNotCrossNodeReady'), tone: 'danger' };
  }
  return { text: tr('cloudSandbox.vmSnapshotNotCrossNodeReady'), tone: 'neutral' };
}

export function WorkspacesSection({
  sdk,
  tr,
  locked,
  refreshToken,
  currentUserId,
  isTenantAdmin = false,
  isPlatformSuperadmin,
}: WorkspacesSectionProps) {
  const canManageWorkspace = (ws: CloudWorkspaceDto): boolean =>
    isPlatformSuperadmin ||
    isTenantAdmin ||
    (Boolean(currentUserId) && ws.owner_user_id === currentUserId);
  const [coordinated, setCoordinated] = useState(false);
  const [workspaces, setWorkspaces] = useState<CloudWorkspaceDto[]>([]);
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [details, setDetails] = useState<Record<string, CloudWorkspaceDetailDto>>({});
  const [loadingDetailId, setLoadingDetailId] = useState<string | null>(null);
  const [pendingDelete, setPendingDelete] = useState<CloudWorkspaceDto | null>(null);
  const [recoverTargetId, setRecoverTargetId] = useState<string | null>(null);
  const [recoverReason, setRecoverReason] = useState('');
  const [recoverConfirmed, setRecoverConfirmed] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [feedback, setFeedback] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);

  const reasonInputId = useId();
  const confirmCheckboxId = useId();
  const loadSeq = useRef(0);

  const loadWorkspaces = useCallback(async () => {
    const token = ++loadSeq.current;
    try {
      const data = await sdk.routes.fetch<Partial<CloudWorkspaceListResponse>>('/workspaces');
      if (token !== loadSeq.current) return;
      if (data?.coordinated === true && Array.isArray(data.workspaces)) {
        setCoordinated(true);
        setWorkspaces(data.workspaces);
      } else {
        setCoordinated(false);
        setWorkspaces([]);
      }
    } catch {
      if (token !== loadSeq.current) return;
      setCoordinated(false);
      setWorkspaces([]);
    }
  }, [sdk]);

  useEffect(() => {
    void loadWorkspaces();
  }, [loadWorkspaces, refreshToken]);

  const loadDetail = useCallback(
    async (workspaceId: string) => {
      setLoadingDetailId(workspaceId);
      setActionError(null);
      try {
        const detail = await sdk.routes.fetch<CloudWorkspaceDetailDto>(
          `/workspaces/${encodeURIComponent(workspaceId)}`,
        );
        setDetails((prev) => ({ ...prev, [workspaceId]: detail }));
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        setActionError(tr('cloudSandbox.workspaceActionError', { message: msg }));
      } finally {
        setLoadingDetailId((cur) => (cur === workspaceId ? null : cur));
      }
    },
    [sdk, tr],
  );

  const toggleExpand = (workspaceId: string) => {
    if (expandedId === workspaceId) {
      setExpandedId(null);
      return;
    }
    setExpandedId(workspaceId);
    void loadDetail(workspaceId);
  };

  const handleConfirmDelete = async (target: CloudWorkspaceDto) => {
    setSubmitting(true);
    setFeedback(null);
    setActionError(null);
    try {
      const res = await sdk.routes.fetch<DeleteWorkspaceResponse>(
        `/workspaces/${encodeURIComponent(target.workspace_id)}`,
        { method: 'DELETE' },
      );
      setFeedback(
        res?.gc_pending
          ? tr('cloudSandbox.workspaceDeletePendingGc', { id: target.workspace_id })
          : tr('cloudSandbox.workspaceDeletedDone', { id: target.workspace_id }),
      );
      if (expandedId === target.workspace_id) {
        setExpandedId(null);
      }
      await loadWorkspaces();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setActionError(tr('cloudSandbox.workspaceActionError', { message: msg }));
    } finally {
      setSubmitting(false);
    }
  };

  const handleRecoverSubmit = async (workspaceId: string) => {
    if (!recoverReason.trim() || !recoverConfirmed) return;
    setSubmitting(true);
    setFeedback(null);
    setActionError(null);
    try {
      const payload: RecoverWorkspaceRequest = {
        reason: recoverReason.trim(),
        confirm_cube_master_checked: recoverConfirmed,
      };
      await sdk.routes.fetch(`/workspaces/${encodeURIComponent(workspaceId)}/recover`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload),
      });
      setRecoverTargetId(null);
      setRecoverReason('');
      setRecoverConfirmed(false);
      setFeedback(tr('cloudSandbox.workspaceRecoveredDone', { id: workspaceId }));
      await loadWorkspaces();
      if (expandedId === workspaceId) {
        void loadDetail(workspaceId);
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setActionError(tr('cloudSandbox.workspaceActionError', { message: msg }));
    } finally {
      setSubmitting(false);
    }
  };

  if (!coordinated) {
    return null;
  }

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
      <h4 style={{ margin: '8px 0 0' }}>
        {tr('cloudSandbox.workspacesHeading', { count: workspaces.length })}
      </h4>

      {feedback && (
        <div role="status" style={{ fontSize: 13, color: 'var(--success-text)' }}>
          {feedback}
        </div>
      )}
      {actionError && (
        <div role="alert" style={{ fontSize: 13, color: 'var(--danger-text)' }}>
          {actionError}
        </div>
      )}

      {workspaces.length === 0 ? (
        <div style={{ opacity: 0.7, fontSize: 13 }}>{tr('cloudSandbox.noWorkspaces')}</div>
      ) : (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          {workspaces.map((ws) => {
            const isExpanded = expandedId === ws.workspace_id;
            const detail = details[ws.workspace_id];
            const isRecoverOpen = recoverTargetId === ws.workspace_id;
            return (
              <div
                key={ws.workspace_id}
                style={{
                  display: 'flex',
                  flexDirection: 'column',
                  gap: 8,
                  padding: 10,
                  border: '1px solid var(--border-subtle)',
                  borderRadius: 8,
                }}
              >
                <div
                  style={{
                    display: 'flex',
                    justifyContent: 'space-between',
                    alignItems: 'flex-start',
                    gap: 8,
                    flexWrap: 'wrap',
                  }}
                >
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                    <div style={{ fontWeight: 600 }}>
                      {ws.name} ({ws.workspace_id})
                    </div>
                    <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                      <span
                        style={badgeStyle(
                          ws.persistence_mode === 'durable_volume' ? 'success' : 'neutral',
                        )}
                      >
                        {ws.persistence_mode}
                      </span>
                      <span style={badgeStyle(lifecycleTone(ws.lifecycle_state))}>
                        {ws.lifecycle_state}
                      </span>
                      <span style={badgeStyle(persistenceStatusTone(ws.persistence_status))}>
                        {ws.persistence_status}
                      </span>
                      {ws.volume_driver && (
                        <span style={badgeStyle('neutral')}>
                          {tr('cloudSandbox.workspaceDriverLabel', { driver: ws.volume_driver })}
                        </span>
                      )}
                      {ws.gc_pending && (
                        <span style={badgeStyle('warning')}>
                          {tr('cloudSandbox.workspaceGcPendingBadge')}
                        </span>
                      )}
                    </div>
                    {ws.active_sandbox_id && (
                      <div style={{ fontSize: 12, opacity: 0.8 }}>
                        {tr('cloudSandbox.workspaceSandboxLabel', {
                          sandbox: `${ws.active_sandbox_id}${ws.active_sandbox_backend ? ` (${ws.active_sandbox_backend})` : ''}`,
                        })}
                      </div>
                    )}
                  </div>

                  <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    <button
                      type="button"
                      className="btn sm"
                      aria-expanded={isExpanded}
                      onClick={() => toggleExpand(ws.workspace_id)}
                    >
                      {isExpanded ? (
                        <ChevronDown size={13} aria-hidden="true" />
                      ) : (
                        <ChevronRight size={13} aria-hidden="true" />
                      )}{' '}
                      {isExpanded
                        ? tr('cloudSandbox.workspaceDetailsHide')
                        : tr('cloudSandbox.workspaceDetailsShow')}
                    </button>

                    {ws.lifecycle_state === 'reconciling' && isPlatformSuperadmin && (
                      <button
                        type="button"
                        className="btn sm"
                        disabled={locked || submitting}
                        onClick={() => {
                          setRecoverTargetId(isRecoverOpen ? null : ws.workspace_id);
                          setRecoverReason('');
                          setRecoverConfirmed(false);
                        }}
                      >
                        <ShieldAlert size={13} aria-hidden="true" />{' '}
                        {tr('cloudSandbox.workspaceRecoverButton')}
                      </button>
                    )}

                    {canManageWorkspace(ws) && (
                      <button
                        type="button"
                        className="btn sm danger"
                        disabled={locked || submitting || ws.lifecycle_state === 'deleted'}
                        aria-label={`${tr('cloudSandbox.workspaceDelete')} ${ws.workspace_id}`}
                        onClick={() => setPendingDelete(ws)}
                      >
                        <Trash2 size={13} aria-hidden="true" />
                      </button>
                    )}
                  </div>
                </div>

                {ws.lifecycle_state === 'reconciling' && (
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: 6,
                      fontSize: 12,
                      color: 'var(--danger-text)',
                    }}
                  >
                    <AlertTriangle size={14} aria-hidden="true" />
                    <span>{tr('cloudSandbox.workspaceReconcilingNotice')}</span>
                  </div>
                )}

                {isRecoverOpen && ws.lifecycle_state === 'reconciling' && isPlatformSuperadmin && (
                  <div
                    style={{
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 8,
                      padding: 10,
                      border: '1px solid var(--danger-text)',
                      borderRadius: 6,
                    }}
                  >
                    <label
                      htmlFor={reasonInputId}
                      style={{ display: 'flex', flexDirection: 'column', gap: 4, fontSize: 12 }}
                    >
                      <span>{tr('cloudSandbox.workspaceRecoverReasonLabel')}</span>
                      <input
                        id={reasonInputId}
                        className="text-input"
                        required
                        value={recoverReason}
                        onChange={(e) => setRecoverReason(e.target.value)}
                        placeholder={tr('cloudSandbox.workspaceRecoverReasonPlaceholder')}
                      />
                    </label>
                    <label
                      htmlFor={confirmCheckboxId}
                      style={{ display: 'flex', alignItems: 'center', gap: 6, fontSize: 12 }}
                    >
                      <input
                        id={confirmCheckboxId}
                        type="checkbox"
                        checked={recoverConfirmed}
                        onChange={(e) => setRecoverConfirmed(e.target.checked)}
                      />
                      <span>{tr('cloudSandbox.workspaceRecoverConfirmLabel')}</span>
                    </label>
                    <div style={{ display: 'flex', gap: 8 }}>
                      <button
                        type="button"
                        className="btn sm primary"
                        disabled={submitting || !recoverReason.trim() || !recoverConfirmed}
                        onClick={() => void handleRecoverSubmit(ws.workspace_id)}
                      >
                        {tr('cloudSandbox.workspaceRecoverSubmit')}
                      </button>
                      <button
                        type="button"
                        className="btn sm"
                        onClick={() => setRecoverTargetId(null)}
                      >
                        {tr('cloudSandbox.cancel')}
                      </button>
                    </div>
                  </div>
                )}

                {isExpanded && (
                  <div
                    style={{
                      display: 'grid',
                      gridTemplateColumns: 'repeat(auto-fit, minmax(260px, 1fr))',
                      gap: 10,
                      paddingTop: 6,
                      borderTop: '1px solid var(--border-subtle)',
                    }}
                  >
                    {loadingDetailId === ws.workspace_id && !detail ? (
                      <div style={{ fontSize: 12, opacity: 0.75 }}>
                        {tr('cloudSandbox.workspaceLoadingDetail')}
                      </div>
                    ) : (
                      <>
                        <div
                          data-testid="vm-snapshots-panel"
                          style={{
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 6,
                            padding: 10,
                            border: '1px solid var(--border-subtle)',
                            borderRadius: 6,
                          }}
                        >
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                            <Layers size={14} aria-hidden="true" />
                            <span>{tr('cloudSandbox.vmSnapshotsPanelTitle')}</span>
                          </div>
                          <div style={{ fontSize: 11, opacity: 0.8 }}>
                            {tr('cloudSandbox.vmSnapshotsPanelNote')}
                          </div>
                          {!detail || detail.vm_snapshots.length === 0 ? (
                            <div style={{ fontSize: 12, opacity: 0.7 }}>
                              {tr('cloudSandbox.vmSnapshotsEmpty')}
                            </div>
                          ) : (
                            detail.vm_snapshots.map((snap) => {
                              const readiness = snapshotReadinessLabel(snap, tr);
                              return (
                                <div
                                  key={snap.vm_snapshot_id}
                                  style={{
                                    display: 'flex',
                                    flexDirection: 'column',
                                    gap: 4,
                                    padding: 6,
                                    border: '1px solid var(--border-subtle)',
                                    borderRadius: 4,
                                    fontSize: 12,
                                  }}
                                >
                                  <div style={{ fontWeight: 600 }}>{snap.vm_snapshot_id}</div>
                                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                                    <span style={badgeStyle('neutral')}>{snap.mode}</span>
                                    {snap.backend && (
                                      <span style={badgeStyle('neutral')}>{snap.backend}</span>
                                    )}
                                    <span style={badgeStyle(readiness.tone)}>
                                      {readiness.text} ({snap.remote_status})
                                    </span>
                                    <span style={badgeStyle('neutral')}>
                                      {tr('cloudSandbox.vmSnapshotCoversExternalFalse')}
                                    </span>
                                  </div>
                                </div>
                              );
                            })
                          )}
                        </div>

                        <div
                          data-testid="volume-versions-panel"
                          style={{
                            display: 'flex',
                            flexDirection: 'column',
                            gap: 6,
                            padding: 10,
                            border: '1px solid var(--border-subtle)',
                            borderRadius: 6,
                          }}
                        >
                          <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 600, fontSize: 13 }}>
                            <HardDrive size={14} aria-hidden="true" />
                            <span>{tr('cloudSandbox.volumeVersionsPanelTitle')}</span>
                          </div>
                          <div style={{ fontSize: 11, opacity: 0.8 }}>
                            {tr('cloudSandbox.volumeVersionsPanelNote')}
                          </div>
                          {!detail || detail.volume_versions.length === 0 ? (
                            <div style={{ fontSize: 12, opacity: 0.7 }}>
                              {tr('cloudSandbox.volumeVersionsEmpty')}
                            </div>
                          ) : (
                            detail.volume_versions.map((ver) => (
                              <div
                                key={ver.version_id}
                                style={{
                                  display: 'flex',
                                  flexDirection: 'column',
                                  gap: 4,
                                  padding: 6,
                                  border: '1px solid var(--border-subtle)',
                                  borderRadius: 4,
                                  fontSize: 12,
                                }}
                              >
                                <div style={{ fontWeight: 600 }}>{ver.ref_value}</div>
                                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 4 }}>
                                  <span style={badgeStyle('neutral')}>{ver.version_kind}</span>
                                  <span
                                    style={badgeStyle(
                                      ver.verified_durable ? 'success' : 'warning',
                                    )}
                                  >
                                    {ver.verified_durable
                                      ? tr('cloudSandbox.volumeVersionVerified')
                                      : tr('cloudSandbox.volumeVersionUnverified')}
                                  </span>
                                </div>
                              </div>
                            ))
                          )}
                        </div>
                      </>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      <ConfirmDialog
        open={pendingDelete !== null}
        destructive
        title={tr('cloudSandbox.workspaceDeleteTitle')}
        description={
          pendingDelete
            ? tr('cloudSandbox.workspaceDeleteDesc', {
                name: pendingDelete.name,
                id: pendingDelete.workspace_id,
              })
            : ''
        }
        confirmLabel={tr('cloudSandbox.workspaceDeleteConfirm')}
        cancelLabel={tr('cloudSandbox.cancel')}
        onCancel={() => setPendingDelete(null)}
        onConfirm={() => {
          const target = pendingDelete;
          setPendingDelete(null);
          if (target) void handleConfirmDelete(target);
        }}
      />
    </div>
  );
}
