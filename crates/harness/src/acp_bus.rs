//! Pure EventBus-driven Agent Client Protocol (ACP) JSON-RPC 2.0 host (`--profile acp`).
//!
//! Zero direct `&HarnessRuntime` bypass: verifies the Agent command provider is active
//! on [`HostKernel`], routes all 7 ACP methods strictly via `HostEventBus`, and uses
//! bounded channels for backpressure-safe streaming.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use agistack_core::agent::session::SessionEventPayload;
use agistack_runtime::{EffectStack, EventEnvelope, HostEventBus, HostKernel, PrincipalContext};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::acp_frames::{
    approval_params, build_wire_projection_resync_update, extract_prompt_text, extract_session_id,
    pending_approval_to_update, send_error, send_json, send_update, session_event_to_acp_update,
    wire_stream_frame_to_acp_update, ACP_OUTBOUND_CHANNEL_CAPACITY, APPROVAL_HELP, UNCONFIRMED,
};
use crate::event_contracts::{
    TOPIC_AGENT_CMD_APPROVAL, TOPIC_AGENT_CMD_APPROVALS_LIST, TOPIC_AGENT_CMD_AUTHORIZE,
    TOPIC_AGENT_CMD_CANCEL, TOPIC_AGENT_CMD_SEND, TOPIC_AGENT_CMD_SNAPSHOT,
    TOPIC_AGENT_SESSION_EVENTS, TOPIC_PLAN_GET, TOPIC_PLAN_MODE_GET, TOPIC_PLAN_MODE_SET,
    TOPIC_WIRE_PROJECTION, TOPIC_WIRE_SESSION_EVENT, TOPIC_WIRE_STREAM_FRAME,
};
use crate::guards::PendingApproval;
use agistack_plan_todo_contracts::{ExecutionMode, PlanDocument};

const ACP_SOURCE_ID: &str = "host.acp";

mod provider;
pub use provider::ensure_agent_runtime_active;

/// Run the EventBus-driven streaming ACP server over standard input and output.
pub async fn run_acp_stdio_via_kernel(kernel: &HostKernel) -> std::io::Result<()> {
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    run_acp_io_via_kernel(kernel, stdin, stdout).await
}

