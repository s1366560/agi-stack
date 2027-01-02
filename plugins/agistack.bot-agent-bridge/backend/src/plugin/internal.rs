//! No Agent imports. Only the public, owner-bound command/event protocol crosses here.
mod approvals;
use super::*;
pub(crate) use crate::turn::{
    activity, command_source, failure, replay_for_run, APPROVE, CANCEL, EVENTS, OPEN, PROVIDER,
    SEND, STEER, TARGETS,
};

pub(super) async fn targets(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    resolve: Option<&str>,
) -> Vec<String> {
    let payload = resolve.map_or_else(|| json!({}), |target| json!({"resolve": target}));
    host.events_request_to(p, PROVIDER, TARGETS, payload)
        .await
        .ok()
        .and_then(|v| serde_json::from_value(v["targets"].clone()).ok())
        .unwrap_or_default()
}

async fn policy(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    op: &str,
    input: Value,
) -> RuntimeResult<Value> {
    if host.has_stream_policy() {
        host.stream_policy(p, op, input).await
    } else {
        crate::policy::process(op, input).map_err(error)
    }
}

async fn history(host: &ScopedHostApi, p: &PrincipalContext, sid: &str) -> RuntimeResult<Value> {
    host.events_request_to(
        p,
        PROVIDER,
        EVENTS,
        json!({"private":true,"session_id":sid}),
    )
    .await
}

pub(super) async fn recover(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    sid: &str,
    run_id: Option<&str>,
) -> Value {
    match history(host, p, sid).await {
        Ok(snapshot) if run_id.is_none() || snapshot["session_id"] == sid => replay_for_run(
            snapshot["events"].as_array().map_or(&[], Vec::as_slice),
            run_id,
        ),
        Ok(_) => update("unknown", "Private Agent session mismatch"),
        Err(_) => update("unknown", "Agent history unavailable"),
    }
}

pub(super) async fn drive(
    host: ScopedHostApi,
    principal: PrincipalContext,
    req: Request,
    worker: Worker,
) -> Value {
    let sid = req.key(&principal);
    let mut stop = worker.stop.clone();
    let until = worker.until;
    if *stop.borrow() {
        return update("cancelled", "Cancelled before launch");
    }
    let run = run_turn(&host, &principal, &req, &sid, worker);
    tokio::pin!(run);
    let cancelled = tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = async {
            match until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        } => false,
        answer = &mut run => return answer,
    };
    // Let the Agent close its turn and synthesize interrupted tool results.
    let cancellation = host.events_request_to(
        &principal,
        PROVIDER,
        CANCEL,
        json!({"private":true,"session_id":sid}),
    );
    let running = tokio::time::timeout(Duration::from_millis(500), cancellation).await;
    if matches!(running,Ok(Ok(ref v)) if v["cancelled"]==true) {
        if let Ok(answer) = tokio::time::timeout(Duration::from_millis(800), &mut run).await {
            return answer;
        }
    }
    // A set cancellation flag is not a terminal event. Recover the durable
    // turn if it raced our stop, otherwise report a failed delegation.
    if let Ok(answer) = tokio::time::timeout(
        Duration::from_millis(350),
        recover(&host, &principal, &sid, req.run_id.as_deref()),
    )
    .await
    {
        if answer["status"] != "unknown" {
            return answer;
        }
    }
    let detail = if cancelled {
        "The Agent did not confirm cancellation."
    } else {
        "The Agent timed out."
    };
    update("unknown", detail)
}

