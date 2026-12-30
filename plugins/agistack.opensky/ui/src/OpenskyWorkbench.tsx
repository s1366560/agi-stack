import type React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  CheckCircle2,
  OctagonAlert,
  Play,
  Plus,
  RefreshCw,
  Sparkles,
} from 'lucide-react';
import { useI18n, usePluginScope, type ClientPluginViewProps } from '@agistack/plugin-ui-sdk';
import type { OpenskyDiagnosticsDto } from '@agistack/opensky-contracts/generated/OpenskyDiagnosticsDto';
import type { OpenskyDisplayDto } from '@agistack/opensky-contracts/generated/OpenskyDisplayDto';
import type { OpenskyRecordingDto } from '@agistack/opensky-contracts/generated/OpenskyRecordingDto';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyWorkflowDto } from '@agistack/opensky-contracts/generated/OpenskyWorkflowDto';

import { translateOpensky, type OpenskyI18nKey } from './locale';
import {
  controlRecording,
  createWorkflow,
  deleteWorkflow,
  fetchDiagnostics,
  fetchDisplays,
  fetchPermissions,
  fetchRecordings,
  fetchStatus,
  fetchWindowLock,
  fetchWorkflows,
  formatOpenskyError,
  openPermissionSettings,
  requestPermission,
  runWorkflow,
  selectDisplay,
  setWindowLock,
  submitCommand,
  useOpenskyStream,
  type DesktopPermissionTarget,
  type PermissionsSnapshotResponse,
  type WindowLockResponse,
} from './openskyApi';
import { ScreenSharing, WorkflowWait } from './ScreenSharing';
import { WorkflowActions } from './WorkflowActions';
import { LearningControls } from './LearningControls';
import { useEmergencyStop } from './useEmergencyStop';
import { canManageOpensky, WorkbenchEnvSection } from './WorkbenchEnvSection';

