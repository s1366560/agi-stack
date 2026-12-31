import { afterEach, expect, it, vi } from 'vitest';
import { PanelIssues } from './panels';
import { NotificationStore } from './store';
import { PluginTaskWatch } from './pluginTasks';
import { hostApiClient } from '@/services/hostApiClient';
import { hostEventStream } from '@/services/hostEventStream';

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

const sample = {
  id: 'one',
  plugin_id: 'demo',
  kind: 'install',
  status: 'running',
  created_at_ms: 1,
  spec: '/private/source',
  progress: 0,
  stage: 'checking',
  needs_reload: false,
  needs_restart: false,
  started_at_ms: null,
  finished_at_ms: null,
  lines: ['secret logs'],
  error: 'raw diagnostics',
};
it('tracks new failures across navigation without resurfacing old tasks or submitting requests', async () => {
  const store = new NotificationStore();
  const open = vi.fn();
  const panel = new PanelIssues(store, open).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([{ ...sample, status: 'failed', id: 'historic' }]);
  expect(store.read().current).toHaveLength(0);
  run.observe([sample, { ...sample, id: 'two' }]);
  run.observe([
    { ...sample, status: 'failed' },
    { ...sample, id: 'two', status: 'failed' },
  ]);
  expect(store.read().current).toHaveLength(2);
  expect(JSON.stringify(store.read())).not.toMatch(/private|diagnostics|secret logs/);
  store.read().current[0].action!.run();
  expect(open).toHaveBeenCalledWith('plugins:tasks');
  panel.resolve('task:one');
  run.observe([
    { ...sample, status: 'failed' },
    { ...sample, id: 'two', status: 'failed' },
  ]);
  expect(store.read().current).toHaveLength(1);
  run.observe([{ ...sample, id: 'three', created_at_ms: 2, status: 'done' }]);
  expect(store.read().current).toHaveLength(0);
  expect(store.read().recent.filter(({ title }) => title.includes('failed'))).toHaveLength(2);
  expect(store.read().recent.filter(({ title }) => title.includes('completed'))).toHaveLength(1);
});

it('does not leak a local installation spec, or poll indefinitely after the task list resets', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([]);
  run.submitted([{ ...sample, plugin_id: '/home/local/package.agipkg' }]);
  run.observe([{ ...sample, plugin_id: '/home/local/package.agipkg', status: 'failed' }]);
  expect(store.read().current[0].detail).toBeFalsy();
  run.submitted([{ ...sample, id: 'two' }]);
  run.observe([]);
  expect(store.read().current.every((item) => item.id !== 'task:one')).toBe(true);
  expect(store.read().current.some((item) => item.title.includes('Request unconfirmed'))).toBe(true);
  expect(store.read().recent).toHaveLength(0);
});

it('follows the live queue when an overview misses a newly submitted batch', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([]);
  run.submitted([sample]);
  const lateOverview = run.beginRead();
  const update = run.beginRead('queue');
  run.beginRead()([]);
  expect(store.read().current).toHaveLength(0);
  update([{ ...sample, status: 'failed' }]);
  lateOverview([]);
  expect([...panel.read().keys()]).toEqual(['task:one']);
});

