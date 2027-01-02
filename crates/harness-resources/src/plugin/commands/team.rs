//! Control a bound attempt without accepting a model prompt, preset, backend
//! or effective permissions from the guest or renderer.
use super::*;
use agistack_contracts::automation::{TeamAction, TeamActionRequest};
use agistack_harness::HarnessRuntime;
use agistack_plugin_sdk::native::EventEnvelope;

pub(super) async fn control(
    rt: &Arc<HarnessRuntime>,
    host: &ScopedHostApi,
    env: &EventEnvelope,
) -> RuntimeResult<Value> {
    let unavailable = || RuntimeError::Other("TEAM_TASK_CHANGED".into());
    let req: TeamActionRequest =
        serde_json::from_value(env.payload["team_control"].clone()).map_err(|_| unavailable())?;
    let expected_topic = match req.action {
        TeamAction::Inspect => TOPIC_AGENT_SUBAGENT_LIST,
        TeamAction::Retry => TOPIC_AGENT_SUBAGENT_SPAWN,
        TeamAction::Cancel => TOPIC_AGENT_SUBAGENT_CANCEL,
    };
    if env.source_plugin != "agistack.subagent-team"
        || env.topic != expected_topic
        || env.caller_auth_method == "session_tool"
        || env.payload.get("private").is_some()
        || req.owner_id.is_empty()
        || req.task_id.is_empty()
        || req.revision == 0
    {
        return Err(unavailable());
    }
    let who = env.to_principal();
    let authorized = || {
        host.check_principal_permission(&who, "agistack.agent-runtime:read")
            .is_ok()
            && host
                .check_principal_permission(&who, "agistack.agent-runtime:write")
                .is_ok()
            && (req.action != TeamAction::Retry
                || host.require_capability(&who.tenant_id, "llm:use").is_ok())
    };
    if !authorized() {
        return Err(unavailable());
    }
    let tenant = authorize_existing_session(
        rt,
        &req.session_id,
        &env.tenant_id,
        env.caller_superadmin,
        None,
    )
    .await
    .map_err(|e| e.into_runtime_error())?;
    if tenant != env.tenant_id {
        return Err(unavailable());
    }
    let mut receipt = rt
        .control_team_task(&tenant, &req, authorized)
        .await
        .map_err(|_| unavailable())?;
    if !authorized() {
        return Err(unavailable());
    }
    receipt.can_retry &= host.require_capability(&tenant, "llm:use").is_ok();
    Ok(json!(receipt))
}
