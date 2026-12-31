import { createContext, useContext, useSyncExternalStore, useEffect, useMemo, type ReactNode, type RefObject } from 'react';
import { isClusterGloballySynced } from '@/components/PluginClusterSyncBanner';
import type { PendingRestartItemDto } from '@/generated/PendingRestartItemDto';
import type { PluginClusterSyncDto } from '@/generated/PluginClusterSyncDto';
import type { PluginToggleResponse } from '@/generated/PluginToggleResponse';
import type { PluginTaskDto } from '@/generated/PluginTaskDto';
import { hostApiClient } from '@/services/hostApiClient';
import { hostEventStream } from '@/services/hostEventStream';
import type { PanelIssues } from './panels';

import { PluginProgress, inProgress } from './pluginProgress';
export { inProgress } from './pluginProgress';

function parseTaskEvent(payload: unknown): PluginTaskDto | undefined {
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return undefined;
  const raw = payload as Record<string, unknown>;
  if (
    typeof raw.id !== 'string' ||
    typeof raw.kind !== 'string' ||
    typeof raw.plugin_id !== 'string' ||
    typeof raw.spec !== 'string' ||
    typeof raw.status !== 'string' ||
    typeof raw.progress !== 'number' ||
    typeof raw.stage !== 'string' ||
    !Array.isArray(raw.lines) ||
    typeof raw.created_at_ms !== 'number'
  ) {
    return undefined;
  }
  return {
    id: raw.id,
    group_id: typeof raw.group_id === 'string' ? raw.group_id : undefined,
    kind: raw.kind,
    plugin_id: raw.plugin_id,
    spec: raw.spec,
    status: raw.status,
    progress: raw.progress,
    stage: raw.stage,
    lines: raw.lines.filter((line): line is string => typeof line === 'string'),
    error: typeof raw.error === 'string' ? raw.error : null,
    needs_restart: Boolean(raw.needs_restart),
    needs_reload: Boolean(raw.needs_reload),
    created_at_ms: raw.created_at_ms,
    started_at_ms: typeof raw.started_at_ms === 'number' ? raw.started_at_ms : null,
    finished_at_ms: typeof raw.finished_at_ms === 'number' ? raw.finished_at_ms : null,
  };
}

const empty = () => 0;
const noop = () => () => {};
export function usePluginProgress() {
  const watch=usePluginTasks();
  const feed=watch?.progress;
  useSyncExternalStore(feed?.subscribe ?? noop,feed?.snapshot ?? empty);
  return feed;
}

// Keep the panel's navigation and task history, including receipts fetched
// before the queue watcher mounted. Prefer the matching live receipt.
export function useVisibleTasks(local:PluginTaskDto[],manage:boolean) {
  const feed=usePluginProgress();
  if (!feed || !manage) return local;
  const ids=new Set(local.map(row=>row.id));
  return [...feed.active().filter(row=>!ids.has(row.id)),...local.map(row=>feed.receipt(row.id) ?? row)];
}

// Before inspection, plugin_id may be the original installation spec.
export const safeTaskPlugin = (id: string) => /^[a-z0-9][a-z0-9._-]{0,100}$/i.test(id) ? id : undefined;
export const pluginLabel = (id: string) => safeTaskPlugin(id)?.split('.').pop()?.replace(/[-_]+/g, ' ');

type Panel = ReturnType<PanelIssues['for']>;
type Handle = Pick<PluginTaskDto, 'id' | 'created_at_ms' | 'plugin_id' | 'kind'>;
const Tasks = createContext<PluginTaskWatch | undefined>(undefined);
// Bare panels and accounts without access to the task queue have no watcher.
export const usePluginTasks = (): PluginTaskWatch | undefined => useContext(Tasks);

const MAX_CLUSTER_MISSING_SNAPSHOTS = 3;

/** The task list includes old failures. Only follow running tasks and the ones
 * submitted here. Opening the notification never invokes the original command. */
