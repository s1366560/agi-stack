//! Persistent multi-tenant session ownership authorization helpers for
//! `agistack.agent-runtime`.

use std::sync::Arc;

use agistack_contracts::recovery::{EffectStatus, FailureDomain, FailureInfo, OperationReceipt};
use agistack_contracts::{SessionEventDto, UploadAttachmentRequest};
use agistack_core::ports::CoreError;
use agistack_core::{
    SessionEventEnvelope, SessionEventPayload as Event, SessionProjectionsSnapshot, TurnEndReason,
};
use agistack_harness::HarnessRuntime;
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpResponse, PrincipalContext, RuntimeError, RuntimeResult, ScopedHostApi,
};
use base64::Engine;
use serde_json::Value;

use super::AgentRuntimePlugin;
use crate::AGENT_RUNTIME_PLUGIN_ID;

mod office;

pub(super) use agistack_agent_runtime_contracts::{
    normalize_tenant_id, validate_session_id, SessionAuthError,
};

pub(super) fn check_visibility(
    header: &agistack_core::agent::session::SessionHeader,
    caller: Option<&agistack_plugin_sdk::native::EventEnvelope>,
) -> Result<(), SessionAuthError> {
    use agistack_core::agent::session::SessionVisibility;
    match (&header.visibility, caller) {
        (SessionVisibility::Tenant, None) => Ok(()),
        (SessionVisibility::PluginPrivate { plugin_id, user_id }, Some(env))
            if plugin_id == &env.source_plugin
                && user_id == &env.user_id
                && header.tenant_id == env.tenant_id =>
        {
            Ok(())
        }
        _ => Err(SessionAuthError::NotFound("session not found".into())),
    }
}

/// Authorize caller access to an existing persisted session.
pub(super) async fn authorize_existing_session(
    rt: &HarnessRuntime,
    session_id: &str,
    caller_tenant: &str,
    caller_is_superadmin: bool,
    caller: Option<&agistack_plugin_sdk::native::EventEnvelope>,
) -> Result<String, SessionAuthError> {
    let sid = validate_session_id(session_id)?;
    let header = rt
        .read_session_header(sid)
        .await
        .map_err(|e| SessionAuthError::Internal(e.to_string()))?;
    let Some(h) = header else {
        return Err(SessionAuthError::NotFound(format!(
            "session '{sid}' not found"
        )));
    };
    check_visibility(&h, caller)?;
    let owner = normalize_tenant_id(&h.tenant_id);
    if caller_is_superadmin || owner == normalize_tenant_id(caller_tenant) {
        Ok(owner)
    } else {
        Err(SessionAuthError::Forbidden(format!(
            "cross-tenant access denied for session '{sid}'"
        )))
    }
}

/// Authorize access to a session or lazily create its persisted header owned by
/// `caller_tenant` when absent. Uses atomic `create_session_header_if_absent_for_tenant`
/// so concurrent races never overwrite existing metadata and always fail closed.
pub(super) async fn ensure_or_authorize_session(
    rt: &HarnessRuntime,
    session_id: &str,
    caller_tenant: &str,
    caller_is_superadmin: bool,
    caller: Option<&agistack_plugin_sdk::native::EventEnvelope>,
) -> Result<String, SessionAuthError> {
    let sid = validate_session_id(session_id)?;
    let desired = normalize_tenant_id(caller_tenant);
    if let Some(h) = rt
        .read_session_header(sid)
        .await
        .map_err(|e| SessionAuthError::Internal(e.to_string()))?
    {
        check_visibility(&h, caller)?;
        let owner = normalize_tenant_id(&h.tenant_id);
        return if caller_is_superadmin || owner == desired {
            Ok(owner)
        } else {
            Err(SessionAuthError::Forbidden(format!(
                "cross-tenant access denied for session '{sid}'"
            )))
        };
    }

    if caller.is_some() {
        return Err(SessionAuthError::NotFound("session not found".into()));
    }
    let created = rt
        .create_session_header_if_absent_for_tenant(sid, &desired, None, None, None)
        .await
        .map_err(|e| match e {
            CoreError::TurnQuotaExceeded(msg) => SessionAuthError::QuotaExceeded(msg),
            other => SessionAuthError::Internal(other.to_string()),
        })?;

    if created {
        return Ok(desired);
    }

    let persisted = rt
        .read_session_header(sid)
        .await
        .map_err(|e| SessionAuthError::Internal(e.to_string()))?;
    let Some(h) = persisted else {
        return Err(SessionAuthError::NotFound(format!(
            "session '{sid}' not found"
        )));
    };
    check_visibility(&h, caller)?;
    let owner = normalize_tenant_id(&h.tenant_id);
    if caller_is_superadmin || owner == desired {
        Ok(owner)
    } else {
        Err(SessionAuthError::Forbidden(format!(
            "cross-tenant access denied for session '{sid}'"
        )))
    }
}

