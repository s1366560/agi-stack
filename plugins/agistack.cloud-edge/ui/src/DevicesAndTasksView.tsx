import type { CloudConnectionStatusDto } from '@agistack/cloud-edge-contracts/generated/CloudConnectionStatusDto';
import type { DispatchedTaskDto as Task } from '@agistack/cloud-edge-contracts/generated/DispatchedTaskDto';
import type { UserDeviceDto as Device } from '@agistack/cloud-edge-contracts/generated/UserDeviceDto';
import type { ClientPluginViewProps, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useI18n, usePluginScope } from '@agistack/plugin-ui-sdk';
import { ConfirmDialog } from '@agistack/ui-primitives';
import { Monitor, RefreshCw, Send, Trash2 } from 'lucide-react';
import { useCallback, useRef, useState } from 'react';
import {
  account,
  available,
  browserId,
  can,
  canReach,
  deviceLabel,
  post,
  useRefresh,
  useWebPresence,
} from './edge';
import { translateCloudEdge, type CloudEdgeI18nKey } from './locale';

const cardStyle = {
  padding: 12,
  marginBottom: 8,
  border: '1px solid var(--border-subtle)',
  borderRadius: 8,
} as const;
const rowStyle = {
  display: 'flex',
  alignItems: 'center',
  justifyContent: 'space-between',
  gap: 8,
} as const;

type ErrorKind = 'read' | 'dispatch' | 'forget' | 'cancel';

const ERROR_KEYS: Record<ErrorKind, CloudEdgeI18nKey> = {
  read: 'cloudEdge.devicesLoadFailed',
  dispatch: 'cloudEdge.dispatchUnconfirmed',
  forget: 'cloudEdge.forgetUnconfirmed',
  cancel: 'cloudEdge.cancelUnconfirmed',
};

const TASK_STATUS_KEYS: Record<Task['status'], CloudEdgeI18nKey> = {
  queued: 'cloudEdge.taskStatus.queued',
  dispatched: 'cloudEdge.taskStatus.dispatched',
  running: 'cloudEdge.taskStatus.running',
  waiting_approval: 'cloudEdge.taskStatus.waiting_approval',
  waiting_intervention: 'cloudEdge.taskStatus.waiting_intervention',
  completed: 'cloudEdge.taskStatus.completed',
  failed: 'cloudEdge.taskStatus.failed',
  cancelled: 'cloudEdge.taskStatus.cancelled',
};

const DEVICE_STATUS_KEYS: Record<Device['status'], CloudEdgeI18nKey> = {
  online: 'cloudEdge.deviceStatus.online',
  busy: 'cloudEdge.deviceStatus.busy',
  offline: 'cloudEdge.deviceStatus.offline',
};

const unconfirmed = (task: Task) => task.error === 'AGENT_COMPLETION_UNCONFIRMED';

function issue(task: Task): CloudEdgeI18nKey | undefined {
  if (task.status === 'waiting_approval') return 'cloudEdge.approval';
  if (unconfirmed(task)) return 'cloudEdge.unconfirmed';
  if (task.status === 'waiting_intervention') {
    switch (task.error) {
      case 'SUPERVISOR_UNAVAILABLE': return 'cloudEdge.supervisor';
      case 'LOOP_PAUSED': return 'cloudEdge.paused';
      case 'AWAITING_HUMAN': return 'cloudEdge.human';
    }
    return 'cloudEdge.taskIssue';
  }
  return task.error && task.status !== 'cancelled' ? 'cloudEdge.taskIssue' : undefined;
}

const cancellable = (task: Task) =>
  ['queued', 'dispatched', 'running', 'waiting_approval'].includes(task.status);

/**
 * Main view (`cloud-edge-devices`): lists logged-in devices for the current account,
 * dispatches tasks with idempotency confirmation, and tracks cancellation state.
 */
