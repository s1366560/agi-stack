//! Bridge between a pre-dispatch desktop permission stop and the original
//! Agent operation. Only confirmation may inspect the target again.
use agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID;
use agistack_runtime::{EventEnvelope, PrincipalContext, RuntimeResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::plugin::OpenskyState;
use crate::sharing::usable;
use crate::workflows::checkpoint::foreground;

fn session_prefix(session_id: &str) -> String {
    format!(
        "opensky:agent-wait:{:x}:",
        Sha256::digest(session_id.as_bytes())
    )
}

fn wait_prefix(session: &str, id: &Value) -> Option<String> {
    let id = Uuid::parse_str(id.as_str()?).ok()?;
    (id.get_version_num() == 4).then(|| format!("{}{id}:", session_prefix(session)))
}

pub(crate) async fn clear_session(state: &OpenskyState, tenant: &str, session: &str) {
    if let Ok(keys) = state
        .host()
        .storage_list(tenant, &session_prefix(session))
        .await
    {
        for key in keys {
            let _ = state.host().storage_delete(tenant, &key).await;
        }
    }
}

async fn target(state: &OpenskyState, principal: &PrincipalContext) -> Option<String> {
    let fg = foreground(state, principal).await?;
    let scope = (
        fg,
        state.locked_window_id(),
        state.selected_display_id(),
        state.window_only_enabled(),
    );
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&scope).ok()?)
    ))
}

pub(crate) async fn pause(
    state: &OpenskyState,
    env: &EventEnvelope,
    session_id: &str,
    message: &str,
) -> RuntimeResult<Value> {
    let permission = message
        .strip_prefix("DESKTOP_PERMISSION_REQUIRED:")
        .unwrap_or_default();
    let unavailable = || {
        env.reject_tool(
            "Desktop permission required. Could not preserve the original target for resumption.",
        )
    };
    if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID
        || !state.host().is_current()
        || !state.has_sharing_controls()
    {
        return Err(unavailable());
    }
    let prefix = wait_prefix(session_id, &env.payload["permission_id"]).ok_or_else(unavailable)?;
    let target = target(state, &env.to_principal())
        .await
        .ok_or_else(unavailable)?;
    let checkpoint = json!({"target":target,"permission":permission});
    if !append_unique(state, env, &prefix, "target", checkpoint).await {
        return Err(unavailable());
    }
    Err(env.reject_tool(message))
}

// The Host resolves the append under a single KV write lock across plugin
// generations. A competing caller receives the winning nonce, never its own.
async fn append_unique(
    state: &OpenskyState,
    env: &EventEnvelope,
    prefix: &str,
    item: &str,
    mut value: Value,
) -> bool {
    value["nonce"] = json!(Uuid::new_v4().to_string());
    state
        .host()
        .storage_append_once(&env.tenant_id, prefix, item, value.clone())
        .await
        .is_ok_and(|stored| stored == value)
}

async fn confirm_target(state: &OpenskyState, env: &EventEnvelope, permission: &str) -> bool {
    let Some(sid) = env.payload["session_id"].as_str() else {
        return false;
    };
    let Some(prefix) = wait_prefix(sid, &env.payload["target"]["permission_id"]) else {
        return false;
    };
    let Ok(keys) = state.host().storage_list(&env.tenant_id, &prefix).await else {
        return false;
    };
    let [key] = keys.as_slice() else {
        return false;
    };
    let Ok(Some(saved)) = state.host().storage_get(&env.tenant_id, key).await else {
        return false;
    };
    // The Agent journal reserves one successor per parent revision. Keep
    // this check read-only so a crash before reservation can be retried,
    // including a fresh validation of the permission and target.
    saved["permission"] == permission
        && saved["target"].is_string()
        && target(state, &env.to_principal()).await.as_deref() == saved["target"].as_str()
        && state.host().is_current()
}

pub(crate) async fn check(state: &OpenskyState, env: &EventEnvelope) -> Value {
    if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID || !state.host().is_current() {
        return json!({"enabled":false,"epoch":"","ready":false});
    }
    let requested = env.payload.get("permission").and_then(Value::as_str);
    if requested.is_some() && env.caller_auth_method != "local_ipc" {
        return json!({"enabled":false,"epoch":"","ready":false});
    }
    let ready = if let Some(permission) = requested {
        let cancel_epoch = state.cancel_epoch();
        let data = state
            .refresh_permissions(&env.to_principal())
            .await
            .unwrap_or_default();
        let p = &data["driver"]["permissions"];
        let sharing_epoch = state.sharing.epoch();
        let granted = match permission {
            "screen_recording" => {
                usable(&p["screen"])
                    && sharing_epoch.is_some()
                    && (!state.window_only_enabled() || state.locked_window_id().is_some())
            }
            "accessibility" => usable(&p["accessibility"]) && p.get("input").is_none_or(usable),
            "microphone" => usable(&p["microphone"]),
            _ => false,
        };
        // Foreground inspection can suspend while sharing is stopped or an
        // emergency stop is issued. Never approve against the previous gate.
        granted
            && (env.payload["confirm"] != true || confirm_target(state, env, permission).await)
            && state.cancel_epoch() == cancel_epoch
            && (permission != "screen_recording" || state.sharing.epoch() == sharing_epoch)
    } else {
        false
    };
    let epoch = state.sharing.epoch();
    let mut response = json!({ "enabled": epoch.is_some() && state.host().is_current(),
                "epoch": epoch.unwrap_or_default() });
    if requested.is_some() {
        response["ready"] = json!(ready && state.host().is_current());
    }
    response
}