pub(super) async fn authorize_http_existing(
    rt: &HarnessRuntime,
    session_id: &str,
    principal: &PrincipalContext,
) -> Result<String, PluginHttpResponse> {
    validate_session_id(session_id).map_err(SessionAuthError::into_http_response)?;
    authorize_existing_session(
        rt,
        session_id,
        &principal.tenant_id,
        principal.is_platform_superadmin(),
        None,
    )
    .await
    .map_err(SessionAuthError::into_http_response)
}

pub(super) async fn ensure_or_authorize_http(
    rt: &HarnessRuntime,
    session_id: &str,
    principal: &PrincipalContext,
) -> Result<String, PluginHttpResponse> {
    validate_session_id(session_id).map_err(SessionAuthError::into_http_response)?;
    ensure_or_authorize_session(
        rt,
        session_id,
        &principal.tenant_id,
        principal.is_platform_superadmin(),
        None,
    )
    .await
    .map_err(SessionAuthError::into_http_response)
}

pub(super) async fn session_missing_or_reclaimed_http(
    rt: &HarnessRuntime,
    session_id: &str,
    expected_tenant: &str,
) -> PluginHttpResponse {
    match rt.read_session_header(session_id).await {
        Ok(Some(hdr)) if normalize_tenant_id(&hdr.tenant_id) != expected_tenant => {
            PluginHttpResponse::error(
                403,
                format!("cross-tenant access denied for session '{session_id}'"),
            )
        }
        Ok(None) => PluginHttpResponse::error(404, format!("session '{session_id}' not found")),
        Ok(Some(_)) => PluginHttpResponse::error(
            409,
            format!("session '{session_id}' was concurrently modified"),
        ),
        Err(e) => PluginHttpResponse::error(500, e.to_string()),
    }
}

/// Only pre-dispatch failures may clear the pending message ID. Never infer
/// an admission rejection from a provider error or a lost lease mid-turn.
pub(super) fn admission_failure(error: &CoreError) -> Option<FailureInfo> {
    match error {
        CoreError::TurnQuotaExceeded(_) => Some(FailureInfo {
            effect: EffectStatus::None,
            ..FailureInfo::new(FailureDomain::Permission, "QUOTA_EXCEEDED")
        }),
        CoreError::Tool(message)
            if message == "MODEL_UNAVAILABLE: no authorized model provider" =>
        {
            Some(FailureInfo::model_unavailable())
        }
        _ => None,
    }
}

pub(super) fn admission_http_error(
    failure: &FailureInfo,
    receipt: Option<&OperationReceipt>,
) -> Option<PluginHttpResponse> {
    let status = match (failure.domain, failure.code.as_str(), failure.effect) {
        (FailureDomain::Permission, "QUOTA_EXCEEDED", EffectStatus::None) => 429,
        (FailureDomain::Model, "MODEL_UNAVAILABLE", EffectStatus::None) => 503,
        _ => return None,
    };
    let mut body = match receipt {
        Some(receipt) => serde_json::json!(receipt),
        None => serde_json::json!({"failure":failure}),
    };
    body["error"] = serde_json::json!(failure.code);
    Some(PluginHttpResponse::json(status, &body).with_header("Cache-Control", "no-store"))
}

pub(super) fn map_tenant_write_http_error(
    err: &CoreError,
    default_status: u16,
) -> PluginHttpResponse {
    if let Some(response) = admission_failure(err).and_then(|f| admission_http_error(&f, None)) {
        return response;
    }
    let msg = err.to_string();
    if msg.contains("tenant ownership changed") || msg.contains("reassigned") {
        PluginHttpResponse::error(403, msg)
    } else if msg.contains("no longer exists")
        || msg.contains("was deleted")
        || msg.contains("cannot fork missing parent session")
    {
        PluginHttpResponse::error(404, msg)
    } else if msg.contains("currently leased by another writer")
        || msg.contains("lease fence rejected")
        || msg.contains("lease expired")
    {
        PluginHttpResponse::error(409, msg)
    } else {
        PluginHttpResponse::error(default_status, msg)
    }
}

