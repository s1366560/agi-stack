//! Registry changes and lifecycle announcements use the same publication boundary.
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::{atomic::Ordering, Arc};
use std::task::{Context, Poll};

use super::{EffectStack, EventEnvelope, HostKernel, RuntimeError, RuntimeResult};
use crate::registry::Branch;
use futures::future::BoxFuture;

pub(super) struct Pending {
    branch: Arc<Branch>,
    events: Vec<EventEnvelope>,
    published: Vec<BoxFuture<'static, ()>>,
    on_committed: Vec<Box<dyn FnOnce() + Send>>,
}

/// Owns one unpublished set of registrations. Dropping it cancels the change.
#[must_use]
pub struct LifecycleBatch {
    preserve: Mutex<BTreeSet<String>>,
    host: Option<HostKernel>,
    branch: Arc<Branch>,
}

/// Private view selected for the duration of each poll of a lifecycle operation.
#[derive(Clone)]
pub struct LifecycleView(Arc<Branch>);

impl LifecycleView {
    // Pin before entering the poll adapter. Large, nested activation futures
    // would otherwise be copied onto each caller's executor stack.
    pub fn run<'a, F: Future + 'a>(&'a self, future: F) -> impl Future<Output = F::Output> + 'a {
        self.0.run(Box::pin(future))
    }
}

impl HostKernel {
    /// In-process work still holds an outgoing activation of this row.
    pub fn has_retired_executions(&self, row: &str) -> bool {
        self.events.has_retired(&self.scope, row)
    }

    /// Revoke access to captured outgoing activations while keeping the
    /// current release mounted and available to new requests.
    pub fn revoke_retired_executions(&self, row: &str) {
        self.events.revoke_retired(&self.scope, row);
    }

    /// Number of distinct retired activation generations currently retained
    /// by in-flight executions for this row.
    pub fn retired_generations(&self, row: &str) -> usize {
        self.events.retired_generations(&self.scope, row)
    }

    /// Direct mounts use the same boundary. An enclosing profile transaction
    /// owns publication and groups its entire dependency graph into one change.
    pub(super) async fn transition<T>(
        &self,
        operation: impl Future<Output = RuntimeResult<T>>,
    ) -> RuntimeResult<T> {
        let pending = self
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if pending {
            if self.context.plugin_registry().inner.busy() {
                return Err(RuntimeError::Other(
                    "another lifecycle change is pending".into(),
                ));
            }
            return operation.await;
        }
        let batch = self.defer_lifecycle(std::iter::empty())?;
        let result = batch.view().run(operation).await;
        // A direct failed activation has already unwound its registrations.
        // Preserve the Failed fiber for callers which support explicit retry.
        batch.commit().await;
        result
    }

    pub fn defer_lifecycle<'a>(
        &self,
        rows: impl Iterator<Item = &'a str>,
    ) -> RuntimeResult<LifecycleBatch> {
        let mut pending = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_some() {
            return Err(RuntimeError::Other(
                "a lifecycle batch is already pending".into(),
            ));
        }
        let branch = Arc::new(Branch::for_rows(rows));
        if let Err(error) = self.begin_registries(&branch) {
            self.finish_registries(&branch);
            return Err(error);
        }
        *pending = Some(Pending {
            branch: branch.clone(),
            events: Vec::new(),
            published: Vec::new(),
            on_committed: Vec::new(),
        });
        Ok(LifecycleBatch {
            preserve: Mutex::default(),
            host: Some(self.clone()),
            branch,
        })
    }

    fn begin_registries(&self, branch: &Arc<Branch>) -> RuntimeResult<()> {
        self.context.plugin_registry().inner.begin(branch)?;
        self.context.settings().entries.begin(branch)?;
        self.routes.entries.begin(branch)?;
        self.ws_routes.entries.begin(branch)?;
        self.events.inner.begin(branch)?;
        self.permissions.inner.begin(branch)?;
        self.active_manifests.begin(branch)?;
        self.active_model.begin(branch)?;
        self.active_realtime_model.begin(branch)?;
        self.active_sandbox_provider.begin(branch)
    }