export function DevicesAndTasksView({ sdk }: ClientPluginViewProps) {
  const { locale } = usePluginScope(sdk);
  if (!can(sdk, 'read')) return <p role="status">{translateCloudEdge('cloudEdge.readAccess', locale)}</p>;
  return <Devices key={account(sdk)} sdk={sdk} />;
}

function Devices({ sdk }: { sdk: PluginUiSdk }) {
  const { t, locale } = useI18n();
  const { sessionId, locale: scopeLocale } = usePluginScope(sdk);
  const [filter, setFilter] = useState<string | null>(null);
  const effectiveLocale = scopeLocale || locale;
  const hostT = locale === effectiveLocale ? t : undefined;
  const tr = (key: CloudEdgeI18nKey, params?: Record<string, string | number>) =>
    translateCloudEdge(key, effectiveLocale, hostT, params);

  const [devices, setDevices] = useState<Device[]>([]);
  const [tasks, setTasks] = useState<Task[]>([]);
  const [status, setStatus] = useState<CloudConnectionStatusDto>();
  const [selected, setSelected] = useState<string>();
  const [prompt, setPrompt] = useState('');
  const [error, setError] = useState<ErrorKind>();
  const [pending, setPending] = useState<string[]>([]);
  const [pendingForget, setPendingForget] = useState<Device | null>(null);
  const [busy, setBusy] = useState(true);
  const checked = useRef(new Map<string, Task | undefined>());
  const processing = useRef(false);
  const intent = useRef<{ device_id: string; prompt: string; idempotency_key: string } | null>(
    null,
  );

  const cloud = status?.runtime_profile === 'cloud';
  const reachable = !!status && canReach(status);
  const online = status && reachable ? available(devices, status) : [];
  const destination = online.find(device => device.device_id === selected);
  const dispatch = can(sdk, 'dispatch');
  const current = sessionId ? tasks.filter(task => task.source_session_id === sessionId) : [];
  const filtered = !!sessionId && filter === sessionId && current.length > 0;
  const rows = filtered ? current : current.length ? [...current, ...tasks.filter(task => task.source_session_id !== sessionId)] : tasks;
  const connect = can(sdk, 'connect');
  const locked = busy || !!error || !reachable;
  const verified = reachable && !error;
  useWebPresence(sdk, cloud);

  const load = useCallback(async () => {
    if (processing.current) return;
    const request = ++generation.current;
    try {
      const [d, tResp, current] = await Promise.all([
        sdk.routes.fetch<{ devices: Device[] }>('/devices'),
        sdk.routes.fetch<{ tasks: Task[] }>('/tasks'),
        sdk.routes.fetch<CloudConnectionStatusDto>('/cloud/status'),
      ]);
      if (request !== generation.current) return;
      if (
        typeof current?.connected !== 'boolean' ||
        !Array.isArray(d?.devices) ||
        !Array.isArray(tResp?.tasks)
      ) {
        throw Error('Incomplete list');
      }
      const targets = available(d.devices, current);
      setDevices(d.devices);

      // Probe once per uncertain receipt. Later refreshes keep following the
      // list, even if this lookup fails. Never repeat dispatch or approval.
      const uncertain = tResp.tasks.filter(unconfirmed);
      const key = (row: Task) => JSON.stringify([
        row.tenant_id, row.user_id, row.target_device_id, row.source_session_id, row.remote_session_id,
        row.task_id, row.idempotency_key, String(row.updated_at_ms),
      ]);
      const remaining = new Set(uncertain.map(key));
      for (const id of checked.current.keys()) if (!remaining.has(id)) checked.current.delete(id);
      // A stale list response cannot undo a newer receipt for this exact request.
      const merged = tResp.tasks.map(row => checked.current.get(key(row)) ?? row);
      setTasks(merged);
      for (const row of uncertain.filter(row => !checked.current.has(key(row))).slice(0, 4)) {
        checked.current.set(key(row), undefined);
        void sdk.routes.fetch<Task>('/tasks/' + encodeURIComponent(row.task_id)).then(next => {
          if (request !== generation.current || next?.task_id !== row.task_id ||
              next.target_device_id !== row.target_device_id || next.idempotency_key !== row.idempotency_key ||
              next.tenant_id !== row.tenant_id || next.user_id !== row.user_id ||
              next.source_session_id !== row.source_session_id ||
              (row.remote_session_id && row.remote_session_id !== next.remote_session_id) ||
              next.updated_at_ms < row.updated_at_ms) return;
          checked.current.set(key(row), next);
          setTasks(rows => rows.map(item => item === row ? next : item));
          if (!cancellable(next)) setPending(ids => ids.filter(id => id !== row.task_id));
        }).catch(() => { /* The last verified status remains visible. */ });
      }
      setStatus(current);
      setSelected((previous) => {
        if (previous === undefined) {
          return targets.length === 1 && targets[0].device_id !== current.device_id ? targets[0].device_id : '';
        }
        return targets.some((device) => device.device_id === previous) ? previous : '';
      });
      setPending((ids) =>
        ids.filter((id) => merged.some((task) => task.task_id === id && cancellable(task))),
      );
      setError(undefined);
    } catch {
      if (request === generation.current) setError((previous) => previous ?? 'read');
    } finally {
      if (request === generation.current) setBusy(false);
    }
  }, [sdk]);
  const generation = useRefresh(load, busy || (error && error !== 'read') ? null : 5000, sdk.events);

  async function mutate(kind: Exclude<ErrorKind, 'read'>, operation: () => Promise<void>) {
    if (locked || processing.current) return;
    processing.current = true;
    const request = ++generation.current;
    setBusy(true);
    try {
      await operation();
      if (generation.current !== request) return;
      processing.current = false;
      await load();
    } catch {
      if (request === generation.current) {
        setBusy(false);
        setError(kind);
      }
    } finally {
      processing.current = false;
    }
  }

  function send() {
    if (!dispatch || !selected || !prompt.trim() || !online.some((d) => d.device_id === selected)) {
      return;
    }
    void mutate('dispatch', async () => {
      // Reuse the same request only when retrying an unconfirmed dispatch.
      const text = prompt.trim();
      if (intent.current?.device_id !== selected || intent.current.prompt !== text) {
        intent.current = { device_id: selected, prompt: text, idempotency_key: crypto.randomUUID() };
      }
      const task = await sdk.routes.fetch<Task>('/tasks', post(intent.current));
      if (
        !task?.task_id ||
        task.target_device_id !== selected ||
        task.idempotency_key !== intent.current.idempotency_key
      ) {
        throw Error('Unconfirmed dispatch');
      }
      intent.current = null;
      setPrompt('');
    });
  }

  function cancel(task: Task) {
    if (!dispatch || !cancellable(task) || pending.includes(task.task_id)) return;
    void mutate('cancel', async () => {
      const reply = await sdk.routes.fetch<Task>(
        '/tasks/' + encodeURIComponent(task.task_id) + '/cancel',
        { method: 'POST' },
      );
      if (reply?.task_id !== task.task_id) throw Error('Unconfirmed cancellation');
      if (cancellable(reply)) setPending((ids) => [...ids, task.task_id]);
    });
  }

  function forget(device: Device) {
    if (!connect || device.status !== 'offline') return;
    void mutate('forget', async () => {
      const reply = await sdk.routes.fetch<{ removed: boolean; device_id: string }>(
        '/devices/' + encodeURIComponent(device.device_id),
        { method: 'DELETE' },
      );
      if (!reply?.removed || reply.device_id !== device.device_id) {
        throw Error('Unconfirmed removal');
      }
    });
  }

  return (
    <div style={{ display: 'grid', gap: 16, padding: 16, overflowWrap: 'anywhere' }}>
      <div style={rowStyle}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
          <Monitor size={18} />
          <h3 style={{ margin: 0 }}>{tr('cloudEdge.devicesTitle')}</h3>
        </div>
        <button
          type="button"
          className="btn sm"
          data-testid="edge-refresh"
          disabled={busy}
          onClick={() => void load()}
        >
          <RefreshCw size={14} /> {tr('cloudEdge.refresh')}
        </button>
      </div>

      {!status && !error && <div role="status">{tr('cloudEdge.listLoading')}</div>}
      {error && (
        <div role="alert" className="pill err">
          {tr(ERROR_KEYS[error])}
          {status && error === 'read' && ` ${tr('cloudEdge.listStale')}`}
        </div>
      )}

      {status && !reachable && <div role="status">{tr('cloudEdge.connectInSettings')}</div>}

      {status && <section>
        <h4 style={{ margin: '4px 0 8px' }}>
          {verified ? tr('cloudEdge.yourDevices', { count: devices.length }) : tr('cloudEdge.devicesHeading')}
        </h4>
        {verified && !devices.length && (
          <p style={{ margin: 0, opacity: 0.75, fontSize: 13 }}>{tr('cloudEdge.noDevices')}</p>
        )}
        {devices.map((d) => {
          const isSelf = cloud
            ? d.kind === 'web' && browserId() === d.device_id
            : status?.device_id === d.device_id;
          const statusKey = DEVICE_STATUS_KEYS[d.status];
          return (
            <div key={d.device_id} style={{ ...cardStyle, ...rowStyle }}>
              <div>
                <strong>{d.device_name}</strong>
                {statusKey ? ` · ${tr(statusKey)}` : ''}
                {isSelf && tr('cloudEdge.thisDeviceSuffix')}
                <div style={{ fontSize: 12, opacity: 0.75 }}>
                  {[d.kind, [d.platform, d.arch].filter(Boolean).join('/'), d.device_id]
                    .filter(Boolean)
                    .join(' · ')}
                </div>
              </div>
              {connect && d.status === 'offline' && (
                <button
                  type="button"
                  className="btn sm danger"
                  title={tr('cloudEdge.forgetDevice')}
                  aria-label={tr('cloudEdge.forgetDevice')}
                  disabled={locked}
                  onClick={() => setPendingForget(d)}
                >
                  <Trash2 size={14} />
                </button>
              )}
            </div>
          );
        })}
      </section>}

      {dispatch && status && (
        <section style={{ ...cardStyle, display: 'grid', gap: 8 }}>
          <h4 style={{ margin: 0 }}>{tr('cloudEdge.dispatchTitle')}</h4>
          <select
            className="select-input"
            disabled={locked || !online.length}
            value={selected ?? ''}
            data-testid="edge-device"
            aria-label={tr('cloudEdge.targetDeviceAria')}
            onChange={(e) => setSelected(e.target.value)}
          >
            <option value="">{tr('cloudEdge.selectDevice')}</option>
            {online.map((d) => {
              const statusKey = DEVICE_STATUS_KEYS[d.status];
              const details = [d.platform, statusKey ? tr(statusKey) : '']
                .filter(Boolean)
                .join(' · ');
              return (
                <option key={d.device_id} value={d.device_id}>
                  {deviceLabel(d, status, tr('cloudEdge.thisDeviceViaCloud'))}
                  {details ? ` (${details})` : ''}
                </option>
              );
            })}
          </select>
          <textarea
            className="text-input"
            data-testid="edge-prompt"
            aria-label={tr('cloudEdge.promptAria')}
            disabled={busy}
            rows={3}
            value={prompt}
            onChange={(e) => setPrompt(e.target.value)}
            placeholder={tr('cloudEdge.promptPlaceholder')}
          />
          <div>
            <button
              type="button"
              className="btn primary"
              data-testid="edge-dispatch"
              onClick={send}
              disabled={locked || !selected || !prompt.trim()}
            >
              <Send size={14} /> {destination
                ? tr('cloudEdge.dispatchTo', { name: deviceLabel(destination, status, tr('cloudEdge.thisDeviceViaCloud')) })
                : tr('cloudEdge.dispatchBtn')}
            </button>
          </div>
        </section>
      )}

      {status && <section>
        <h4 style={{ margin: '4px 0 8px' }}>
          {verified ? tr('cloudEdge.tasksTitle', { count: tasks.length }) : tr('cloudEdge.tasksHeading')}
        </h4>
        {verified && current.length > 0 && current.length < tasks.length &&
          <button type="button" className="btn sm" aria-pressed={filtered}
            onClick={() => setFilter(filtered ? null : sessionId)}>
            {tr('cloudEdge.sessionTasks', { count: current.length })}
          </button>}
        {rows.map((task) => {
          const reason = issue(task);
          const statusKey = unconfirmed(task) ? 'cloudEdge.checking' : TASK_STATUS_KEYS[task.status];
          const pillClass =
            task.status === 'completed'
              ? 'pill ok'
              : task.status === 'failed' || task.status === 'cancelled'
                ? 'pill err'
                : 'pill warn';
          const targetName =
            devices.find((d) => d.device_id === task.target_device_id)?.device_name ??
            task.target_device_id;
          return (
            <div key={task.task_id} style={cardStyle} data-testid="edge-task">
              <div style={rowStyle}>
                <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                  <strong>{targetName}</strong>
                  {statusKey && <span className={pillClass}>{tr(statusKey)}</span>}
                </div>
                {pending.includes(task.task_id) ? (
                  <span role="status" style={{ fontSize: 12.5 }}>
                    {tr('cloudEdge.cancelRequested')}
                  </span>
                ) : (
                  dispatch &&
                  cancellable(task) && (
                    <button
                      type="button"
                      className="btn sm danger"
                      data-testid="edge-cancel"
                      onClick={() => cancel(task)}
                      disabled={locked || !online.some((d) => d.device_id === task.target_device_id)}
                    >
                      {tr('cloudEdge.cancelTask')}
                    </button>
                  )
                )}
              </div>
              {verified && sessionId && task.source_session_id === sessionId && <>
                <small>{tr('cloudEdge.thisSession')}</small>
                {sdk.ui?.SessionRecords && <sdk.ui.SessionRecords sessionId={sessionId} />}
              </>}
              <details><summary>{tr('cloudEdge.identifiers')}</summary>
                <code>{task.task_id}</code>
                {!reason && task.remote_session_id && <div>{tr('cloudEdge.remoteSession')} <code>{task.remote_session_id}</code></div>}
              </details>
              {task.prompt && <p style={{ margin: '6px 0' }}>{task.prompt}</p>}
              {task.final_text && (
                <pre style={{ fontSize: 12, margin: '6px 0 0', whiteSpace: 'pre-wrap' }}>
                  {task.final_text}
                </pre>
              )}
              {reason && (
                <div role="status" style={{ marginTop: 6 }}>
                  {tr(reason)}
                  {task.remote_session_id && <div>{tr('cloudEdge.remoteSession')} <code>{task.remote_session_id}</code></div>}
                </div>
              )}
            </div>
          );
        })}
      </section>}

      <ConfirmDialog
        open={pendingForget !== null}
        destructive
        title={tr('cloudEdge.forgetDeviceTitle')}
        description={
          pendingForget
            ? tr('cloudEdge.forgetDeviceDesc', { name: pendingForget.device_name })
            : ''
        }
        confirmLabel={tr('cloudEdge.confirm')}
        cancelLabel={tr('cloudEdge.cancel')}
        onCancel={() => setPendingForget(null)}
        onConfirm={() => {
          const target = pendingForget;
          setPendingForget(null);
          if (target) forget(target);
        }}
      />
    </div>
  );
}
