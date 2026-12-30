//! Live WebSocket bridge for dynamic plugin WS routes (`/api/v1/p/{plugin_id}/ws/*`).
//!
//! Extracted from `dynamic_router.rs` so both modules stay compact (`<= 800 LoC`)
//! while enforcing live membership, governance, session revocation, and permission
//! checks on every inbound frame and periodic recheck ticks.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agistack_runtime::{
    ws_channel_pair, ExecutionBinding, MatchedWsRoute, PluginBodyStream, PluginWsSession,
    RouteAuthMode, ScopePath, ScopedWsPort, WsFrame, WsSink, WsStream, DEFAULT_WS_CHANNEL_CAPACITY,
};
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message as AxumWsMessage, WebSocket};
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::{SinkExt, StreamExt};
use serde_json::json;

use crate::dynamic_router::{
    check_post_catchup_auth_mode, check_route_permission,
    revalidate_post_catchup_membership_and_governance, sanitize_query_params, stale_activation,
};
use crate::state::{ApiState, ResolvedPrincipal, ShutdownSignal, WsAuthSessionOutcome};

const PLUGIN_WS_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
const PLUGIN_TASK_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

fn shutdown_close_msg() -> AxumWsMessage {
    AxumWsMessage::Close(Some(CloseFrame {
        code: 1001,
        reason: "server shutting down".into(),
    }))
}

/// Wrap a plugin `text/event-stream` response body so Host shutdown terminates the SSE
/// stream promptly instead of blocking graceful HTTP drain until hard timeout.
pub(crate) fn shutdown_aware_sse_body(
    stream: PluginBodyStream,
    shutdown: ShutdownSignal,
    sse_guard: crate::metrics::SseConnectionGuard,
) -> Body {
    let wrapped = futures::stream::unfold(
        (stream, shutdown, sse_guard),
        |(mut stream, shutdown, sse_guard)| async move {
            if shutdown.is_cancelled() {
                return None;
            }
            let next = tokio::select! {
                biased;
                _ = shutdown.cancelled() => None,
                item = stream.next() => item,
            };
            next.map(|res| {
                let mapped = res
                    .map(axum::body::Bytes::from)
                    .map_err(std::io::Error::other);
                (mapped, (stream, shutdown, sse_guard))
            })
        },
    );
    Body::from_stream(wrapped)
}

async fn verify_live_plugin_ws_access(
    state: &ApiState,
    resolved: &mut ResolvedPrincipal,
    auth_mode: RouteAuthMode,
    required_permission: Option<&str>,
    started_as_superadmin: bool,
) -> bool {
    if auth_mode == RouteAuthMode::Public && resolved.principal.auth_method == "none" {
        return true;
    }
    if !state
        .has_current_membership_for_role(&resolved.principal, resolved.credential_role.as_deref())
    {
        return false;
    }
    if matches!(
        resolved.principal.auth_method.as_str(),
        "jwt" | "api_key" | "device_token"
    ) {
        if let Some(ref base_role) = resolved.credential_role {
            resolved.principal.role = base_role.clone();
        }
        resolved.principal.permissions = state
            .kernel
            .permissions()
            .effective_permissions_for_role(&resolved.principal.role);
    }
    if crate::governance::check_principal_governance(
        state,
        &mut resolved.principal,
        resolved.session_id.as_deref(),
    )
    .await
    .is_err()
    {
        return false;
    }
    if started_as_superadmin && !resolved.principal.is_platform_superadmin() {
        return false;
    }
    if let Some(perm) = required_permission {
        if state
            .kernel
            .permissions()
            .check_principal_permission(&resolved.principal, perm)
            .is_err()
        {
            return false;
        }
    }
    true
}

pub(crate) struct ScopedWsBridgeParams {
    pub(crate) state: ApiState,
    pub(crate) plugin_id: String,
    pub(crate) relative_path: String,
    pub(crate) matched: MatchedWsRoute,
    pub(crate) query: BTreeMap<String, String>,
    pub(crate) resolved: ResolvedPrincipal,
    pub(crate) binding: ExecutionBinding,
}

