//! Zero-privilege `agistack.opensky` in-host plugin, EventBus tool
//! advertisement/invocation, model/realtime rebind subscriptions, and
//! publication-gated OS hotkey/Tray binding.

use std::sync::Arc;

use agistack_agent_runtime_contracts::{tool_invoke_topic, TOPIC_AGENT_SESSION_DELETED};
use agistack_opensky_contracts::{OPENSKY_PLUGIN_ID, TOOL_DESKTOP};
use agistack_plugin_sdk::native::{PrincipalContext, RuntimeResult, ScopedHostApi};
use agistack_runtime::DesktopSurfaceRequest;
use agistack_skills_rules_contracts::TOPIC_SKILLS_REGISTER_RUNTIME;

use serde_json::Value;

mod state;
pub(crate) use state::{Resource, TenantSseEnvelope};

pub use agistack_opensky_contracts::OPENSKY_PLUGIN_ID as PLUGIN_ID;
pub use state::{
    ActiveEscapeGuard, BrowserSessionRecord, OpenskyImageStore, OpenskyState, RecordingStopClaim,
    HOTKEY_TOGGLE_BAR_ID,
};

use crate::guard::execute_desktop_tool;
use crate::routes;

const TOPIC_LLM_MODEL_REBOUND: &str = "llm.model.rebound";
const TOPIC_LLM_REALTIME_REBOUND: &str = "llm.realtime.rebound";
const TOPIC_HOST_PLUGIN_ACTIVATED: &str = "host.plugin.activated";
const TOPIC_DESKTOP_SURFACE_HOTKEY: &str = "desktop.surface.hotkey";
const TOPIC_DESKTOP_SURFACE_TRAY_ASK: &str = "desktop.surface.tray_ask";
const TOPIC_DESKTOP_SURFACE_VOICE_CONTROL: &str = "desktop.surface.voice_control";
const TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED: &str = "desktop.surface.prompt_submitted";
const TOPIC_DESKTOP_EPOCH_BUMPED: &str = "desktop.epoch.bumped";

fn matches_current_instance(api: &ScopedHostApi, payload: &Value) -> bool {
    if !api.is_current() {
        return false;
    }
    if let Some(pid) = payload.get("plugin_id").and_then(Value::as_str) {
        if pid != OPENSKY_PLUGIN_ID {
            return false;
        }
    }
    if let Some(gen) = payload.get("generation").and_then(Value::as_u64) {
        if gen != api.generation() {
            return false;
        }
    }
    true
}

async fn register_opensky_runtime_skill(state: &OpenskyState) {
    let _ = state
        .host()
        .events_request(
            &PrincipalContext::system(),
            TOPIC_SKILLS_REGISTER_RUNTIME,
            state.presentation.skill.clone(),
        )
        .await;
}

pub(crate) fn attach(
    host: &ScopedHostApi,
    images: Option<OpenskyImageStore>,
    presentation: crate::policies::Presentation,
) -> RuntimeResult<()> {
    let mut state = OpenskyState::new(host.clone(), images);
    state.presentation = presentation;
    attach_state(host, Arc::new(state))
}

#[cfg(feature = "legacy")]
pub fn attach_legacy(
    host: &ScopedHostApi,
    images: Option<OpenskyImageStore>,
    policy: fn(&str, Value) -> Option<Value>,
) -> RuntimeResult<()> {
    let mut state = OpenskyState::new(host.clone(), images);
    state.legacy_policy = Some(policy);
    state.presentation = crate::policies::Presentation::parse(
        policy("opensky.presentation", Value::Null).unwrap_or_default(),
    )?;
    attach_state(host, Arc::new(state))
}