export class PluginTaskWatch {
  readonly progress = new PluginProgress();
  private active = new Set<string>();
  // Only the initial history can race a late submission receipt. Keep its
  // outcome (no diagnostics or specs) until claimed. Null means handled.
  private finished = new Map<string, Pick<PluginTaskDto, 'status' | 'needs_restart'> | null>();
  private failed = new Map<string, Handle>();
  private restarts = new Map<string, string>();
  private nextRestart = 0;
  private revision = 0;
  private first = true;
  private clusterMode = false;
  private clusterMisses = new Map<string, number>();
  private pendingConvergence = new Map<
    string,
    { plugin_id: string; target_rev?: number; degradedReported?: boolean }
  >();
  private sseLive = false;
  private sseEnabled = false;
  private schedule?: (delay: number) => void;
  constructor(private panel: Panel) {}

  isSseLive = () => this.sseLive;

  // A slow overview request can predate a submission or a newer poll.
  beginRead = (source: 'overview' | 'queue' = 'overview') => {
    const revision = this.revision;
    return (
      tasks: PluginTaskDto[],
      pending?: PendingRestartItemDto[],
      clusterSync?: PluginClusterSyncDto,
    ) => {
      // Pending jobs may not yet be present in the full profile. Only the
      // independent queue can establish their terminal or missing status.
      if (revision !== this.revision || (source === 'overview' && this.active.size)) return;
      this.observe(tasks, true, pending, clusterSync);
    };
  };

  readFailed = () => {
    if (this.active.size || this.pendingConvergence.size) this.panel.report('task-read', 'notice.tasksRead');
  };

  reportSubmissionFailure = () => this.panel.report('submission', 'notice.checkTask');

  // An enqueue reply can arrive after the queue already returned a terminal
  // result. Only observe may register a still-running job, after checking finished.
  submitted = (tasks: PluginTaskDto[]) => this.observe(tasks, false);

  applyEvent = (task: PluginTaskDto) => {
    if (!this.progress.applyEvent(task)) return;
    this.revision++;
    const effectiveSync = task.cluster_sync;
    if (effectiveSync != null) {
      this.clusterMode = true;
    }
    this.syncRestarts([task]);
    this.reconcileTaskStates([task], false, effectiveSync);
    if (this.pendingConvergence.size) {
      this.schedule?.(1500);
    } else if (this.active.size && !this.sseLive) {
      this.schedule?.(this.sseEnabled ? 5000 : 1500);
    }
  };

  // The queue has bounded history. Follow completed tasks while the profile
  // is locked, then reconcile against the host's full pending restart list.
  private syncRestarts(tasks: PluginTaskDto[], pending?: PendingRestartItemDto[]) {
    const next = pending
      ? new Set(pending.filter((row) => row.needs_restart).map((row) => row.plugin_id))
      : new Set(this.restarts.keys());
    if (!pending) {
      // Newest completed task comes first. Apply older changes first so a
      // later uninstall retires the correct plugin's restart request.
      for (const task of [...tasks].reverse()) {
        if (task.status !== 'done' || this.finished.has(task.id)) continue;
        if (task.kind === 'uninstall') next.delete(task.plugin_id);
        else if (task.needs_restart) next.add(task.plugin_id);
      }
    }
    for (const [plugin, id] of this.restarts) {
      if (next.has(plugin)) continue;
      this.panel.resolve(id);
      this.restarts.delete(plugin);
    }
    for (const plugin of next) this.requireRestart(plugin);
  }

  toggled = (result: PluginToggleResponse) => {
    if (result.needs_restart) {
      // An overview already in flight predates this change.
      this.revision++;
      this.requireRestart(result.plugin_id);
    } else {
      this.panel.remember(result.enabled ? 'notice.pluginEnabled' : 'notice.pluginDisabled', pluginLabel(result.plugin_id));
    }
  };

