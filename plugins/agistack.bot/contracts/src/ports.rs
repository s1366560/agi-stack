//! Caller and tenant checks shared by providers of the Bot event protocol.
use agistack_plugin_sdk::native::{
    EventEnvelope, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi,
};
use serde_json::Value;

pub use super::*;

// A saved grant list from before the Bot integration may intentionally omit
// these handlers. Keep existing provider functionality, never widen grants.
pub fn enabled(host: &ScopedHostApi, topics: &[&str]) -> bool {
    topics.iter().all(|topic| {
        host.require_capability("default", &format!("event:handle:{topic}"))
            .is_ok()
    })
}

pub fn mcp_eligible(host: &ScopedHostApi, principal: &PrincipalContext) -> bool {
    principal.tenant_id == "default"
        && if host.runtime_profile().eq_ignore_ascii_case("cloud") {
            principal.is_platform_superadmin()
        } else {
            matches!(principal.role.as_str(), "owner" | "admin")
        }
}

pub fn mcp_enabled(host: &ScopedHostApi, principal: &PrincipalContext) -> bool {
    mcp_eligible(host, principal)
        && host
            .check_principal_permission(principal, MCP_GRANT)
            .is_ok()
}

pub fn error(reason: &str) -> RuntimeError {
    RuntimeError::Other(reason.into())
}

fn from_bot(env: &EventEnvelope) -> bool {
    env.source_plugin == "agistack.bot" && env.payload.get("principal").is_none()
}

pub fn principal(env: &EventEnvelope) -> RuntimeResult<PrincipalContext> {
    let actor = env.to_principal();
    if !from_bot(env)
        || actor.tenant_id.is_empty()
        || actor.user_id.is_empty()
        || matches!(
            env.caller_auth_method.as_str(),
            "" | "none" | "system" | "anonymous"
        )
    {
        return Err(error("Invalid Bot event source or principal"));
    }
    Ok(actor)
}

// A nested worker tick and host.task each reconstruct IPC as "system".
// An envelope by itself is insufficient. Only the original, authenticated
// desktop execution can attest that the nested caller is still its owner.
fn nested_owner(env: &EventEnvelope, origin: PrincipalContext) -> RuntimeResult<PrincipalContext> {
    let owner = PrincipalContext::local_desktop();
    if !from_bot(env)
        || env.caller_auth_method != "system"
        || !env.caller_superadmin
        || origin.auth_method != owner.auth_method
        || origin.tenant_id != owner.tenant_id
        || origin.user_id != owner.user_id
        || origin.role != owner.role
        || env.tenant_id != origin.tenant_id
        || env.user_id != origin.user_id
        || env.caller_role != origin.role
    {
        return Err(error("Invalid nested Bot owner"));
    }
    Ok(origin)
}

pub fn authorize(host: &ScopedHostApi, env: &EventEnvelope, permission: &str) -> RuntimeResult<()> {
    authorized_principal(host, env, permission).map(drop)
}

/// Resolve the authenticated actor once. Nested desktop ticks carry a system
/// principal on the wire, so callers must use the verified execution origin.
pub fn authorized_principal(
    host: &ScopedHostApi,
    env: &EventEnvelope,
    permission: &str,
) -> RuntimeResult<PrincipalContext> {
    let actor = if env.caller_auth_method == "system"
        && !host.runtime_profile().eq_ignore_ascii_case("cloud")
    {
        let origin = host
            .execution_principal()
            .ok_or_else(|| error("Missing Bot execution"))?;
        let actor = nested_owner(env, origin)?;
        host.verify_execution_identity(&actor)?;
        actor
    } else {
        principal(env)?
    };
    host.require_capability(&actor.tenant_id, &format!("event:handle:{}", env.topic))?;
    if permission == MCP_GRANT && !mcp_enabled(host, &actor) {
        return Err(error("No tools configured for this tenant"));
    }
    host.check_principal_permission(&actor, permission)?;
    Ok(actor)
}

pub fn text<'a>(value: &'a Value, key: &str) -> RuntimeResult<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RuntimeError::Other(format!("Missing {key}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_local_events_require_the_original_authenticated_execution() {
        let owner = PrincipalContext::local_desktop();
        let tick = EventEnvelope::new("bot.worker.tick.v1", "agistack.bot", &owner, json!({}));
        let event = EventEnvelope::new(MODELS, "agistack.bot", &tick.to_principal(), json!({}));
        assert_eq!(event.caller_auth_method, "system");
        assert!(principal(&event).is_err());
        assert_eq!(nested_owner(&event, owner.clone()).unwrap(), owner);
        assert!(nested_owner(&event, tick.to_principal()).is_err());
        for change in [
            |e: &mut EventEnvelope| e.caller_superadmin = false,
            |e: &mut EventEnvelope| e.caller_role = "member".into(),
            |e: &mut EventEnvelope| e.user_id = "other".into(),
            |e: &mut EventEnvelope| e.tenant_id = "other".into(),
            |e: &mut EventEnvelope| e.source_plugin = "another".into(),
            |e: &mut EventEnvelope| e.payload["principal"] = json!({"role":"owner"}),
        ] {
            let mut forged = event.clone();
            change(&mut forged);
            assert!(nested_owner(&forged, owner.clone()).is_err());
        }
        let mut wrong = owner;
        wrong.user_id = "other".into();
        assert!(nested_owner(&event, wrong).is_err());
    }

    #[test]
    fn rejects_mismatched_identity_and_source() {
        let owner = PrincipalContext::local_desktop();
        let mut env = EventEnvelope::new("tools.bot.root", "agistack.bot", &owner, json!({}));
        assert_eq!(principal(&env).unwrap(), env.to_principal());
        env.payload["principal"] = json!({"role":"superadmin"});
        assert!(principal(&env).is_err());
        env.payload = json!({});
        env.user_id.clear();
        assert!(principal(&env).is_err());
        env.user_id = owner.user_id;
        env.source_plugin = "another".into();
        assert!(principal(&env).is_err());
    }
}