    fn finish_registries(&self, branch: &Arc<Branch>) {
        self.context.plugin_registry().inner.finish(branch);
        self.context.settings().entries.finish(branch);
        self.routes.entries.finish(branch);
        self.ws_routes.entries.finish(branch);
        self.events.inner.finish(branch);
        self.permissions.inner.finish(branch);
        self.active_manifests.finish(branch);
        self.active_model.finish(branch);
        self.active_realtime_model.finish(branch);
        self.active_sandbox_provider.finish(branch);
    }

    pub(crate) fn after_publication(&self, work: BoxFuture<'static, ()>) -> RuntimeResult<()> {
        let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let batch = guard
            .as_mut()
            .filter(|p| p.branch.selected())
            .ok_or_else(|| RuntimeError::Other("activation outside a lifecycle draft".into()))?;
        batch.published.push(work);
        Ok(())
    }

    pub(crate) fn on_committed(&self, work: Box<dyn FnOnce() + Send>) -> RuntimeResult<()> {
        let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let batch = guard
            .as_mut()
            .filter(|p| p.branch.selected())
            .ok_or_else(|| RuntimeError::Other("activation outside a lifecycle draft".into()))?;
        batch.on_committed.push(work);
        Ok(())
    }

    pub(super) async fn announce(&self, row: &str, env: EventEnvelope) {
        {
            let mut guard = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(batch) = guard.as_mut().filter(|b| b.branch.rows.contains(row)) {
                batch.events.push(env);
                return;
            }
        }
        self.events.publish_lifecycle(&self.scope, env).await;
    }
}

impl LifecycleBatch {
    /// Opt a verified parallel replacement into draining. Unmarked unloads
    /// and permission revocations never inherit an earlier execution.
    pub fn preserve_executions(&self, row: &str) -> RuntimeResult<()> {
        if !self.branch.rows.contains(row) {
            return Err(RuntimeError::Other("row outside lifecycle batch".into()));
        }
        self.preserve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(row.into());
        Ok(())
    }

    /// Replace one validated provider without tearing down its consumers.
    /// This deliberately cannot be used for a disable or public unload.
    pub fn retire_provider(&self, next: &crate::PluginManifestV2) -> RuntimeResult<()> {
        self.retire_provider_with_drains(next, &[])
    }

