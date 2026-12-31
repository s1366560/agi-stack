//! A private view of an in-flight set of runtime row changes. The snapshot
//! belongs only to this profile transaction and is never logged or serialized.
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;

use agistack_runtime::{
    host_api::{LifecycleBatch, LifecycleView},
    volatile::LiveSettings,
};

use crate::config::commit::RECOVERY_PENDING;
use crate::manager::PluginManager;

struct PreviousRow {
    grants: Vec<String>,
    live: Option<LiveSettings>,
}

pub(super) struct StagedLifecycle<'a> {
    manager: &'a PluginManager,
    notifications: LifecycleBatch,
    before: BTreeMap<String, PreviousRow>,
}

impl PluginManager {
    /// The caller holds the profile lock through commit or rollback.
    pub(super) fn stage_lifecycle<'a>(
        &self,
        rows: impl Iterator<Item = &'a str>,
    ) -> Result<StagedLifecycle<'_>, String> {
        // Freeze affected live cells before reading any snapshot. The
        // lifecycle guard releases them on success, rollback or cancellation.
        let rows: BTreeSet<_> = rows.collect();
        let notifications = self
            .kernel
            .defer_lifecycle(rows.iter().copied())
            .map_err(|e| e.to_string())?;
        let mut before = BTreeMap::new();
        for id in rows {
            let live = self
                .runtime()
                .settings()
                .snapshot_live(&format!("plugin:{id}"))?;
            let grants = self.kernel.permissions().plugin_grants(id);
            before.insert(id.to_owned(), PreviousRow { grants, live });
        }
        Ok(StagedLifecycle {
            manager: self,
            notifications,
            before,
        })
    }
}

impl StagedLifecycle<'_> {
    pub(super) fn preserve_executions(&self, row: &str) -> Result<(), String> {
        self.notifications
            .preserve_executions(row)
            .map_err(|e| e.to_string())
    }

    pub(super) fn retire_provider(
        &self,
        next: &agistack_runtime::PluginManifestV2,
        drains: &[agistack_runtime::upgrade::PluginDrain],
    ) -> Result<(), String> {
        self.notifications
            .retire_provider_with_drains(next, drains)
            .map_err(|e| e.to_string())
    }

    pub(super) fn view(&self) -> LifecycleView {
        self.notifications.view()
    }

    /// Apply only to unchanged implementations that were reactivated in the draft.
    pub(super) fn restore_live(&mut self, unloaded: &[String]) -> Result<(), String> {
        for id in unloaded.iter().rev() {
            let row = self.before.get_mut(id).ok_or(RECOVERY_PENDING)?;
            if let Some(snapshot) = &row.live {
                let settings = self.manager.runtime().settings();
                settings
                    .restore_live(snapshot)
                    .map_err(|_| RECOVERY_PENDING)?;
            }
        }
        Ok(())
    }

    pub(super) async fn remount(&mut self, unloaded: &[String]) -> Result<(), String> {
        for id in unloaded.iter().rev() {
            let grants = self.before.get(id).ok_or(RECOVERY_PENDING)?.grants.clone();
            self.manager.activate_with_grants(id, Some(grants)).await?;
            self.restore_live(std::slice::from_ref(id))?;
        }
        Ok(())
    }

    pub(super) async fn rollback(self) {
        self.notifications.rollback().await;
    }

    /// Detach under the lock. Deliver after unlocking in strict commit order so
    /// subscribers can safely read the committed profile or initiate another
    /// transaction without adjacent commits inverting notifications or cleanup.
    pub(super) fn commit(self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        let ticket = self.manager.post_commit.reserve();
        let notify = self.notifications.commit();
        Box::pin(async move {
            ticket.run(notify).await;
        })
    }
}

/// Strict FIFO ticket queue for post-commit notifications.
///
/// Tickets are reserved synchronously while holding `config_serial` (zero
/// blocking under the profile lock) and awaited after `config_serial` drops so
/// commit `N + 1` never overtakes commit `N` in `published` hooks, cleanup, or
/// lifecycle event delivery, even if an intermediate ticket is dropped early.
#[derive(Clone, Default)]
pub(crate) struct PostCommitQueue {
    inner: std::sync::Arc<std::sync::Mutex<PostCommitState>>,
}

#[derive(Default)]
struct PostCommitState {
    next_seq: u64,
    live: BTreeSet<u64>,
    waiters: BTreeMap<u64, tokio::sync::oneshot::Sender<()>>,
}

pub(crate) struct PostCommitTicket {
    inner: std::sync::Arc<std::sync::Mutex<PostCommitState>>,
    seq: u64,
    released: bool,
}

impl PostCommitQueue {
    pub(crate) fn reserve(&self) -> PostCommitTicket {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        state.live.insert(seq);
        PostCommitTicket {
            inner: std::sync::Arc::clone(&self.inner),
            seq,
            released: false,
        }
    }
}

impl PostCommitTicket {
    pub(crate) async fn run<F: Future<Output = ()>>(mut self, fut: F) {
        let wait = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if state.live.first().copied() == Some(self.seq) {
                None
            } else {
                let (tx, rx) = tokio::sync::oneshot::channel();
                state.waiters.insert(self.seq, tx);
                Some(rx)
            }
        };
        if let Some(rx) = wait {
            let _ = rx.await;
        }
        fut.await;
        self.release();
    }

    pub(crate) fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let wake = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.live.remove(&self.seq);
            state.waiters.remove(&self.seq);
            state
                .live
                .first()
                .copied()
                .and_then(|head| state.waiters.remove(&head))
        };
        if let Some(tx) = wake {
            let _ = tx.send(());
        }
    }
}

impl Drop for PostCommitTicket {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn post_commit_queue_preserves_commit_order_and_survives_dropped_ticket() {
        let queue = PostCommitQueue::default();
        let t1 = queue.reserve();
        let t2 = queue.reserve();
        let t3 = queue.reserve();

        let order = Arc::new(Mutex::new(Vec::<u32>::new()));
        let (release_t1_tx, release_t1_rx) = tokio::sync::oneshot::channel::<()>();

        let o1 = Arc::clone(&order);
        let h1 = tokio::spawn(t1.run(async move {
            let _ = release_t1_rx.await;
            o1.lock().unwrap().push(1);
        }));

        // Drop t2 without ever running it: must NOT wedge t3!
        drop(t2);

        let o3 = Arc::clone(&order);
        let h3 = tokio::spawn(t3.run(async move {
            o3.lock().unwrap().push(3);
        }));

        tokio::task::yield_now().await;
        assert!(order.lock().unwrap().is_empty(), "t3 must wait for t1");

        let _ = release_t1_tx.send(());
        h1.await.unwrap();
        h3.await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec![1, 3]);
    }
}