pub(super) fn map_tenant_write_runtime_error(err: &CoreError) -> RuntimeError {
    if let Some(failure) = admission_failure(err) {
        return RuntimeError::Other(failure.code);
    }
    let msg = err.to_string();
    if msg.contains("tenant ownership changed") || msg.contains("reassigned") {
        RuntimeError::PermissionDenied {
            plugin: AGENT_RUNTIME_PLUGIN_ID.to_string(),
            capability: "session:tenant_isolation".to_string(),
            reason: msg,
        }
    } else {
        RuntimeError::Other(msg)
    }
}

impl AgentRuntimePlugin {
    pub(super) fn register_attachment_routes(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        {
            let h = Arc::clone(&self.harness);
            host.routes_register(
                "GET",
                "/sessions/{id}/attachments",
                route_handler(move |req| {
                    let rt = Arc::clone(&h);
                    async move {
                        let sid = req.param("id").unwrap_or("");
                        let owner_tenant =
                            match authorize_http_existing(&rt, sid, &req.principal).await {
                                Ok(owner) => owner,
                                Err(resp) => return resp,
                            };
                        let Some(store) = rt.attachments() else {
                            return PluginHttpResponse::ok_json(&Vec::<Value>::new());
                        };
                        match store.list_for_session_for_tenant(&owner_tenant, sid) {
                            Ok(list) => PluginHttpResponse::ok_json(&list),
                            Err(e) => PluginHttpResponse::error(500, e.to_string()),
                        }
                    }
                }),
            )?;
        }
        {
            let h = Arc::clone(&self.harness);
            host.routes_register(
                "POST",
                "/sessions/{id}/attachments",
                route_handler(move |req| {
                    let rt = Arc::clone(&h);
                    async move {
                        let sid = req.param("id").unwrap_or("");
                        let owner_tenant =
                            match ensure_or_authorize_http(&rt, sid, &req.principal).await {
                                Ok(owner) => owner,
                                Err(resp) => return resp,
                            };
                        let Some(store) = rt.attachments() else {
                            return PluginHttpResponse::error(503, "attachment store unavailable");
                        };
                        let body: UploadAttachmentRequest = match req.json_body() {
                            Ok(v) => v,
                            Err(e) => return PluginHttpResponse::error(400, e),
                        };
                        let bytes = match base64::engine::general_purpose::STANDARD
                            .decode(&body.data_base64)
                        {
                            Ok(b) => b,
                            Err(e) => {
                                return PluginHttpResponse::error(
                                    400,
                                    format!("invalid base64: {e}"),
                                )
                            }
                        };
                        let _turn_guard = rt.session_turn_lock(sid).await;
                        match rt.read_session_header(sid).await {
                            Ok(Some(hdr))
                                if normalize_tenant_id(&hdr.tenant_id) == owner_tenant => {}
                            Ok(Some(_)) => {
                                return PluginHttpResponse::error(
                                    403,
                                    format!("cross-tenant access denied for session '{sid}'"),
                                );
                            }
                            Ok(None) => {
                                return PluginHttpResponse::error(
                                    404,
                                    format!("session '{sid}' not found"),
                                );
                            }
                            Err(e) => return PluginHttpResponse::error(500, e.to_string()),
                        }
                        let filename =
                            agistack_harness::runtime::user_upload_filename(&body.filename);
                        match store.save_bytes_for_tenant(
                            &owner_tenant,
                            sid,
                            &filename,
                            &body.mime_type,
                            &bytes,
                        ) {
                            Ok(meta) => PluginHttpResponse::ok_json(&meta),
                            Err(e) => map_tenant_write_http_error(&e, 400),
                        }
                    }
                }),
            )?;
        }
        {
            let h = Arc::clone(&self.harness);
            host.routes_register(
                "GET",
                "/attachments/{id}",
                route_handler(move |req| {
                    let rt = Arc::clone(&h);
                    async move {
                        let id = req.param("id").unwrap_or("");
                        let Some(store) = rt.attachments() else {
                            return PluginHttpResponse::error(404, "not found");
                        };
                        let is_superadmin = req.principal.is_platform_superadmin();
                        let caller_tenant = normalize_tenant_id(&req.principal.tenant_id);
                        let meta = if is_superadmin {
                            store.get_meta(id)
                        } else {
                            store.get_meta_for_tenant(&caller_tenant, id)
                        };
                        let meta = match meta {
                            Ok(Some(m)) => m,
                            Ok(None) => {
                                return PluginHttpResponse::error(404, "attachment not found")
                            }
                            Err(e) => return PluginHttpResponse::error(500, e.to_string()),
                        };
                        if req
                            .query_param("session_id")
                            .is_some_and(|sid| sid != meta.session_id)
                        {
                            return PluginHttpResponse::error(404, "attachment not found");
                        }
                        match rt.read_session_header(&meta.session_id).await {
                            Ok(Some(h)) if !h.visibility.is_public() => {
                                return PluginHttpResponse::error(404, "attachment not found")
                            }
                            Ok(Some(h)) if normalize_tenant_id(&h.tenant_id) == caller_tenant => {}
                            Err(e) => return PluginHttpResponse::error(500, e.to_string()),
                            _ if is_superadmin => {}
                            _ => return PluginHttpResponse::error(403, "attachment unavailable"),
                        }
                        let read_res = if is_superadmin {
                            store.read_bytes(id)
                        } else {
                            store.read_bytes_for_tenant(&caller_tenant, id)
                        };
                        match read_res {
                            Ok(Some((actual, bytes))) if actual == meta => {
                                if let Some(format) = req.query_param("preview") {
                                    if format != "pdf" {
                                        return PluginHttpResponse::error(400, "unknown preview");
                                    }
                                    let preview = office::preview(&meta.filename, &bytes).await;
                                    let Ok(owner) = authorize_http_existing(
                                        &rt,
                                        &meta.session_id,
                                        &req.principal,
                                    )
                                    .await
                                    else {
                                        return PluginHttpResponse::error(
                                            404,
                                            "attachment not found",
                                        );
                                    };
                                    if !store
                                        .exists_for_session_for_tenant(&owner, &meta.session_id, id)
                                        .unwrap_or(false)
                                    {
                                        return PluginHttpResponse::error(
                                            404,
                                            "attachment not found",
                                        );
                                    }
                                    return preview;
                                }
                                let safe_name: String = meta
                                    .filename
                                    .chars()
                                    .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n'))
                                    .collect();
                                let inline_safe = matches!(
                                    meta.mime_type.as_str(),
                                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                                );
                                let disposition = if inline_safe {
                                    format!("inline; filename=\"{safe_name}\"")
                                } else {
                                    format!("attachment; filename=\"{safe_name}\"")
                                };
                                PluginHttpResponse {
                                    status: 200,
                                    headers: [
                                        ("content-type".to_string(), meta.mime_type),
                                        ("cache-control".into(), "private, no-store".into()),
                                        (
                                            "x-content-type-options".to_string(),
                                            "nosniff".to_string(),
                                        ),
                                        ("content-disposition".to_string(), disposition),
                                        (
                                            "content-security-policy".to_string(),
                                            "sandbox; default-src 'none'".to_string(),
                                        ),
                                    ]
                                    .into_iter()
                                    .collect(),
                                    body: agistack_plugin_sdk::native::PluginHttpBody::Bytes(bytes),
                                }
                            }
                            Ok(_) => PluginHttpResponse::error(404, "attachment not found"),
                            Err(e) => PluginHttpResponse::error(500, e.to_string()),
                        }
                    }
                }),
            )?;
        }
        Ok(())
    }
}