  private requireRestart(plugin: string) {
    if (this.restarts.has(plugin)) return;
    const id = 'task:restart:' + ++this.nextRestart;
    this.restarts.set(plugin, id);
    this.panel.report(id, 'notice.pluginRestart', pluginLabel(plugin));
  }

  private settleClusterDone(taskId: string, pluginId: string, targetRev: number | undefined, sync?: PluginClusterSyncDto) {
    const existing = this.pendingConvergence.get(taskId);
    if (sync && (sync.status === 'degraded' || sync.degraded_replicas > 0)) {
      if (!existing?.degradedReported) {
        this.panel.report('cluster-degraded:' + taskId, 'notice.pluginClusterDegraded', pluginLabel(pluginId));
      }
      this.pendingConvergence.set(taskId, {
        plugin_id: pluginId,
        target_rev: targetRev,
        degradedReported: true,
      });
      return;
    }
    if (isClusterGloballySynced(sync, targetRev)) {
      this.pendingConvergence.delete(taskId);
      this.panel.resolve('cluster-degraded:' + taskId);
      this.panel.remember('notice.pluginDone', pluginLabel(pluginId));
      return;
    }
    this.pendingConvergence.set(taskId, {
      plugin_id: pluginId,
      target_rev: targetRev,
      degradedReported: existing?.degradedReported,
    });
  }

  private reconcileTaskStates(
    tasks: PluginTaskDto[],
    snapshot: boolean,
    effectiveSync?: PluginClusterSyncDto,
  ) {
    for (const task of tasks) {
      const initial = snapshot ? undefined : this.finished.get(task.id);
      if (this.finished.has(task.id) && !initial) continue;
      if (!initial && inProgress(task)) {
        this.active.add(task.id);
        this.clusterMisses.delete(task.id);
        continue;
      }
      const followed = this.active.delete(task.id);
      this.clusterMisses.delete(task.id);
      if (snapshot && !followed && this.first) {
        const { status, needs_restart } = task;
        this.finished.set(task.id, { status, needs_restart });
        continue;
      }
      this.finished.set(task.id, null);
      const outcome = initial ?? task;
      if (outcome.status === 'failed') {
        const { id, kind, plugin_id, created_at_ms } = task;
        this.failed.set(id, { id, kind, plugin_id, created_at_ms });
        this.panel.report('task:' + id, 'notice.pluginFailure', pluginLabel(plugin_id));
      } else if (outcome.status === 'cancelled') {
        this.panel.remember('notice.pluginCancelled', pluginLabel(task.plugin_id));
      } else if (outcome.status === 'done' && !outcome.needs_restart) {
        const taskSync = task.cluster_sync ?? effectiveSync;
        if (this.clusterMode || taskSync != null) {
          this.settleClusterDone(task.id, task.plugin_id, task.target_desired_revision, taskSync);
        } else {
          this.panel.remember('notice.pluginDone', pluginLabel(task.plugin_id));
        }
      }
    }
    if (effectiveSync != null && this.pendingConvergence.size > 0) {
      for (const [id, entry] of [...this.pendingConvergence.entries()]) {
        this.settleClusterDone(id, entry.plugin_id, entry.target_rev, effectiveSync);
      }
    }
    for (const [id, old] of this.failed) {
      if (!this.panel.read().has('task:' + id)) {
        this.failed.delete(id);
        continue;
      }
      if (
        tasks.some(
          (t) =>
            t.status === 'done' &&
            t.kind === old.kind &&
            t.plugin_id === old.plugin_id &&
            t.created_at_ms > old.created_at_ms,
        )
      ) {
        this.panel.resolve('task:' + id);
        this.failed.delete(id);
      }
    }
  }

