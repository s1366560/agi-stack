//! A service-to-guest transition cannot retain old handlers behind the new
//! permission set. Admission belongs to a single activation, never a package
//! name shared by two releases. No locks cross guest work or the drain wait.
use super::{unavailable, Arc, Mutex, RuntimeResult};
use crate::HostKernel;
use futures::channel::oneshot;

#[derive(Default)]
struct State {
    active: usize,
    closed: bool,
    drained: Option<oneshot::Sender<()>>,
}

#[derive(Default, Clone)]
pub(crate) struct Admissions(Arc<Mutex<State>>);

#[must_use]
pub(crate) struct Invocation {
    admissions: Admissions,
}

/// Keep through publication. Dropping before commit, including cancellation
/// of the drain future, immediately reopens the original activation.
#[must_use]
pub struct PluginDrain {
    admissions: Admissions,
    committed: bool,
}

impl Admissions {
    pub(crate) fn enter(&self) -> RuntimeResult<Invocation> {
        let mut state = self.0.lock().map_err(|_| unavailable())?;
        if state.closed {
            return Err(unavailable());
        }
        state.active = state.active.checked_add(1).ok_or_else(unavailable)?;
        Ok(Invocation {
            admissions: self.clone(),
        })
    }

    async fn drain(&self) -> RuntimeResult<PluginDrain> {
        let wait = {
            let mut state = self.0.lock().map_err(|_| unavailable())?;
            if state.closed {
                return Err(unavailable());
            }
            state.closed = true;
            (state.active != 0).then(|| {
                let (tx, rx) = oneshot::channel();
                state.drained = Some(tx);
                rx
            })
        };
        let guard = PluginDrain {
            admissions: self.clone(),
            committed: false,
        };
        if let Some(wait) = wait {
            wait.await.map_err(|_| unavailable())?;
        }
        Ok(guard)
    }
}

impl Drop for Invocation {
    fn drop(&mut self) {
        let wake = {
            let mut state = self.admissions.0.lock().unwrap_or_else(|e| e.into_inner());
            state.active -= 1;
            if state.active == 0 {
                state.drained.take()
            } else {
                None
            }
        };
        if let Some(tx) = wake {
            let _ = tx.send(());
        }
    }
}

impl PluginDrain {
    pub(crate) fn holds(&self, activation: &Admissions) -> bool {
        Arc::ptr_eq(&self.admissions.0, &activation.0)
    }

    /// Permanently close the outgoing activation, including delayed requests
    /// that had already selected a handler before publication.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PluginDrain {
    fn drop(&mut self) {
        if !self.committed {
            let waiter = {
                let mut state = self.admissions.0.lock().unwrap_or_else(|e| e.into_inner());
                state.closed = false;
                state.drained.take()
            };
            drop(waiter);
        }
    }
}

impl HostKernel {
    /// Pause inbound event and transport handlers of the active plugin row.
    /// The installer controls the deadline and handles absent/disabled rows.
    pub async fn drain_plugin(&self, row: &str) -> RuntimeResult<PluginDrain> {
        let registry = self.context().plugin_registry();
        let (activation, effects) = registry.activation(row).ok_or_else(unavailable)?;
        let guard = effects.admissions.drain().await?;
        if !registry
            .activation(row)
            .is_some_and(|(id, stack)| id == activation && stack.same_stack(&effects))
        {
            return Err(unavailable());
        }
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        route_handler, EventEnvelope, PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
        PluginRuntimeKind, PrincipalContext, ScopedHostApi, ZeroPrivilegePlugin,
    };
    use futures::FutureExt;
    use serde_json::{json, Value};

    struct Probe(&'static str);

    #[async_trait::async_trait]
    impl ZeroPrivilegePlugin for Probe {
        fn manifest(&self) -> PluginManifestV2 {
            let mut m =
                PluginManifestV2::new(self.0, "Probe", "1.0.0", PluginRuntimeKind::NativeModule);
            m.permissions
                .required
                .push(format!("event:handle:{}", self.0));
            m.permissions.required.push("route:register:/tail".into());
            m.routes.push(
                serde_json::from_value(json!({
                    "method":"GET","path":"/tail","response_mode":"sse_stream"
                }))
                .unwrap(),
            );
            m
        }

        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            host.routes_register(
                "GET",
                "/tail",
                route_handler(|_| async {
                    PluginHttpResponse::stream(
                        200,
                        "text/event-stream",
                        Box::pin(futures::stream::pending()),
                    )
                }),
            )?;
            host.events_handle(
                self.0,
                Arc::new(|env| {
                    Box::pin(async move {
                        if env.payload == "pending" {
                            futures::future::pending().await
                        } else {
                            Ok(env.payload)
                        }
                    })
                }),
            )
        }
    }

