import { useCallback, useEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { OpenskyStatusDto } from '@agistack/opensky-contracts/generated/OpenskyStatusDto';
import type { OpenskyI18nKey } from './locale';
import { canManageOpensky, resolvePermissionStatus } from './WorkbenchEnvSection';
import {
  fetchPermissions, fetchStatus, formatOpenskyError, openPermissionSettings, requestPermission,
  runWorkflow, setScreenSharing, type PermissionsSnapshotResponse,
} from './openskyApi';

type Translate = (key: OpenskyI18nKey, params?: Record<string, string | number>) => string;

interface Props {
  sdk: PluginUiSdk;
  status: OpenskyStatusDto | null;
  onStatus: (status: OpenskyStatusDto) => void;
  onError: (error: string | null) => void;
  permissionRequest?: number;
  onPermissions?: (value: PermissionsSnapshotResponse) => void;
  tr: Translate;
}

export function ScreenSharing({
  sdk, status, onStatus, onError, onPermissions, permissionRequest = 0, tr,
}: Props) {
  const [busy, setBusy] = useState(false);
  const [settings, setSettings] = useState(false);
  const [screenRequest, setScreenRequest] = useState(0);
  const revision = useRef(0);
  const canManage = canManageOpensky(sdk.auth?.getPrincipal?.());
  const refresh = useCallback(async () => {
    const current = ++revision.current;
    try {
      const permissions = await fetchPermissions(sdk);
      const next = await fetchStatus(sdk);
      if (current !== revision.current) return;
      onPermissions?.(permissions);
      onStatus(next);
    } catch (err) {
      if (current === revision.current) onError(formatOpenskyError(err, tr));
    }
  }, [sdk, onPermissions, onStatus, onError, tr]);

  useEffect(() => {
    const recheck = () => { if (!document.hidden) void refresh(); };
    window.addEventListener('focus', recheck);
    document.addEventListener('visibilitychange', recheck);
    return () => {
      ++revision.current;
      window.removeEventListener('focus', recheck);
      document.removeEventListener('visibilitychange', recheck);
    };
  }, [refresh]);

  // Some OS prompts do not blur the desktop window. Bound checks to the
  // current request. The observer can only read and never resumes an action.
  useEffect(() => {
    if (!permissionRequest && !screenRequest) return;
    let pending = false;
    const poll = async () => {
      if (pending || document.hidden) return;
      pending = true;
      try { await refresh(); } finally { pending = false; }
    };
    const timers = [900, 2400, 5500, 11000].map((ms) => window.setTimeout(() => void poll(), ms));
    return () => timers.forEach((timer) => window.clearTimeout(timer));
  }, [refresh, permissionRequest, screenRequest]);

  if (!status?.sharing) return null;
  const stopped = status.sharing === 'stopped';
  const pending = status.sharing === 'permission-required';
  const label = stopped ? 'opensky.share.stopped' : pending ? 'opensky.share.permission'
    : status.sharing === 'window-required' ? 'opensky.share.window'
    : status.sharing === 'sharing' ? 'opensky.share.sharing' : 'opensky.share.ready';

  const change = async () => {
    setBusy(true);
    onError(null);
    ++revision.current;
    try {
      const next = await setScreenSharing(sdk, stopped);
      ++revision.current;
      onStatus({ ...next, pending_workflow: status.pending_workflow });
    } catch (err) {
      onError(formatOpenskyError(err, tr));
      await refresh();
    } finally {
      setBusy(false);
    }
  };

  const allow = async () => {
    try {
      if (settings) {
        const result = await openPermissionSettings(sdk, 'screen');
        if (!result.opened) onError(tr('opensky.share.notOpened'));
      } else {
        const result = await requestPermission(sdk, 'screen');
        if (result.prompt_initiated === false) onError(tr('opensky.share.noPrompt'));
        setSettings(true);
      }
      setScreenRequest((request) => request + 1);
      await refresh();
    } catch (err) {
      onError(formatOpenskyError(err, tr));
    }
  };

  return (
    <section className="opensky-sharing" data-testid="opensky-sharing" data-state={status.sharing}>
      <div role="status">
        <strong>{tr(label)}</strong>
        {!stopped && <span className="opensky-muted">
          {status.window_locked ? status.locked_window_title || tr('opensky.bar.windowLocked')
            : status.selected_display_id || tr('opensky.workbench.primary')}
        </span>}
      </div>
      <div className="opensky-row-actions">
        {pending && canManage && (
          <button className="btn sm" type="button" onClick={() => void allow()}>
            {tr(settings ? 'opensky.workbench.openOsSettings' : 'opensky.share.allow')}
          </button>
        )}
        <button className="btn sm" type="button" data-testid="opensky-sharing-toggle"
          disabled={busy || (stopped && !canManage)} onClick={() => void change()}>
          {tr(stopped ? 'opensky.share.resume' : 'opensky.share.stop')}
        </button>
      </div>
    </section>
  );
}

export function WorkflowWait({ sdk, status, onStatus, onError, tr, variables, permissions }: Props & {
  permissions: PermissionsSnapshotResponse | null;
  variables: Record<string, Record<string, string>>;
}) {
  const [busy, setBusy] = useState(false);
  const wait = status?.pending_workflow;
  if (!wait) return null;
  const required = wait.permission === 'screen_recording' ? 'screen' : 'accessibility';
  const ready = ['available', 'granted'].includes(resolvePermissionStatus(permissions, required));
  const decide = async (discard: boolean) => {
    setBusy(true);
    onError(null);
    try {
      await runWorkflow(sdk, wait.workflow_id, {
        ...(discard ? { discard_run_id: wait.run_id } : { resume_run_id: wait.run_id }),
        display_id: status?.selected_display_id ?? null,
        window_only: null,
        variables: variables[wait.workflow_id] ?? {},
      });
    } catch (err) {
      onError(formatOpenskyError(err, tr));
    } finally {
      try { onStatus(await fetchStatus(sdk)); } catch (err) { onError(formatOpenskyError(err, tr)); }
      setBusy(false);
    }
  };
  return (
    <section className="opensky-consent-banner" data-testid="opensky-workflow-wait">
      <strong>{wait.workflow_id}</strong>
      <p>{wait.outcome_unknown ? tr('opensky.share.unknown') : tr('opensky.share.pending', {
        step: wait.step_index + 1, total: wait.total_steps, permission: wait.permission,
      })}</p>
      <div className="opensky-row-actions">
        {!wait.outcome_unknown && <button type="button" className="btn sm" disabled={busy || !ready}
          onClick={() => void decide(false)}>{tr('opensky.share.continue')}</button>}
        <button type="button" className="btn ghost sm" disabled={busy}
          onClick={() => void decide(true)}>{tr('opensky.share.discard')}</button>
      </div>
    </section>
  );
}
