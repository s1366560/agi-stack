//! Serialized FIFO plugin mutation task queue (inspired by `dsh-plugin-hub`).
//!
//! Guarantees that at most one install/update/uninstall mutation runs at a time,
//! preventing concurrent filesystem corruption, enforcing monotonic progress
//! (`0..=100`), exposing bounded log tails, and supporting cooperative cancellation.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_TASK_HISTORY: usize = 100;
const MAX_TASK_LINES: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTaskKind {
    Install,
    Update,
    Uninstall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginTaskStatus {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginTaskSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub kind: PluginTaskKind,
    pub plugin_id: String,
    pub spec: String,
    pub status: PluginTaskStatus,
    pub progress: u8,
    pub stage: String,
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub needs_restart: bool,
    pub needs_reload: bool,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_desired_revision: Option<u64>,
}

/// Outcome returned by a task runner upon successful completion.
#[derive(Debug, Clone, Default)]
pub struct TaskCompletion {
    pub needs_restart: bool,
    pub needs_reload: bool,
    pub summary_line: Option<String>,
}

/// Live progress and cancellation handle passed into each queued task closure.
#[derive(Clone)]
pub struct TaskContext {
    task_id: String,
    member_ids: Vec<String>,
    cancelled: Arc<AtomicBool>,
    queue: Arc<PluginTaskQueueInner>,
}

impl TaskContext {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn check_cancelled(&self) -> Result<(), String> {
        if self.is_cancelled() {
            Err("task cancelled by user".to_string())
        } else {
            Ok(())
        }
    }

    /// Serialize the last cancellation check with cancel(). The publication
    /// itself can fail, but its result can no longer be hidden by a late cancel.
    pub(crate) fn begin_commit(&self) -> Result<(), String> {
        let mut state = self
            .queue
            .state
            .lock()
            .map_err(|_| "task queue lock poisoned")?;
        self.check_cancelled()?;
        for id in &self.member_ids {
            let entry = state
                .active_tasks
                .get_mut(id)
                .ok_or("task no longer active")?;
            entry.committing = true;
        }
        Ok(())
    }

    /// Serialize the last cancellation checkpoint with cancel(). Once the
    /// publisher wins, only the actual commit result can finish the task.
    pub(crate) fn begin_publication(&self) -> Result<(), String> {
        let mut guard = self.queue.state.lock().map_err(|_| "queue unavailable")?;
        self.check_cancelled()?;
        for id in &self.member_ids {
            let entry = guard.active_tasks.get_mut(id).ok_or("inactive task")?;
            entry.publishing = true;
            entry.snapshot.progress = entry.snapshot.progress.max(95);
            entry.snapshot.stage = "publishing".into();
        }
        Ok(())
    }

    /// Advance monotonic progress (`0..=100`), stage label, and append an optional log line.
    pub fn report(&self, progress: u8, stage: impl Into<String>, line: Option<String>) {
        let stage = stage.into();
        let emitted = if let Ok(mut guard) = self.queue.state.lock() {
            let capped = progress.min(100);
            let mut snaps = Vec::with_capacity(self.member_ids.len());
            for id in &self.member_ids {
                if let Some(entry) = guard.active_tasks.get_mut(id) {
                    if capped > entry.snapshot.progress {
                        entry.snapshot.progress = capped;
                    }
                    entry.snapshot.stage = stage.clone();
                    if let Some(msg) = &line {
                        entry.snapshot.lines.push(msg.clone());
                        if entry.snapshot.lines.len() > MAX_TASK_LINES {
                            let drop_n = entry.snapshot.lines.len() - MAX_TASK_LINES;
                            entry.snapshot.lines.drain(..drop_n);
                        }
                    }
                    snaps.push(entry.snapshot.clone());
                }
            }
            snaps
        } else {
            Vec::new()
        };
        self.queue.emit(emitted);
    }
}

type TaskRunner =
    Box<dyn FnOnce(TaskContext) -> BoxFuture<'static, Result<TaskCompletion, String>> + Send>;

pub(crate) struct PreparedTask {
    snapshots: Vec<PluginTaskSnapshot>,
    runner: TaskRunner,
}

impl PreparedTask {
    pub(crate) fn new<F, Fut>(
        kind: PluginTaskKind,
        plugin_id: impl Into<String>,
        spec: impl Into<String>,
        runner: F,
    ) -> Self
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TaskCompletion, String>> + Send + 'static,
    {
        let plugin_id = plugin_id.into();
        let spec = spec.into();
        let snapshot = Self::make_snapshot(kind, plugin_id, spec, None);
        Self {
            snapshots: vec![snapshot],
            runner: Box::new(move |ctx| Box::pin(runner(ctx))),
        }
    }

    pub(crate) fn new_group<F, Fut>(
        kind: PluginTaskKind,
        group_id: impl Into<String>,
        members: Vec<(String, String)>,
        runner: F,
    ) -> Self
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TaskCompletion, String>> + Send + 'static,
    {
        let group_id = group_id.into();
        let snapshots = members
            .into_iter()
            .map(|(plugin_id, spec)| {
                Self::make_snapshot(kind, plugin_id, spec, Some(group_id.clone()))
            })
            .collect();
        Self {
            snapshots,
            runner: Box::new(move |ctx| Box::pin(runner(ctx))),
        }
    }

    fn make_snapshot(
        kind: PluginTaskKind,
        plugin_id: String,
        spec: String,
        group_id: Option<String>,
    ) -> PluginTaskSnapshot {
        let id = format!("ptask-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let now_ms = Utc::now().timestamp_millis();
        PluginTaskSnapshot {
            id,
            group_id,
            kind,
            plugin_id: plugin_id.clone(),
            spec,
            status: PluginTaskStatus::Pending,
            progress: 0,
            stage: "queued".to_string(),
            lines: vec![format!("Queued {:?} task for '{}'", kind, plugin_id)],
            error: None,
            needs_restart: false,
            needs_reload: false,
            created_at_ms: now_ms,
            started_at_ms: None,
            finished_at_ms: None,
            target_desired_revision: None,
        }
    }
}

struct TaskEntry {
    committing: bool,
    seq: u64,
    snapshot: PluginTaskSnapshot,
    cancelled: Arc<AtomicBool>,
    publishing: bool,
}

struct QueuedJob {
    ids: Vec<String>,
    runner: TaskRunner,
}

#[derive(Default)]
struct QueueState {
    /// Active tasks (`Pending` or `Running`). Never truncated.
    active_tasks: HashMap<String, TaskEntry>,
    /// Monotonic sequence number for deterministic newest-first ordering in `list()`.
    next_seq: u64,
    /// Completed/failed/cancelled history, newest at front, capped at `MAX_TASK_HISTORY`.
    completed_history: VecDeque<PluginTaskSnapshot>,
    /// FIFO execution queue of pending job runners.
    pending_jobs: VecDeque<QueuedJob>,
    /// True while a worker task owns draining `pending_jobs`.
    worker_running: bool,
}

impl QueueState {
    fn record_completed(&mut self, snapshot: PluginTaskSnapshot) {
        self.completed_history.push_front(snapshot);
        while self.completed_history.len() > MAX_TASK_HISTORY {
            self.completed_history.pop_back();
        }
    }
}

pub type TaskObserver = Arc<dyn Fn(PluginTaskSnapshot) + Send + Sync>;

struct PluginTaskQueueInner {
    state: Mutex<QueueState>,
    observer: Option<TaskObserver>,
}

impl PluginTaskQueueInner {
    fn emit(&self, snapshots: impl IntoIterator<Item = PluginTaskSnapshot>) {
        if let Some(observer) = &self.observer {
            for snap in snapshots {
                observer(snap);
            }
        }
    }
}

/// Serialized FIFO background task queue for plugin install/update/uninstall operations.
#[derive(Clone)]
pub struct PluginTaskQueue {
    inner: Arc<PluginTaskQueueInner>,
}

impl Default for PluginTaskQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginTaskQueue {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(PluginTaskQueueInner {
                state: Mutex::new(QueueState::default()),
                observer: None,
            }),
        }
    }

    pub fn with_observer(observer: TaskObserver) -> Self {
        Self {
            inner: Arc::new(PluginTaskQueueInner {
                state: Mutex::new(QueueState::default()),
                observer: Some(observer),
            }),
        }
    }

    /// Enqueue a serialized mutation task. Rejects duplicate active tasks for the same `plugin_id`.
    pub fn enqueue<F, Fut>(
        &self,
        kind: PluginTaskKind,
        plugin_id: impl Into<String>,
        spec: impl Into<String>,
        runner: F,
    ) -> Result<PluginTaskSnapshot, String>
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TaskCompletion, String>> + Send + 'static,
    {
        self.enqueue_prepared(PreparedTask::new(kind, plugin_id, spec, runner))
    }

    pub(crate) fn enqueue_prepared(
        &self,
        task: PreparedTask,
    ) -> Result<PluginTaskSnapshot, String> {
        self.enqueue_batch(vec![task])?
            .pop()
            .ok_or_else(|| "missing queued task".into())
    }

    /// Check every target and insert the entire selection under the same lock, so
    /// a concurrent operation cannot leave a rejected batch partially queued.
    pub(crate) fn enqueue_batch(
        &self,
        batch: Vec<PreparedTask>,
    ) -> Result<Vec<PluginTaskSnapshot>, String> {
        let mut snapshots = Vec::new();
        if batch.is_empty() {
            return Ok(snapshots);
        }
        let should_spawn = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| "task queue lock poisoned".to_string())?;
            {
                let mut active: BTreeSet<&str> = guard
                    .active_tasks
                    .values()
                    .map(|t| t.snapshot.plugin_id.as_str())
                    .collect();
                for task in &batch {
                    for snap in &task.snapshots {
                        let plugin_id = &snap.plugin_id;
                        if !active.insert(plugin_id.as_str()) {
                            return Err(format!(
                                "a plugin operation is already in progress for '{plugin_id}'"
                            ));
                        }
                    }
                }
            }
            for PreparedTask {
                snapshots: group_snaps,
                runner,
            } in batch
            {
                if group_snaps.is_empty() {
                    continue;
                }
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut ids = Vec::with_capacity(group_snaps.len());
                for snapshot in group_snaps {
                    guard.next_seq = guard.next_seq.saturating_add(1);
                    let seq = guard.next_seq;
                    ids.push(snapshot.id.clone());
                    guard.active_tasks.insert(
                        snapshot.id.clone(),
                        TaskEntry {
                            committing: false,
                            seq,
                            snapshot: snapshot.clone(),
                            cancelled: Arc::clone(&cancelled),
                            publishing: false,
                        },
                    );
                    snapshots.push(snapshot);
                }
                guard.pending_jobs.push_back(QueuedJob { ids, runner });
            }
            if !guard.worker_running && !guard.pending_jobs.is_empty() {
                guard.worker_running = true;
                true
            } else {
                false
            }
        };

        self.inner.emit(snapshots.iter().cloned());

        if should_spawn {
            let worker_guard = WorkerRunningGuard {
                inner: Arc::clone(&self.inner),
                in_flight_task_ids: Vec::new(),
                polled: false,
                exited_cleanly: false,
            };
            tokio::spawn(async move {
                run_worker_loop(worker_guard).await;
            });
        }

        Ok(snapshots)
    }

    pub fn list(&self) -> Vec<PluginTaskSnapshot> {
        self.inner
            .state
            .lock()
            .map(|g| {
                let mut active: Vec<&TaskEntry> = g.active_tasks.values().collect();
                active.sort_by_key(|a| std::cmp::Reverse(a.seq));
                let mut out = Vec::with_capacity(active.len() + g.completed_history.len());
                out.extend(active.into_iter().map(|t| t.snapshot.clone()));
                out.extend(g.completed_history.iter().cloned());
                out
            })
            .unwrap_or_default()
    }

    pub fn get(&self, task_id: &str) -> Option<PluginTaskSnapshot> {
        self.inner.state.lock().ok().and_then(|g| {
            g.active_tasks
                .get(task_id)
                .map(|t| t.snapshot.clone())
                .or_else(|| {
                    g.completed_history
                        .iter()
                        .find(|t| t.id == task_id)
                        .cloned()
                })
        })
    }

    /// Cancel a pending or running task cooperatively (cancels all linked group siblings).
    pub fn cancel(&self, task_id: &str) -> Result<PluginTaskSnapshot, String> {
        let (result, emitted) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .map_err(|_| "task queue lock poisoned".to_string())?;
            if let Some((status, group_id)) = guard
                .active_tasks
                .get(task_id)
                .map(|e| (e.snapshot.status, e.snapshot.group_id.clone()))
            {
                match status {
                    PluginTaskStatus::Pending => {
                        let target_ids: Vec<String> = if let Some(pos) = guard
                            .pending_jobs
                            .iter()
                            .position(|job| job.ids.iter().any(|id| id == task_id))
                        {
                            guard
                                .pending_jobs
                                .remove(pos)
                                .map_or_else(|| vec![task_id.to_owned()], |job| job.ids)
                        } else {
                            vec![task_id.to_owned()]
                        };
                        let now_ms = Utc::now().timestamp_millis();
                        let mut requested_snap = None;
                        let mut cancelled_snaps = Vec::with_capacity(target_ids.len());
                        for id in target_ids {
                            if let Some(mut entry) = guard.active_tasks.remove(&id) {
                                entry.cancelled.store(true, Ordering::Release);
                                entry.snapshot.status = PluginTaskStatus::Cancelled;
                                entry.snapshot.stage = "cancelled".to_string();
                                entry.snapshot.finished_at_ms = Some(now_ms);
                                entry
                                    .snapshot
                                    .lines
                                    .push("Cancelled before execution".to_string());
                                if id == task_id {
                                    requested_snap = Some(entry.snapshot.clone());
                                }
                                cancelled_snaps.push(entry.snapshot.clone());
                                guard.record_completed(entry.snapshot);
                            }
                        }
                        (
                            requested_snap
                                .ok_or_else(|| format!("unknown plugin task '{task_id}'")),
                            cancelled_snaps,
                        )
                    }
                    PluginTaskStatus::Running => {
                        if guard.active_tasks[task_id].committing {
                            return Err("plugin_manager/commit_in_progress".into());
                        }
                        if guard.active_tasks[task_id].publishing {
                            return Ok(guard.active_tasks[task_id].snapshot.clone());
                        }
                        let sibling_ids: Vec<String> = match group_id.as_deref() {
                            Some(gid) => guard
                                .active_tasks
                                .values()
                                .filter(|e| e.snapshot.group_id.as_deref() == Some(gid))
                                .map(|e| e.snapshot.id.clone())
                                .collect(),
                            None => vec![task_id.to_owned()],
                        };
                        let mut updated_snaps = Vec::with_capacity(sibling_ids.len());
                        for id in sibling_ids {
                            if let Some(entry) = guard.active_tasks.get_mut(&id) {
                                entry.cancelled.store(true, Ordering::Release);
                                entry.snapshot.lines.push(
                                    "Cancellation requested; rolling back at next checkpoint"
                                        .to_string(),
                                );
                                updated_snaps.push(entry.snapshot.clone());
                            }
                        }
                        (
                            Ok(guard.active_tasks[task_id].snapshot.clone()),
                            updated_snaps,
                        )
                    }
                    _ => (Ok(guard.active_tasks[task_id].snapshot.clone()), Vec::new()),
                }
            } else if let Some(snap) = guard
                .completed_history
                .iter()
                .find(|t| t.id == task_id)
                .cloned()
            {
                (Ok(snap), Vec::new())
            } else {
                (Err(format!("unknown plugin task '{task_id}'")), Vec::new())
            }
        };
        self.inner.emit(emitted);
        result
    }

    /// Await completion of a specific task (convenience helper for tests & synchronous agent tools).
    pub async fn wait_for(&self, task_id: &str, timeout_ms: u64) -> Option<PluginTaskSnapshot> {
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(50));
        loop {
            let snap = self.get(task_id)?;
            if matches!(
                snap.status,
                PluginTaskStatus::Done | PluginTaskStatus::Failed | PluginTaskStatus::Cancelled
            ) {
                return Some(snap);
            }
            if tokio::time::Instant::now() >= deadline {
                return self.get(task_id);
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }
}