it.each(['done', 'failed'])('keeps a fast %s result when the enqueue reply arrives late', (status) => {
  const panel = new PanelIssues(new NotificationStore(), vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([]);
  const terminal = { ...sample, status };
  run.observe([terminal]);
  run.submitted([{ ...sample, status: 'pending' }]);
  run.observe([terminal]);
  run.readFailed();
  expect(panel.read().has('task-read')).toBe(false);
  expect(panel.read().has('task:one')).toBe(status === 'failed');
  run.beginRead()([terminal, { ...sample, id: 'two', status: 'failed' }]);
  expect(panel.read().has('task:two')).toBe(true);
});

it('tracks an immediately failed submission even before the first background read', () => {
  const panel = new PanelIssues(new NotificationStore(), vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.submitted([{ ...sample, status: 'failed' }]);
  run.readFailed();
  expect([...panel.read().keys()]).toEqual(['task:one']);
});

it.each(['done', 'failed'])('identifies our fast %s result in the initial history when the receipt arrives', (status) => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([{ ...sample, status }]);
  expect(store.read()).toMatchObject({ current: [], recent: [] });
  run.submitted([sample]);
  run.submitted([sample]);
  run.readFailed();
  expect([...panel.read().keys()]).toEqual(status === 'failed' ? ['task:one'] : []);
  expect(store.read().recent).toHaveLength(status === 'done' ? 1 : 0);
});

it('retires the submission alert, actions and late receipts when access is revoked', () => {
  const store = new NotificationStore();
  const open = vi.fn();
  const panels = new PanelIssues(store, open);
  const run = new PluginTaskWatch(panels.for('plugins:tasks'));
  run.reportSubmissionFailure();
  run.reportSubmissionFailure();
  expect(store.read().current).toHaveLength(1);
  const action = store.read().current[0].action!;
  panels.restrict(() => false);
  action.run();
  run.reportSubmissionFailure();
  run.submitted([{ ...sample, status: 'done' }]);
  expect(open).not.toHaveBeenCalled();
  expect(store.read()).toMatchObject({ current: [], recent: [] });
});

it('records success and cancellation once without turning them into unread errors or resurfacing history', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([{ ...sample, id: 'history', status: 'done' }]);
  expect(store.read().recent).toHaveLength(0);
  const pending = { ...sample, plugin_id: '/private/build.agipkg' };
  const second = { ...sample, id: 'two' };
  run.submitted([pending, second]);
  const results = [
    { ...pending, status: 'done', needs_reload: true },
    { ...second, status: 'cancelled' },
  ];
  run.observe(results);
  run.observe(results);
  run.submitted([pending, second]);
  expect(store.read().current).toHaveLength(0);
  expect(store.read().recent).toHaveLength(2);
  expect(store.read().recent.map(row => row.title).join(' ')).toMatch(/completed/i);
  expect(store.read().recent.map(row => row.title).join(' ')).toMatch(/cancelled/i);
  expect(JSON.stringify(store.read())).not.toMatch(/private|agipkg|secret logs|raw diagnostics/);
});

const restart = {
  plugin_id: 'demo',
  needs_restart: true,
  needs_reload: true,
  recorded_at_ms: 4,
  reason: '/private/startup-settings',
};

it('keeps one current restart across queue, overview and tab changes until confirmed cleared', () => {
  const store = new NotificationStore();
  const open = vi.fn();
  const panel = new PanelIssues(store, open).for('plugins:tasks');
  const leave = panel.enter();
  const run = new PluginTaskWatch(panel);
  run.submitted([sample]);
  const stale = run.beginRead();
  const done = { ...sample, status: 'done', needs_restart: true };
  run.beginRead('queue')([done]);
  stale([], []);
  expect(store.read().current).toMatchObject([{ viewId: 'host:plugins', inline: true, detail: 'demo' }]);
  leave();
  run.beginRead()([done], [restart]);
  run.beginRead('queue')([done]);
  expect(store.read().current).toMatchObject([{ inline: false, detail: 'demo' }]);
  store.read().current[0].action!.run();
  expect(open).toHaveBeenCalledExactlyOnceWith('plugins:tasks');
  run.beginRead()([done], []);
  run.beginRead('queue')([done]);
  expect(store.read().current).toHaveLength(0);
  expect(JSON.stringify(store.read())).not.toContain('private');
});

it('honors pending restarts beyond the queue history and clears only the uninstalled plugin', () => {
  const store = new NotificationStore();
  const run = new PluginTaskWatch(new PanelIssues(store, vi.fn()).for('plugins:tasks'));
  run.beginRead()([], [
    restart,
    { ...restart, plugin_id: '/private/package.agipkg' },
    { ...restart, plugin_id: 'reload', needs_restart: false },
  ]);
  expect(store.read().current).toHaveLength(2);
  expect(JSON.stringify(store.read())).not.toContain('private');
  run.submitted([{ ...sample, kind: 'uninstall', status: 'done' }]);
  expect(store.read().current).toHaveLength(1);
  expect(store.read().current[0].detail).toBeFalsy();
});

