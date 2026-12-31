import type { CloudConnectionStatusDto } from '@agistack/cloud-edge-contracts/generated/CloudConnectionStatusDto';
import type { ExecutionTarget } from '@agistack/cloud-edge-contracts/generated/ExecutionTarget';
import type { UserDeviceDto } from '@agistack/cloud-edge-contracts/generated/UserDeviceDto';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import { ChevronDown, Cloud, Laptop, Monitor } from 'lucide-react';
import { useCallback, useEffect, useState } from 'react';
import {
  account,
  available,
  can,
  canReach,
  deviceLabel,
  post,
  useRefresh,
  useWebPresence,
} from './edge';
import { translateCloudEdge, type CloudEdgeI18nKey } from './locale';
import './executionTarget.css';

type Props = { sdk: PluginUiSdk; sessionId?: string | null };
type Selection = { session_id: string; target: ExecutionTarget };

function encode(target: ExecutionTarget): string {
  if (target?.mode === 'device' && target.device_id) return 'device:' + target.device_id;
  if (target?.mode === 'cloud' || target?.mode === 'local') return target.mode;
  throw Error('Invalid execution target');
}

function isCrossEnvironment(target: string, cloudHost: boolean): boolean {
  if (!target || target === 'local') return false;
  if (cloudHost) return target.startsWith('device:');
  return target === 'cloud' || target.startsWith('device:');
}

/**
 * Composer toolbar slot (`composer.toolbar`): chooses Local, Cloud, or a reachable
 * user device for the active session, preserving confirmed server state across polls
 * and requiring explicit inline user confirmation for cross-environment execution.
 */
export function ExecutionTargetSelector({ sdk, sessionId }: Props) {
  const scope = usePluginScope(sdk);
  const id = sessionId === undefined ? scope.sessionId : sessionId;
  return (
    <SessionTarget
      key={JSON.stringify([account(sdk), id])}
      sdk={sdk}
      id={id}
      scopeLocale={scope.locale}
      hasLocalWorkspace={scope.folderCount > 0}
    />
  );
}

