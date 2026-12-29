//! Live WebSocket bridge for dynamic plugin WS routes (`/api/v1/p/{plugin_id}/ws/*`).
//!
//! Extracted from `dynamic_router.rs` so both modules stay compact (`<= 800 LoC`)
//! while enforcing live membership, governance, session revocation, and permission
//! checks on every inbound frame and periodic recheck ticks.

use std::collections::BTreeMap;
use std::time::Duration;

use agistack_runtime::{
    ws_channel_pair, ExecutionBinding, MatchedWsRoute, PluginBodyStream, PluginWsSession,
    RouteAuthMode, WsFrame, WsSink, WsStream, DEFAULT_WS_CHANNEL_CAPACITY,
};
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message as AxumWsMessage, WebSocket};
use futures::{SinkExt, StreamExt};

use crate::state::{ApiState, ResolvedPrincipal, ShutdownSignal};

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