it('does not resurrect a restart for an installation already removed before the first read', () => {
  const store = new NotificationStore();
  const run = new PluginTaskWatch(new PanelIssues(store, vi.fn()).for('plugins:tasks'));
  run.observe([
    { ...sample, id: 'uninstall', status: 'done', kind: 'uninstall', created_at_ms: 3 },
    { ...sample, id: 'install', status: 'done', needs_restart: true },
  ]);
  expect(store.read()).toMatchObject({ current: [], recent: [] });
});

it('drops a restart from a previous host when its entire task queue resets', () => {
  const store = new NotificationStore();
  const run = new PluginTaskWatch(new PanelIssues(store, vi.fn()).for('plugins:tasks'));
  run.submitted([{ ...sample, status: 'done', needs_restart: true }]);
  run.submitted([]);
  expect(store.read().current).toHaveLength(1);
  run.beginRead('queue')([]);
  expect(store.read()).toMatchObject({ current: [], recent: [] });
});

it('suppresses false lost-task in cluster mode and defers pluginDone until globally synced', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  const syncing = {
    desired_revision: 4,
    active_replicas: 2,
    synced_replicas: 1,
    syncing_replicas: 1,
    degraded_replicas: 0,
    status: 'syncing',
    management_mode: 'dynamic',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 4, sync_phase: 'synced', last_sync_ms: 10 },
      { replica_id: 'pod-b', applied_revision: 3, sync_phase: 'syncing', last_sync_ms: 10 },
    ],
  };
  const synced = {
    ...syncing,
    synced_replicas: 2,
    syncing_replicas: 0,
    status: 'synced',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 4, sync_phase: 'synced', last_sync_ms: 20 },
      { replica_id: 'pod-b', applied_revision: 4, sync_phase: 'synced', last_sync_ms: 20 },
    ],
  };

  // Establish cluster mode via initial snapshot.
  run.observe([], true, undefined, syncing);
  run.submitted([{ ...sample, id: 'ctask-1', status: 'running', cluster_sync: syncing }]);

  // Cross-Pod snapshot momentarily misses task -> MUST NOT emit lost-task in cluster mode!
  run.observe([], true, undefined, syncing);
  expect(panel.read().has('lost-task')).toBe(false);
  expect(store.read().current).toHaveLength(0);

  // Task commits to PG (done, target_desired_revision=4) while cluster is still 1/2 syncing.
  run.observe(
    [{ ...sample, id: 'ctask-1', status: 'done', target_desired_revision: 4, cluster_sync: syncing }],
    true,
    undefined,
    syncing,
  );
  expect(store.read().recent).toHaveLength(0);

  // Subsequent poll observes 2/2 synced -> emits notice.pluginDone exactly once.
  run.observe(
    [{ ...sample, id: 'ctask-1', status: 'done', target_desired_revision: 4, cluster_sync: synced }],
    true,
    undefined,
    synced,
  );
  expect(store.read().recent).toHaveLength(1);
  expect(store.read().recent[0].title).toMatch(/completed/i);
  expect(panel.read().has('lost-task')).toBe(false);
});

it('reports cluster degraded warning instead of pluginDone when a replica degrades during convergence', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  const syncing = {
    desired_revision: 7,
    active_replicas: 2,
    synced_replicas: 1,
    syncing_replicas: 1,
    degraded_replicas: 0,
    status: 'syncing',
    management_mode: 'dynamic',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 7, sync_phase: 'synced', last_sync_ms: 10 },
      { replica_id: 'pod-b', applied_revision: 6, sync_phase: 'syncing', last_sync_ms: 10 },
    ],
  };
  const degraded = {
    ...syncing,
    syncing_replicas: 0,
    degraded_replicas: 1,
    status: 'degraded',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 7, sync_phase: 'synced', last_sync_ms: 10 },
      {
        replica_id: 'pod-b',
        applied_revision: 6,
        sync_phase: 'degraded',
        last_sync_ms: 20,
        last_error: 'tampered bytes',
      },
    ],
  };

  run.observe([], true, undefined, syncing);
  run.submitted([{ ...sample, id: 'ctask-deg', status: 'running', cluster_sync: syncing }]);
  run.observe(
    [{ ...sample, id: 'ctask-deg', status: 'done', target_desired_revision: 7, cluster_sync: degraded }],
    true,
    undefined,
    degraded,
  );

  expect(store.read().recent).toHaveLength(0);
  expect(panel.read().has('cluster-degraded:ctask-deg')).toBe(true);
});

