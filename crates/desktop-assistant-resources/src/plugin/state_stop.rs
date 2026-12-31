//! Interrupt synchronously, then clean up independent resources concurrently.
//! A disconnected HTTP client must not cancel cleanup. Only the latest receipt
//! for the caller's tenant may be updated or returned by a status read.

use std::sync::Arc;
use std::time::Duration;

use agistack_opensky_contracts::{
    OpenskyStopOutcome as Outcome, OpenskyStopReceiptDto as Receipt, OpenskyStopResponse,
    OpenskyStopScope as Scope, OpenskyStreamEvent,
};
use agistack_runtime::{
    DesktopBrowserRequest, DesktopInputRequest, DesktopInspectRequest, DesktopSurfaceRequest,
    PrincipalContext,
};
use futures::future::join_all;
use serde_json::Value;
use tokio::time::timeout;

use super::{now_ms, resources::Transition, BrowserSessionRecord, OpenskyState, Resource};
use crate::agent_turn::cancel_desktop_session;

const REPLY_LIMIT: Duration = Duration::from_secs(4);
const CLEANUP_LIMIT: Duration = Duration::from_secs(30);

struct StopWork {
    recordings: Vec<(String, String)>,
    browsers: Vec<BrowserSessionRecord>,
    sessions: Vec<String>,
    _closing: Vec<Transition>,
}

fn aggregate(results: Vec<Outcome>) -> Outcome {
    if results.is_empty() {
        Outcome::NotActive
    } else if results.contains(&Outcome::Failed) {
        Outcome::Failed
    } else if results.iter().all(|r| *r == Outcome::Confirmed) {
        Outcome::Confirmed
    } else {
        Outcome::Unconfirmed
    }
}

fn complete(receipt: &Receipt) -> bool {
    receipt.modifiers == Outcome::Confirmed
        && [
            receipt.voice,
            receipt.recording,
            receipt.browser,
            receipt.agent,
        ]
        .iter()
        .all(|r| matches!(r, Outcome::Confirmed | Outcome::NotActive))
}

impl OpenskyState {
    fn interrupt(
        &self,
        principal: &PrincipalContext,
        scope: Scope,
        request_id: String,
    ) -> (Receipt, StopWork) {
        let tenant = &principal.tenant_id;
        let global = scope == Scope::Desktop;
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.cancel_epoch = st.cancel_epoch.saturating_add(1);
        let epoch = st.cancel_epoch;
        st.active = false;
        st.mode = "idle".into();
        st.badges = None;
        st.control_refs.clear();

        let mut recordings: Vec<_> = if global {
            for (_, (_, timer)) in st.recording_timers.drain() {
                timer.abort();
            }
            st.active_workflows.clear();
            st.lessons.clear();
            st.zoom_crops.clear();
            st.active_recordings.drain().collect()
        } else {
            if let Some((_, timer)) = st.recording_timers.remove(tenant) {
                timer.abort();
            }
            st.active_workflows.remove(tenant);
            st.lessons.remove(tenant);
            let prefixes = ["session", "local", "workflow"].map(|kind| format!("{kind}:{tenant}:"));
            st.zoom_crops
                .retain(|key, _| !prefixes.iter().any(|p| key.starts_with(p)));
            st.active_recordings
                .remove_entry(tenant)
                .into_iter()
                .collect()
        };
        let count = recordings.len();
        recordings.retain(|(_, id)| st.stopping_recordings.insert(id.clone()));
        let browsers: Vec<_> = if global {
            st.browser_sessions.drain().collect()
        } else {
            st.browser_sessions
                .remove_entry(tenant)
                .into_iter()
                .collect()
        };
        // Only cancel in-flight Opensky turns, never a later unrelated turn
        // in a remembered chat session.
        let sessions = st
            .session_turn_scopes
            .values()
            .filter(|turn| global || (turn.tenant == *tenant && turn.user == principal.user_id))
            .map(|turn| turn.session.clone())
            .collect();

        // A previous cleanup or a native start without an ID is still in flight.
        let pending = |resource| {
            st.resource_calls
                .keys()
                .any(|(tid, kind)| (global || tid == tenant) && *kind == resource)
        };
        let pending_recording = pending(Resource::Recording);
        let pending_browser = pending(Resource::Browser);
        let mut closing = Vec::new();
        for (tid, _) in &recordings {
            closing.push(self.track_transition(&mut st, tid, Resource::Recording));
        }
        for (tid, _) in &browsers {
            closing.push(self.track_transition(&mut st, tid, Resource::Browser));
        }
        let receipt = Receipt {
            request_id,
            epoch,
            scope,
            modifiers: Outcome::Pending,
            voice: Outcome::Pending,
            recording: if recordings.len() != count || pending_recording {
                Outcome::Unconfirmed
            } else if recordings.is_empty() {
                Outcome::NotActive
            } else {
                Outcome::Pending
            },
            browser: if pending_browser {
                Outcome::Unconfirmed
            } else if browsers.is_empty() {
                Outcome::NotActive
            } else {
                Outcome::Pending
            },
            agent: Outcome::Pending,
        };
        st.last_stops.insert(tenant.clone(), receipt.clone());
        st.updated_at_ms = now_ms();
        drop(st);
        self.cancel_epoch_tx.send_if_modified(|v| {
            if epoch <= *v {
                return false;
            }
            *v = epoch;
            true
        });
        (
            receipt,
            StopWork {
                recordings,
                browsers: browsers.into_iter().map(|(_, b)| b).collect(),
                sessions,
                _closing: closing,
            },
        )
    }