    /// A first migration closes admission before staging. Only the guard
    /// for this activation can retire it without preserving its old grants.
    pub fn retire_provider_with_drains(
        &self,
        next: &crate::PluginManifestV2,
        drains: &[crate::upgrade::PluginDrain],
    ) -> RuntimeResult<()> {
        let id = &next.id;
        let host = self
            .host
            .as_ref()
            .ok_or_else(|| RuntimeError::Other("closed draft".into()))?;
        let registry = host.context.plugin_registry();
        let draining = self
            .preserve
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id);
        if !next.runtime.parallel
            || !self.branch.selected()
            || !self.branch.rows.contains(id)
            || !(draining
                || registry.activation(id).is_some_and(|(_, stack)| {
                    drains.iter().any(|guard| guard.holds(&stack.admissions))
                }))
        {
            return Err(RuntimeError::Other(
                "provider replacement requires a draining draft".into(),
            ));
        }
        let effects = registry
            .mark_unloading(id, None)
            .ok_or_else(|| RuntimeError::PluginNotFound { plugin: id.clone() })?;
        self.retire_registrations(&effects)?;
        registry.mark_disposed(id, &effects);
        Ok(())
    }

    /// Remove the previous handlers in this draft only. The live stack stays
    /// intact on rollback. Consuming the batch also ends access to this method.
    pub fn retire_registrations(&self, effects: &EffectStack) -> RuntimeResult<()> {
        if !self.branch.selected() || !self.branch.retire(effects) {
            return Err(RuntimeError::Other(
                "retirement requires the current lifecycle draft and an existing stack".into(),
            ));
        }
        Ok(())
    }

    /// Existing notification-only callers can omit this. A transaction must
    /// run all registry mutations through the private view.
    pub fn view(&self) -> LifecycleView {
        self.branch.enabled.store(true, Ordering::Release);
        LifecycleView(Arc::clone(&self.branch))
    }

    fn cleanup(&self, commit: bool) -> Cleanup {
        let host = self.host.as_ref().expect("batch is consumed exactly once");
        let mut stacks = self.branch.cleanup(commit);
        for effects in &stacks {
            effects.forget_registrations();
        }
        let admitted = if commit && self.branch.enabled.load(Ordering::Acquire) {
            let preserve = self.preserve.lock().unwrap_or_else(|e| e.into_inner());
            host.events
                .publish_change(host, &preserve, &mut stacks, || {
                    self.branch.published.store(true, Ordering::Release);
                })
        } else {
            Vec::new()
        };
        let branch = Arc::clone(&self.branch);
        Cleanup {
            parent: host.context.effects().clone(),
            pending: Some(Box::pin(async move {
                // A task may have completed during publication. Release the
                // last lease only after leaving the profile and admission locks.
                drop(admitted);
                branch
                    .run(async move {
                        for stack in stacks {
                            stack.dispose().await;
                        }
                    })
                    .await;
            })),
        }
    }

    fn seal(&mut self, commit: bool) -> (HostKernel, Option<Pending>) {
        let host = self.host.take().expect("batch is consumed exactly once");
        host.finish_registries(&self.branch);
        let mut guard = host.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut events = guard.take();
        if commit {
            if let Some(pending) = &mut events {
                for hook in std::mem::take(&mut pending.on_committed) {
                    hook();
                }
            }
        }
        drop(guard);
        (host, events)
    }

    /// Publish synchronously under the profile lock. Run retirements and
    /// notify subscribers only after releasing the lock.
    pub fn commit(mut self) -> impl Future<Output = ()> + Send + 'static {
        let cleanup = self.cleanup(true);
        let (kernel, mut batch) = self.seal(true);
        // Replacing a generation does not disable its logical capability.
        // A real removal (no published successor) still notifies consumers.
        if let Some(batch) = &mut batch {
            let draining = self.preserve.lock().unwrap_or_else(|e| e.into_inner());
            batch.events.retain(|event| {
                event.topic != "host.plugin.deactivated"
                    || !event.payload["plugin_id"].as_str().is_some_and(|id| {
                        draining.contains(id) && kernel.context.plugin_registry().is_active(id)
                    })
            });
        }
        async move {
            let Some(batch) = batch else {
                return;
            };
            for start in batch.published {
                start.await;
            }
            cleanup.await;
            for event in batch.events {
                kernel.events.publish_lifecycle(&kernel.scope, event).await;
            }
        }
    }

    pub async fn rollback(mut self) {
        // Bound release requests still need the provisional grant and the
        // original provider. Discard these private tables only after cleanup.
        self.cleanup(false).await;
        self.seal(false);
    }
}

impl Drop for LifecycleBatch {
    fn drop(&mut self) {
        if self.host.is_some() {
            drop(self.cleanup(false));
            self.seal(false);
        }
    }
}

/// Cancellation cannot await. Drain ready cleanup immediately and retain any
/// suspended continuation on the parent stack without requiring an executor.
struct Cleanup {
    parent: EffectStack,
    pending: Option<BoxFuture<'static, ()>>,
}

impl Future for Cleanup {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(future) = self.pending.as_mut() else {
            return Poll::Ready(());
        };
        if future.as_mut().poll(cx).is_ready() {
            self.pending = None;
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(mut remaining) = self.pending.take() {
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            if remaining.as_mut().poll(&mut cx).is_pending() {
                self.parent.push_async(move || remaining);
            }
        }
    }
}