pub(crate) async fn bridge_axum_socket_to_scoped_ws(
    socket: WebSocket,
    params: ScopedWsBridgeParams,
) {
    let ScopedWsBridgeParams {
        state,
        plugin_id,
        relative_path,
        matched,
        query,
        mut resolved,
        binding,
    } = params;
    let auth_mode = matched.info.auth;
    let required_perm = matched.info.permission.clone();
    let started_as_superadmin = resolved.principal.is_platform_superadmin();
    let ((mut transport_sink, mut transport_stream), (plugin_sink, plugin_stream)) =
        ws_channel_pair(DEFAULT_WS_CHANNEL_CAPACITY);
    let session = PluginWsSession {
        plugin_id,
        relative_path,
        path_params: matched.path_params,
        query,
        principal: resolved.principal.clone(),
        stream: Box::new(plugin_stream),
        sink: Box::new(plugin_sink),
    };
    let mut plugin_task = tokio::spawn(async move {
        binding
            .run(async move { (matched.handler)(session).await })
            .await;
    });

    let (revoke_tx, mut revoke_rx) = tokio::sync::watch::channel(false);
    let shutdown_out = state.shutdown.clone();
    let (mut axum_tx, mut axum_rx) = socket.split();
    let mut outbound = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = shutdown_out.cancelled() => {
                    let _ = tokio::time::timeout(
                        PLUGIN_WS_CLOSE_TIMEOUT,
                        axum_tx.send(shutdown_close_msg()),
                    )
                    .await;
                    let _ = tokio::time::timeout(Duration::from_millis(250), axum_tx.flush()).await;
                    break;
                }
                changed = revoke_rx.changed() => {
                    if changed.is_err() || *revoke_rx.borrow() {
                        let _ = axum_tx.send(AxumWsMessage::Close(None)).await;
                        break;
                    }
                }
                maybe_frame = transport_stream.next_frame() => {
                    let Some(frame) = maybe_frame else { break; };
                    let msg = match frame {
                        WsFrame::Text(txt) => AxumWsMessage::Text(txt.into()),
                        WsFrame::Binary(bin) => AxumWsMessage::Binary(bin.into()),
                        WsFrame::Close => {
                            let _ = axum_tx.send(AxumWsMessage::Close(None)).await;
                            break;
                        }
                    };
                    if axum_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut inbound = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(state.stream_recheck_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            enum InboundEvent {
                Shutdown,
                Recheck,
                Msg(Option<Result<AxumWsMessage, axum::Error>>),
            }
            let ev = tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => InboundEvent::Shutdown,
                _ = ticker.tick() => InboundEvent::Recheck,
                msg = axum_rx.next() => InboundEvent::Msg(msg),
            };
            match ev {
                InboundEvent::Shutdown => {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(500),
                        transport_sink.send_frame(WsFrame::Close),
                    )
                    .await;
                    break;
                }
                InboundEvent::Recheck => {
                    if !verify_live_plugin_ws_access(
                        &state,
                        &mut resolved,
                        auth_mode,
                        required_perm.as_deref(),
                        started_as_superadmin,
                    )
                    .await
                    {
                        let _ = transport_sink.send_frame(WsFrame::Close).await;
                        revoke_tx.send_replace(true);
                        break;
                    }
                }
                InboundEvent::Msg(Some(Ok(msg))) => {
                    let frame = match msg {
                        AxumWsMessage::Text(txt) => {
                            if !verify_live_plugin_ws_access(
                                &state,
                                &mut resolved,
                                auth_mode,
                                required_perm.as_deref(),
                                started_as_superadmin,
                            )
                            .await
                            {
                                let _ = transport_sink.send_frame(WsFrame::Close).await;
                                revoke_tx.send_replace(true);
                                break;
                            }
                            WsFrame::Text(txt.to_string())
                        }
                        AxumWsMessage::Binary(bin) => {
                            if !verify_live_plugin_ws_access(
                                &state,
                                &mut resolved,
                                auth_mode,
                                required_perm.as_deref(),
                                started_as_superadmin,
                            )
                            .await
                            {
                                let _ = transport_sink.send_frame(WsFrame::Close).await;
                                revoke_tx.send_replace(true);
                                break;
                            }
                            WsFrame::Binary(bin.to_vec())
                        }
                        AxumWsMessage::Close(_) => {
                            let _ = transport_sink.send_frame(WsFrame::Close).await;
                            break;
                        }
                        AxumWsMessage::Ping(_) | AxumWsMessage::Pong(_) => continue,
                    };
                    if transport_sink.send_frame(frame).await.is_err() {
                        break;
                    }
                }
                InboundEvent::Msg(_) => break,
            }
        }
        let _ = transport_sink.close().await;
    });

    tokio::select! {
        _ = &mut outbound => {
            if tokio::time::timeout(Duration::from_millis(750), &mut inbound)
                .await
                .is_err()
            {
                inbound.abort();
                let _ = inbound.await;
            }
        }
        _ = &mut inbound => {
            if tokio::time::timeout(PLUGIN_WS_CLOSE_TIMEOUT, &mut outbound)
                .await
                .is_err()
            {
                outbound.abort();
                let _ = outbound.await;
            }
        }
    }
    if tokio::time::timeout(PLUGIN_TASK_DRAIN_TIMEOUT, &mut plugin_task)
        .await
        .is_err()
    {
        plugin_task.abort();
        let _ = plugin_task.await;
    }
}