async fn run_turn(
    host: &ScopedHostApi,
    p: &PrincipalContext,
    req: &Request,
    sid: &str,
    mut worker: Worker,
) -> Value {
    if !targets(host, p, Some(&req.target))
        .await
        .contains(&req.target)
    {
        return update("failed", "Agent or selected preset unavailable");
    }
    let mut open = json!({"session_id":sid});
    if let Some(selection) = &req.workspace_binding {
        open["workspace_binding"] = selection.clone();
    }
    let opened = host.events_request_to(p, PROVIDER, OPEN, open).await;
    if !opened
        .is_ok_and(|reply| req.workspace_binding.is_none() || reply["workspace_bound"] == true)
    {
        return update("failed", "Private Agent session unavailable");
    }
    let snapshot = history(host, p, sid).await;
    let Some(snapshot) = snapshot.ok() else {
        return update("unknown", "Agent history unavailable");
    };
    let Some(events) = snapshot["events"].as_array() else {
        return update("unknown", "Invalid Agent history");
    };
    if req.run_id.is_some() && snapshot["session_id"] != sid {
        return update("unknown", "Private Agent session mismatch");
    }
    if !events.is_empty() {
        return replay_for_run(events, req.run_id.as_deref());
    }
    // The journal must stop claiming "reserved, no effects" before
    // crossing the private event boundary, including on a process crash.
    if let Some(receipts) = &worker.receipts {
        if receipts.session(sid).await.is_err() {
            return update("unknown", "Unable to confirm private Agent reservation");
        }
    }
    if *worker.stop.borrow()
        || worker
            .until
            .is_some_and(|at| at <= tokio::time::Instant::now())
    {
        return update("cancelled", "Stopped before launch");
    }
    let preset = req
        .target
        .strip_prefix("agent:")
        .filter(|p| *p != "default");
    let Ok(command) = policy(
        host,
        p,
        "bridge.prepare",
        json!({"target":req.target,"message":req.message}),
    )
    .await
    else {
        return update("failed", "Agent delegation policy unavailable");
    };
    let Some(message) = command["message"]
        .as_str()
        .filter(|m| !m.trim().is_empty() && m.len() <= MAX_BYTES)
    else {
        return update("failed", "Agent delegation message unavailable");
    };
    if command["preset_id"] != json!(preset) {
        return update("failed", "Agent delegation target mismatch");
    }
    let mut payload = json!({"private":true,"session_id":sid,"message":message,"preset_id":preset,
            "run_id":req.run_id});
    let mut topic = SEND;
    let mut pump = approvals::Pump::new(host, p, sid, &mut worker);
    loop {
        if !pump.authorized() {
            return update("unknown", "Agent delegation unavailable");
        }
        // Modern Harness turns wait inside the send call until an inline
        // approval is resolved. Preserve that future as the sole result.
        let dispatch = host.events_request_to(p, PROVIDER, topic, payload);
        let reply = tokio::select! {
            biased;
            result = dispatch => result,
            error = pump.watch_inline() => {
                let cancel = host.events_request_to(
                    p, PROVIDER, CANCEL, json!({"private":true,"session_id":sid})
                );
                let _ = tokio::time::timeout(Duration::from_millis(500), cancel).await;
                return error;
            }
        };
        let Ok(reply) = reply else {
            return recover(host, p, sid, req.run_id.as_deref()).await;
        };
        let reason = reply["reason"].as_str().unwrap_or("");
        if reason != "awaiting_human" {
            let text = reply["final_text"].as_str().unwrap_or_default();
            let status = policy(
                host,
                p,
                "bridge.finish",
                json!({
                    "reason":reason,"has_text":!text.trim().is_empty()
                }),
            )
            .await
            .unwrap_or(Value::Null);
            let mut answer = failure::Evidence::direct(&reply).finish(
                status.as_str().unwrap_or_default(),
                reason,
                text,
            );
            // A direct command reply has no diagnostic fields. Read the same run
            // once on terminal error; never resend or let enrichment change status.
            if matches!(reason, "error" | "max_tokens") && answer["status"] == "failed" {
                if let Ok(Ok(snapshot)) =
                    tokio::time::timeout(Duration::from_millis(800), history(host, p, sid)).await
                {
                    if let Some(source) =
                        command_source(&snapshot, sid, req.run_id.as_deref(), &reply)
                    {
                        answer["code"] = json!(source.code);
                        answer["retryable"] = json!(false);
                        answer["source_failure"] = json!(source);
                    }
                }
            }
            return answer;
        }
        // A separate pause reason is not an approval, even if an older peer
        // retained a typed request in its session snapshot.
        if !reply["pause_code"].is_null() {
            return agistack_bot_bridge::missing_approval();
        }
        // Older providers instead end the turn and require a second request
        // to resume it. Do not send a new user message for either protocol.
        topic = APPROVE;
        payload = match pump.detached().await {
            Ok(payload) => payload,
            Err(error) => return error,
        };
    }
}
