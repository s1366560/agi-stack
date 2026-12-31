//! Keep only a process identity and a digest of the observed window. Native
//! handles and input arguments are never used as a restart checkpoint.
use crate::{CuaSessionState, DshCuaEngine, DshCuaRequest};
use serde_json::{json, Value};

// A first selection has no native handle yet. Checkpoint only the exact
// application identifier that the desktop owner can approve in Settings.
pub fn valid_application_id(id: &str) -> bool {
    id.len() <= 255
        && id.contains('.')
        && id.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl crate::dsh_engine::CuaEffects {
    pub fn with_app_checkpoint(mut self, enabled: bool) -> Self {
        self.pause_for_app = enabled;
        self
    }

    pub(crate) fn observe_app_consent(&self, req: &DshCuaRequest) {
        if !self.pause_for_app || req.method != "getApp" {
            return;
        }
        if let Some(id) = req.params["selector"]
            .as_str()
            .filter(|id| valid_application_id(id))
        {
            let _ = self
                .permission
                .set(("CUA_APP_CONSENT_REQUIRED", json!({"consent_app":id})));
        }
    }
}

fn window_key(row: &Value) -> Option<String> {
    let title = row["title"].as_str()?;
    let bounds = row["bounds"].as_object()?;
    // Canonicalize floating point coordinates as text for the portable digest.
    let key = json!([
        row["observedNumber"].as_u64()?,
        title,
        serde_json::to_string(bounds).ok()?
    ]);
    agistack_core::tool_permission::permission_input_digest(&key.to_string()).ok()
}

impl CuaSessionState {
    pub(crate) fn observe_target(&self, session: &str, request: &DshCuaRequest, result: &Value) {
        let key = if request.method == "getApp" {
            &result["appHandle"]
        } else {
            &request.params["appHandle"]
        };
        let Some(key) = key.as_str() else { return };
        let mut sessions = self.sessions.lock().expect("session state");
        let Some(handle) = sessions
            .get_mut(session)
            .and_then(|s| s.handles.get_mut(key))
        else {
            return;
        };
        if request.method == "getApp" {
            handle.process = result["pid"].as_u64();
            handle.process_start = result["processStart"].as_str().map(str::to_owned);
        } else if let Some(rows) = result.as_array() {
            handle.windows = rows
                .iter()
                .take(128)
                .filter_map(|r| Some((r["windowId"].as_str()?.to_owned(), window_key(r)?)))
                .collect();
        }
    }

    pub(crate) fn target(&self, session: &str, request: &DshCuaRequest) -> Option<Value> {
        let handle = self.lookup_handle(session, request.params["appHandle"].as_str()?)?;
        let window = request.params["windowId"].as_str();
        Some(
            json!({"app":handle.app_id,"pid":handle.process,"start":handle.process_start,"window":window.is_some(),
            "digest":window.and_then(|w| handle.windows.get(w))}),
        )
    }
}

// Old helpers could omit the process start time or the window fingerprint.
// Those checkpoints cannot be confirmed, even after permission is granted.
fn checkpoint_identity(target: &Value) -> Option<(&str, u64, &str)> {
    let app = target["app"].as_str()?;
    let pid = target["pid"].as_u64()?;
    let start = target["start"].as_str()?;
    if app.is_empty() || pid == 0 || start.is_empty() {
        return None;
    }
    if target["window"].as_bool()? && target["digest"].as_str()?.is_empty() {
        return None;
    }
    Some((app, pid, start))
}

impl DshCuaEngine {
    /// Check whether a permission pause can be offered for review without
    /// selecting an application or enumerating any windows.
    pub fn has_permission_target(target: &Value) -> bool {
        checkpoint_identity(target).is_some()
    }

    /// A new handle is obtained through normal app consent. Window IDs change
    /// on restart, so require a single match in the original process.
    pub async fn recheck_target(&self, session: &str, target: &Value) -> bool {
        let Some((app, pid, start)) = checkpoint_identity(target) else {
            return false;
        };
        let effects = self.effects();
        let select = DshCuaRequest {
            method: "getApp".into(),
            params: json!({"selector":app}),
        };
        let Ok(result) = self.execute_tracked(session, &select, &effects).await else {
            return false;
        };
        if result["pid"] != pid || result["appId"] != app {
            return false;
        }
        let Some(key) = result["appHandle"].as_str() else {
            return false;
        };
        let Some(handle) = self.sessions.lookup_handle(session, key) else {
            return false;
        };
        if handle.process_start.as_deref() != Some(start) {
            return false;
        }
        if target["window"] == false {
            return true;
        }
        let Some(digest) = target["digest"].as_str() else {
            return false;
        };
        let windows = DshCuaRequest {
            method: "listWindows".into(),
            params: json!({"appHandle":result["appHandle"]}),
        };
        let Ok(_) = self.execute_tracked(session, &windows, &effects).await else {
            return false;
        };
        self.sessions
            .lookup_handle(session, key)
            .is_some_and(|handle| {
                handle
                    .windows
                    .values()
                    .filter(|d| d.as_str() == digest)
                    .count()
                    == 1
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_looking_replacement_window_cannot_reuse_a_checkpoint() {
        let mut row = json!({"title":"Main", "bounds":{"x":0,"y":0,"width":200,"height":150}});
        assert_eq!(window_key(&row), None);
        row["observedNumber"] = json!(101);
        let first = window_key(&row).unwrap();
        row["observedNumber"] = json!(102);
        assert_ne!(window_key(&row).unwrap(), first);
    }
}
