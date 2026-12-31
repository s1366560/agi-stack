//! HTTP and SSE route handlers mounted strictly at `/api/v1/p/agistack.opensky/*`.

use std::sync::Arc;
use std::time::Duration;

use agistack_opensky_contracts::{
    OpenskyCommandRequest, OpenskyDeleteWorkflowRequest, OpenskyStopRequest, OpenskyStreamEvent,
    OpenskyVoiceActionRequest, OpenskyWorkflowRunRequest,
};
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpRequest, PluginHttpResponse, PrincipalContext, RuntimeResult,
    ScopedHostApi,
};
use agistack_runtime::{format_sse_frame, PluginBodyStream};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::commands::{execute_command, run_diagnostics};
use crate::learning;
use crate::plugin::OpenskyState;
use crate::workflows::{
    create_workflow, delete_workflow, get_workflow, list_workflows, run_workflow, update_workflow,
    workflow_error_json, CreateWorkflowInput, UpdateWorkflowInput,
};

mod desktop_env;

pub(super) const PERM_USE: &str = "agistack.opensky:use";
pub(super) const PERM_MANAGE: &str = "agistack.opensky:manage";

pub(super) fn err_resp(status: u16, code: &str, message: &str) -> PluginHttpResponse {
    PluginHttpResponse::json(status, &json!({ "error": code, "message": message }))
}

pub(super) fn require_perm(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    perm: &str,
) -> Option<PluginHttpResponse> {
    host.check_principal_permission(principal, perm)
        .err()
        .map(|_| err_resp(403, "FORBIDDEN", &format!("permission '{perm}' required")))
}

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

#[derive(Debug, Deserialize)]
struct StartLearningBody {
    name: String,
}

#[derive(Debug, Deserialize)]
struct SaveLearningBody {
    expected_revision: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    lines: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct ResizeBarBody {
    width: u32,
    height: u32,
}

const MIN_BAR_WIDTH: u32 = 240;
const MAX_BAR_WIDTH: u32 = 1600;
const MIN_BAR_HEIGHT: u32 = 48;
const MAX_BAR_HEIGHT: u32 = 900;

/// Registers all routes declared in `plugins/agistack.opensky/agistack-plugin.toml`.
pub(crate) fn register_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    register_core_routes(host, Arc::clone(&state))?;
    register_workflow_routes(host, Arc::clone(&state))?;
    register_learning_routes(host, Arc::clone(&state))?;
    desktop_env::register_desktop_env_routes(host, state)?;
    Ok(())
}