fn attach_state(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        host.on_settings_change(move |val| {
            let hotkey_changed = st.apply_settings(val);
            if st.host().is_current() && st.host().runtime_profile() == "desktop" {
                if hotkey_changed {
                    st.spawn_sync_hotkeys();
                }
                crate::hud::spawn_publish_hud_state(&st);
            }
        });
    }

    // 1. Register HTTP & SSE routes declared in agistack-plugin.toml.
    routes::register_routes(host, Arc::clone(&state))?;

    if host.runtime_profile() != "desktop" {
        return Ok(());
    }

    if state.has_sharing_controls() {
        let st = Arc::clone(&state);
        host.events_handle(
            "opensky.sharing.check",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move { Ok(crate::permission_wait::check(&st, &env).await) })
            }),
        )?;
    }

    // 3. Handle `tools.invoke.desktop`.
    {
        let st = Arc::clone(&state);
        host.events_handle(
            tool_invoke_topic(TOOL_DESKTOP),
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move { execute_desktop_tool(&st, &env).await })
            }),
        )?;
    }

    // 4. Subscribe to `llm.model.rebound` and `llm.realtime.rebound` ->
    //    reset reviewMode (never -> matters) and shareControls (-> false).
    {
        let st = Arc::clone(&state);
        host.events_subscribe(
            TOPIC_LLM_MODEL_REBOUND,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move {
                    st.sharing.invalidate();
                    st.handle_model_rebind(false, &env.payload);
                    crate::hud::publish_hud_state(&st, &PrincipalContext::local_desktop()).await;
                })
            }),
        )?;
    }
    {
        let st = Arc::clone(&state);
        host.events_subscribe(
            TOPIC_LLM_REALTIME_REBOUND,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move {
                    st.voice().bump_rebind_epoch();
                    st.voice().stop_all(&st).await;
                    st.sharing.invalidate();
                    st.handle_model_rebind(true, &env.payload);
                    crate::hud::publish_hud_state(&st, &PrincipalContext::local_desktop()).await;
                })
            }),
        )?;
    }

    // Stop any active live voice session cleanly on plugin unload/reload/disable
    // so background tasks release Arc<OpenskyState> and microphone handles immediately.
    {
        let st = Arc::clone(&state);
        host.on_dispose_async(move || async move {
            st.sharing.invalidate();
            st.voice().bump_rebind_epoch();
            st.voice().stop_all(&st).await;
        });
    }

    // 5. Subscribe to `agent.session.deleted` -> release tenant-scoped session mappings & zoom budgets.
    {
        let st = Arc::clone(&state);
        host.events_subscribe(
            TOPIC_AGENT_SESSION_DELETED,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move {
                    let tenant_ok = env
                        .payload
                        .get("tenant_id")
                        .and_then(Value::as_str)
                        .is_none_or(|t| t == env.tenant_id);
                    if tenant_ok {
                        if let Some(sid) = env.payload.get("session_id").and_then(Value::as_str) {
                            st.handle_session_deleted(&env.tenant_id, sid);
                            if env.source_plugin
                                == agistack_agent_runtime_contracts::AGENT_RUNTIME_PLUGIN_ID
                            {
                                crate::permission_wait::clear_session(&st, &env.tenant_id, sid)
                                    .await;
                            }
                        }
                    }
                })
            }),
        )?;
    }

    // 6. Subscribe to `host.plugin.activated` -> re-register runtime skill when skills-rules mounts.
    {
        let st = Arc::clone(&state);
        host.events_subscribe(
            TOPIC_HOST_PLUGIN_ACTIVATED,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                Box::pin(async move {
                    if env.payload.get("plugin_id").and_then(Value::as_str)
                        == Some("agistack.skills-rules")
                    {
                        register_opensky_runtime_skill(&st).await;
                    }
                })
            }),
        )?;
    }

    // 7. Subscribe to generic Host desktop surface/epoch notifications so global invoke
    //    hotkey, Tray "Ask", and Escape/Tray Stop work end-to-end strictly on the current generation.
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.events_subscribe(
            TOPIC_DESKTOP_SURFACE_HOTKEY,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                let api = api.clone();
                Box::pin(async move {
                    if !matches_current_instance(&api, &env.payload) {
                        return;
                    }
                    if env.payload.get("id").and_then(Value::as_str) == Some(HOTKEY_TOGGLE_BAR_ID) {
                        let _ = st
                            .toggle_floating_bar(&PrincipalContext::local_desktop())
                            .await;
                    }
                })
            }),
        )?;
    }
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.events_subscribe(
            TOPIC_DESKTOP_SURFACE_TRAY_ASK,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                let api = api.clone();
                Box::pin(async move {
                    if !matches_current_instance(&api, &env.payload) {
                        return;
                    }
                    let _ = st
                        .open_floating_bar(&PrincipalContext::local_desktop())
                        .await;
                })
            }),
        )?;
    }
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.events_subscribe(
            TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                let api = api.clone();
                Box::pin(async move {
                    if !matches_current_instance(&api, &env.payload) {
                        return;
                    }
                    if env.source_plugin != "host" {
                        return;
                    }
                    // Only a current, host-authenticated companion click may
                    // re-enable a persisted opt-out.
                    if matches!(
                        env.payload["action"].as_str(),
                        Some("start" | "toggle" | "start_sharing" | "stop_sharing")
                    ) && (env.payload["plugin_id"] != OPENSKY_PLUGIN_ID
                        || env.payload["generation"].as_u64() != Some(api.generation()))
                    {
                        return;
                    }
                    crate::hud::handle_voice_control_event(&st, &env.payload).await;
                })
            }),
        )?;
    }
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.events_subscribe(
            TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                let api = api.clone();
                Box::pin(async move {
                    if !matches_current_instance(&api, &env.payload) {
                        return;
                    }
                    crate::hud::spawn_prompt_submitted_event(&st, &env.payload);
                })
            }),
        )?;
    }
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.events_subscribe(
            TOPIC_DESKTOP_EPOCH_BUMPED,
            "*",
            Arc::new(move |env| {
                let st = Arc::clone(&st);
                let api = api.clone();
                Box::pin(async move {
                    if !matches_current_instance(&api, &env.payload) {
                        return;
                    }
                    let reason = env
                        .payload
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if matches!(
                        reason,
                        "escape_hotkey"
                            | "tray_stop"
                            | "pill_stop"
                            | "double_escape"
                            | "companion_crashed"
                    ) {
                        st.emergency_stop_all(&PrincipalContext::local_desktop())
                            .await;
                    }
                })
            }),
        )?;
    }

    // 8. Bind ONLY the invoke hotkey (`opensky.toggle_bar`) and Tray strictly inside
    //    `host.on_published(...)` — never hijack bare `"Escape"` while idle!
    {
        let published_host = host.clone();
        let published_state = Arc::clone(&state);
        host.on_published(move || async move {
            let principal = PrincipalContext::local_desktop();
            // Load the opt-out before an activation can initiate any screen work.
            published_state.restore_sharing().await;
            let _ = published_state.refresh_permissions(&principal).await;
            let _ = published_state.status_snapshot_for_tenant(&principal.tenant_id);
            published_state.sync_hotkeys_now().await;
            let _ = published_host
                .desktop_surface_call(
                    &principal,
                    DesktopSurfaceRequest::SetTrayStatus {
                        status: "idle".into(),
                        tooltip: Some(published_state.presentation.tray.clone()),
                    },
                )
                .await;
            crate::hud::publish_hud_state(&published_state, &principal).await;
            register_opensky_runtime_skill(&published_state).await;
        })?;
    }

    Ok(())
}