export function OpenskyWorkbench({
  sdk,
}: Partial<ClientPluginViewProps> & Pick<ClientPluginViewProps, 'sdk'>): React.JSX.Element {
  const { locale: scopeLocale } = usePluginScope(sdk);
  const { t, locale: i18nLocale } = useI18n();
  const activeLocale = scopeLocale || i18nLocale || 'en';
  const tr = useCallback(
    (key: OpenskyI18nKey, params?: Record<string, string | number>) =>
      translateOpensky(key, activeLocale, t, params),
    [activeLocale, t],
  );
  const canManage = canManageOpensky(sdk.auth?.getPrincipal?.());

  const [status, setStatus] = useState<OpenskyStatusDto | null>(null);
  const guardedWrites = status?.guarded_workflow_writes === true;
  const [workflows, setWorkflows] = useState<OpenskyWorkflowDto[]>([]);
  const [workflowRead, setWorkflowRead] = useState<'pending' | 'ready' | 'failed'>('pending');
  const [diagnostics, setDiagnostics] = useState<OpenskyDiagnosticsDto | null>(null);
  const [displays, setDisplays] = useState<OpenskyDisplayDto[]>([]);
  const [windowLock, setWindowLockState] = useState<WindowLockResponse | null>(null);
  const [recordings, setRecordings] = useState<OpenskyRecordingDto[]>([]);
  const [permissionRequest, setPermissionRequest] = useState(0);
  const [permissions, setPermissions] = useState<PermissionsSnapshotResponse | null>(null);

  const [varValues, setVarValues] = useState<Record<string, Record<string, string>>>({});
  const [showCreateForm, setShowCreateForm] = useState(false);
  const [wfName, setWfName] = useState('');
  const [wfDesc, setWfDesc] = useState('');
  const [wfLines, setWfLines] = useState('');
  const [recordingSeconds, setRecordingSeconds] = useState(5);

  const [busy, setBusy] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refreshGenRef = useRef(0);

  const refreshAll = useCallback(async () => {
    const gen = ++refreshGenRef.current;
    const isLatest = (): boolean => gen === refreshGenRef.current;
    setBusy('refresh');
    setError(null);
    const results = await Promise.allSettled([
      fetchStatus(sdk).then((v) => { if (isLatest()) setStatus(v); }),
      fetchWorkflows(sdk).then((v) => {
        if (!isLatest()) return;
        if (!Array.isArray(v)) throw new Error();
        setWorkflows(v);
        setWorkflowRead('ready');
      }).catch((err) => {
        if (isLatest()) {
          setWorkflows([]);
          setWorkflowRead('failed');
        }
        throw err;
      }),
      fetchDiagnostics(sdk).then((v) => { if (isLatest()) setDiagnostics(v); }),
      fetchDisplays(sdk).then((v) => { if (isLatest()) setDisplays(v); }),
      fetchWindowLock(sdk).then((v) => { if (isLatest()) setWindowLockState(v); }),
      fetchRecordings(sdk).then((v) => { if (isLatest()) setRecordings(v); }),
      fetchPermissions(sdk).then((v) => { if (isLatest()) setPermissions(v); }),
    ]);
    if (!isLatest()) return;
    if (results[0].status === 'rejected') setStatus(null);
    const failed = results.find((result) => result.status === 'rejected');
    if (failed) setError(formatOpenskyError(failed.reason, tr));
    setBusy(null);
  }, [sdk, tr]);

  useEffect(() => {
    void refreshAll();
    return () => {
      refreshGenRef.current += 1;
    };
  }, [refreshAll]);

  useOpenskyStream(sdk, (event) => {
    if (event.kind === 'status') {
      setStatus((prev) => ({...event.status, pending_workflow: prev?.pending_workflow}));
    }
    if (event.kind === 'workflow_progress' && event.status === 'permission_required') {
      void fetchStatus(sdk).then(setStatus).catch((err) => setError(formatOpenskyError(err, tr)));
    }
  });

  const handleRunDiagnostics = async (): Promise<void> => {
    setBusy('diagnostics');
    setError(null);
    try {
      const next = await fetchDiagnostics(sdk);
      setDiagnostics(next);
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleRunWorkflow = async (wf: OpenskyWorkflowDto): Promise<void> => {
    setBusy(`run:${wf.id}`);
    setError(null);
    setNotice(null);
    try {
      const variables = varValues[wf.id] ?? {};
      const result = await runWorkflow(sdk, wf.id, {
        variables,
        display_id: status?.selected_display_id ?? null,
        window_only: null,
      });
      if (result.status === 'permission_required') {
        setPermissionRequest((request) => request + 1);
        setPermissions(await fetchPermissions(sdk));
        setStatus(await fetchStatus(sdk));
      }
      setNotice(
        `${wf.name}: ${result.status} (${result.steps_executed} steps, run ${result.run_id})`,
      );
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleCreateWorkflow = async (e: React.FormEvent<HTMLFormElement>): Promise<void> => {
    e.preventDefault();
    if (!canManage) return;
    const lines = wfLines
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean);
    if (!wfName.trim() || lines.length === 0) return;
    setBusy('create-wf');
    setError(null);
    try {
      const created = await createWorkflow(sdk, {
        name: wfName.trim(),
        description: wfDesc.trim(),
        lines,
      });
      setWorkflows((prev) => [...prev, created]);
      setWfName('');
      setWfDesc('');
      setWfLines('');
      setShowCreateForm(false);
      setNotice(`Saved workflow "${created.name}".`);
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleDeleteWorkflow = async (wf: OpenskyWorkflowDto): Promise<void> => {
    if (!canManage || !guardedWrites || busy !== null ||
      status?.active_workflow_id === wf.id || status?.pending_workflow?.workflow_id === wf.id) return;
    setBusy(`del:${wf.id}`);
    setError(null);
    setNotice(null);
    try {
      const receipt = await deleteWorkflow(sdk, wf);
      if (receipt?.deleted !== true || receipt.id !== wf.id) {
        setError(tr('opensky.workflow.deleteUnknown'));
        return;
      }
      setWorkflows((prev) => prev.filter((item) => item.id !== wf.id));
      setNotice(tr('opensky.workflow.deleted', { name: wf.name }));
    } catch (err) {
      setError((err as { status?: number })?.status === 409
        ? tr('opensky.workflow.deleteConflict')
        : formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleSelectDisplay = async (displayId: string): Promise<void> => {
    if (!canManage) return;
    setBusy(`disp:${displayId}`);
    setError(null);
    try {
      const selection = await selectDisplay(sdk, displayId);
      setDisplays(selection.displays);
      if (!selection.confirmed) {
        setError(tr('opensky.workbench.displayUnconfirmed'));
        return;
      }
      setStatus((prev) => (prev ? { ...prev, selected_display_id: displayId } : prev));
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleToggleWindowLock = async (): Promise<void> => {
    setBusy('window-lock');
    setError(null);
    try {
      const next = await setWindowLock(
        sdk,
        windowLock?.window_locked ? { release: true } : { lock: true },
      );
      setWindowLockState(next);
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleRecordingToggle = async (): Promise<void> => {
    setBusy('recording');
    setError(null);
    try {
      const clampedSecs = Math.max(1, Math.min(15, Math.round(recordingSeconds || 5)));
      if (status?.recording_active) {
        await controlRecording(sdk, { action: 'stop' });
      } else {
        await controlRecording(sdk, {
          action: 'start',
          duration_seconds: clampedSecs,
          display_id: status?.selected_display_id ?? null,
        });
      }
      const [nextStatus, nextRecs] = await Promise.all([
        fetchStatus(sdk),
        fetchRecordings(sdk),
      ]);
      setStatus(nextStatus);
      setRecordings(nextRecs);
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleRevealRecording = async (rec: OpenskyRecordingDto): Promise<void> => {
    const targetPath = rec.output_path?.trim();
    if (!targetPath) return;
    setBusy(`reveal:${rec.id}`);
    setError(null);
    setNotice(null);
    try {
      if (typeof sdk.ui.revealPluginFile === 'function') {
        const revealed = await sdk.ui.revealPluginFile(targetPath);
        if (revealed) {
          setNotice(tr('opensky.workbench.recordingRevealed', { path: targetPath }));
        } else {
          setError(tr('opensky.workbench.recordingRevealUnavailable'));
        }
      } else {
        await navigator.clipboard?.writeText?.(targetPath).catch(() => undefined);
        setNotice(tr('opensky.workbench.recordingPathCopied', { path: targetPath }));
      }
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handlePermissionAction = async (
    target: DesktopPermissionTarget,
    openOs: boolean,
  ): Promise<void> => {
    if (!canManage) return;
    setBusy(`perm:${target}`);
    setError(null);
    try {
      if (openOs) {
        const res = await openPermissionSettings(sdk, target);
        setNotice(res.opened ? res.guidance : tr('opensky.share.notOpened'));
      } else {
        const res = await requestPermission(sdk, target);
        setNotice(
          res.guidance ?? (res.prompt_initiated === false ? tr('opensky.share.noPrompt') : null),
        );
      }
      setPermissionRequest((request) => request + 1);
      setPermissions(await fetchPermissions(sdk));
      setStatus(await fetchStatus(sdk));
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const handleToggleFloatingBar = async (): Promise<void> => {
    setBusy('bar');
    setError(null);
    try {
      const res = await submitCommand(sdk, {
        text: '/bar toggle',
        locale: activeLocale,
        source: 'workbench',
        session_id: null,
        display_id: null,
        window_only: null,
      });
      if (res.message) setNotice(res.message);
    } catch (err) {
      setError(formatOpenskyError(err, tr));
    } finally {
      setBusy(null);
    }
  };

  const emergency = useEmergencyStop(sdk, tr, setStatus);

  const onboardingSteps = [
    {
      id: 'desktop',
      label: 'Desktop runtime mounted',
      ok: Boolean(status?.mounted),
    },
    {
      id: 'diagnostics',
      label: 'Desktop drivers and permissions verified',
      ok: Boolean(diagnostics?.all_ok),
    },
    {
      id: 'display',
      label: 'Target display detected',
      ok: displays.some((display) => display.is_selected),
    },
    {
      id: 'model',
      label: status?.model_bound
        ? `Vision/text model bound (${status.active_model ?? 'active'})`
        : 'Offline LocalCommands ready (optional Host model unbound)',
      ok: true,
    },
  ];

  return (
    <div className="opensky-page" data-testid="opensky-workbench">
      <header className="opensky-header">
        <div className="opensky-title-group">
          <Sparkles size={18} />
          <div>
            <h2>{tr('opensky.title')}</h2>
            <p className="opensky-muted">{tr('opensky.subtitle')}</p>
          </div>
        </div>
        <div className="opensky-header-actions">
          <button
            type="button"
            className="btn sm"
            data-testid="opensky-toggle-bar"
            disabled={busy !== null}
            onClick={() => void handleToggleFloatingBar()}
          >
            <Sparkles size={13} />
            {tr('opensky.workbench.floatingBar')}
          </button>
          <button
            type="button"
            className="btn sm"
            disabled={busy !== null}
            onClick={() => void refreshAll()}
          >
            <RefreshCw size={13} />
            {tr('opensky.workbench.refresh')}
          </button>
          <button
            type="button"
            className="btn danger sm"
            onClick={() => void emergency.stop()}
          >
            <OctagonAlert size={13} />
            {tr('opensky.bar.stop')}
          </button>
        </div>
      </header>

      {emergency.notice('opensky-workbench-stop-notice')}
      <ScreenSharing sdk={sdk} status={status} onStatus={setStatus} onError={setError}
        onPermissions={setPermissions} permissionRequest={permissionRequest} tr={tr} />
      <WorkflowWait sdk={sdk} status={status} onStatus={setStatus} onError={setError}
        variables={varValues} permissions={permissions} tr={tr} />
      {notice && (
        <div className="opensky-notice" role="status" data-testid="opensky-workbench-notice">
          {notice}
        </div>
      )}
      {error && (
        <div className="opensky-error" role="alert" data-testid="opensky-workbench-error">
          <AlertTriangle size={14} />
          <span>{error}</span>
        </div>
      )}

      <section className="opensky-card" data-testid="opensky-onboarding">
        <div className="opensky-card-header">
          <h3>{tr('opensky.workbench.onboardingTitle')}</h3>
          <span className={diagnostics?.all_ok ? 'pill ok' : 'pill warn'}>
            {diagnostics?.all_ok
              ? tr('opensky.workbench.healthy')
              : tr('opensky.workbench.issuesFound')}
          </span>
        </div>
        <p className="opensky-muted">{tr('opensky.workbench.onboardingSubtitle')}</p>
        <ul className="opensky-checklist">
          {onboardingSteps.map((step) => (
            <li key={step.id} className="opensky-check-item">
              {step.ok ? (
                <CheckCircle2 size={14} className="opensky-icon-ok" />
              ) : (
                <AlertTriangle size={14} className="opensky-icon-warn" />
              )}
              <span>{step.label}</span>
            </li>
          ))}
        </ul>
      </section>

      <section className="opensky-card" data-testid="opensky-workflows-section">
        <div className="opensky-card-header">
          <h3>{tr('opensky.workbench.workflows')}</h3>
          <button
            type="button"
            className="btn sm"
            data-testid="opensky-toggle-create-workflow"
            disabled={!canManage}
            onClick={() => setShowCreateForm((v) => !v)}
          >
            <Plus size={13} />
            {tr('opensky.workbench.createWorkflow')}
          </button>
        </div>

        {status && !guardedWrites && canManage && (
          <p className="opensky-muted">{tr('opensky.workflow.updateRequired')}</p>
        )}
        {showCreateForm && canManage && (
          <form className="opensky-subform" onSubmit={(e) => void handleCreateWorkflow(e)}>
            <input
              type="text"
              className="text-input"
              placeholder={tr('opensky.workbench.workflowName')}
              value={wfName}
              onChange={(e) => setWfName(e.target.value)}
            />
            <input
              type="text"
              className="text-input"
              placeholder={tr('opensky.workbench.workflowDesc')}
              value={wfDesc}
              onChange={(e) => setWfDesc(e.target.value)}
            />
            <textarea
              className="text-area mono"
              rows={3}
              placeholder={tr('opensky.workbench.workflowLines')}
              value={wfLines}
              onChange={(e) => setWfLines(e.target.value)}
            />
            <button
              type="submit"
              className="btn primary sm"
              data-testid="opensky-create-workflow-submit"
              disabled={!canManage || busy !== null}
            >
              {tr('opensky.workbench.createWorkflow')}
            </button>
          </form>
        )}

        {workflowRead === 'failed' && (
          <p className="opensky-muted">{tr('opensky.error.workflows')}</p>
        )}
        {workflows.length === 0 ? workflowRead === 'ready' && (
          <p className="opensky-muted">{tr('opensky.workbench.noWorkflows')}</p>
        ) : (
          <ul className="opensky-list">
            {workflows.map((wf) => (
              <li key={wf.id} className="opensky-list-row" data-testid={`opensky-workflow-${wf.id}`}>
                <div className="opensky-list-main">
                  <div className="opensky-row-title">
                    <strong>{wf.name}</strong>
                    <span className="pill">{wf.steps.length} steps</span>
                  </div>
                  {wf.description && <p className="opensky-muted">{wf.description}</p>}
                  {wf.variables.length > 0 && (
                    <div className="opensky-var-grid">
                      {wf.variables.map((variable) => (
                        <label key={variable} className="opensky-var-field">
                          <span className="mono">{`{{${variable}}}`}</span>
                          <input
                            type="text"
                            className="text-input"
                            data-testid={`opensky-workflow-var-${wf.id}-${variable}`}
                            value={varValues[wf.id]?.[variable] ?? ''}
                            onChange={(e) =>
                              setVarValues((prev) => ({
                                ...prev,
                                [wf.id]: {
                                  ...(prev[wf.id] ?? {}),
                                  [variable]: e.target.value,
                                },
                              }))
                            }
                          />
                        </label>
                      ))}
                    </div>
                  )}
                </div>
                <div className="opensky-row-actions">
                  <button
                    type="button"
                    className="btn primary sm"
                    data-testid={`opensky-run-workflow-${wf.id}`}
                    disabled={busy !== null || !status || Boolean(status.pending_workflow)}
                    onClick={() => void handleRunWorkflow(wf)}
                  >
                    <Play size={12} />
                    {tr('opensky.workbench.runWorkflow')}
                  </button>
                  {canManage && guardedWrites && (
                    <WorkflowActions
                      key={`${wf.id}:${wf.created_at_ms}:${wf.version}`}
                      workflow={wf}
                      running={status?.active_workflow_id === wf.id || busy === `run:${wf.id}`}
                      disabled={busy !== null || status === null || status.pending_workflow?.workflow_id === wf.id}
                      deleting={busy === `del:${wf.id}`}
                      onDelete={() => void handleDeleteWorkflow(wf)}
                      tr={tr}
                    />
                  )}
                </div>
              </li>
            ))}
          </ul>
        )}

        <LearningControls
          sdk={sdk}
          tr={tr}
          status={status}
          canManage={canManage}
          disabled={busy !== null}
          onSaved={(wf) => setWorkflows((prev) => [...prev.filter((w) => w.id !== wf.id), wf])}
        />
      </section>

      <section className="opensky-card" data-testid="opensky-diagnostics-section">
        <div className="opensky-card-header">
          <div className="opensky-inline-title">
            <Activity size={15} />
            <h3>{tr('opensky.workbench.diagnostics')}</h3>
            {diagnostics && <span className="pill mono">{diagnostics.platform}</span>}
          </div>
          <button
            type="button"
            className="btn sm"
            data-testid="opensky-run-diagnostics-btn"
            disabled={busy === 'diagnostics'}
            onClick={() => void handleRunDiagnostics()}
          >
            <RefreshCw size={12} />
            {tr('opensky.workbench.runDiagnostics')}
          </button>
        </div>

        <ul className="opensky-list">
          {(diagnostics?.items ?? []).map((item) => (
            <li key={item.name} className="opensky-list-row">
              <div className="opensky-row-title">
                <span className="mono">{item.name}</span>
                <span className={item.ok ? 'pill ok' : item.skipped ? 'pill warn' : 'pill err'}>
                  {item.ok ? 'ok' : item.skipped ? 'skipped' : 'fail'}
                </span>
              </div>
              <span className="opensky-muted">{item.detail}</span>
            </li>
          ))}
        </ul>
      </section>

      <WorkbenchEnvSection
        tr={tr}
        canManage={canManage}
        busy={busy}
        recordingActive={Boolean(status?.recording_active)}
        recordingSeconds={recordingSeconds}
        displays={displays}
        windowLock={windowLock}
        recordings={recordings}
        permissions={permissions}
        onToggleWindowLock={handleToggleWindowLock}
        onSelectDisplay={handleSelectDisplay}
        onRecordingSecondsChange={setRecordingSeconds}
        onToggleRecording={handleRecordingToggle}
        onRevealRecording={handleRevealRecording}
        onPermissionAction={handlePermissionAction}
      />
    </div>
  );
}
