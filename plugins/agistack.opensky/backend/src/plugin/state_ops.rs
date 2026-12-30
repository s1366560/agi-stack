//! Recording history and model/session lifecycle operations for [`OpenskyState`].

use agistack_opensky_contracts::OpenskyRecordingDto;
use agistack_runtime::DesktopSurfaceRequest;
use serde_json::{json, Value};
use tokio::task::AbortHandle;

use crate::guard::ReviewMode;

use super::{now_ms, BrowserSessionRecord, OpenskyState, MAX_RECORDING_HISTORY};

/// Outcome of inspecting a tenant's recording before initiating a stop call.
pub enum RecordingStopClaim {
    /// Recording is active and now claimed exclusively for `RecordStop`.
    Claimed,
    /// Recording already finished cleanly and persisted its artifact.
    AlreadyCompleted(OpenskyRecordingDto),
    /// Another task (manual stop or auto-finalize) is already stopping this recording.
    AlreadyStopping,
    /// Recording does not exist for this tenant or is no longer active.
    NotFound,
}

impl OpenskyState {
    pub fn list_recordings(&self, tenant_id: &str) -> Vec<OpenskyRecordingDto> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recordings
            .get(tenant_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_recording_id(&self, tenant_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_recordings
            .get(tenant_id)
            .cloned()
    }

    pub(crate) fn push_recording(
        &self,
        tenant_id: &str,
        mut dto: OpenskyRecordingDto,
        epoch: u64,
    ) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = epoch == st.cancel_epoch;
        if dto.status == "recording" && !current {
            dto.status = "stopping".into();
        } else if dto.status == "recording" {
            if let Some((_, prev_timer)) = st.recording_timers.remove(tenant_id) {
                prev_timer.abort();
            }
            st.active_recordings
                .insert(tenant_id.to_string(), dto.id.clone());
        }
        let history = st.recordings.entry(tenant_id.to_string()).or_default();
        history.insert(0, dto);
        history.truncate(MAX_RECORDING_HISTORY);
        st.updated_at_ms = now_ms();
        current
    }

