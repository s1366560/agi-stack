//! Device-wide automatic screen sharing for the local desktop. Each captured
//! frame is usable only with the exact grant and target it was acquired under.

use agistack_runtime::{DesktopInspectRequest, PrincipalContext};
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};
use tokio::time::{timeout, Duration};

use crate::plugin::OpenskyState;

const AUTO_SHARE_KEY: &str = "privacy.auto_share_screen";

#[derive(Clone, Debug, Default)]
struct Snapshot {
    preference: Option<bool>,
    screen: bool,
    epoch: String,
}

impl Snapshot {
    fn invalidate(&mut self) {
        self.epoch = uuid::Uuid::new_v4().to_string();
    }
}

pub(crate) struct ScreenSharing {
    gate: watch::Sender<Snapshot>,
    update: Mutex<()>,
    probe: Mutex<()>,
}

impl Default for ScreenSharing {
    fn default() -> Self {
        Self {
            gate: watch::channel(Snapshot::default()).0,
            update: Mutex::new(()),
            probe: Mutex::new(()),
        }
    }
}

impl ScreenSharing {
    pub(crate) fn stopped(&self) -> bool {
        self.gate.borrow().preference == Some(false)
    }

    pub(crate) fn epoch(&self) -> Option<String> {
        let snapshot = self.gate.borrow();
        (snapshot.preference == Some(true) && snapshot.screen).then(|| snapshot.epoch.clone())
    }

    pub(crate) fn label(&self, active: bool, missing_window: bool) -> &'static str {
        let s = self.gate.borrow();
        if s.preference != Some(true) {
            "stopped"
        } else if !s.screen {
            "permission-required"
        } else if missing_window {
            "window-required"
        } else if active {
            "sharing"
        } else {
            "ready"
        }
    }

    pub(crate) fn invalidate(&self) {
        self.gate.send_modify(Snapshot::invalidate);
    }

    /// Cancels a blocked capture or realtime send on stop, scope change or
    /// revocation. A rapid stop/start pair still invalidates the old frame.
    pub(crate) async fn invalidated(&self, epoch: &str) {
        let mut rx = self.gate.subscribe();
        let _ = rx.wait_for(|s| s.epoch != epoch).await;
    }

    fn set_preference(&self, enabled: bool) {
        self.gate.send_if_modified(|s| {
            if s.preference == Some(enabled) {
                return false;
            }
            s.preference = Some(enabled);
            s.invalidate();
            true
        });
    }

    fn set_screen(&self, ready: bool) -> bool {
        self.gate.send_if_modified(|s| {
            if s.screen == ready {
                return false;
            }
            s.screen = ready;
            s.invalidate();
            true
        })
    }
}

pub(crate) fn usable(value: &Value) -> bool {
    value.as_bool() == Some(true) || matches!(value.as_str(), Some("granted" | "available"))
}

impl OpenskyState {
    pub(crate) fn has_sharing_controls(&self) -> bool {
        let manifest = self.host().manifest();
        manifest
            .routes
            .iter()
            .any(|r| r.path == "/sharing" && r.method == "POST")
            && manifest
                .events
                .handles
                .iter()
                .any(|e| e.topic == "opensky.sharing.check")
    }

    pub(crate) async fn restore_sharing(&self) {
        let _guard = self.sharing.update.lock().await;
        if !self.has_sharing_controls() {
            // An older UI cannot disclose or stop sharing. Don't overwrite
            // the user's preference while that UI is mounted.
            self.sharing.set_preference(false);
            return;
        }
        if self.sharing.gate.borrow().preference.is_some() {
            return;
        }
        let tenant = PrincipalContext::local_desktop().tenant_id;
        // Only a missing preference defaults to automatic sharing. An unreadable
        // or malformed preference must never undo a previous explicit stop.
        let enabled = match self.host().storage_get(&tenant, AUTO_SHARE_KEY).await {
            Ok(None) => true,
            Ok(Some(value)) => value.as_bool() == Some(true),
            Err(_) => false,
        };
        self.sharing.set_preference(enabled);
    }