fn parse_pagination_params(
    before_seq_raw: Option<&str>,
    limit_raw: Option<&str>,
) -> Result<(Option<u64>, Option<usize>), PluginHttpResponse> {
    let before_seq = match before_seq_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => {
                return Err(PluginHttpResponse::error(
                    400,
                    "invalid before_seq query parameter",
                ));
            }
        },
        None => None,
    };
    let limit = match limit_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<usize>() {
            Ok(v) if v > 0 => Some(v),
            _ => {
                return Err(PluginHttpResponse::error(
                    400,
                    "invalid limit query parameter",
                ));
            }
        },
        None => None,
    };
    Ok((before_seq, limit))
}

/// A historic progress hold has no approval to resolve. Keep storage and
/// checkpoints intact, but present the same terminal state in the snapshot
/// and its last event, even if the client requests a one-event page.
pub(super) async fn session_view(
    rt: &HarnessRuntime,
    sid: &str,
) -> Result<(SessionProjectionsSnapshot, Option<u64>), CoreError> {
    let mut snap = rt.snapshot(sid).await?;
    let mut end = snap.event_count as u64;
    if snap.last_turn_end_reason != Some(TurnEndReason::AwaitingHuman)
        || !snap.pending_hitl_calls.is_empty()
    {
        return Ok((snap, None));
    }

    let mut held = None;
    while end > 0 {
        let start = end.saturating_sub(32);
        let rows = rt.load_events_range(sid, start, Some(end)).await?;
        if rows.is_empty() {
            break;
        }
        for row in rows.iter().rev() {
            match &row.payload {
                Event::TurnEnd {
                    turn,
                    reason: TurnEndReason::AwaitingHuman,
                } if held.is_none() && *turn == snap.current_turn => held = Some(row.seq),
                Event::TurnStart { .. } | Event::TurnEnd { .. } => return Ok((snap, None)),
                Event::PluginCustom {
                    plugin_id,
                    event_type,
                    payload,
                } if held.is_some()
                    && plugin_id == AGENT_RUNTIME_PLUGIN_ID
                    && payload["turn"] == snap.current_turn =>
                {
                    match event_type.as_str() {
                        "supervisor.review.v1"
                            if matches!(
                                payload["decision"].as_str(),
                                Some("paused" | "unavailable")
                            ) =>
                        {
                            snap.last_turn_end_reason = Some(TurnEndReason::Error);
                            return Ok((snap, held));
                        }
                        "supervisor.review.v1" | "model.attempt.v1" | "tool.dispatch.v1" => {
                            return Ok((snap, None))
                        }
                        _ => (),
                    }
                }
                _ => (),
            }
        }
        end = start;
    }
    Ok((snap, None))
}