pub(crate) fn release_retired(parent: &EffectStack, stack: EffectStack) -> BoxFuture<'static, ()> {
    Box::pin(Cleanup {
        parent: parent.clone(),
        pending: Some(Box::pin(async move { stack.dispose().await })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PluginManifestV2, PluginRuntimeKind, ScopedHostApi, ZeroPrivilegePlugin};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct HookPlugin {
        manifest: PluginManifestV2,
        committed: Arc<AtomicUsize>,
        published: Arc<AtomicBool>,
    }

    #[async_trait]
    impl ZeroPrivilegePlugin for HookPlugin {
        fn manifest(&self) -> PluginManifestV2 {
            self.manifest.clone()
        }

        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            let committed = Arc::clone(&self.committed);
            let published = Arc::clone(&self.published);
            host.on_committed(move || {
                committed.fetch_add(1, Ordering::SeqCst);
            })?;
            host.on_published(move || async move {
                published.store(true, Ordering::SeqCst);
            })?;
            Ok(())
        }
    }

    #[test]
    fn on_committed_runs_synchronously_on_commit_and_is_discarded_on_rollback() {
        let kernel = HostKernel::new("test");
        let committed = Arc::new(AtomicUsize::new(0));
        let published = Arc::new(AtomicBool::new(false));
        let manifest = PluginManifestV2::new(
            "demo.hook",
            "Hook",
            "1.0.0",
            PluginRuntimeKind::NativeModule,
        );

        // Rollback case: on_committed must NOT run.
        let batch = kernel
            .defer_lifecycle(std::iter::once("demo.hook"))
            .unwrap();
        let plugin = Arc::new(HookPlugin {
            manifest: manifest.clone(),
            committed: Arc::clone(&committed),
            published: Arc::clone(&published),
        });
        futures::executor::block_on(async {
            batch
                .view()
                .run(kernel.mount_plugin(plugin, None, None))
                .await
                .unwrap();
            batch.rollback().await;
        });
        assert_eq!(committed.load(Ordering::SeqCst), 0);
        assert!(!published.load(Ordering::SeqCst));

        // Commit case: on_committed runs synchronously BEFORE polling notify; on_published runs only after polling notify.
        let batch = kernel
            .defer_lifecycle(std::iter::once("demo.hook"))
            .unwrap();
        let plugin = Arc::new(HookPlugin {
            manifest,
            committed: Arc::clone(&committed),
            published: Arc::clone(&published),
        });
        futures::executor::block_on(async {
            batch
                .view()
                .run(kernel.mount_plugin(plugin, None, None))
                .await
                .unwrap();
        });
        let notify = batch.commit();
        assert_eq!(
            committed.load(Ordering::SeqCst),
            1,
            "on_committed must execute synchronously inside commit()"
        );
        assert!(
            !published.load(Ordering::SeqCst),
            "on_published must remain deferred until notify is awaited"
        );
        futures::executor::block_on(notify);
        assert!(published.load(Ordering::SeqCst));
    }

    #[test]
    fn retired_generations_counts_active_draining_generations_and_clears_on_drop() {
        let kernel = HostKernel::new("test");
        let mut v1 =
            PluginManifestV2::new("demo.gen", "Gen", "1.0.0", PluginRuntimeKind::NativeModule);
        v1.schema_version = "2.1".into();
        v1.runtime.parallel = true;
        let mut v2 = v1.clone();
        v2.version = "2.0.0".into();

        struct Noop(PluginManifestV2);
        #[async_trait]
        impl ZeroPrivilegePlugin for Noop {
            fn manifest(&self) -> PluginManifestV2 {
                self.0.clone()
            }
            async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
                Ok(())
            }
        }

        futures::executor::block_on(kernel.mount_plugin(Arc::new(Noop(v1)), None, None)).unwrap();
        assert_eq!(kernel.retired_generations("demo.gen"), 0);

        // Start an execution on V1 and keep it alive across replacement to V2.
        let principal = crate::PrincipalContext::anonymous("default");
        let binding = kernel
            .events()
            .bind_execution(kernel.scope(), &principal)
            .unwrap();
        futures::executor::block_on(binding.run(async {
            let batch = kernel.defer_lifecycle(std::iter::once("demo.gen")).unwrap();
            batch.preserve_executions("demo.gen").unwrap();
            batch
                .view()
                .run(async {
                    kernel.unload_plugin("demo.gen", false).await.unwrap();
                    kernel
                        .mount_plugin(Arc::new(Noop(v2)), None, None)
                        .await
                        .unwrap();
                })
                .await;
            batch.commit().await;
            assert_eq!(kernel.retired_generations("demo.gen"), 1);
            assert!(kernel.events().activation(&kernel, "demo.gen").is_some());
            kernel.revoke_retired_executions("demo.gen");
            assert!(kernel.events().activation(&kernel, "demo.gen").is_none());
        }));
        assert!(kernel.events().activation(&kernel, "demo.gen").is_some());
        drop(binding);
        assert_eq!(kernel.retired_generations("demo.gen"), 0);
    }
}