  observe = (
    tasks: PluginTaskDto[],
    snapshot = true,
    pending?: PendingRestartItemDto[],
    clusterSync?: PluginClusterSyncDto,
  ) => {
    this.revision++;
    const effectiveSync = clusterSync ?? tasks.find((t) => t.cluster_sync != null)?.cluster_sync;
    if (effectiveSync != null) {
      this.clusterMode = true;
    }
    if (snapshot) this.panel.resolve('task-read');
    // The queue keeps its newest terminal task until the host is replaced.
    if (snapshot && !pending && !this.clusterMode && this.finished.size && !tasks.length) {
      for (const id of this.restarts.values()) this.panel.resolve(id, 'removed');
      this.restarts.clear();
    }
    this.progress.accept(tasks, snapshot);
    this.syncRestarts(tasks, pending);
    this.reconcileTaskStates(tasks, snapshot, effectiveSync);
    if (snapshot) {
      this.first = false;
      const ids = new Set(tasks.map((t) => t.id));
      // The in-memory task list can disappear on a host restart. Never turn
      // a missing receipt into success, or leave an unreachable task action.
      // In cluster mode PG plugin_tasks is durable across replicas, so transient
      // cross-Pod misses or bounded history eviction must not raise lost-task.
      for (const id of [...this.active]) {
        if (ids.has(id)) {
          this.clusterMisses.delete(id);
          continue;
        }
        if (this.clusterMode) {
          const misses = (this.clusterMisses.get(id) ?? 0) + 1;
          if (misses >= MAX_CLUSTER_MISSING_SNAPSHOTS) {
            this.active.delete(id);
            this.clusterMisses.delete(id);
          } else {
            this.clusterMisses.set(id, misses);
          }
          continue;
        }
        this.active.delete(id);
        this.panel.report('lost-task', 'notice.checkTask');
      }
      for (const id of this.finished.keys()) {
        if (ids.has(id)) continue;
        this.finished.delete(id);
        if (this.failed.delete(id)) this.panel.resolve('task:' + id, 'removed');
      }
    }
    if (this.pendingConvergence.size) {
      this.schedule?.(1500);
    } else if (this.active.size && !this.sseLive) {
      this.schedule?.(this.sseEnabled ? 5000 : 1500);
    }
  };

  start = (canInspectHostEvents = false) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let alive = true;
    let busy = false;
    this.sseEnabled = canInspectHostEvents;
    this.sseLive = canInspectHostEvents && hostEventStream.getConnectionState() === 'live';
    const schedule = (delay: number) => {
      clearTimeout(timer);
      if (alive) timer = setTimeout(() => void read(), delay);
    };
    this.schedule = schedule;
    const read = async () => {
      if (busy || !alive || document.visibilityState === 'hidden') return;
      const revision = this.revision;
      busy = true;
      try {
        const tasks = await hostApiClient.listPluginTasks();
        if (alive && revision === this.revision && Array.isArray(tasks)) this.observe(tasks);
      } catch {
        if (alive && (this.active.size || this.pendingConvergence.size) && revision === this.revision) {
          this.readFailed();
          schedule(8000);
        }
      } finally {
        busy = false;
        if (alive && revision !== this.revision) {
          if (this.pendingConvergence.size) {
            schedule(1500);
          } else if (this.active.size && !this.sseLive) {
            schedule(this.sseEnabled ? 5000 : 1500);
          }
        }
      }
    };
    const unsubEvents = canInspectHostEvents
      ? hostEventStream.subscribe(['host.plugin.task'], (frame) => {
          if (!alive || frame.topic !== 'host.plugin.task') return;
          const task = parseTaskEvent(frame.payload);
          if (task) this.applyEvent(task);
        })
      : undefined;
    const unsubStatus = canInspectHostEvents
      ? hostEventStream.onStatus((connected) => {
          if (!alive) return;
          const wasLive = this.sseLive;
          this.sseLive = connected;
          if (connected) {
            clearTimeout(timer);
            if (!wasLive) void read();
          } else if (this.active.size) {
            schedule(5000);
          }
        })
      : undefined;
    const refresh = () => {
      if (!this.sseLive) schedule(150);
    };
    window.addEventListener('online', refresh);
    document.addEventListener('visibilitychange', refresh);
    void read();
    return () => {
      alive = false;
      this.sseLive = false;
      this.sseEnabled = false;
      this.schedule = undefined;
      clearTimeout(timer);
      unsubEvents?.();
      unsubStatus?.();
      window.removeEventListener('online', refresh);
      document.removeEventListener('visibilitychange', refresh);
    };
  };
}