/// Hand off the HTTP worker while synchronously verifying a package. Keep
/// borrowed guards in this task and never park a blocking thread across an
/// async wait (including nested I/O or a guest compiler job).
pub(crate) fn package_step<T>(step: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(step)
    } else {
        step()
    }
}

/// RAII guard guaranteeing `worker_running` is never wedged if a task runner
/// panics or the worker future is cancelled/dropped mid-execution or before
/// its first poll (e.g. during Tokio runtime shutdown).
struct WorkerRunningGuard {
    inner: Arc<PluginTaskQueueInner>,
    in_flight_task_ids: Vec<String>,
    polled: bool,
    exited_cleanly: bool,
}

impl Drop for WorkerRunningGuard {
    fn drop(&mut self) {
        if self.exited_cleanly {
            return;
        }
        let (respawn_handle, failed_snaps) = {
            let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !self.polled {
                // Dropped before first poll (e.g., runtime shutting down): do NOT respawn
                // to avoid recursive drop->spawn->drop cycles, and release `worker_running`.
                guard.worker_running = false;
                (None, Vec::new())
            } else {
                let now_ms = Utc::now().timestamp_millis();
                let mut failed = Vec::new();
                for task_id in std::mem::take(&mut self.in_flight_task_ids) {
                    if let Some(mut entry) = guard.active_tasks.remove(&task_id) {
                        entry.snapshot.finished_at_ms = Some(now_ms);
                        entry.snapshot.status = PluginTaskStatus::Failed;
                        entry.snapshot.stage = "failed".to_string();
                        entry.snapshot.error = Some("task runner panicked or aborted".to_string());
                        entry
                            .snapshot
                            .lines
                            .push("Error: task runner panicked or aborted".to_string());
                        failed.push(entry.snapshot.clone());
                        guard.record_completed(entry.snapshot);
                    }
                }
                let handle = if !guard.pending_jobs.is_empty() {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        guard.worker_running = true;
                        Some(handle)
                    } else {
                        guard.worker_running = false;
                        None
                    }
                } else {
                    guard.worker_running = false;
                    None
                };
                (handle, failed)
            }
        };
        self.inner.emit(failed_snaps);
        if let Some(handle) = respawn_handle {
            let next_guard = WorkerRunningGuard {
                inner: Arc::clone(&self.inner),
                in_flight_task_ids: Vec::new(),
                polled: false,
                exited_cleanly: false,
            };
            handle.spawn(async move {
                run_worker_loop(next_guard).await;
            });
        }
    }
}