it('reschedules polling on transient listPluginTasks failure while awaiting convergence and emits pluginDone once synced', async () => {
  vi.useFakeTimers();
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  const syncing = {
    desired_revision: 9,
    active_replicas: 2,
    synced_replicas: 1,
    syncing_replicas: 1,
    degraded_replicas: 0,
    status: 'syncing',
    management_mode: 'dynamic',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 9, sync_phase: 'synced', last_sync_ms: 10 },
      { replica_id: 'pod-b', applied_revision: 8, sync_phase: 'syncing', last_sync_ms: 10 },
    ],
  };
  const synced = {
    ...syncing,
    synced_replicas: 2,
    syncing_replicas: 0,
    status: 'synced',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 9, sync_phase: 'synced', last_sync_ms: 20 },
      { replica_id: 'pod-b', applied_revision: 9, sync_phase: 'synced', last_sync_ms: 20 },
    ],
  };

  const listSpy = vi
    .spyOn(hostApiClient, 'listPluginTasks')
    .mockResolvedValueOnce([])
    .mockRejectedValueOnce(new Error('transient 502'))
    .mockResolvedValueOnce([
      { ...sample, id: 'ctask-retry', status: 'done', target_desired_revision: 9, cluster_sync: synced },
    ]);

  const stop = run.start();
  await vi.advanceTimersByTimeAsync(0);

  // Task commits while cluster is still syncing -> enters pendingConvergence and schedules next poll (1500ms).
  run.submitted([{ ...sample, id: 'ctask-retry', status: 'running', cluster_sync: syncing }]);
  run.observe(
    [{ ...sample, id: 'ctask-retry', status: 'done', target_desired_revision: 9, cluster_sync: syncing }],
    true,
    undefined,
    syncing,
  );
  expect(store.read().recent).toHaveLength(0);

  // First scheduled poll throws transient error -> MUST reschedule (8000ms), not stall permanently!
  await vi.advanceTimersByTimeAsync(1_500);
  expect(listSpy).toHaveBeenCalledTimes(2);
  expect(store.read().recent).toHaveLength(0);

  // Retry poll observes global convergence -> emits notice.pluginDone!
  await vi.advanceTimersByTimeAsync(8_000);
  expect(listSpy).toHaveBeenCalledTimes(3);
  expect(store.read().current).toHaveLength(0);
  expect(store.read().recent.filter((row) => /completed/i.test(row.title))).toHaveLength(1);
  stop();
});

it('resolves cluster-degraded alert and emits pluginDone when a degraded replica later recovers and converges', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  const degraded = {
    desired_revision: 11,
    active_replicas: 2,
    synced_replicas: 1,
    syncing_replicas: 0,
    degraded_replicas: 1,
    status: 'degraded',
    management_mode: 'dynamic',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 11, sync_phase: 'synced', last_sync_ms: 10 },
      { replica_id: 'pod-b', applied_revision: 10, sync_phase: 'degraded', last_sync_ms: 10, last_error: 's3 timeout' },
    ],
  };
  const recovered = {
    ...degraded,
    synced_replicas: 2,
    degraded_replicas: 0,
    status: 'synced',
    replicas: [
      { replica_id: 'pod-a', applied_revision: 11, sync_phase: 'synced', last_sync_ms: 30 },
      { replica_id: 'pod-b', applied_revision: 11, sync_phase: 'synced', last_sync_ms: 30 },
    ],
  };

  run.observe([], true, undefined, degraded);
  run.submitted([{ ...sample, id: 'ctask-rec', status: 'running', cluster_sync: degraded }]);
  run.observe(
    [{ ...sample, id: 'ctask-rec', status: 'done', target_desired_revision: 11, cluster_sync: degraded }],
    true,
    undefined,
    degraded,
  );
  expect(panel.read().has('cluster-degraded:ctask-rec')).toBe(true);
  expect(store.read().recent).toHaveLength(0);

  // Subsequent poll shows degraded replica healed and converged -> clears degraded alert & emits pluginDone!
  run.observe(
    [{ ...sample, id: 'ctask-rec', status: 'done', target_desired_revision: 11, cluster_sync: recovered }],
    true,
    undefined,
    recovered,
  );
  expect(panel.read().has('cluster-degraded:ctask-rec')).toBe(false);
  expect(store.read().current).toHaveLength(0);
  expect(store.read().recent.filter((row) => /completed/i.test(row.title))).toHaveLength(1);
});