    pub fn set_recording_timer(&self, tenant_id: &str, rec_id: &str, handle: AbortHandle) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_recordings.get(tenant_id).map(String::as_str) == Some(rec_id) {
            if let Some((_, prev)) = st
                .recording_timers
                .insert(tenant_id.to_string(), (rec_id.to_string(), handle))
            {
                prev.abort();
            }
        } else {
            handle.abort();
        }
    }

    pub fn claim_recording_stop(
        &self,
        tenant_id: &str,
        rec_id: &str,
        from_auto_timer: bool,
    ) -> RecordingStopClaim {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_active = st.active_recordings.get(tenant_id).map(String::as_str) == Some(rec_id);
        if !is_active {
            if !from_auto_timer {
                if let Some(existing) = st
                    .recordings
                    .get(tenant_id)
                    .and_then(|list| list.iter().find(|r| r.id == rec_id))
                    .cloned()
                {
                    if existing.status == "completed" {
                        return RecordingStopClaim::AlreadyCompleted(existing);
                    }
                }
            }
            return RecordingStopClaim::NotFound;
        }
        if from_auto_timer {
            if st
                .recording_timers
                .get(tenant_id)
                .is_some_and(|(id, _)| id == rec_id)
            {
                st.recording_timers.remove(tenant_id);
            }
        } else if st
            .recording_timers
            .get(tenant_id)
            .is_some_and(|(id, _)| id == rec_id)
        {
            if let Some((_, handle)) = st.recording_timers.remove(tenant_id) {
                handle.abort();
            }
        }
        if !st.stopping_recordings.insert(rec_id.to_string()) {
            return RecordingStopClaim::AlreadyStopping;
        }
        RecordingStopClaim::Claimed
    }

    pub fn complete_recording(
        &self,
        tenant_id: &str,
        rec_id: &str,
        completed_at: u64,
        output_path: Option<String>,
        status_override: Option<&str>,
        abort_timer: bool,
    ) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.stopping_recordings.remove(rec_id);
        if st.active_recordings.get(tenant_id).map(String::as_str) == Some(rec_id) {
            st.active_recordings.remove(tenant_id);
        }
        if abort_timer
            && st
                .recording_timers
                .get(tenant_id)
                .is_some_and(|(id, _)| id == rec_id)
        {
            if let Some((_, handle)) = st.recording_timers.remove(tenant_id) {
                handle.abort();
            }
        }
        if let Some(list) = st.recordings.get_mut(tenant_id) {
            if let Some(rec) = list.iter_mut().find(|r| r.id == rec_id) {
                rec.status = status_override.unwrap_or("completed").into();
                rec.completed_at_ms = Some(completed_at);
                if output_path.is_some() {
                    rec.output_path = output_path;
                }
            }
        }
        st.updated_at_ms = now_ms();
    }

    /// Resets `reviewMode: never -> matters` and `shareControls -> false` whenever
    /// the host LLM or realtime model binding changes.
    pub fn handle_model_rebind(&self, is_realtime: bool, payload: &Value) {
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("");
        let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
        let display_model = match (provider.is_empty(), model.is_empty()) {
            (false, false) => Some(format!("{provider}/{model}")),
            (true, false) => Some(model.to_string()),
            _ => None,
        };
        let bound_flag = payload.get("bound").and_then(Value::as_bool);

        // Drop the state lock BEFORE calling `settings_edit` to avoid reentrant locks.
        {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if is_realtime {
                let bound = bound_flag.unwrap_or(display_model.is_some());
                st.realtime_bound = bound;
                if !bound {
                    st.active_realtime_model = None;
                } else if display_model.is_some() {
                    st.active_realtime_model = display_model;
                }
            } else {
                let bound = bound_flag.unwrap_or(true);
                st.model_bound = bound;
                if !bound {
                    st.active_model = None;
                } else if display_model.is_some() {
                    st.active_model = display_model;
                }
            }
            if st.review_mode == ReviewMode::Never {
                st.review_mode = ReviewMode::Matters;
            }
            st.share_controls = false;
            st.updated_at_ms = now_ms();
        }

        let _ = self.host.settings_edit(|val| {
            if let Some(obj) = val.as_object_mut() {
                let current_rm = obj
                    .get("review_mode")
                    .or_else(|| obj.get("reviewMode"))
                    .and_then(Value::as_str)
                    .and_then(ReviewMode::parse);
                if current_rm == Some(ReviewMode::Never) {
                    obj.insert("review_mode".into(), json!("matters"));
                    if obj.contains_key("reviewMode") {
                        obj.insert("reviewMode".into(), json!("matters"));
                    }
                }
                obj.insert("share_controls".into(), json!(false));
                if obj.contains_key("shareControls") {
                    obj.insert("shareControls".into(), json!(false));
                }
            }
        });

        self.broadcast_global_status();
    }

    pub fn handle_session_deleted(&self, tenant_id: &str, session_id: &str) {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let tenant_prefix = format!("{tenant_id}:");
        st.desktop_sessions
            .retain(|key, sid| !(key.starts_with(&tenant_prefix) && sid == session_id));
        let zoom_exact = Self::session_zoom_key(tenant_id, session_id);
        let zoom_prefix = format!("{zoom_exact}:");
        st.zoom_crops
            .retain(|k, _| k != &zoom_exact && !k.starts_with(&zoom_prefix));
        st.updated_at_ms = now_ms();
    }

    pub fn active_browser_session(&self, tenant_id: &str) -> Option<BrowserSessionRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .browser_sessions
            .get(tenant_id)
            .cloned()
    }

    pub(crate) fn set_active_browser_session(
        &self,
        tenant_id: &str,
        record: BrowserSessionRecord,
        epoch: u64,
    ) -> Result<Option<BrowserSessionRecord>, BrowserSessionRecord> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.cancel_epoch != epoch {
            return Err(record);
        }
        st.updated_at_ms = now_ms();
        Ok(st.browser_sessions.insert(tenant_id.to_string(), record))
    }

    pub fn take_active_browser_session(&self, tenant_id: &str) -> Option<BrowserSessionRecord> {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed = st.browser_sessions.remove(tenant_id);
        st.updated_at_ms = now_ms();
        removed
    }

    /// Builds a generic [`DesktopSurfaceRequest::PublishHudState`] snapshot from
    /// the current tenant/runtime state without holding locks across `.await`.
    pub(crate) fn build_hud_state_request_with_mute(
        &self,
        tenant_id: &str,
        voice_muted_override: Option<bool>,
    ) -> DesktopSurfaceRequest {
        let voice_active = self.voice.is_active_for_tenant(tenant_id);
        let voice_muted =
            voice_muted_override.unwrap_or_else(|| self.voice.is_muted_for_tenant(tenant_id));
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let raw_mode = if st.active_workflows.contains_key(tenant_id) {
            "acting"
        } else if st.lessons.contains_key(tenant_id) {
            "learning"
        } else if voice_active && st.mode == "idle" {
            "listening"
        } else {
            st.mode.as_str()
        };
        let mode = crate::hud::normalize_hud_mode(raw_mode);
        let locale = if st.locale.trim().is_empty() {
            "auto".to_string()
        } else {
            st.locale.clone()
        };
        let hotkey = (!st.hotkey.trim().is_empty()).then(|| st.hotkey.clone());
        DesktopSurfaceRequest::PublishHudState {
            mode: mode.to_string(),
            voice_active,
            voice_muted,
            sharing: Some(
                self.sharing
                    .label(
                        voice_active || st.active,
                        st.window_only && !st.window_locked,
                    )
                    .into(),
            ),
            realtime_available: st.realtime_bound,
            model_available: st.model_bound,
            window_locked: st.window_locked,
            locked_window_title: st.locked_window_title.clone(),
            locale,
            hotkey,
            show_overlay_marks: st.show_overlay_marks,
            status_label: crate::hud::status_label_for_mode(mode, voice_muted),
        }
    }
}