/// Run the EventBus-driven ACP JSON-RPC 2.0 loop over arbitrary async streams
/// with bounded output buffering and zero direct `HarnessRuntime` access.
pub async fn run_acp_io_via_kernel<R, W>(
    kernel: &HostKernel,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    ensure_agent_runtime_active(kernel).map_err(std::io::Error::other)?;

    let bus = kernel.events().clone();
    let principal = PrincipalContext::local_desktop();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(ACP_OUTBOUND_CHANNEL_CAPACITY);

    let writer_task = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.write_all(b"\n").await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = req
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = req.get("id").cloned();
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    send_json(
                        &out_tx,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": {
                                    "name": "agistack-host",
                                    "version": env!("CARGO_PKG_VERSION")
                                },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "streamingUpdates": true,
                                    "promptCancellation": true,
                                    "modes": available_modes(Some(&bus))
                                }
                            }
                        }),
                    )
                    .await;
                }
            }
            "session/new" => {
                let sid = params
                    .get("sessionId")
                    .or_else(|| params.get("session_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("acp-{}", &Uuid::new_v4().simple().to_string()[..10])
                    });
                let Some(mode) = requested_mode(&params, Some(ExecutionMode::Execute)) else {
                    if let Some(id) = id {
                        send_error(
                            &out_tx,
                            id,
                            -32602,
                            "invalid mode (expected execute or plan)",
                        )
                        .await;
                    }
                    continue;
                };
                if !available_modes(Some(&bus)).contains(&mode.as_str()) {
                    if let Some(id) = id {
                        send_error(&out_tx, id, -32000, "plan mode unavailable").await;
                    }
                    continue;
                }
                if provider::request(
                    &bus,
                    &principal,
                    TOPIC_AGENT_CMD_AUTHORIZE,
                    agistack_agent_runtime_contracts::AuthorizeSession {
                        create_if_missing: true,
                        ..agistack_agent_runtime_contracts::AuthorizeSession::existing(&sid)
                    }
                    .payload(),
                )
                .await
                .is_err()
                {
                    if let Some(id) = id {
                        send_error(
                            &out_tx,
                            id,
                            -32000,
                            "Session unavailable. Check agent access.",
                        )
                        .await;
                    }
                    continue;
                }
                let resolved_mode =
                    match bus_set_mode(&bus, ACP_SOURCE_ID, &principal, &sid, mode).await {
                        Ok(resolved) => resolved,
                        Err(_) => {
                            if let Some(id) = id {
                                send_error(
                                    &out_tx,
                                    id,
                                    -32000,
                                    "Mode change unconfirmed. Check session/load.",
                                )
                                .await;
                            }
                            continue;
                        }
                    };
                if let Some(id) = id {
                    send_json(
                        &out_tx,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "mode": resolved_mode.as_str(),
                                "availableModes": available_modes(Some(&bus))
                            }
                        }),
                    )
                    .await;
                }
            }
            "session/load" => {
                let sid = extract_session_id(&params);
                let Ok(agent) = provider::Agent::bind(&bus, &principal, &sid) else {
                    if let Some(id) = id {
                        send_error(
                            &out_tx,
                            id,
                            -32000,
                            "Session unavailable. Check agent access.",
                        )
                        .await;
                    }
                    continue;
                };
                match agent
                    .request(TOPIC_AGENT_SESSION_EVENTS, json!({"session_id":sid}))
                    .await
                {
                    Ok(resp) => {
                        let events = resp
                            .get("events")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        for ev in &events {
                            if let Some(payload_val) = ev.get("payload") {
                                if let Ok(payload) = serde_json::from_value::<SessionEventPayload>(
                                    payload_val.clone(),
                                ) {
                                    if let Some(update) = session_event_to_acp_update(&payload) {
                                        send_update(&out_tx, &sid, update).await;
                                    }
                                }
                            }
                        }
                        for item in agent.pending().await {
                            send_update(&out_tx, &sid, pending_approval_to_update(&item)).await;
                        }
                        let mode = bus_get_mode(&bus, &principal, &sid).await;
                        if let Some(id) = id {
                            send_json(
                                &out_tx,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "sessionId": sid,
                                        "eventCount": events.len(),
                                        "mode": mode.as_str(),
                                    }
                                }),
                            )
                            .await;
                        }
                    }
                    Err(_) => {
                        if let Some(id) = id {
                            send_error(
                                &out_tx,
                                id,
                                -32000,
                                "Session unavailable. Check agent access.",
                            )
                            .await;
                        }
                    }
                }
            }
            "session/set_mode" => {
                let sid = extract_session_id(&params);
                if let Some(mode) = requested_mode(&params, None) {
                    match bus_set_mode(&bus, ACP_SOURCE_ID, &principal, &sid, mode).await {
                        Ok(resolved) => {
                            if let Some(id) = id {
                                send_json(
                                    &out_tx,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "sessionId": sid, "mode": resolved.as_str() }
                                    }),
                                )
                                .await;
                            }
                        }
                        Err(_) => {
                            if let Some(id) = id {
                                send_error(
                                    &out_tx,
                                    id,
                                    -32000,
                                    "Mode change unconfirmed. Check session/load.",
                                )
                                .await;
                            }
                        }
                    }
                } else if let Some(id) = id {
                    send_error(
                        &out_tx,
                        id,
                        -32602,
                        "invalid mode (expected execute or plan)",
                    )
                    .await;
                }
            }
            "session/cancel" => {
                let sid = extract_session_id(&params);
                match provider::request(
                    &bus,
                    &principal,
                    TOPIC_AGENT_CMD_CANCEL,
                    json!({ "session_id": sid }),
                )
                .await
                {
                    Ok(resp) => {
                        let cancelled = resp
                            .get("cancelled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if let Some(id) = id {
                            send_json(
                                &out_tx,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "sessionId": sid, "cancelled": cancelled }
                                }),
                            )
                            .await;
                        }
                    }
                    Err(_) => {
                        if let Some(id) = id {
                            send_error(
                                &out_tx,
                                id,
                                -32000,
                                "Cancellation unconfirmed. Check session/load.",
                            )
                            .await;
                        }
                    }
                }
            }
            "session/resolve_approval" => {
                let sid = extract_session_id(&params);
                let Some((call_id, decision, text)) = approval_params(&params) else {
                    if let Some(id) = id {
                        send_error(&out_tx, id, -32602, APPROVAL_HELP).await;
                    }
                    continue;
                };
                let bus_bg = bus.clone();
                let p_bg = principal.clone();
                let tx_bg = out_tx.clone();
                tokio::spawn(async move {
                    let res = provider::request(
                        &bus_bg,
                        &p_bg,
                        TOPIC_AGENT_CMD_APPROVAL,
                        json!({
                            "session_id": sid,
                            "call_id": call_id,
                            "decision": decision,
                            "text": text,
                        }),
                    )
                    .await;
                    if let Some(id) = id {
                        match res {
                            Ok(val) => send_turn_result(&tx_bg, id, None, &val).await,
                            Err(_) => send_error(&tx_bg, id, -32000, UNCONFIRMED).await,
                        }
                    }
                });
            }
            "session/prompt" => {
                let sid = extract_session_id(&params);
                let prompt = extract_prompt_text(&params);
                let preset = params
                    .get("preset")
                    .and_then(Value::as_str)
                    .map(str::to_string);

                let bus_bg = bus.clone();
                let p_bg = principal.clone();
                let tx_bg = out_tx.clone();
                tokio::spawn(async move {
                    run_prompt_via_bus(bus_bg, p_bg, tx_bg, id, sid, prompt, preset).await;
                });
            }
            _ => {
                if let Some(id) = id {
                    send_error(
                        &out_tx,
                        id,
                        -32601,
                        "Unknown ACP method. Use initialize to check capabilities.",
                    )
                    .await;
                }
            }
        }
    }

    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn run_prompt_via_bus(
    bus: HostEventBus,
    principal: PrincipalContext,
    tx: mpsc::Sender<String>,
    id: Option<Value>,
    sid: String,
    prompt: String,
    preset: Option<String>,
) {
    let agent = match provider::Agent::bind(&bus, &principal, &sid) {
        Ok(agent) => Arc::new(agent),
        Err(_) => {
            if let Some(id) = id {
                send_error(&tx, id, -32000, "Session unavailable. Check agent access.").await;
            }
            return;
        }
    };
    let turn_effects = EffectStack::new();
    // A fast model may finish before the asynchronous wire bridge catches up.
    // Serialize completion with in-flight deltas and close this turn's stream.
    let text_stream = Arc::new(tokio::sync::Mutex::new(Some(false)));
    let emitted_approvals = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let last_seen_seq = Arc::new(Mutex::new(Option::<u64>::None));

    {
        let stream = text_stream.clone();
        let sid_sub = sid.clone();
        let tx_sub = tx.clone();
        let agent_sub = Arc::downgrade(&agent);
        let emitted_sub = Arc::clone(&emitted_approvals);
        let seq_sub = Arc::clone(&last_seen_seq);
        bus.subscribe_local_publisher(
            &agent.scope,
            agent.owner.clone(),
            principal.tenant_id.clone(),
            Arc::new(move |env| {
                let stream = stream.clone();
                let target_sid = sid_sub.clone();
                let tx_inner = tx_sub.clone();
                let bound = agent_sub.upgrade();
                let emitted_inner = Arc::clone(&emitted_sub);
                let seq_inner = Arc::clone(&seq_sub);
                Box::pin(async move {
                    let Some(bound) = bound.filter(|agent| agent.accepts(&env)) else {
                        return;
                    };
                    match env.topic.as_str() {
                        TOPIC_WIRE_STREAM_FRAME => {
                            if let Some(update) = wire_stream_frame_to_acp_update(&env.payload) {
                                let mut state = stream.lock().await;
                                let Some(sent) = state.as_mut() else {
                                    return;
                                };
                                *sent |= update["sessionUpdate"] == "agent_message_chunk";
                                send_update(&tx_inner, &target_sid, update).await;
                            }
                        }
                        TOPIC_WIRE_SESSION_EVENT => {
                            if let Some(curr_seq) = env
                                .payload
                                .get("event")
                                .and_then(|e| e.get("seq"))
                                .and_then(Value::as_u64)
                            {
                                let gap = {
                                    let mut guard =
                                        seq_inner.lock().unwrap_or_else(|e| e.into_inner());
                                    let skipped = match *guard {
                                        Some(prev) if curr_seq > prev.saturating_add(1) => {
                                            Some(curr_seq - prev - 1)
                                        }
                                        _ => None,
                                    };
                                    if guard.is_none_or(|prev| curr_seq > prev) {
                                        *guard = Some(curr_seq);
                                    }
                                    skipped
                                };
                                if let Some(skipped) = gap {
                                    if let Ok(snap_val) = bound
                                        .request(
                                            TOPIC_AGENT_CMD_SNAPSHOT,
                                            json!({ "session_id": target_sid }),
                                        )
                                        .await
                                    {
                                        send_update(
                                            &tx_inner,
                                            &target_sid,
                                            build_wire_projection_resync_update(&snap_val, skipped),
                                        )
                                        .await;
                                    }
                                }
                            }
                            if let Some(payload_val) =
                                env.payload.get("event").and_then(|e| e.get("payload"))
                            {
                                if let Ok(payload) = serde_json::from_value::<SessionEventPayload>(
                                    payload_val.clone(),
                                ) {
                                    if let Some(update) = session_event_to_acp_update(&payload) {
                                        send_update(&tx_inner, &target_sid, update).await;
                                    }
                                }
                            }
                        }
                        TOPIC_WIRE_PROJECTION => {
                            let pending_ids: Vec<String> = env
                                .payload
                                .get("snapshot")
                                .and_then(|s| s.get("pending_hitl_calls"))
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let new_calls: Vec<String> = {
                                let mut guard =
                                    emitted_inner.lock().unwrap_or_else(|e| e.into_inner());
                                guard.retain(|existing| pending_ids.iter().any(|p| p == existing));
                                pending_ids
                                    .iter()
                                    .filter(|cid| guard.insert((*cid).clone()))
                                    .cloned()
                                    .collect()
                            };
                            if !new_calls.is_empty() {
                                let pending_list = bound.pending().await;
                                for call_id in new_calls {
                                    if let Some(item) =
                                        pending_list.iter().find(|p| p.call_id == call_id)
                                    {
                                        send_update(
                                            &tx_inner,
                                            &target_sid,
                                            pending_approval_to_update(item),
                                        )
                                        .await;
                                    } else {
                                        send_update(
                                            &tx_inner,
                                            &target_sid,
                                            json!({
                                                "sessionUpdate": "approval_required",
                                                "callId": call_id,
                                            }),
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                })
            }),
            &turn_effects,
        );
    }

    let result = agent
        .request(
            TOPIC_AGENT_CMD_SEND,
            json!({
                "session_id": sid,
                "message": prompt,
                "preset_id": preset,
                "attachment_ids": [],
            }),
        )
        .await;

    turn_effects.dispose().await;
    let empty = text_stream.lock().await.take() == Some(false);
    // An old provider can still list a previous approval when it stops
    // for an unrelated reason. Never reissue that card or its partial text.
    if let Some(reply) = result.as_ref().ok().filter(|v| !v["pause_code"].is_null()) {
        if let Some(id) = id {
            send_turn_result(&tx, id, Some(&sid), reply).await;
        }
        return;
    }
    if let Some(text) = result
        .as_ref()
        .ok()
        .and_then(|v| v["final_text"].as_str())
        .filter(|text| empty && !text.is_empty())
    {
        send_update(
            &tx,
            &sid,
            json!({
                "sessionUpdate":"agent_message_chunk",
                "content":{"type":"text","text":text}
            }),
        )
        .await;
    }

    if let Some(plan) = bus_get_plan(&bus, &principal, &sid).await {
        send_update(
            &tx,
            &sid,
            json!({
                "sessionUpdate": "plan",
                "title": plan.title,
                "status": plan.status.as_str(),
                "version": plan.version,
                "content": plan.content_markdown,
            }),
        )
        .await;
    }

    let pending_list = agent.pending().await;
    let unemitted: Vec<PendingApproval> = {
        let mut guard = emitted_approvals.lock().unwrap_or_else(|e| e.into_inner());
        pending_list
            .into_iter()
            .filter(|p| guard.insert(p.call_id.clone()))
            .collect()
    };
    for pending in unemitted {
        send_update(&tx, &sid, pending_approval_to_update(&pending)).await;
    }

    if let Some(id) = id {
        match result {
            Ok(val) => send_turn_result(&tx, id, Some(&sid), &val).await,
            Err(_) => send_error(&tx, id, -32000, UNCONFIRMED).await,
        }
    }
}

async fn send_turn_result(
    tx: &mpsc::Sender<String>,
    id: Value,
    session: Option<&str>,
    reply: &Value,
) {
    // Both prompts and resolution requests can receive a legacy stop.
    if !reply["pause_code"].is_null() {
        send_error(
            tx,
            id,
            -32000,
            "Agent turn ended without a valid approval request.",
        )
        .await;
        return;
    }
    let Some(reason) = reply["reason"].as_str().filter(|s| !s.trim().is_empty()) else {
        send_error(tx, id, -32000, UNCONFIRMED).await;
        return;
    };
    let pending = matches!(reason, "awaiting_human" | "awaiting_user");
    let mut result = json!({
        "stopReason": reason,
        "turn": reply["turn"].as_u64().unwrap_or(0),
        "text": if pending { None } else { reply.get("final_text") },
    });
    if reason == "completed" && reply["deliverables"].is_array() {
        result["deliverables"] = reply["deliverables"].clone();
    }
    if let Some(sid) = session {
        result["sessionId"] = json!(sid);
        result["steps_executed"] = json!(reply["steps_executed"].as_u64().unwrap_or(0));
    }
    send_json(tx, json!({"jsonrpc":"2.0","id":id,"result":result})).await;
}

/// Only a new session with no mode field may default to execute.
pub(crate) fn requested_mode(
    params: &Value,
    default: Option<ExecutionMode>,
) -> Option<ExecutionMode> {
    match params.as_object()?.get("mode") {
        Some(mode) => ExecutionMode::parse(mode.as_str()?),
        None => default,
    }
}

pub(crate) fn available_modes(bus: Option<&HostEventBus>) -> &'static [&'static str] {
    // Only a standalone harness without a plugin bus owns local mode state.
    if bus.is_none_or(|bus| bus.has_handler(TOPIC_PLAN_MODE_SET)) {
        &["execute", "plan"]
    } else {
        &["execute"]
    }
}

pub(crate) async fn bus_set_mode(
    bus: &HostEventBus,
    source: &str,
    principal: &PrincipalContext,
    session_id: &str,
    mode: ExecutionMode,
) -> Result<ExecutionMode, String> {
    if !bus.has_handler(TOPIC_PLAN_MODE_SET) {
        return match mode {
            ExecutionMode::Execute => Ok(mode),
            ExecutionMode::Plan => Err("plan mode unavailable".into()),
        };
    }
    let resp = bus
        .request(EventEnvelope::new(
            TOPIC_PLAN_MODE_SET,
            source,
            principal,
            json!({ "session_id": session_id, "mode": mode.as_str() }),
        ))
        .await
        .map_err(|e| e.to_string())?;
    resp.get("mode")
        .and_then(Value::as_str)
        .and_then(ExecutionMode::parse)
        .ok_or_else(|| "invalid plan mode response".into())
}

async fn bus_get_mode(
    bus: &HostEventBus,
    principal: &PrincipalContext,
    session_id: &str,
) -> ExecutionMode {
    if !bus.has_handler(TOPIC_PLAN_MODE_GET) {
        return ExecutionMode::Execute;
    }
    bus.request(EventEnvelope::new(
        TOPIC_PLAN_MODE_GET,
        ACP_SOURCE_ID,
        principal,
        json!({ "session_id": session_id }),
    ))
    .await
    .ok()
    .and_then(|resp| {
        resp.get("mode")
            .and_then(Value::as_str)
            .and_then(ExecutionMode::parse)
    })
    .unwrap_or(ExecutionMode::Execute)
}

async fn bus_get_plan(
    bus: &HostEventBus,
    principal: &PrincipalContext,
    session_id: &str,
) -> Option<PlanDocument> {
    if !bus.has_handler(TOPIC_PLAN_GET) {
        return None;
    }
    let resp = bus
        .request(EventEnvelope::new(
            TOPIC_PLAN_GET,
            ACP_SOURCE_ID,
            principal,
            json!({ "session_id": session_id }),
        ))
        .await
        .ok()?;
    resp.get("plan")
        .filter(|v| !v.is_null())
        .and_then(|v| serde_json::from_value::<PlanDocument>(v.clone()).ok())
}

#[cfg(test)]
#[path = "acp_bus_tests.rs"]
mod tests;