    pub(crate) async fn set_sharing(
        &self,
        principal: &PrincipalContext,
        enabled: bool,
    ) -> Result<(), String> {
        if !self.host().is_current() || self.host().runtime_profile() != "desktop" {
            return Err("Screen sharing requires an active desktop session".into());
        }
        if enabled && !self.has_sharing_controls() {
            return Err("Update OpenSky to enable screen sharing".into());
        }
        let _guard = self.sharing.update.lock().await;
        if !enabled {
            self.sharing.set_preference(false);
        }
        let tenant = PrincipalContext::local_desktop().tenant_id;
        let result = self
            .host()
            .storage_set(&tenant, AUTO_SHARE_KEY, json!(enabled))
            .await;
        if enabled && result.is_ok() {
            self.sharing.set_preference(true);
        }
        drop(_guard);
        if enabled && result.is_ok() {
            let _ = self.refresh_permissions(principal).await;
        }
        self.broadcast_status_for_tenant(&principal.tenant_id);
        crate::hud::publish_hud_state(self, principal).await;
        result.map_err(|_| "Could not save screen sharing preference".into())
    }

    /// A silent probe. Never opens settings, starts capture or asks the
    /// companion for an OS grant attributed to a different executable.
    pub(crate) async fn refresh_permissions(
        &self,
        principal: &PrincipalContext,
    ) -> Result<Value, String> {
        // Include time queued behind another check in this limit. A stuck
        // native driver must not leave a stale grant active or block voice.
        let (data, changed) = timeout(Duration::from_secs(2), self.probe_permissions(principal))
            .await
            .unwrap_or_else(|_| {
                (
                    Err("Desktop permission check timed out".into()),
                    self.sharing.set_screen(false),
                )
            });
        if changed {
            self.broadcast_status_for_tenant(&principal.tenant_id);
            let _ = timeout(
                Duration::from_secs(1),
                crate::hud::publish_hud_state(self, principal),
            )
            .await;
        }
        data
    }

    async fn probe_permissions(
        &self,
        principal: &PrincipalContext,
    ) -> (Result<Value, String>, bool) {
        let _guard = self.sharing.probe.lock().await;
        let data = match self
            .host()
            .desktop_inspect_call(principal, DesktopInspectRequest::PermissionStatus)
            .await
        {
            Ok(reply) if reply.ok => Ok(reply.data),
            Ok(reply) => Err(reply
                .error
                .unwrap_or_else(|| "Desktop permission status unavailable".into())),
            Err(e) => Err(e.to_string()),
        };
        let granted = data
            .as_ref()
            .is_ok_and(|d| usable(&d["driver"]["permissions"]["screen"]));
        (data, self.sharing.set_screen(granted))
    }

    pub(crate) async fn check_batch_permissions(
        &self,
        principal: &PrincipalContext,
        actions: &[agistack_opensky_contracts::DesktopActionDto],
    ) -> Result<(bool, Option<String>), crate::guard::GuardError> {
        use crate::guard::{is_mutating_action, is_pointer_action, GuardError};
        let includes_images = actions
            .iter()
            .any(|a| matches!(a.action.as_str(), "screenshot" | "zoom"));
        let needs_input = actions
            .iter()
            .any(|a| is_mutating_action(&a.action) || a.action == "move");
        let needs_screen = includes_images
            || actions
                .iter()
                .any(|a| is_pointer_action(&a.action) || a.action == "scroll");
        if let Some(missing) = self
            .missing_permission(principal, needs_input, needs_screen)
            .await
        {
            return Err(GuardError::Invalid(format!(
                "DESKTOP_PERMISSION_REQUIRED:{missing}"
            )));
        }
        let epoch = self.sharing.epoch();
        if includes_images && epoch.is_none() {
            return Err(GuardError::Invalid("SCREEN_SHARING_STOPPED".into()));
        }
        Ok((includes_images, epoch))
    }

    pub(crate) async fn missing_permission(
        &self,
        principal: &PrincipalContext,
        input: bool,
        screen: bool,
    ) -> Option<&'static str> {
        if !screen && !input {
            return None;
        }
        let status = self
            .refresh_permissions(principal)
            .await
            .unwrap_or_default();
        let p = &status["driver"]["permissions"];
        if input && !usable(p.get("input").unwrap_or(&p["accessibility"])) {
            return Some("accessibility");
        }
        if screen && !usable(&p["screen"]) {
            return Some("screen_recording");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stale_frames_stay_invalid_across_stop_start_and_scope_changes() {
        let sharing = ScreenSharing::default();
        sharing.set_screen(true);
        assert!(sharing.epoch().is_none());
        sharing.set_preference(true);
        let first = sharing.epoch().unwrap();
        sharing.set_preference(false);
        assert!(sharing.epoch().is_none());
        sharing.set_preference(true);
        sharing.invalidated(&first).await;
        let next = sharing.epoch().unwrap();
        assert_ne!(first, next);
        sharing.invalidate();
        assert_ne!(Some(next), sharing.epoch());
        sharing.set_screen(false);
        assert!(sharing.epoch().is_none());
    }
}