fn register_core_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        host.routes_register(
            "GET",
            "/status",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    if let Some(denied) = require_perm(st.host(), &req.principal, PERM_USE) {
                        return denied;
                    }
                    let mut status = st.status_snapshot_for_tenant(&req.principal.tenant_id);
                    if st.host().runtime_profile() == "desktop" {
                        status.pending_workflow =
                            crate::workflows::checkpoint::load(&st, &req.principal)
                                .await
                                .ok()
                                .flatten()
                                .map(|c| c.pending);
                    }
                    PluginHttpResponse::ok_json(&status)
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/bar/resize",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(denied) = require_perm(&api, &req.principal, PERM_USE) {
                        return denied;
                    }
                    let body: ResizeBarBody = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    if !(MIN_BAR_WIDTH..=MAX_BAR_WIDTH).contains(&body.width)
                        || !(MIN_BAR_HEIGHT..=MAX_BAR_HEIGHT).contains(&body.height)
                    {
                        return err_resp(
                            400,
                            "INVALID_DIMENSIONS",
                            "bar width must be 240..=1600 and height must be 48..=900",
                        );
                    }
                    match st
                        .resize_floating_bar(&req.principal, body.width, body.height)
                        .await
                    {
                        Ok(resp) if resp.ok => PluginHttpResponse::ok_json(&json!({
                            "resized": true,
                            "width": body.width,
                            "height": body.height,
                        })),
                        Ok(resp) => err_resp(
                            503,
                            "SURFACE_UNAVAILABLE",
                            resp.error
                                .as_deref()
                                .unwrap_or("unable to resize floating bar"),
                        ),
                        Err(err) => err_resp(503, "SURFACE_UNAVAILABLE", &err.to_string()),
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/command",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    if let Some(denied) = require_perm(st.host(), &req.principal, PERM_USE) {
                        return denied;
                    }
                    let parsed: OpenskyCommandRequest = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    match execute_command(&st, &req.principal, parsed).await {
                        Ok(resp) => PluginHttpResponse::ok_json(&resp),
                        Err((status, msg)) => {
                            let code = if status == 403 {
                                "FORBIDDEN"
                            } else if msg.contains("recording_encoder_unavailable") {
                                "recording_encoder_unavailable"
                            } else {
                                "COMMAND_ERROR"
                            };
                            err_resp(status, code, &msg)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/stop",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    if let Some(denied) = require_perm(st.host(), &req.principal, PERM_USE) {
                        return denied;
                    }
                    // A missing or invalid correlation ID must never block an emergency stop.
                    let id = req
                        .json_body::<OpenskyStopRequest>()
                        .ok()
                        .and_then(|body| body.request_id)
                        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    let result = st.emergency_stop(&req.principal, id).await;
                    PluginHttpResponse::json(if result.stopped { 200 } else { 503 }, &result)
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "GET",
            "/voice",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_USE) {
                        return resp;
                    }
                    PluginHttpResponse::ok_json(&st.voice().status(&st, &req.principal.tenant_id))
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/voice",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_USE) {
                        return resp;
                    }
                    let body: OpenskyVoiceActionRequest = match req.json_body_or_default() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    match body.action.trim().to_ascii_lowercase().as_str() {
                        "start" | "" => match st.voice().start(&st, &req.principal, body).await {
                            Ok(dto) => PluginHttpResponse::ok_json(&dto),
                            Err((status, msg)) => {
                                let code = match status {
                                    403 => "FORBIDDEN",
                                    409 => "VOICE_BUSY",
                                    400 => "INVALID_VOICE_REQUEST",
                                    _ => "VOICE_UNAVAILABLE",
                                };
                                err_resp(status, code, &msg)
                            }
                        },
                        "stop" => {
                            let dto = st
                                .voice()
                                .stop_for_tenant(&st, &req.principal.tenant_id)
                                .await;
                            PluginHttpResponse::ok_json(&dto)
                        }
                        "interrupt" => match st
                            .voice()
                            .interrupt_for_tenant(&st, &req.principal.tenant_id)
                            .await
                        {
                            Ok(dto) => PluginHttpResponse::ok_json(&dto),
                            Err((status, msg)) => err_resp(status, "VOICE_NOT_ACTIVE", &msg),
                        },
                        "mute" => match st
                            .voice()
                            .set_muted_for_tenant(&st, &req.principal, true)
                            .await
                        {
                            Ok(dto) => PluginHttpResponse::ok_json(&dto),
                            Err((status, msg)) => err_resp(status, "VOICE_NOT_ACTIVE", &msg),
                        },
                        "unmute" => match st
                            .voice()
                            .set_muted_for_tenant(&st, &req.principal, false)
                            .await
                        {
                            Ok(dto) => PluginHttpResponse::ok_json(&dto),
                            Err((status, msg)) => err_resp(status, "VOICE_NOT_ACTIVE", &msg),
                        },
                        other => err_resp(
                            400,
                            "INVALID_VOICE_ACTION",
                            &format!(
                                "unsupported voice action '{other}' (expected start, stop, interrupt, mute, or unmute)"
                            ),
                        ),
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "GET",
            "/stream",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_USE) {
                        return resp;
                    }
                    if api.manifest().delivery.is_some() {
                        let after = req.query.get("after").and_then(|raw| raw.parse().ok());
                        return PluginHttpResponse::ok_json(
                            &st.frame_page(&req.principal.tenant_id, after),
                        );
                    }
                    let rx = st.subscribe_sse();
                    let principal = req.principal;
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
                                    let data =
                                        serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                                    let frame = format_sse_frame(Some("status"), Some("0"), &data);
                                    return Some((Ok(frame), (true, 1, rx)));
                                }
                                let deadline =
                                    tokio::time::Instant::now() + Duration::from_secs(15);
                                loop {
                                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                                        Ok(Ok(env)) => {
                                            if !api.is_current()
                                                || api
                                                    .check_principal_permission(
                                                        &principal, PERM_USE,
                                                    )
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
                                                        status: st.status_snapshot_for_tenant(
                                                            &principal.tenant_id,
                                                        ),
                                                    }
                                                }
                                                (_, other) => other,
                                            };
                                            let data = serde_json::to_string(&ev)
                                                .unwrap_or_else(|_| "{}".into());
                                            let id_str = seq.to_string();
                                            let frame = format_sse_frame(
                                                Some(sse_event_name(&ev)),
                                                Some(&id_str),
                                                &data,
                                            );
                                            return Some((
                                                Ok(frame),
                                                (true, seq.saturating_add(1), rx),
                                            ));
                                        }
                                        Ok(Err(RecvError::Lagged(_))) => {
                                            let ev = OpenskyStreamEvent::Status {
                                                status: st.status_snapshot_for_tenant(
                                                    &principal.tenant_id,
                                                ),
                                            };
                                            let data = serde_json::to_string(&ev)
                                                .unwrap_or_else(|_| "{}".into());
                                            let id_str = seq.to_string();
                                            let frame = format_sse_frame(
                                                Some("status"),
                                                Some(&id_str),
                                                &data,
                                            );
                                            return Some((
                                                Ok(frame),
                                                (true, seq.saturating_add(1), rx),
                                            ));
                                        }
                                        Ok(Err(RecvError::Closed)) => return None,
                                        Err(_) => {
                                            return Some((
                                                Ok(b": keepalive\n\n".to_vec()),
                                                (true, seq, rx),
                                            ));
                                        }
                                    }
                                }
                            }
                        },
                    ));
                    PluginHttpResponse::sse(stream)
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "GET",
            "/diagnostics",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    let diag = run_diagnostics(&st, &req.principal).await;
                    PluginHttpResponse::ok_json(&diag)
                }
            }),
        )?;
    }

    Ok(())
}

