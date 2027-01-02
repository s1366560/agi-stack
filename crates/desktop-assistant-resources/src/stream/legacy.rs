//! V2-only broadcast stream for frozen service contracts.
use crate::{plugin::OpenskyState, routes::PERM_USE};
use agistack_opensky_contracts::OpenskyStreamEvent;
use agistack_runtime::{
    format_sse_frame, PluginBodyStream, PluginHttpResponse, PrincipalContext, ScopedHostApi,
};
use std::{sync::Arc, time::Duration};
use tokio::sync::broadcast::error::RecvError;
fn sse_event_name(event: &OpenskyStreamEvent) -> &'static str {
    match event {
        OpenskyStreamEvent::Status { .. } => "status",
        OpenskyStreamEvent::Note { .. } => "note",
        OpenskyStreamEvent::Transcript { .. } => "transcript",
        OpenskyStreamEvent::VoiceLevel { .. } => "voice_level",
        OpenskyStreamEvent::ActionProposed { .. } => "action_proposed",
        OpenskyStreamEvent::ActionCompleted { .. } => "action_completed",
        OpenskyStreamEvent::ConsentRequired { .. } => "consent_required",
        OpenskyStreamEvent::ConsentResolved { .. } => "consent_resolved",
        OpenskyStreamEvent::BadgesUpdated { .. } => "badges_updated",
        OpenskyStreamEvent::WorkflowProgress { .. } => "workflow_progress",
        OpenskyStreamEvent::Error { .. } => "error",
    }
}

pub(crate) fn open(
    api: ScopedHostApi,
    st: Arc<OpenskyState>,
    principal: PrincipalContext,
) -> PluginHttpResponse {
    let rx = st.subscribe_sse();
    let stream: PluginBodyStream = Box::pin(futures::stream::unfold(
        (false, 0u64, rx),
        move |(initial_sent, seq, mut rx)| {
            let st = Arc::clone(&st);
            let api = api.clone();
            let principal = principal.clone();
            async move {
                if !api.is_current()
                    || api
                        .check_principal_permission(&principal, PERM_USE)
                        .is_err()
                {
                    return None;
                }
                if !initial_sent {
                    let ev = OpenskyStreamEvent::Status {
                        status: st.status_snapshot_for_tenant(&principal.tenant_id),
                    };
                    let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                    let frame = format_sse_frame(Some("status"), Some("0"), &data);
                    return Some((Ok(frame), (true, 1, rx)));
                }
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                loop {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Ok(env)) => {
                            if !api.is_current()
                                || api
                                    .check_principal_permission(&principal, PERM_USE)
                                    .is_err()
                            {
                                return None;
                            }
                            if env
                                .tenant_id
                                .as_deref()
                                .is_some_and(|tid| tid != principal.tenant_id)
                            {
                                continue;
                            }
                            let ev = match (&env.tenant_id, env.event) {
                                (None, OpenskyStreamEvent::Status { .. }) => {
                                    OpenskyStreamEvent::Status {
                                        status: st.status_snapshot_for_tenant(&principal.tenant_id),
                                    }
                                }
                                (_, other) => other,
                            };
                            let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                            let id_str = seq.to_string();
                            let frame =
                                format_sse_frame(Some(sse_event_name(&ev)), Some(&id_str), &data);
                            return Some((Ok(frame), (true, seq.saturating_add(1), rx)));
                        }
                        Ok(Err(RecvError::Lagged(_))) => {
                            let ev = OpenskyStreamEvent::Status {
                                status: st.status_snapshot_for_tenant(&principal.tenant_id),
                            };
                            let data = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                            let id_str = seq.to_string();
                            let frame = format_sse_frame(Some("status"), Some(&id_str), &data);
                            return Some((Ok(frame), (true, seq.saturating_add(1), rx)));
                        }
                        Ok(Err(RecvError::Closed)) => return None,
                        Err(_) => {
                            return Some((Ok(b": keepalive\n\n".to_vec()), (true, seq, rx)));
                        }
                    }
                }
            }
        },
    ));
    PluginHttpResponse::sse(stream)
}