async fn run_worker_loop(mut worker_guard: WorkerRunningGuard) {
    worker_guard.polled = true;
    let inner = Arc::clone(&worker_guard.inner);

    loop {
        let (next_job, started_snaps) = {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut found = None;
            let mut started = Vec::new();
            while let Some(job) = guard.pending_jobs.pop_front() {
                let primary_id = match job.ids.first() {
                    Some(id) if guard.active_tasks.contains_key(id) => id.clone(),
                    _ => continue,
                };
                let now_ms = Utc::now().timestamp_millis();
                let mut cancelled = None;
                for id in &job.ids {
                    if let Some(entry) = guard.active_tasks.get_mut(id) {
                        entry.snapshot.status = PluginTaskStatus::Running;
                        entry.snapshot.started_at_ms = Some(now_ms);
                        entry.snapshot.stage = "running".to_string();
                        started.push(entry.snapshot.clone());
                        if cancelled.is_none() {
                            cancelled = Some(Arc::clone(&entry.cancelled));
                        }
                    }
                }
                if let Some(cancelled) = cancelled {
                    worker_guard.in_flight_task_ids = job.ids.clone();
                    found = Some((primary_id, job, cancelled));
                    break;
                }
            }
            if found.is_none() {
                guard.worker_running = false;
                worker_guard.exited_cleanly = true;
            }
            (found, started)
        };
        inner.emit(started_snaps);

        let Some((primary_id, job, cancelled)) = next_job else {
            return;
        };

        let ctx = TaskContext {
            task_id: primary_id,
            member_ids: job.ids.clone(),
            cancelled: Arc::clone(&cancelled),
            queue: Arc::clone(&inner),
        };
        let mut run = (job.runner)(ctx);
        let outcome = std::future::poll_fn(|cx| package_step(|| run.as_mut().poll(cx))).await;
        let finished_ms = Utc::now().timestamp_millis();

        let finished_snaps = {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            worker_guard.in_flight_task_ids.clear();
            let mut done_snaps = Vec::with_capacity(job.ids.len());
            for id in job.ids {
                if let Some(mut entry) = guard.active_tasks.remove(&id) {
                    entry.snapshot.finished_at_ms = Some(finished_ms);
                    match &outcome {
                        Ok(done) => {
                            if cancelled.load(Ordering::Acquire) {
                                entry.snapshot.status = PluginTaskStatus::Cancelled;
                                entry.snapshot.stage = "cancelled".to_string();
                            } else {
                                entry.snapshot.status = PluginTaskStatus::Done;
                                entry.snapshot.progress = 100;
                                entry.snapshot.stage = "done".to_string();
                                entry.snapshot.needs_restart = done.needs_restart;
                                entry.snapshot.needs_reload = done.needs_reload;
                                if let Some(line) = &done.summary_line {
                                    entry.snapshot.lines.push(line.clone());
                                }
                            }
                        }
                        Err(err) => {
                            if cancelled.load(Ordering::Acquire) {
                                entry.snapshot.status = PluginTaskStatus::Cancelled;
                                entry.snapshot.stage = "cancelled".to_string();
                                entry.snapshot.error = Some(err.clone());
                                entry.snapshot.lines.push(format!("Cancelled: {err}"));
                            } else {
                                entry.snapshot.status = PluginTaskStatus::Failed;
                                entry.snapshot.stage = "failed".to_string();
                                entry.snapshot.error = Some(err.clone());
                                entry.snapshot.lines.push(format!("Error: {err}"));
                            }
                        }
                    }
                    done_snaps.push(entry.snapshot.clone());
                    guard.record_completed(entry.snapshot);
                }
            }
            done_snaps
        };
        inner.emit(finished_snaps);
    }
}

#[cfg(test)]
#[path = "task_queue_tests.rs"]
mod tests;