function SessionTarget({
  sdk,
  id,
  scopeLocale,
  hasLocalWorkspace,
}: {
  sdk: PluginUiSdk;
  id: string | null;
  scopeLocale: string;
  hasLocalWorkspace: boolean;
}) {
  const { t, locale } = useI18n();
  const effectiveLocale = scopeLocale || locale;
  const hostT = locale === effectiveLocale ? t : undefined;
  const tr = (key: CloudEdgeI18nKey, params?: Record<string, string | number>) =>
    translateCloudEdge(key, effectiveLocale, hostT, params);

  const [state, setState] = useState<{
    status: CloudConnectionStatusDto;
    devices: UserDeviceDto[];
    value: string;
  }>();
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<'read' | 'write'>();
  const [pending, setPending] = useState<{ target: string; label: string } | null>(null);
  const pendingTarget = pending?.target;
  const [acknowledgedTarget, setAcknowledgedTarget] = useState<string | null>(null);
  const path = id ? '/sessions/' + encodeURIComponent(id) + '/target' : null;

  const refresh = useCallback(async () => {
    const request = ++generation.current;
    try {
      const [status, data, selection] = await Promise.all([
        sdk.routes.fetch<CloudConnectionStatusDto>('/cloud/status'),
        sdk.routes.fetch<{ devices: UserDeviceDto[] }>('/devices'),
        path ? sdk.routes.fetch<Selection>(path) : null,
      ]);
      if (request !== generation.current) return;
      if (
        typeof status?.connected !== 'boolean' ||
        !Array.isArray(data?.devices) ||
        (path && selection?.session_id !== id)
      ) {
        throw Error('Missing selection');
      }
      const value = selection ? encode(selection.target) : '';
      setPending((pending) => pending?.target === value ? null : pending);
      setState({
        status,
        devices: available(data.devices, status),
        value,
      });
      setError(undefined);
    } catch {
      if (request === generation.current) setError('read');
    }
  }, [sdk, path, id]);

  const isIdleUnpairedDesktop =
    !!state &&
    state.status.runtime_profile !== 'cloud' &&
    !state.status.connected &&
    !state.status.cloud_url &&
    state.status.tunnel_state === 'disconnected' &&
    state.value === 'local';
  const generation = useRefresh(
    refresh,
    saving || error === 'write' || isIdleUnpairedDesktop ? null : 5000,
  );
  const cloud = state?.status.runtime_profile === 'cloud';
  useWebPresence(sdk, cloud);

  const devices = state && canReach(state.status) ? state.devices : [];
  const online = !cloud && !!state?.status.connected;
  const value = state?.value ?? '';
  const missingCloud = value === 'cloud' && !cloud && !online;
  const missingDevice = value.startsWith('device:') && !devices.some((d) => 'device:' + d.device_id === value);
  const missing = missingCloud || missingDevice;
  const canDispatch = can(sdk, 'dispatch');
  const locked = !id || !state || !!error || saving || !canDispatch;

  async function commitChange(next: string) {
    if (!can(sdk, 'dispatch')) {
      // Grants can change between the last poll and the confirmation click.
      if (pending) setPending({ ...pending });
      return;
    }
    if (locked || !path || next === value || (next === 'cloud' && !online)) return;
    if (next !== 'cloud' && next !== 'local' && !devices.some((d) => 'device:' + d.device_id === next)) {
      return;
    }
    const target: ExecutionTarget =
      next === 'cloud' || next === 'local'
        ? { mode: next }
        : { mode: 'device', device_id: next.slice(7) };
    const request = ++generation.current;
    setSaving(true);
    setPending(null);
    try {
      const saved = await sdk.routes.fetch<Selection>(path, { ...post(target), method: 'PUT' });
      if (saved?.session_id !== id || encode(saved.target) !== next) {
        throw Error('Target not confirmed');
      }
      if (generation.current === request) {
        setState((previous) => previous && { ...previous, value: next });
        setAcknowledgedTarget(isCrossEnvironment(next, cloud) ? next : null);
      }
    } catch {
      if (generation.current === request) setError('write');
    } finally {
      if (generation.current === request) setSaving(false);
    }
  }

  function handleSelectChange(next: string) {
    if (locked || !path || next === value || (next === 'cloud' && !online)) return;
    if (next !== 'cloud' && next !== 'local' && !devices.some((d) => 'device:' + d.device_id === next)) {
      return;
    }
    if (isCrossEnvironment(next, cloud)) {
      setPending({ target: next, label: describeTarget(next) });
      return;
    }
    setPending(null);
    void commitChange(next);
  }

  function describeTarget(raw: string): string {
    if (raw === 'cloud') return tr('cloudEdge.cloud');
    if (raw === 'local') return cloud ? tr('cloudEdge.cloud') : tr('cloudEdge.local');
    if (raw.startsWith('device:')) {
      const devId = raw.slice(7);
      const dev = devices.find((d) => d.device_id === devId);
      if (dev) return deviceLabel(dev, state?.status, tr('cloudEdge.thisDeviceViaCloud'));
    }
    return raw;
  }

  const label = tr('cloudEdge.targetAria');
  const Icon = value.startsWith('device:') ? Monitor : value === 'cloud' || cloud ? Cloud : Laptop;
  const effectiveLocation = !state || !value || missing
    ? 'undetermined'
    : value.startsWith('device:')
      ? 'device'
      : value === 'cloud' || cloud
        ? 'cloud'
        : 'local';

  const mode = error || saving || effectiveLocation === 'undetermined' ? 'unknown'
    : effectiveLocation === 'device' ? 'remote' : effectiveLocation;
  const targetLabel = mode === 'remote' ? describeTarget(value) : undefined;
  useEffect(() => {
    // Report only a checked read or matching PUT receipt from this session.
    // A pending confirmation still points to the previously verified target.
    if (!id || !sdk.commands?.available('execution.target.status')) return;
    void sdk.commands.execute('execution.target.status', {
      session: id, mode, label: targetLabel,
    }).catch(() => undefined);
  }, [sdk, id, mode, targetLabel]);

  const placeholderText = !state
    ? tr('cloudEdge.locationPending')
    : !id
      ? cloud
        ? tr('cloudEdge.startSessionCloud')
        : tr('cloudEdge.startSessionLocal')
      : tr('cloudEdge.locationPending');

  const showMismatchNotice =
    !error &&
    !pendingTarget &&
    !missing &&
    !!state &&
    isCrossEnvironment(value, cloud) &&
    acknowledgedTarget !== value;

  const confirmTargetLabel = pending?.label ?? '';
  const unavailable = !canDispatch
    ? tr('cloudEdge.targetDenied')
    : pendingTarget === 'cloud' && !online
      ? tr('cloudEdge.cloudDisconnected')
      : pendingTarget?.startsWith('device:') && !devices.some((d) => 'device:' + d.device_id === pendingTarget)
        ? tr('cloudEdge.deviceUnavailable')
        : null;
  const confirmDetail = unavailable ?? (pendingTarget === 'cloud'
    ? hasLocalWorkspace
      ? tr('cloudEdge.confirmNoLocalSync')
      : tr('cloudEdge.confirmIsolatedCloud')
    : pendingTarget
      ? tr('cloudEdge.confirmRemoteNoSync')
      : '');

  const mismatchTitle = value === 'cloud'
    ? hasLocalWorkspace
      ? tr('cloudEdge.notLocal')
      : tr('cloudEdge.cloud')
    : tr('cloudEdge.remoteShort');
  const mismatchDetail = value === 'cloud'
    ? hasLocalWorkspace
      ? tr('cloudEdge.noSync')
      : tr('cloudEdge.mismatchCloudShort')
    : tr('cloudEdge.noSync');

  const compactSelect = showMismatchNotice || missing || !!error;

  if (pendingTarget && !error) {
    return (
      <div
        className="edge-target-shell"
        data-location={effectiveLocation}
        onKeyDown={(e) => {
          if (e.key === 'Escape' && !saving) {
            e.preventDefault();
            setPending(null);
          }
        }}
      >
        <span
          role={unavailable ? 'alert' : 'status'}
          data-testid="edge-target-confirm"
          className="pill warn edge-target-confirm-bar"
          title={`${confirmTargetLabel} · ${confirmDetail}`}
        >
          <span className="edge-target-copy">
            <strong>{confirmTargetLabel}</strong>
            <span>{confirmDetail}</span>
          </span>
          <span className="edge-target-actions">
            <button
              type="button"
              className="btn primary sm"
              data-testid="edge-target-confirm-btn"
              disabled={locked || !!unavailable}
              autoFocus
              onClick={() => void commitChange(pendingTarget)}
            >
              {tr('cloudEdge.confirm')}
            </button>
            <button
              type="button"
              className="btn sm"
              data-testid="edge-target-cancel-btn"
              disabled={saving}
              onClick={() => setPending(null)}
            >
              {tr('cloudEdge.cancel')}
            </button>
          </span>
        </span>
      </div>
    );
  }

  return (
    <div className="edge-target-shell" data-location={effectiveLocation}>
      <label
        className={compactSelect ? 'edge-target compact' : 'edge-target'}
        title={tr('cloudEdge.targetTitle')}
        data-location={effectiveLocation}
      >
        <Icon size={14} />
        <select
          data-testid="edge-target"
          aria-label={label}
          disabled={locked}
          value={value}
          onChange={(e) => handleSelectChange(e.target.value)}
        >
          {!value && <option value="">{placeholderText}</option>}
          <option value="local">{cloud ? tr('cloudEdge.cloud') : tr('cloudEdge.local')}</option>
          {(!cloud || value === 'cloud') && (
            <option value="cloud" disabled={!online}>
              {online ? tr('cloudEdge.cloud') : tr('cloudEdge.cloudDisconnected')}
            </option>
          )}
          {missingDevice && (
            <option disabled value={value}>
              {tr('cloudEdge.deviceUnavailable')}
            </option>
          )}
          {devices.map((d) => {
            const name = deviceLabel(d, state?.status, tr('cloudEdge.thisDeviceViaCloud'));
            return (
              <option key={d.device_id} value={'device:' + d.device_id}>
                {d.platform
                  ? tr('cloudEdge.deviceOption', { name, platform: d.platform })
                  : tr('cloudEdge.deviceOptionNoPlatform', { name })}
              </option>
            );
          })}
        </select>
        <ChevronDown size={12} />
      </label>
      {showMismatchNotice && (
        <span
          role="status"
          data-testid="edge-target-mismatch"
          className="pill warn edge-target-notice"
          title={`${mismatchTitle} · ${mismatchDetail}`}
        >
          <span className="edge-target-copy">
            <strong>{mismatchTitle}</strong>
            <span>{mismatchDetail}</span>
          </span>
          <span className="edge-target-actions">
            <button
              type="button"
              className="btn sm"
              data-testid="edge-target-ack-btn"
              onClick={() => setAcknowledgedTarget(value)}
            >
              {tr('cloudEdge.acknowledge')}
            </button>
            {canDispatch && (
              <button
                type="button"
                className="btn sm"
                data-testid="edge-target-return-btn"
                disabled={saving}
                onClick={() => void commitChange('local')}
              >
                {cloud ? tr('cloudEdge.useCloud') : tr('cloudEdge.useLocal')}
              </button>
            )}
          </span>
        </span>
      )}
      {missing && !error && (
        <span
          role="alert"
          data-testid="edge-target-undetermined"
          className="pill err edge-target-notice"
          title={tr(missingCloud ? 'cloudEdge.cloudDisconnected' : 'cloudEdge.deviceUndetermined')}
        >
          <span className="edge-target-copy">
            <span>{tr(missingCloud ? 'cloudEdge.cloudDisconnected' : 'cloudEdge.deviceUndetermined')}</span>
          </span>
        </span>
      )}
      {error && (
        <span role="alert" className="pill err edge-target-error">
          <span className="edge-target-copy">
            <span>
              {error === 'write'
                ? tr('cloudEdge.targetWriteUnconfirmed')
                : tr('cloudEdge.targetUnavailable')}
            </span>
          </span>
          <button type="button" className="btn sm" onClick={() => void refresh()}>
            {tr('cloudEdge.refresh')}
          </button>
        </span>
      )}
    </div>
  );
}
