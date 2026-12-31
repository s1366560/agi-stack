//! Last confirmed action per desktop session. Never retain typed text, key names,
//! titles, screenshots or raw provider payloads for the presentation layer.
use crate::{CuaSessionState, CuaVirtualCursor, DshCuaEngine, DshCuaError, DshCuaRequest};
use agistack_cua_contracts::{CuaInputStateDto, CuaPointerDto};
use serde_json::Value;

impl CuaSessionState {
    pub fn input_state(&self, session: &str) -> Option<CuaInputStateDto> {
        let sessions = self.sessions.lock().expect("session state lock");
        let entry = sessions.get(session)?;
        let mut info = entry.last_input.clone()?;
        info.held = entry.held_inputs.len();
        info.uncertain = entry.unconfirmed_down;
        Some(info)
    }

    pub(crate) fn publish_input(&self, session: &str, req: &DshCuaRequest, receipt: &Value) {
        let mut sessions = self.sessions.lock().expect("session state lock");
        let Some(entry) = sessions.get_mut(session) else {
            return;
        };
        let Some(handle) = req.params["appHandle"]
            .as_str()
            .and_then(|h| entry.handles.get(h))
        else {
            return;
        };
        let cursor = &receipt["virtualCursor"];
        let pointer = (|| {
            let point = CuaVirtualCursor {
                x: cursor["x"].as_f64()?,
                y: cursor["y"].as_f64()?,
                width: cursor["width"].as_f64()?,
                height: cursor["height"].as_f64()?,
                window_id: req.params["windowId"].as_str()?.to_owned(),
            };
            point.in_bounds().then(|| CuaPointerDto {
                x: point.x.floor() as u32,
                y: point.y.floor() as u32,
                width: point.width.ceil() as u32,
                height: point.height.ceil() as u32,
            })
        })();
        entry.last_input = Some(CuaInputStateDto {
            application: handle.app_name.chars().take(128).collect(),
            method: req.method.clone(),
            system: req.params["useSystemInput"] == true,
            effect: match receipt["effect"].as_str() {
                Some("matched") => "matched",
                Some("unchanged") => "unchanged",
                _ => "unverified",
            }
            .into(),
            overlay: receipt["overlayVisible"] == true,
            pointer,
            held: 0,
            uncertain: false,
        });
    }

    // Native window tokens can differ across sessions. Reserve the application
    // for the duration of a held action instead of comparing opaque tokens.
    pub(crate) fn check_input_owner(&self, session: &str, app: &str) -> Result<(), DshCuaError> {
        let sessions = self.sessions.lock().expect("session state lock");
        for (sid, entry) in sessions.iter() {
            if entry.unconfirmed_down {
                return Err(DshCuaError::new(
                    "INPUT_RELEASE_UNCONFIRMED",
                    "release held inputs or reset the owning session before writing",
                )
                .rejected());
            }
            if sid != session
                && entry.held_inputs.iter().any(|held| {
                    entry
                        .handles
                        .get(&held.app_handle)
                        .is_none_or(|h| h.app_id == app)
                })
            {
                return Err(DshCuaError::new(
                    "INPUT_BUSY",
                    "another session holds input for the target application",
                )
                .rejected());
            }
        }
        Ok(())
    }
}

impl DshCuaEngine {
    /// The route already persisted the new permission. Fence stale handles
    /// synchronously, then drain native inputs after any admitted write exits.
    pub async fn retire_app(&self, app: &str) -> Result<(), DshCuaError> {
        let sessions = self.sessions.invalidate_app(app);
        let mut failure = None;
        for session in sessions {
            if let Err(error) = self.reset_session(&session).await {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}