pub(super) fn project_closed_hold(
    page: &mut [SessionEventEnvelope],
    turn: u32,
    closed: Option<u64>,
) {
    let Some(seq) = closed else { return };
    if let Some(Event::TurnEnd { turn: t, reason }) = page
        .iter_mut()
        .find(|row| row.seq == seq)
        .map(|row| &mut row.payload)
    {
        if *t == turn && *reason == TurnEndReason::AwaitingHuman {
            *reason = TurnEndReason::Error;
        }
    }
}

fn build_paginated_events_response(
    events: &[SessionEventEnvelope],
    has_more: bool,
) -> PluginHttpResponse {
    let dtos: Vec<SessionEventDto> = events.iter().map(SessionEventDto::from).collect();
    let mut resp = PluginHttpResponse::ok_json(&dtos)
        .with_header("x-has-more", if has_more { "true" } else { "false" });
    if let Some(oldest) = dtos.first() {
        resp = resp.with_header("x-oldest-seq", oldest.seq.to_string());
    }
    resp
}

/// Read one page. Only a hold without an approval can require a separate
/// backwards scan of the most recent turn, in bounded chunks.
pub(super) async fn paginate_session_events_range_response(
    rt: &HarnessRuntime,
    session_id: &str,
    before_seq_raw: Option<&str>,
    limit_raw: Option<&str>,
) -> PluginHttpResponse {
    let (before_seq, limit) = match parse_pagination_params(before_seq_raw, limit_raw) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let (total_events, turn, closed) = match session_view(rt, session_id).await {
        Ok((snap, closed)) => (snap.event_count as u64, snap.current_turn, closed),
        Err(e) => return PluginHttpResponse::error(500, e.to_string()),
    };
    let end_excl = before_seq.map_or(total_events, |b| b.min(total_events));
    if end_excl == 0 {
        return build_paginated_events_response(&[], false);
    }
    let (start_seq, has_more) = match limit {
        Some(lim) => {
            let start = end_excl.saturating_sub(lim as u64);
            (start, start > 0)
        }
        None => (0, false),
    };
    match rt
        .load_events_range(session_id, start_seq, Some(end_excl))
        .await
    {
        Ok(mut page) => {
            project_closed_hold(&mut page, turn, closed);
            build_paginated_events_response(&page, has_more)
        }
        Err(e) => PluginHttpResponse::error(500, e.to_string()),
    }
}

