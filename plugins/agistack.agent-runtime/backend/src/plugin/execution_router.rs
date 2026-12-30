//! Shared execution-router bail helpers for `agistack.agent-runtime` HTTP and EventBus entrypoints.

use agistack_harness::event_contracts::{
    TOPIC_AGENT_EXECUTION_CONTROL, TOPIC_AGENT_EXECUTION_DISPATCH,
};
use agistack_plugin_sdk::native::{PrincipalContext, RuntimeResult, ScopedHostApi};
use serde_json::{json, Value};

pub(super) const ROUTING_CAPABILITIES: [&str; 2] = [
    "event:request:agent.execution.dispatch",
    "event:request:agent.execution.control",
];

// Pre-routing guests only support local execution. An actual denial for a
// declared operation must still propagate through the scoped API.
pub(super) fn local_only(scoped: &ScopedHostApi) -> bool {
    !scoped
        .manifest()
        .permissions
        .required
        .iter()
        .any(|cap| ROUTING_CAPABILITIES.contains(&cap.as_str()))
}

pub(super) struct BailDispatchInput<'a> {
    pub session_id: &'a str,
    pub tenant_id: &'a str,
    pub message: &'a str,
    pub preset_id: Option<&'a str>,
    pub attachment_ids: &'a [String],
    pub has_overrides: bool,
    pub has_inline_attachments: bool,
}

pub(super) async fn bail_dispatch(
    scoped: &ScopedHostApi,
    principal: &PrincipalContext,
    input: BailDispatchInput<'_>,
) -> RuntimeResult<Option<Value>> {
    if local_only(scoped) {
        return Ok(None);
    }
    let mut payload = json!({
        "session_id": input.session_id,
        "tenant_id": input.tenant_id,
        "message": input.message,
        "preset_id": input.preset_id,
        "attachment_ids": input.attachment_ids,
    });
    if input.has_overrides {
        payload["has_overrides"] = json!(true);
        payload["query_only"] = json!(true);
    }
    if input.has_inline_attachments {
        payload["has_inline_attachments"] = json!(true);
        payload["query_only"] = json!(true);
    }
    let bailed = scoped
        .events_bail(principal, TOPIC_AGENT_EXECUTION_DISPATCH, payload)
        .await?;
    if bailed.is_some() && (input.has_overrides || input.has_inline_attachments) {
        return Err(agistack_plugin_sdk::native::RuntimeError::Other(
            "unsupported remote request: turn overrides and inline attachments require local execution"
                .into(),
        ));
    }
    Ok(bailed)
}

pub(super) async fn bail_control(
    scoped: &ScopedHostApi,
    principal: &PrincipalContext,
    action: &str,
    session_id: &str,
    tenant_id: &str,
    message: Option<&str>,
) -> RuntimeResult<Option<Value>> {
    if local_only(scoped) {
        return Ok(None);
    }
    let mut payload = json!({
        "action": action,
        "session_id": session_id,
        "tenant_id": tenant_id,
    });
    if let Some(msg) = message {
        payload["message"] = Value::String(msg.to_string());
    }
    scoped
        .events_bail(principal, TOPIC_AGENT_EXECUTION_CONTROL, payload)
        .await
}

// Probing must not send task data or reserve an operation. A remote binding
// and an unavailable provider both disqualify host-local workspace actions.
fn route_probe(actor: &PrincipalContext, sid: &str) -> Value {
    json!({"session_id":sid,"tenant_id":actor.tenant_id,"query_only":true})
}

/// Only a confirmed local route may use this Host's model. An unavailable
/// remote, including an old router that cannot answer probes, must not.
pub(super) async fn session_model(
    host: &ScopedHostApi,
    actor: &PrincipalContext,
    sid: &str,
) -> RuntimeResult<Option<agistack_contracts::session::SessionModelStateDto>> {
    use agistack_contracts::session::SessionModelStateDto;
    use agistack_plugin_sdk::native::RuntimeError;

    if local_only(host) {
        return Ok(None);
    }
    let mut probe = route_probe(actor, sid);
    probe["view"] = json!("model");
    let Some(reply) = host
        .events_bail(actor, TOPIC_AGENT_EXECUTION_DISPATCH, probe)
        .await?
    else {
        return Ok(None);
    };
    serde_json::from_value::<SessionModelStateDto>(reply)
        .ok()
        .filter(|state| {
            state.target == "cloud"
                || state
                    .target
                    .strip_prefix("device:")
                    .is_some_and(|id| !id.is_empty())
        })
        .map(Some)
        .ok_or_else(|| RuntimeError::Other("invalid execution model response".into()))
}

pub(super) async fn confirmed_local(
    host: &ScopedHostApi,
    actor: &PrincipalContext,
    sid: &str,
) -> bool {
    !local_only(host)
        && matches!(
            host.events_bail(
                actor,
                TOPIC_AGENT_EXECUTION_DISPATCH,
                route_probe(actor, sid)
            )
            .await,
            Ok(None)
        )
}

#[cfg(test)]
mod local_tests {
    use super::*;
    #[test]
    fn local_probe_never_transmits_task_content_or_an_operation() {
        let mut p = PrincipalContext::anonymous("acme");
        p.user_id = "owner".into();
        let raw = route_probe(&p, "active-session");
        assert_eq!(
            raw,
            json!({"session_id":"active-session","tenant_id":"acme","query_only":true})
        );
    }
}