export function PluginTaskProvider({
  panel,
  canInspectHostEvents = false,
  children,
}: {
  panel?: Panel;
  canInspectHostEvents?: boolean;
  children: ReactNode;
}) {
  const tasks = useMemo(() => panel && new PluginTaskWatch(panel), [panel]);
  useEffect(() => tasks?.start(canInspectHostEvents), [tasks, canInspectHostEvents]);
  return <Tasks.Provider value={tasks}>{children}</Tasks.Provider>;
}

/** Read the queue immediately on entry, refresh and cancellation. When live SSE
 * task push is active, subscribe to `tracking.progress` instead of running a
 * duplicate 600ms HTTP poll loop; keep HTTP polling only as a fallback. */
export function usePluginTaskPolling({
  running, request, setRequest, taskRevision, setTasks, loadAll, onAssemblyChanged, panel,
}: {
  running: boolean;
  request: number;
  setRequest: (request: number) => void;
  taskRevision: RefObject<number>;
  setTasks: (tasks: PluginTaskDto[]) => void;
  loadAll: () => Promise<void>;
  onAssemblyChanged?: () => Promise<void>;
  panel: Panel;
}) {
  const tracking = usePluginTasks();
  useEffect(() => {
    if (!running && !request) return;
    let stopped = false;
    let wasActive = (tracking?.progress.active().length ?? 0) > 0 || running;
    const unsubProgress =
      tracking && running
        ? tracking.progress.subscribe(() => {
            if (stopped) return;
            const all = tracking.progress.all();
            if (all.length > 0) {
              taskRevision.current++;
              setTasks(all);
            }
            const stillActive = all.some(inProgress);
            if (wasActive && !stillActive) {
              wasActive = false;
              if (panel.target !== 'plugins:tasks') void loadAll();
              void onAssemblyChanged?.();
            } else {
              wasActive = stillActive;
            }
          })
        : undefined;
    if (tracking?.isSseLive() && !request) {
      return () => {
        stopped = true;
        unsubProgress?.();
      };
    }
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      const revision = taskRevision.current;
      const applyTasks = tracking?.beginRead('queue');
      try {
        const next = await hostApiClient.listPluginTasks();
        if (stopped) return;
        if (revision === taskRevision.current) {
          taskRevision.current++;
          applyTasks?.(next);
          if (!tracking) panel.resolve('task-read');
          setTasks(next);
          if (!next.some(inProgress)) {
            if (running && wasActive) {
              wasActive = false;
              // The Tasks tab resumes its deferred overview on this transition.
              if (panel.target !== 'plugins:tasks') void loadAll();
              void onAssemblyChanged?.();
            }
            return;
          }
        }
      } catch {
        if (!stopped && revision === taskRevision.current) {
          if (tracking) tracking.readFailed();
          else if (panel.target === 'plugins:tasks') panel.report('task-read', 'notice.tasksRead');
        }
      } finally {
        if (!stopped && request) setRequest(0);
      }
      if (!stopped && !request && !tracking?.isSseLive()) timer = setTimeout(poll, 600);
    };
    timer = setTimeout(poll, request ? 0 : 600);
    return () => {
      stopped = true;
      clearTimeout(timer);
      unsubProgress?.();
    };
  }, [running, request, setRequest, loadAll, onAssemblyChanged, panel, setTasks, taskRevision, tracking]);
}