    pub async fn emergency_stop(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request_id: String,
    ) -> OpenskyStopResponse {
        self.run_stop(principal, Scope::Tenant, request_id).await
    }

    pub async fn emergency_stop_all(self: &Arc<Self>, principal: &PrincipalContext) {
        let result = self
            .run_stop(principal, Scope::Desktop, uuid::Uuid::new_v4().to_string())
            .await;
        if !result.stopped
            && result
                .receipt
                .is_some_and(|r| self.cancel_epoch() == r.epoch)
        {
            crate::hud::publish_hud_note(
                self,
                principal,
                "trouble",
                Some("STOP_UNCONFIRMED"),
                "Opensky stop result unconfirmed. Check the desktop before continuing.",
                false,
            )
            .await;
        }
    }

    async fn run_stop(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        scope: Scope,
        request_id: String,
    ) -> OpenskyStopResponse {
        let (receipt, work) = self.interrupt(principal, scope, request_id);
        let state = Arc::clone(self);
        let actor = principal.clone();
        let epoch = receipt.epoch;
        let cleanup = tokio::spawn(async move {
            state.cleanup_stop(&actor, scope, epoch, work).await;
        });
        // Dropping the join handle detaches the task, retaining the read-only
        // receipt for a later /status request.
        let _ = timeout(REPLY_LIMIT, cleanup).await;
        let status = self.status_snapshot_for_tenant(&principal.tenant_id);
        let current = status.last_stop.as_ref().filter(|r| r.epoch == epoch);
        let stopped = current.is_some_and(complete);
        OpenskyStopResponse {
            stopped,
            receipt: Some(current.cloned().unwrap_or(receipt)),
            status: Some(status),
            error: (!stopped).then(|| "STOP_UNCONFIRMED".into()),
        }
    }