fn register_workflow_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let api = host.clone();
        host.routes_register(
            "GET",
            "/workflows",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                async move {
                    match list_workflows(&api, &req.principal.tenant_id).await {
                        Ok(list) => PluginHttpResponse::ok_json(&list),
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/workflows",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                let st = Arc::clone(&st);
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let input: CreateWorkflowInput = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let _write = st.workflow_write(&req.principal.tenant_id).await;
                    match create_workflow(&api, &req.principal.tenant_id, input).await {
                        Ok(wf) => PluginHttpResponse::ok_json(&wf),
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let api = host.clone();
        host.routes_register(
            "GET",
            "/workflows/{id}",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                async move {
                    let Some(id) = req.param("id") else {
                        return err_resp(400, "MISSING_ID", "workflow id required");
                    };
                    match get_workflow(&api, &req.principal.tenant_id, id).await {
                        Ok(Some(wf)) => PluginHttpResponse::ok_json(&wf),
                        Ok(None) => err_resp(404, "WORKFLOW_NOT_FOUND", "workflow not found"),
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "PUT",
            "/workflows/{id}",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                let st = Arc::clone(&st);
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let Some(id) = req.param("id").map(str::to_owned) else {
                        return err_resp(400, "MISSING_ID", "workflow id required");
                    };
                    let input: UpdateWorkflowInput = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    let _write = st.workflow_write(&req.principal.tenant_id).await;
                    match update_workflow(&api, &req.principal.tenant_id, &id, input).await {
                        Ok(wf) => PluginHttpResponse::ok_json(&wf),
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "DELETE",
            "/workflows/{id}",
            route_handler(move |req: PluginHttpRequest| {
                let api = api.clone();
                let st = Arc::clone(&st);
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    // Legacy hosts ignore the body but reject '@' in workflow IDs.
                    // Keep the existing route and permissions across host upgrades.
                    let (Some("@checked"), Ok(body)) = (
                        req.param("id"),
                        req.json_body::<OpenskyDeleteWorkflowRequest>(),
                    ) else {
                        return err_resp(
                            409,
                            "REVIEW_REQUIRED",
                            "Review the workflow before deleting it",
                        );
                    };
                    let id = body.workflow_id;
                    let _write = st.workflow_write(&req.principal.tenant_id).await;
                    if st.workflow_running(&req.principal.tenant_id, &id) {
                        return err_resp(
                            409,
                            "WORKFLOW_RUNNING",
                            "Cannot delete a running workflow",
                        );
                    }
                    let current = match get_workflow(&api, &req.principal.tenant_id, &id).await {
                        Ok(Some(wf)) => wf,
                        Ok(None) => {
                            return err_resp(404, "WORKFLOW_NOT_FOUND", "workflow not found")
                        }
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            return PluginHttpResponse::json(status, &val);
                        }
                    };
                    if current.id != id
                        || current.version != body.expected_version
                        || current.created_at_ms != body.expected_created_at_ms
                    {
                        return err_resp(
                            409,
                            "WORKFLOW_CHANGED",
                            "Review the changed workflow before deleting it",
                        );
                    }
                    match delete_workflow(&api, &req.principal.tenant_id, &id).await {
                        Ok(deleted) => {
                            PluginHttpResponse::ok_json(&json!({ "deleted": deleted, "id": id }))
                        }
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/workflows/{id}/run",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    let Some(id) = req.param("id").map(str::to_owned) else {
                        return err_resp(400, "MISSING_ID", "workflow id required");
                    };
                    let body: OpenskyWorkflowRunRequest = match req.json_body_or_default() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    match run_workflow(&st, &req.principal, &id, body).await {
                        Ok(res) => PluginHttpResponse::ok_json(&res),
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    Ok(())
}

fn register_learning_routes(host: &ScopedHostApi, state: Arc<OpenskyState>) -> RuntimeResult<()> {
    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/learning/start",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let body: StartLearningBody = match req.json_body() {
                        Ok(v) => v,
                        Err(e) => return err_resp(400, "INVALID_BODY", &e),
                    };
                    match learning::start_lesson(&st, &req.principal.tenant_id, &body.name) {
                        Ok(dto) => {
                            st.sync_hotkeys_now().await;
                            PluginHttpResponse::ok_json(&dto)
                        }
                        Err(crate::workflows::WorkflowError::Invalid(e)) => {
                            err_resp(400, "INVALID_LESSON", &e)
                        }
                        Err(e) => err_resp(409, "LESSON_ACTIVE", &e.to_string()),
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/learning/review",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    match learning::review_lesson(&st, &req.principal.tenant_id) {
                        Ok(dto) => PluginHttpResponse::ok_json(&dto),
                        Err(e) => err_resp(404, "NO_ACTIVE_LESSON", &e),
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        let api = host.clone();
        host.routes_register(
            "POST",
            "/learning/save",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                let api = api.clone();
                async move {
                    if let Some(resp) = require_perm(&api, &req.principal, PERM_MANAGE) {
                        return resp;
                    }
                    let Ok(body) = req.json_body::<SaveLearningBody>() else {
                        return err_resp(
                            409,
                            "REVIEW_REQUIRED",
                            "Review the learning draft before saving it",
                        );
                    };
                    match learning::save_lesson(
                        &st,
                        &api,
                        &req.principal,
                        body.name,
                        body.lines,
                        Some(&body.expected_revision),
                    )
                    .await
                    {
                        Ok(wf) => {
                            st.sync_hotkeys_now().await;
                            PluginHttpResponse::ok_json(&wf)
                        }
                        Err(e) => {
                            let (status, val) = workflow_error_json(&e);
                            PluginHttpResponse::json(status, &val)
                        }
                    }
                }
            }),
        )?;
    }

    {
        let st = Arc::clone(&state);
        host.routes_register(
            "POST",
            "/learning/cancel",
            route_handler(move |req: PluginHttpRequest| {
                let st = Arc::clone(&st);
                async move {
                    let Ok(body) = req.json_body::<SaveLearningBody>() else {
                        return err_resp(
                            409,
                            "REVIEW_REQUIRED",
                            "Review the learning draft before discarding it",
                        );
                    };
                    let dto = match learning::cancel_lesson(
                        &st,
                        &req.principal.tenant_id,
                        Some(&body.expected_revision),
                    )
                    .await
                    {
                        Ok(dto) => dto,
                        Err(e) => return err_resp(409, "LESSON_CHANGED", &e.to_string()),
                    };
                    st.sync_hotkeys_now().await;
                    PluginHttpResponse::ok_json(&dto)
                }
            }),
        )?;
    }

    Ok(())
}