it.each([true, false])('follows an active cluster queue even with live local SSE (cluster=%s)', async cluster => {
  vi.useFakeTimers();
  vi.spyOn(hostEventStream, 'getConnectionState').mockReturnValue('live');
  vi.spyOn(hostEventStream, 'subscribe').mockReturnValue(() => {});
  const status = vi.spyOn(hostEventStream, 'onStatus').mockReturnValue(() => {});
  const store = new NotificationStore();
  const run = new PluginTaskWatch(new PanelIssues(store, vi.fn()).for('plugins:tasks'));
  const sync = {
    desired_revision: 1, active_replicas: 1, synced_replicas: 1, syncing_replicas: 0,
    degraded_replicas: 0, status: 'synced', replicas: [],
  };
  const queue = vi.spyOn(hostApiClient, 'listPluginTasks')
    .mockResolvedValueOnce([])
    .mockResolvedValueOnce([{ ...sample, cluster_sync: sync }])
    .mockResolvedValue([{ ...sample, status: 'done', progress: 100, cluster_sync: sync, target_desired_revision: 1 }]);
  const stop = run.start(true);
  try {
    await vi.advanceTimersByTimeAsync(0);
    run.beginRead()([], [], cluster ? sync : undefined);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(queue).toHaveBeenCalledTimes(1);
    // Only the overview carries cluster metadata when a new install is enqueued.
    run.submitted([{ ...sample, status: 'pending' }]);
    // A topic change can open a replacement stream without a disconnected event.
    status.mock.calls[0][0](true);
    await vi.advanceTimersByTimeAsync(3_000);
    expect(queue).toHaveBeenCalledTimes(cluster ? 3 : 1);
    expect(run.progress.receipt(sample.id)?.status).toBe(cluster ? 'done' : 'pending');
    expect(store.read().recent).toHaveLength(cluster ? 1 : 0);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(queue).toHaveBeenCalledTimes(cluster ? 3 : 1);
  } finally {
    stop();
  }
});

it('applies monotonic SSE task events without losing terminal notifications to stale frames', () => {
  const store = new NotificationStore();
  const panel = new PanelIssues(store, vi.fn()).for('plugins:tasks');
  const run = new PluginTaskWatch(panel);
  run.observe([]);
  run.applyEvent({ ...sample, id: 'sse-1', status: 'pending', progress: 0, stage: 'queued' });
  expect(run.progress.active()).toHaveLength(1);
  run.applyEvent({ ...sample, id: 'sse-1', status: 'running', progress: 50, stage: 'installing', lines: ['step 1'] });
  expect(run.progress.receipt('sse-1')?.progress).toBe(50);
  // Stale lower-progress SSE event is ignored
  run.applyEvent({ ...sample, id: 'sse-1', status: 'running', progress: 20, stage: 'checking', lines: [] });
  expect(run.progress.receipt('sse-1')?.progress).toBe(50);
  // Terminal completion triggers recent notice and cannot be overwritten by stale running frame
  run.applyEvent({ ...sample, id: 'sse-1', status: 'done', progress: 100, stage: 'done', lines: ['step 1', 'done'] });
  run.applyEvent({ ...sample, id: 'sse-1', status: 'running', progress: 90, stage: 'installing', lines: ['step 1'] });
  expect(run.progress.receipt('sse-1')?.status).toBe('done');
  expect(run.progress.active()).toHaveLength(0);
  expect(store.read().recent).toHaveLength(1);
  expect(store.read().recent[0].title).toMatch(/completed/i);
});