/// Authenticate plugin WebSocket upgrades via one-time `?ticket=` or standard auth headers.
///
/// Fail-closed: an invalid, empty, expired, or replayed `?ticket=` ALWAYS yields `401`
/// even on `RouteAuthMode::Public` or `RouteAuthMode::Optional` routes.
fn authenticate_ws_for_mode(
    state: &ApiState,
    headers: &HeaderMap,
    query: &BTreeMap<String, String>,
    auth_mode: RouteAuthMode,
    path: &str,
) -> Result<ResolvedPrincipal, Response> {
    let auth_hdr = headers.get("authorization").and_then(|v| v.to_str().ok());
    let ipc_hdr = headers
        .get("x-agistack-ipc-secret")
        .and_then(|v| v.to_str().ok());
    let api_key_hdr = headers.get("x-api-key").and_then(|v| v.to_str().ok());
    let q_ticket = query.get("ticket").map(String::as_str);

    match state.resolve_ws_principal_with_session(auth_hdr, ipc_hdr, api_key_hdr, q_ticket, path) {
        WsAuthSessionOutcome::Authenticated(resolved) => Ok(resolved),
        WsAuthSessionOutcome::InvalidTicket => {
            let (method, reason) =
                state.classify_auth_failure(auth_hdr, ipc_hdr, api_key_hdr, q_ticket);
            state.metrics.record_auth_failure(method, reason);
            Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing or invalid credentials" })),
            )
                .into_response())
        }
        WsAuthSessionOutcome::Unauthenticated
            if matches!(auth_mode, RouteAuthMode::Public | RouteAuthMode::Optional) =>
        {
            Ok(ResolvedPrincipal::without_session(
                agistack_runtime::PrincipalContext::anonymous("default"),
            ))
        }
        WsAuthSessionOutcome::Unauthenticated => {
            let (method, reason) =
                state.classify_auth_failure(auth_hdr, ipc_hdr, api_key_hdr, q_ticket);
            state.metrics.record_auth_failure(method, reason);
            Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "missing or invalid credentials" })),
            )
                .into_response())
        }
    }
}

async fn auth_and_govern_ws(
    state: &ApiState,
    headers: &HeaderMap,
    query: &BTreeMap<String, String>,
    auth_mode: RouteAuthMode,
    path: &str,
) -> Result<ResolvedPrincipal, Response> {
    let mut resolved = authenticate_ws_for_mode(state, headers, query, auth_mode, path)?;
    if let Some(resp) = crate::governance::enforce_principal_governance(
        state,
        &mut resolved.principal,
        resolved.session_id.as_deref(),
    )
    .await
    {
        return Err(resp);
    }
    Ok(resolved)
}