/// Slice `events` using optional `?before_seq=<u64>&limit=<usize>` cursor pagination
/// and attach `x-has-more` (`"true"`/`"false"`) and `x-oldest-seq` headers.
#[cfg(test)]
pub(super) fn paginate_session_events_response(
    events: &[SessionEventEnvelope],
    before_seq_raw: Option<&str>,
    limit_raw: Option<&str>,
) -> PluginHttpResponse {
    let (before_seq, limit) = match parse_pagination_params(before_seq_raw, limit_raw) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };

    let filtered: Vec<&SessionEventEnvelope> = match before_seq {
        Some(bound) => events.iter().filter(|e| e.seq < bound).collect(),
        None => events.iter().collect(),
    };
    let (page, has_more) = match limit {
        Some(lim) if filtered.len() > lim => (&filtered[filtered.len() - lim..], true),
        _ => (filtered.as_slice(), false),
    };
    let owned: Vec<SessionEventEnvelope> = page.iter().map(|e| (*e).clone()).collect();
    build_paginated_events_response(&owned, has_more)
}

pub(super) async fn validate_http_workspace_root_opt(
    raw_opt: Option<&str>,
    rt: &HarnessRuntime,
    is_cloud: bool,
    principal: &PrincipalContext,
) -> Result<Option<String>, PluginHttpResponse> {
    let Some(raw) = raw_opt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let default_ws = rt.default_workspace_root();
    let is_superadmin = principal.is_platform_superadmin();
    match tokio::task::spawn_blocking(move || {
        agistack_workspace_policy::dev_workspace_auth::validate_session_workspace_root_http(
            &raw,
            default_ws.as_deref(),
            is_cloud,
            is_superadmin,
        )
    })
    .await
    {
        Ok(Ok(valid)) => Ok(Some(valid)),
        Ok(Err((status, msg))) => Err(PluginHttpResponse::error(status, msg)),
        Err(e) => Err(PluginHttpResponse::error(
            500,
            format!("workspace validation task failed: {e}"),
        )),
    }
}

#[cfg(test)]
mod pagination_tests {
    use super::*;
    use agistack_core::agent::session::{SessionEventPayload, SessionLog};

    #[test]
    fn paginate_session_events_sets_cursor_headers_and_validates_query_params() {
        let mut log = SessionLog::new("s-page");
        for i in 1..=5u32 {
            log.append(
                SessionEventPayload::TurnStart { turn: i },
                u64::from(i) * 10,
                None,
                vec![],
                "",
                false,
            )
            .unwrap();
        }
        // seqs are 0, 1, 2, 3, 4
        let page1 = paginate_session_events_response(log.events(), None, Some("2"));
        assert_eq!(page1.status, 200);
        assert_eq!(
            page1.headers.get("x-has-more").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            page1.headers.get("x-oldest-seq").map(String::as_str),
            Some("3")
        );

        let page2 = paginate_session_events_response(log.events(), Some("3"), Some("2"));
        assert_eq!(page2.status, 200);
        assert_eq!(
            page2.headers.get("x-has-more").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            page2.headers.get("x-oldest-seq").map(String::as_str),
            Some("1")
        );

        let page3 = paginate_session_events_response(log.events(), Some("1"), Some("5"));
        assert_eq!(page3.status, 200);
        assert_eq!(
            page3.headers.get("x-has-more").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            page3.headers.get("x-oldest-seq").map(String::as_str),
            Some("0")
        );

        let empty = paginate_session_events_response(&[], Some("1"), Some("5"));
        assert_eq!(empty.status, 200);
        assert_eq!(
            empty.headers.get("x-has-more").map(String::as_str),
            Some("false")
        );
        assert!(!empty.headers.contains_key("x-oldest-seq"));

        assert_eq!(
            paginate_session_events_response(log.events(), Some("bad"), None).status,
            400
        );
        assert_eq!(
            paginate_session_events_response(log.events(), None, Some("0")).status,
            400
        );
    }
}
