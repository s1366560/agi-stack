//! Composite [`SurfaceBridgeTransport`] routing `surface.*`, `consent.*`, and
//! `lease.*` calls to the supervised native companion process while keeping
//! `browser.*` and temporary `capture.*` calls on the optional Electron aux
//! bridge.

use std::sync::{Arc, Mutex as StdMutex};

use agistack_runtime::{DesktopConsentProposal, DesktopLeaseScope};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::task::AbortHandle;

use crate::bridge_client::{SurfaceBridgeNotification, SurfaceBridgeTransport};
use crate::companion_supervisor::NativeSurfaceSupervisor;
use crate::companion_transport_map::dispatch_surface_method;

/// Composite surface transport wiring [`NativeSurfaceSupervisor`] alongside an
/// optional Electron aux bridge (`SurfaceBridgeTransport`).
pub struct NativeSurfaceTransport {
    supervisor: Arc<NativeSurfaceSupervisor>,
    aux_bridge: Arc<dyn SurfaceBridgeTransport>,
    aux_forward_abort: StdMutex<Option<AbortHandle>>,
}

impl Drop for NativeSurfaceTransport {
    fn drop(&mut self) {
        if let Some(handle) = self
            .aux_forward_abort
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl NativeSurfaceTransport {
    /// Creates a composite transport backed by `supervisor` and `aux_bridge`.
    ///
    /// Spawns a lightweight notification relay from `aux_bridge` into
    /// `supervisor`'s notification stream when a Tokio runtime is active.
    pub fn new(
        supervisor: Arc<NativeSurfaceSupervisor>,
        aux_bridge: Arc<dyn SurfaceBridgeTransport>,
    ) -> Self {
        let abort_handle = tokio::runtime::Handle::try_current().ok().map(|handle| {
            let mut aux_rx = aux_bridge.subscribe_notifications();
            let tx = supervisor.notification_sender();
            let sup = Arc::clone(&supervisor);
            handle
                .spawn(async move {
                    loop {
                        match aux_rx.recv().await {
                            Ok(notif) => {
                                // Forward epoch bumps plus aux-owned capture.* and browser.*
                                // notifications unconditionally; forward legacy surface
                                // notifications only when no native companion holds the lease.
                                if notif.method == "epoch.bump"
                                    || notif.method.starts_with("capture.")
                                    || notif.method.starts_with("browser.")
                                    || !sup.has_active_lease()
                                {
                                    let _ = tx.send(notif);
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                })
                .abort_handle()
        });
        Self {
            supervisor,
            aux_bridge,
            aux_forward_abort: StdMutex::new(abort_handle),
        }
    }

    pub fn supervisor(&self) -> &Arc<NativeSurfaceSupervisor> {
        &self.supervisor
    }

    pub fn aux_bridge(&self) -> &Arc<dyn SurfaceBridgeTransport> {
        &self.aux_bridge
    }
}

#[async_trait]
impl SurfaceBridgeTransport for NativeSurfaceTransport {
    async fn request(
        &self,
        method: &str,
        scope: Option<&DesktopLeaseScope>,
        params: Value,
    ) -> Result<Value, String> {
        // Isolated browser and temporary capture/audio fallbacks ALWAYS route to aux_bridge.
        if method.starts_with("browser.") || method.starts_with("capture.") {
            return self.aux_bridge.request(method, scope, params).await;
        }

        // Lease notifications must update BOTH the supervisor and aux_bridge (which may own
        // isolated browser or capture sessions for the same plugin/generation).
        if method == "lease.release_generation" {
            let plugin_id = params
                .get("plugin_id")
                .and_then(Value::as_str)
                .or_else(|| scope.map(|s| s.plugin_id.as_str()));
            let generation = params
                .get("generation")
                .and_then(Value::as_u64)
                .or_else(|| scope.map(|s| s.generation));
            if let (Some(pid), Some(gen)) = (plugin_id, generation) {
                self.supervisor
                    .on_plugin_generation_released(pid, gen)
                    .await;
            }
            if self.aux_bridge.is_connected() {
                let _ = self.aux_bridge.request(method, scope, params).await;
            }
            return Ok(json!({ "ok": true }));
        }

        if method == "lease.revoke_plugin" {
            let plugin_id = params
                .get("plugin_id")
                .and_then(Value::as_str)
                .or_else(|| scope.map(|s| s.plugin_id.as_str()));
            if let Some(pid) = plugin_id {
                self.supervisor.on_plugin_revoked(pid);
            }
            if self.aux_bridge.is_connected() {
                let _ = self.aux_bridge.request(method, scope, params).await;
            }
            return Ok(json!({ "ok": true }));
        }

        if method == "surface.set_login_item" {
            if self.aux_bridge.is_connected() {
                return self.aux_bridge.request(method, scope, params).await;
            }
            return Ok(json!({ "ok": true, "supported": false }));
        }

        // When no plugin holds a native companion lease, fall back cleanly to aux_bridge
        // (preserving full legacy Electron surface behavior when aux_bridge is connected).
        if !self.supervisor.has_active_lease() {
            if self.aux_bridge.is_connected() {
                return self.aux_bridge.request(method, scope, params).await;
            }
            return Err("desktop surface companion unavailable".into());
        }

        match method {
            "consent.request" => {
                let scope =
                    scope.ok_or_else(|| "consent.request requires a lease scope".to_string())?;
                let proposal: DesktopConsentProposal = serde_json::from_value(params)
                    .map_err(|e| format!("invalid consent.request proposal: {e}"))?;
                self.supervisor.request_consent(scope, proposal).await
            }
            "consent.cancel" => {
                self.supervisor
                    .cancel_consents_for_scope(scope, "cancelled");
                Ok(json!({ "ok": true }))
            }
            m if m.starts_with("surface.") => {
                dispatch_surface_method(&self.supervisor, m, scope, params)
            }
            _ => {
                if self.aux_bridge.is_connected() {
                    self.aux_bridge.request(method, scope, params).await
                } else {
                    Err(format!("unsupported surface bridge method '{method}'"))
                }
            }
        }
    }

    fn subscribe_notifications(&self) -> broadcast::Receiver<SurfaceBridgeNotification> {
        self.supervisor.subscribe_notifications()
    }

    fn is_connected(&self) -> bool {
        self.supervisor.is_connected() || self.aux_bridge.is_connected()
    }
}