    #[test]
    fn a_drained_provider_can_be_replaced_only_with_its_own_guard() {
        futures::executor::block_on(async {
            let kernel = HostKernel::new("test");
            for row in ["demo.one", "demo.two"] {
                kernel
                    .mount_plugin(Arc::new(Probe(row)), None, None)
                    .await
                    .unwrap();
            }
            let mut next = Probe("demo.one").manifest();
            next.runtime.parallel = true;
            let other = kernel.drain_plugin("demo.two").await.unwrap();
            let own = kernel.drain_plugin("demo.one").await.unwrap();
            let batch = kernel.defer_lifecycle(std::iter::once("demo.one")).unwrap();
            batch
                .view()
                .run(async {
                    assert!(batch.retire_provider(&next).is_err());
                    assert!(batch.retire_provider_with_drains(&next, &[other]).is_err());
                    batch
                        .retire_provider_with_drains(&next, std::slice::from_ref(&own))
                        .unwrap();
                })
                .await;
            drop(batch);
            drop(own);
            assert!(kernel.drain_plugin("demo.one").await.is_ok());
        });
    }

    #[test]
    fn retained_route_waits_for_body_and_distinguishes_pause_from_revocation() {
        futures::executor::block_on(async {
            let kernel = HostKernel::new("test");
            let row = "demo.stream";
            kernel
                .mount_plugin(Arc::new(Probe(row)), None, None)
                .await
                .unwrap();
            let route = kernel.routes().match_route(row, "GET", "/tail").unwrap();
            let request = || {
                (route.handler)(PluginHttpRequest {
                    method: "GET".into(),
                    plugin_id: row.into(),
                    relative_path: "/tail".into(),
                    full_path: format!("/api/v1/p/{row}/tail"),
                    path_params: Default::default(),
                    query: Default::default(),
                    headers: Default::default(),
                    body: vec![],
                    principal: PrincipalContext::anonymous("tenant"),
                    trace_id: String::new(),
                })
            };
            let body = request().await.body;
            assert!(body.is_stream());
            let mut drain = Box::pin(kernel.drain_plugin(row));
            assert!(drain.as_mut().now_or_never().is_none());
            assert_eq!(request().await.status, 503);
            drop(body);
            let guard = drain.now_or_never().unwrap().unwrap();
            kernel.unload_plugin(row, false).await.unwrap();
            guard.commit();
            assert_eq!(request().await.status, 403);
            kernel.dispose().await;
        });
    }

    #[test]
    fn cancellation_reopens_only_the_draining_activation_and_publish_seals_it() {
        futures::executor::block_on(async {
            let kernel = HostKernel::new("test");
            for row in ["demo.one", "demo.two"] {
                kernel
                    .mount_plugin(Arc::new(Probe(row)), None, None)
                    .await
                    .unwrap();
            }
            let request = |row: &str, payload: Value| {
                kernel.events().request(EventEnvelope::new(
                    row,
                    "caller",
                    &PrincipalContext::anonymous("tenant"),
                    payload,
                ))
            };
            let mut running = Box::pin(request("demo.one", json!("pending")));
            assert!(running.as_mut().now_or_never().is_none());
            let mut drain = Box::pin(kernel.drain_plugin("demo.one"));
            assert!(drain.as_mut().now_or_never().is_none());
            assert!(kernel.drain_plugin("demo.one").await.is_err());
            assert!(request("demo.one", json!(1)).await.is_err());
            assert_eq!(request("demo.two", json!(2)).await.unwrap(), 2);
            drop(drain);
            assert_eq!(request("demo.one", json!(1)).await.unwrap(), 1);

            let mut retry = Box::pin(kernel.drain_plugin("demo.one"));
            assert!(retry.as_mut().now_or_never().is_none());
            drop(running);
            let guard = retry.now_or_never().unwrap().unwrap();
            assert!(request("demo.one", json!(1)).await.is_err());
            drop(guard);
            assert_eq!(request("demo.one", json!(1)).await.unwrap(), 1);

            let old = kernel
                .context()
                .plugin_registry()
                .activation("demo.one")
                .unwrap()
                .1;
            let guard = kernel.drain_plugin("demo.one").await.unwrap();
            kernel.unload_plugin("demo.one", false).await.unwrap();
            kernel
                .mount_plugin(Arc::new(Probe("demo.one")), None, None)
                .await
                .unwrap();
            guard.commit();
            assert!(old.admissions.enter().is_err());
            assert_eq!(request("demo.one", json!(3)).await.unwrap(), 3);
            kernel.dispose().await;
        });
    }
}