pub async fn dispatch_plugin_ws(
    ws: WebSocketUpgrade,
    State(state): State<ApiState>,
    Path((plugin_id, rest)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let relative = format!("/{}", rest.trim_start_matches('/'));
    let full_path = format!("/api/v1/p/{plugin_id}/ws{relative}");

    // 1. Primary path: wasm32-clean `ScopedWsPort` (`HostKernel::ws_routes`),
    //    fallback: legacy Axum `HostWsRegistry` (retained strictly for existing API tests).
    let mut matched_scoped_ws = state.kernel.ws_routes().match_ws(&plugin_id, &relative);
    let mut matched_legacy_ws = if matched_scoped_ws.is_none() {
        state.ws_registry.match_ws(&plugin_id, &relative)
    } else {
        None
    };

    // [C1] On route miss, authenticate & enforce governance BEFORE any cluster catch-up
    // or PG `get_head()` call, and reuse the resulting principal (never double-consume `?ticket=`).
    let mut pre_resolved: Option<ResolvedPrincipal> = None;
    if matched_scoped_ws.is_none() && matched_legacy_ws.is_none() {
        let resolved = match auth_and_govern_ws(
            &state,
            &headers,
            &query,
            RouteAuthMode::Required,
            &full_path,
        )
        .await
        {
            Ok(r) => r,
            Err(resp) => return resp,
        };
        if state.plugin_manager.is_cluster_mode() {
            match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
                agistack_plugins::CatchUpOutcome::Converged => {
                    matched_scoped_ws = state.kernel.ws_routes().match_ws(&plugin_id, &relative);
                    if matched_scoped_ws.is_none() {
                        matched_legacy_ws = state.ws_registry.match_ws(&plugin_id, &relative);
                    }
                }
                agistack_plugins::CatchUpOutcome::TimedOut
                | agistack_plugins::CatchUpOutcome::Degraded => {
                    return crate::plugin_sync_catchup::plugin_syncing_503_response();
                }
                agistack_plugins::CatchUpOutcome::AlreadyCurrent => {}
            }
        }
        pre_resolved = Some(resolved);
    }

    if let Some(mut matched) = matched_scoped_ws {
        let mut resolved = match pre_resolved {
            Some(r) => r,
            None => {
                match auth_and_govern_ws(&state, &headers, &query, matched.info.auth, &full_path)
                    .await
                {
                    Ok(r) => r,
                    Err(resp) => return resp,
                }
            }
        };
        if let Err(resp) = check_route_permission(
            &state,
            &resolved.principal,
            matched.info.permission.as_ref(),
            false,
        ) {
            return resp;
        }
        let Ok(mut binding) = state
            .kernel
            .events()
            .bind_execution(&ScopePath::Global, &resolved.principal)
        else {
            return StatusCode::FORBIDDEN.into_response();
        };
        let mut unchanged = binding
            .run(async {
                state
                    .kernel
                    .ws_routes()
                    .match_ws(&plugin_id, &relative)
                    .is_some_and(|current| {
                        current.info == matched.info
                            && Arc::ptr_eq(&current.handler, &matched.handler)
                    })
            })
            .await;
        let mut stale = stale_activation(&state, &plugin_id, &resolved.principal, &headers, &query);
        // [I6][R1-C1] Post-auth stale generation catch-up in cluster mode.
        if stale && state.plugin_manager.is_cluster_mode() {
            drop(binding);
            match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
                agistack_plugins::CatchUpOutcome::Converged => {
                    if let Err(resp) =
                        revalidate_post_catchup_membership_and_governance(&state, &mut resolved)
                            .await
                    {
                        return resp;
                    }
                    let Ok(next_binding) = state
                        .kernel
                        .events()
                        .bind_execution(&ScopePath::Global, &resolved.principal)
                    else {
                        return StatusCode::FORBIDDEN.into_response();
                    };
                    binding = next_binding;
                    let refreshed = binding
                        .run(async { state.kernel.ws_routes().match_ws(&plugin_id, &relative) })
                        .await;
                    if let Some(next_matched) = refreshed {
                        if let Err(resp) = check_post_catchup_auth_mode(
                            &state,
                            &resolved.principal,
                            next_matched.info.auth,
                            &headers,
                            query.get("ticket").map(String::as_str),
                        ) {
                            return resp;
                        }
                        if let Err(resp) = check_route_permission(
                            &state,
                            &resolved.principal,
                            next_matched.info.permission.as_ref(),
                            false,
                        ) {
                            return resp;
                        }
                        matched = next_matched;
                        unchanged = true;
                        stale = stale_activation(
                            &state,
                            &plugin_id,
                            &resolved.principal,
                            &headers,
                            &query,
                        );
                    } else {
                        unchanged = false;
                    }
                }
                agistack_plugins::CatchUpOutcome::TimedOut
                | agistack_plugins::CatchUpOutcome::Degraded => {
                    return crate::plugin_sync_catchup::plugin_syncing_503_response();
                }
                agistack_plugins::CatchUpOutcome::AlreadyCurrent => {
                    return StatusCode::CONFLICT.into_response();
                }
            }
        }
        if !unchanged || stale {
            return StatusCode::CONFLICT.into_response();
        }
        let sanitized_query = sanitize_query_params(query);
        let metrics = Arc::clone(&state.metrics);
        return ws
            .on_upgrade(move |socket| async move {
                let _ws_guard = metrics.track_ws_connection();
                bridge_axum_socket_to_scoped_ws(
                    socket,
                    ScopedWsBridgeParams {
                        state,
                        plugin_id,
                        relative_path: relative,
                        matched,
                        query: sanitized_query,
                        resolved,
                        binding,
                    },
                )
                .await;
            })
            .into_response();
    }

    let Some(mut matched) = matched_legacy_ws else {
        if !state
            .kernel
            .context()
            .plugin_registry()
            .is_active(&plugin_id)
        {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "plugin_disabled", "plugin_id": plugin_id })),
            )
                .into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no WS route '/api/v1/p/{plugin_id}{relative}'") })),
        )
            .into_response();
    };

    let mut resolved = match pre_resolved {
        Some(r) => r,
        None => {
            match auth_and_govern_ws(&state, &headers, &query, matched.auth, &full_path).await {
                Ok(r) => r,
                Err(resp) => return resp,
            }
        }
    };
    if let Err(resp) = check_route_permission(
        &state,
        &resolved.principal,
        matched.permission.as_ref(),
        false,
    ) {
        return resp;
    }

    let Ok(mut binding) = state
        .kernel
        .events()
        .bind_execution(&ScopePath::Global, &resolved.principal)
    else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let mut unchanged = state
        .ws_registry
        .match_ws(&plugin_id, &relative)
        .is_some_and(|current| {
            Arc::ptr_eq(&current.handler, &matched.handler)
                && current.auth == matched.auth
                && current.permission == matched.permission
        });
    let mut stale = stale_activation(&state, &plugin_id, &resolved.principal, &headers, &query);
    if stale && state.plugin_manager.is_cluster_mode() {
        drop(binding);
        match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
            agistack_plugins::CatchUpOutcome::Converged => {
                if let Err(resp) =
                    revalidate_post_catchup_membership_and_governance(&state, &mut resolved).await
                {
                    return resp;
                }
                let Ok(next_binding) = state
                    .kernel
                    .events()
                    .bind_execution(&ScopePath::Global, &resolved.principal)
                else {
                    return StatusCode::FORBIDDEN.into_response();
                };
                binding = next_binding;
                if let Some(next_matched) = state.ws_registry.match_ws(&plugin_id, &relative) {
                    if let Err(resp) = check_post_catchup_auth_mode(
                        &state,
                        &resolved.principal,
                        next_matched.auth,
                        &headers,
                        query.get("ticket").map(String::as_str),
                    ) {
                        return resp;
                    }
                    if let Err(resp) = check_route_permission(
                        &state,
                        &resolved.principal,
                        next_matched.permission.as_ref(),
                        false,
                    ) {
                        return resp;
                    }
                    matched = next_matched;
                    unchanged = true;
                    stale =
                        stale_activation(&state, &plugin_id, &resolved.principal, &headers, &query);
                } else {
                    unchanged = false;
                }
            }
            agistack_plugins::CatchUpOutcome::TimedOut
            | agistack_plugins::CatchUpOutcome::Degraded => {
                return crate::plugin_sync_catchup::plugin_syncing_503_response();
            }
            agistack_plugins::CatchUpOutcome::AlreadyCurrent => {
                return StatusCode::CONFLICT.into_response();
            }
        }
    }
    if !unchanged || stale {
        return StatusCode::CONFLICT.into_response();
    }
    let principal = resolved.principal;
    let handler = matched.handler;
    let params = matched.path_params;
    let metrics = Arc::clone(&state.metrics);
    let shutdown = state.shutdown.clone();
    ws.on_upgrade(move |socket| async move {
        let _ws_guard = metrics.track_ws_connection();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {}
            _ = binding.run(async move { handler(socket, params, principal).await }) => {}
        }
    })
    .into_response()
}