    async fn cleanup_stop(
        &self,
        principal: &PrincipalContext,
        scope: Scope,
        epoch: u64,
        work: StopWork,
    ) {
        let tenant = principal.tenant_id.as_str();
        let voice_scope = (scope == Scope::Tenant).then_some(tenant);
        let release = async {
            match self
                .host
                .desktop_input_call(principal, DesktopInputRequest::ReleaseAll)
                .await
            {
                Ok(r) if r.ok && r.data.get("released").and_then(Value::as_bool) == Some(true) => {
                    Outcome::Confirmed
                }
                Ok(r) if r.ok => Outcome::Unconfirmed,
                _ => Outcome::Failed,
            }
        };
        let agents = async {
            aggregate(
                join_all(
                    work.sessions
                        .iter()
                        .map(|sid| cancel_desktop_session(self, principal, sid)),
                )
                .await,
            )
        };
        let recordings = async {
            aggregate(
                join_all(
                    work.recordings
                        .iter()
                        .map(|(tid, id)| self.finalize_stop_recording(principal, tid, id)),
                )
                .await,
            )
        };
        let browsers = async {
            aggregate(
                join_all(work.browsers.into_iter().map(|browser| async move {
                    let id = browser.session_id;
                    let close = DesktopBrowserRequest::Close {
                        session_id: id.clone(),
                    };
                    match self.host.desktop_browser_call(principal, close).await {
                        Ok(r)
                            if r.ok
                                && r.data.get("closed").and_then(Value::as_bool) == Some(true)
                                && r.data.get("session_id").and_then(Value::as_str)
                                    == Some(&id) =>
                        {
                            Outcome::Confirmed
                        }
                        Ok(r) if r.ok => Outcome::Unconfirmed,
                        _ => Outcome::Failed,
                    }
                }))
                .await,
            )
        };
        tokio::join!(
            biased;
            self.track_step(tenant, epoch, release, |r| &mut r.modifiers),
            self.track_step(tenant, epoch, self.voice.stop_with_receipt(self, voice_scope), |r| &mut r.voice),
            self.track_step(tenant, epoch, agents, |r| &mut r.agent),
            self.track_step(tenant, epoch, browsers, |r| &mut r.browser),
            self.track_step(tenant, epoch, recordings, |r| &mut r.recording),
            async { let _ = timeout(REPLY_LIMIT, self.clear_surfaces(principal, scope, epoch)).await; },
        );
        if scope == Scope::Desktop {
            self.broadcast_global_status();
        } else {
            self.broadcast_status_for_tenant(tenant);
        }
    }

    async fn track_step(
        &self,
        tenant: &str,
        epoch: u64,
        step: impl std::future::Future<Output = Outcome>,
        field: fn(&mut Receipt) -> &mut Outcome,
    ) {
        let outcome = timeout(CLEANUP_LIMIT, step)
            .await
            .unwrap_or(Outcome::Unconfirmed);
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(receipt) = st.last_stops.get_mut(tenant).filter(|r| r.epoch == epoch) {
            let result = field(receipt);
            if *result != Outcome::Unconfirmed || outcome == Outcome::Failed {
                *result = outcome;
            }
            st.updated_at_ms = now_ms();
        }
    }

    pub(crate) async fn finalize_stop_recording(
        &self,
        principal: &PrincipalContext,
        tenant: &str,
        id: &str,
    ) -> Outcome {
        let request = DesktopInspectRequest::RecordStop {
            recording_id: id.to_owned(),
        };
        let response = timeout(
            Duration::from_secs(20),
            self.host.desktop_inspect_call(principal, request),
        )
        .await;
        let path = match &response {
            Ok(Ok(r)) if r.ok => r
                .data
                .get("output_path")
                .and_then(Value::as_str)
                .filter(|p| crate::recordings::is_supported_recording_path(p))
                .map(str::to_owned),
            _ => None,
        };
        let saved = path.is_some();
        self.complete_recording(
            tenant,
            id,
            now_ms(),
            path,
            Some(if saved { "completed" } else { "failed" }),
            true,
        );
        if response.is_err() {
            Outcome::Unconfirmed
        } else if saved && crate::recordings::persist_recording_by_id(self, tenant, id).await {
            Outcome::Confirmed
        } else {
            Outcome::Failed
        }
    }

    async fn clear_surfaces(&self, principal: &PrincipalContext, scope: Scope, epoch: u64) {
        if self.cancel_epoch() != epoch {
            return;
        }
        let _ = self
            .host
            .desktop_surface_call(
                principal,
                DesktopSurfaceRequest::OverlayClear { mark_id: None },
            )
            .await;
        if self.cancel_epoch() != epoch {
            return;
        }
        let _ = self
            .host
            .desktop_surface_call(
                principal,
                DesktopSurfaceRequest::SetTrayStatus {
                    status: "idle".into(),
                    tooltip: Some("Opensky Desktop Assistant (Idle)".into()),
                },
            )
            .await;
        if self.cancel_epoch() != epoch {
            return;
        }
        crate::hud::publish_hud_state(self, principal).await;
        crate::hud::publish_hud_transcript(self, principal, "assistant", "", true, true).await;
        self.sync_hotkeys_now().await;
        let cleared = OpenskyStreamEvent::BadgesUpdated { badges: Vec::new() };
        if self.cancel_epoch() != epoch {
            return;
        }
        if scope == Scope::Desktop {
            self.emit_sse_global(cleared);
        } else {
            self.emit_sse_for_tenant(&principal.tenant_id, cleared);
        }
    }
}
