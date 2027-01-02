use super::{now_ms, OpenskyLessonDto, OpenskyState, WorkflowLesson};
use std::sync::{Arc, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// Removed even if a replay future is dropped or an older run finishes after a stop.
pub(crate) struct WorkflowRun<'a> {
    state: &'a OpenskyState,
    tenant: &'a str,
    run: &'a str,
}

impl Drop for WorkflowRun<'_> {
    fn drop(&mut self) {
        let mut st = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(runs) = st.active_workflows.get_mut(self.tenant) {
            runs.retain(|(run, _)| run != self.run);
            if runs.is_empty() {
                st.active_workflows.remove(self.tenant);
            }
            st.updated_at_ms = now_ms();
        }
    }
}

impl OpenskyState {
    /// Serialize KV mutations and replay registration per tenant. Never held during
    /// playback, hotkey updates or emergency stop.
    pub(crate) async fn workflow_write(&self, tenant: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.workflow_locks.retain(|_, lock| lock.strong_count() > 0);
            let weak = st.workflow_locks.entry(tenant.to_string()).or_default();
            Weak::upgrade(weak).unwrap_or_else(|| {
                let lock = Arc::new(Mutex::new(()));
                *weak = Arc::downgrade(&lock);
                lock
            })
        };
        lock.lock_owned().await
    }

    pub(crate) fn workflow_running(&self, tenant: &str, id: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_workflows
            .get(tenant)
            .is_some_and(|runs| runs.iter().any(|(_, wf)| wf == id.trim()))
    }

    pub(crate) fn register_workflow<'a>(
        &'a self,
        tenant: &'a str,
        run: &'a str,
        id: &str,
        epoch: u64,
    ) -> Option<WorkflowRun<'a>> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancel_epoch != epoch {
            return None;
        }
        st.active_workflows
            .entry(tenant.to_string())
            .or_default()
            .push((run.to_string(), id.to_string()));
        st.updated_at_ms = now_ms();
        Some(WorkflowRun {
            state: self,
            tenant,
            run,
        })
    }

    pub fn start_lesson_inner(&self, tenant_id: &str, slug: String) -> Option<OpenskyLessonDto> {
        let dto = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.lessons.get(tenant_id).is_some_and(|l| !l.is_expired()) {
                return None;
            }
            let lesson = WorkflowLesson::new(slug);
            let dto = lesson.to_dto(Vec::new());
            st.lessons.insert(tenant_id.to_string(), lesson);
            st.updated_at_ms = now_ms();
            dto
        };
        self.spawn_sync_hotkeys();
        Some(dto)
    }

    pub fn active_lesson_snapshot(&self, tenant_id: &str) -> Option<WorkflowLesson> {
        let (snap, expired) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .lessons
                .get(tenant_id)
                .is_some_and(WorkflowLesson::is_expired)
            {
                st.lessons.remove(tenant_id);
                (None, true)
            } else {
                (st.lessons.get(tenant_id).cloned(), false)
            }
        };
        if expired {
            self.spawn_sync_hotkeys();
        }
        snap
    }

    pub fn record_lesson_step<F>(&self, tenant_id: &str, f: F)
    where
        F: FnOnce(&mut WorkflowLesson),
    {
        let expired = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st
                .lessons
                .get(tenant_id)
                .is_some_and(WorkflowLesson::is_expired)
            {
                st.lessons.remove(tenant_id);
                true
            } else {
                if let Some(lesson) = st.lessons.get_mut(tenant_id) {
                    let count = lesson.steps.len();
                    f(lesson);
                    if count != lesson.steps.len() {
                        lesson.revision = uuid::Uuid::new_v4().to_string();
                    }
                    st.updated_at_ms = now_ms();
                }
                false
            }
        };
        if expired {
            self.spawn_sync_hotkeys();
        }
    }

    pub fn clear_lesson_inner(&self, tenant_id: &str, expected_revision: Option<&str>) -> bool {
        let removed = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(expected) = expected_revision {
                if !st
                    .lessons
                    .get(tenant_id)
                    .is_some_and(|l| !l.is_expired() && l.revision == expected)
                {
                    return false;
                }
            }
            let removed = st.lessons.remove(tenant_id).is_some();
            st.updated_at_ms = now_ms();
            removed
        };
        if removed {
            self.spawn_sync_hotkeys();
        }
        true
    }
}
