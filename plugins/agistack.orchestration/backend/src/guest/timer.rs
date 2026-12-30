//! Durable Host timer orchestration, schedule creation/cancellation, misfire
//! handling, exponential delivery retry with dead-lettering, and supervision
//! intervention for standalone `agistack.orchestration`.
use agistack_agent_runtime_contracts::{AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_SEND};
use agistack_orchestration_contracts::{ScheduleDto, TOPIC_SCHEDULE_FIRED};
use agistack_plugin_sdk::{
    AbiTimerArmRequest, AbiTimerCallbackAction, EventEnvelope, GuestHostApi, PluginError,
    PluginHttpRequest, PluginHttpResponse,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::planning::PlannedSchedule;
use super::state::{
    authorize_session, error_response, json_response, load_journal, mutate_journal,
    next_after_occurrence, probe_schedule_route, PendingDelivery, ScheduleEntry, PERM_READ,
    PERM_WRITE,
};

pub(super) const TOPIC_TIMER_FIRED: &str = "orchestration.timer.fired";
const DEFAULT_MISFIRE_GRACE_MS: i64 = 15 * 60 * 1_000;
const MAX_RETRIES: u32 = 12;

fn fire_timer_id(schedule_id: &str) -> String {
    format!("sched-fire:{schedule_id}")
}

fn deliver_timer_id(operation_id: &str) -> String {
    format!("sched-deliver:{operation_id}")
}

fn delivery_backoff_ms(attempt: u32) -> i64 {
    (3_000i64 << attempt.min(6)).min(300_000)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MisfirePolicy {
    CoalesceOnce,
    SkipMissed,
}

fn configured_misfire_policy(host: &GuestHostApi) -> (MisfirePolicy, i64) {
    let settings = host.settings_get();
    let policy = match settings
        .get("misfire_policy")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some("skip_missed") => MisfirePolicy::SkipMissed,
        _ => MisfirePolicy::CoalesceOnce,
    };
    let grace_ms = settings
        .get("misfire_grace_ms")
        .and_then(Value::as_i64)
        .filter(|&ms| ms > 0)
        .unwrap_or(DEFAULT_MISFIRE_GRACE_MS);
    (policy, grace_ms)
}

pub(super) async fn create_schedule_entry(
    host: &GuestHostApi,
    planned: PlannedSchedule,
    legacy_id: Option<String>,
) -> Result<ScheduleDto, PluginError> {
    let raw_uuid = host.timer_mint_id().await?;
    let id = match legacy_id.as_deref() {
        Some(_) => format!("shared-legacy-{raw_uuid}"),
        None => format!("shared-{raw_uuid}"),
    };
    let session_id = if planned.tenant_wide {
        format!("sched-{id}")
    } else {
        planned.scope_id.clone()
    };
    let auth = authorize_session(host, &session_id, planned.tenant_wide).await?;
    if let Some(expected_stamp) = planned.expected_session_stamp {
        if !auth
            .session_identity
            .ends_with(&format!(":{expected_stamp}"))
        {
            return Err(PluginError::new("conflict", "schedule session changed"));
        }
    }
    let active = planned.next_fire_at_ms.is_some();
    let entry = ScheduleEntry {
        id: id.clone(),
        scope_id: planned.scope_id,
        title: planned.title,
        prompt: planned.prompt,
        spec: planned.spec,
        next_fire_at_ms: planned.next_fire_at_ms,
        active,
        prompt_only: planned.prompt_only,
        tenant_wide: planned.tenant_wide,
        session_id: session_id.clone(),
        session_identity: auth.session_identity,
        pending_operation_id: None,
        failed_due_ms: None,
        legacy_id: legacy_id.clone(),
    };
    let dto = entry.to_dto();
    let inserted = mutate_journal(host, PERM_WRITE, |state| {
        if let Some(source) = legacy_id.as_deref() {
            if state
                .entries
                .values()
                .any(|existing| existing.legacy_id.as_deref() == Some(source))
            {
                return None;
            }
        }
        state.entries.insert(id.clone(), entry.clone());
        Some((entry.clone(), None))
    })
    .await?;
    let Some(saved) = inserted else {
        return Err(PluginError::new(
            "conflict",
            "legacy schedule already assigned",
        ));
    };
    if let Some(fire_at_ms) = saved.next_fire_at_ms {
        host.timer_arm(AbiTimerArmRequest {
            timer_id: fire_timer_id(&saved.id),
            fire_at_ms,
            callback_topic: TOPIC_TIMER_FIRED.to_owned(),
            payload: json!({ "kind": "fire", "schedule_id": saved.id }),
            session_id: (!saved.tenant_wide).then_some(saved.session_id),
        })
        .await?;
    }
    Ok(dto)
}

pub(super) async fn cancel_schedule_entry(
    host: &GuestHostApi,
    id: &str,
    required_scope: Option<&str>,
) -> Result<bool, PluginError> {
    let target_id = if id.starts_with("shared-") {
        id.to_owned()
    } else {
        format!("shared-{id}")
    };
    let outcome = mutate_journal(host, PERM_WRITE, |state| {
        let key = if state.entries.contains_key(id) {
            id.to_owned()
        } else if state.entries.contains_key(&target_id) {
            target_id.clone()
        } else {
            return None;
        };
        let entry = state.entries.get_mut(&key)?;
        if let Some(scope) = required_scope {
            if entry.scope_id != scope {
                return None;
            }
        }
        let was_active = entry.active;
        entry.active = false;
        entry.next_fire_at_ms = None;
        entry.failed_due_ms = None;
        state.failures.remove(&key);
        for pending in state.pending.values_mut() {
            if pending.schedule_id == key {
                pending.cancelled = true;
            }
        }
        Some(((key, was_active), None))
    })
    .await?;
    if let Some((key, was_active)) = outcome {
        let _ = host.timer_cancel(&fire_timer_id(&key)).await;
        return Ok(was_active);
    }
    Ok(false)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TimerPayload {
    Fire { schedule_id: String },
    Deliver { operation_id: String },
}

pub(super) async fn handle_timer_fired(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    if env.source_plugin != "host" {
        return Err(PluginError::new(
            "permission_denied",
            "orchestration timer callback requires host caller",
        ));
    }
    let inner = env.payload.get("payload").cloned().unwrap_or(env.payload);
    let parsed: TimerPayload = serde_json::from_value(inner)
        .map_err(|_| PluginError::new("invalid_request", "invalid orchestration timer payload"))?;
    let now = host.clock_now_ms().await?;
    let action = match parsed {
        TimerPayload::Fire { schedule_id } => on_fire_timer(host, &schedule_id, now).await?,
        TimerPayload::Deliver { operation_id } => {
            deliver_operation(host, &operation_id, now).await?
        }
    };
    serde_json::to_value(action).map_err(|e| PluginError::new("encode", e.to_string()))
}

async fn on_fire_timer(
    host: &GuestHostApi,
    schedule_id: &str,
    now: i64,
) -> Result<AbiTimerCallbackAction, PluginError> {
    let (_, state) = load_journal(host, PERM_WRITE).await?;
    let Some(entry) = state.entries.get(schedule_id).cloned() else {
        return Ok(AbiTimerCallbackAction::Disarm);
    };
    if !entry.active {
        return Ok(AbiTimerCallbackAction::Disarm);
    }
    let Some(due) = entry.next_fire_at_ms else {
        return Ok(AbiTimerCallbackAction::Disarm);
    };
    if due > now {
        return Ok(AbiTimerCallbackAction::Reschedule {
            next_fire_at_ms: due,
            payload: None,
        });
    }
    if entry.pending_operation_id.is_some()
        || state.pending.values().any(|p| p.schedule_id == schedule_id)
    {
        // Wait for the preceding occurrence receipt before claiming the next occurrence.
        return Ok(AbiTimerCallbackAction::Reschedule {
            next_fire_at_ms: now.saturating_add(3_000),
            payload: None,
        });
    }

    let valid_session = authorize_session(host, &entry.session_id, false)
        .await
        .is_ok_and(|auth| auth.session_identity == entry.session_identity);
    if !valid_session {
        let _ = mutate_journal(host, PERM_WRITE, |s| {
            let row = s.entries.get_mut(schedule_id)?;
            row.active = false;
            row.next_fire_at_ms = None;
            Some(((), None))
        })
        .await;
        return Ok(AbiTimerCallbackAction::Disarm);
    }

    let (misfire_policy, misfire_grace_ms) = configured_misfire_policy(host);
    let misfire_lag_ms = now.saturating_sub(due);
    let skip_misfired =
        misfire_policy == MisfirePolicy::SkipMissed && misfire_lag_ms > misfire_grace_ms;
    let next = next_after_occurrence(&entry.spec, now)
        .ok_or_else(|| PluginError::new("schedule", "invalid recurrence"))?;

    let message = if skip_misfired || entry.prompt.trim().is_empty() {
        None
    } else {
        let occ = crate::policy::process(
            "schedule.occurrence",
            json!({
                "kind": entry.spec.kind_name(),
                "projected_ms": next,
                "now_ms": now,
                "due_ms": due,
                "misfire_lag_ms": misfire_lag_ms,
                "id": entry.id,
                "title": entry.title,
                "prompt": entry.prompt,
                "prompt_only": entry.prompt_only,
            }),
        )
        .map_err(|reason| PluginError::new("policy", reason))?;
        let msg = occ["message"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| PluginError::new("policy", "empty schedule occurrence message"))?
            .to_owned();
        if entry.prompt_only && msg != entry.prompt {
            return Err(PluginError::new("policy", "prompt_only mismatch"));
        }
        Some(msg)
    };

    let op_id = if message.is_some() {
        Some(format!("sched-{}", host.timer_mint_id().await?))
    } else {
        None
    };

    let claimed = mutate_journal(host, PERM_WRITE, |s| {
        let has_pending = s.pending.values().any(|p| p.schedule_id == schedule_id);
        let row = s.entries.get_mut(schedule_id)?;
        if !row.active || row.next_fire_at_ms != Some(due) || has_pending {
            return None;
        }
        row.next_fire_at_ms = next;
        row.active = next.is_some();
        if let (Some(op), Some(msg)) = (op_id.clone(), message.clone()) {
            row.pending_operation_id = Some(op.clone());
            s.pending.insert(
                op.clone(),
                PendingDelivery {
                    operation_id: op,
                    schedule_id: row.id.clone(),
                    session_id: row.session_id.clone(),
                    session_identity: row.session_identity.clone(),
                    due_ms: due,
                    title: row.title.clone(),
                    message: msg,
                    prompt_only: row.prompt_only,
                    cancelled: false,
                    received: false,
                    attempts: 0,
                    retry_at_ms: now,
                },
            );
        }
        Some((row.tenant_wide, None))
    })
    .await?;

    let Some(tenant_wide) = claimed else {
        return Ok(match next {
            Some(next_fire_at_ms) => AbiTimerCallbackAction::Reschedule {
                next_fire_at_ms,
                payload: None,
            },
            None => AbiTimerCallbackAction::Disarm,
        });
    };

    if let Some(op) = op_id {
        // Arm the durable retry timer BEFORE touching Agent so crashes,
        // aborted reservations, lost acknowledgements, or slot retirement
        // always recover cleanly.
        let armed = host
            .timer_arm(AbiTimerArmRequest {
                timer_id: deliver_timer_id(&op),
                fire_at_ms: now.saturating_add(3_000),
                callback_topic: TOPIC_TIMER_FIRED.to_owned(),
                payload: json!({ "kind": "deliver", "operation_id": op }),
                session_id: (!tenant_wide).then_some(entry.session_id.clone()),
            })
            .await
            .is_ok();
        let delivered = deliver_operation(host, &op, now).await;
        if matches!(delivered, Ok(AbiTimerCallbackAction::Disarm)) {
            if armed {
                let _ = host.timer_cancel(&deliver_timer_id(&op)).await;
            }
        } else if !armed {
            let _ = mutate_journal(host, PERM_WRITE, |s| {
                let removed = s.pending.remove(&op)?;
                if let Some(row) = s.entries.get_mut(&removed.schedule_id) {
                    if row.pending_operation_id.as_deref() == Some(op.as_str()) {
                        row.pending_operation_id = None;
                    }
                    row.failed_due_ms = Some(removed.due_ms);
                }
                s.record_failure(&removed, "timer_arm_failed");
                Some(((), None))
            })
            .await;
        }
    } else if !skip_misfired && entry.prompt.trim().is_empty() {
        let _ = host
            .events_publish(
                TOPIC_SCHEDULE_FIRED,
                json!({
                    "schedule_id": entry.id,
                    "session_id": entry.scope_id,
                    "title": entry.title,
                    "due_ms": due,
                    "confirmed": true,
                }),
            )
            .await;
    }

    Ok(match next {
        Some(next_fire_at_ms) => AbiTimerCallbackAction::Reschedule {
            next_fire_at_ms,
            payload: None,
        },
        None => AbiTimerCallbackAction::Disarm,
    })
}

pub(super) async fn deliver_operation(
    host: &GuestHostApi,
    operation_id: &str,
    now: i64,
) -> Result<AbiTimerCallbackAction, PluginError> {
    let (_, state) = load_journal(host, PERM_WRITE).await?;
    let Some(delivery) = state.pending.get(operation_id).cloned() else {
        return Ok(AbiTimerCallbackAction::Disarm);
    };
    if delivery.attempts >= MAX_RETRIES {
        let receipt = json!({
            "schedule_id": delivery.schedule_id,
            "session_id": delivery.session_id,
            "due_ms": delivery.due_ms,
            "operation_id": operation_id,
            "status": "dead_letter",
            "attempts": delivery.attempts,
        });
        let settled = mutate_journal(host, PERM_WRITE, |s| {
            let removed = s.pending.remove(operation_id)?;
            if let Some(entry) = s.entries.get_mut(&removed.schedule_id) {
                if entry.pending_operation_id.as_deref() == Some(operation_id) {
                    entry.pending_operation_id = None;
                }
                entry.failed_due_ms = Some(removed.due_ms);
            }
            s.record_failure(&removed, "dead_letter");
            Some((
                (),
                Some((
                    removed.schedule_id,
                    operation_id.to_owned(),
                    receipt.clone(),
                )),
            ))
        })
        .await?;
        if settled.is_some() {
            let _ = host
                .events_publish(
                    TOPIC_SCHEDULE_FIRED,
                    json!({
                        "schedule_id": delivery.schedule_id,
                        "session_id": delivery.session_id,
                        "title": delivery.title,
                        "due_ms": delivery.due_ms,
                        "confirmed": false,
                        "dead_letter": true,
                        "operation_id": operation_id,
                    }),
                )
                .await;
        }
        return Ok(AbiTimerCallbackAction::Disarm);
    }

    let backoff = delivery_backoff_ms(delivery.attempts);
    let next_retry = now.saturating_add(backoff);
    let query_reply = send_agent_command(host, &delivery, None, None).await;
    let Ok(mut reply) = query_reply else {
        bump_retry_attempt(host, operation_id, next_retry).await;
        return Ok(AbiTimerCallbackAction::Reschedule {
            next_fire_at_ms: next_retry,
            payload: None,
        });
    };

    let decision = classify_receipt(&delivery, &reply)?;
    if decision == "send" && !delivery.cancelled && !delivery.received {
        let still_valid = authorize_session(host, &delivery.session_id, false)
            .await
            .is_ok_and(|auth| auth.session_identity == delivery.session_identity);
        if !still_valid {
            reply = rejected_reply(&delivery.session_id, operation_id);
        } else {
            let local_ok =
                !delivery.prompt_only || probe_schedule_route(host, &delivery.session_id).await;
            reply = if local_ok {
                match send_agent_command(host, &delivery, Some(&delivery.message), None).await {
                    Ok(r) => r,
                    Err(_) => {
                        bump_retry_attempt(host, operation_id, next_retry).await;
                        return Ok(AbiTimerCallbackAction::Reschedule {
                            next_fire_at_ms: next_retry,
                            payload: None,
                        });
                    }
                }
            } else {
                rejected_reply(&delivery.session_id, operation_id)
            };
        }
    }

    settle_delivery(host, &delivery, &reply, next_retry).await
}

async fn bump_retry_attempt(host: &GuestHostApi, operation_id: &str, next_retry: i64) {
    let _ = mutate_journal(host, PERM_WRITE, |s| {
        let row = s.pending.get_mut(operation_id)?;
        row.attempts = row.attempts.saturating_add(1);
        row.retry_at_ms = next_retry;
        Some(((), None))
    })
    .await;
}

pub(super) async fn send_agent_command(
    host: &GuestHostApi,
    d: &PendingDelivery,
    message: Option<&str>,
    intervention: Option<&InterventionInput>,
) -> Result<Value, PluginError> {
    let mut payload = json!({
        "session_id": d.session_id,
        "operation_id": d.operation_id,
        "current_operation_id": intervention.and_then(|r| r.current_operation_id.as_deref()),
        "expected_session_identity": d.session_identity,
        "require_existing": true,
        "query_only": message.is_none(),
        "message": message,
        "supervision": intervention.map(|r| &r.supervision),
    });
    if d.prompt_only && message.is_some() {
        payload["local_only"] = json!(true);
    }
    let reply = host
        .events_request_to(AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_SEND, payload)
        .await?;
    if reply["session_id"] != d.session_id || reply["operation_id"] != d.operation_id {
        return Err(PluginError::new(
            "invalid_reply",
            "mismatched agent receipt",
        ));
    }
    Ok(reply)
}

fn rejected_reply(sid: &str, op_id: &str) -> Value {
    json!({
        "operation_id": op_id,
        "session_id": sid,
        "status": "rejected",
        "failure": { "code": "SCHEDULE_TARGET_UNAVAILABLE" },
    })
}

fn classify_receipt(d: &PendingDelivery, r: &Value) -> Result<String, PluginError> {
    if r["operation_id"] != d.operation_id || r["session_id"] != d.session_id {
        return Err(PluginError::new("stale", "mismatched receipt identity"));
    }
    let res = crate::policy::process(
        "schedule.receipt",
        json!({
            "session_id": d.session_id,
            "operation_id": d.operation_id,
            "receipt": r,
        }),
    )
    .map_err(|reason| PluginError::new("policy", reason))?;
    let action = res["action"]
        .as_str()
        .ok_or_else(|| PluginError::new("policy", "missing receipt action"))?;
    match (action, r["status"].as_str()) {
        ("send", Some("not_found"))
        | ("done", Some("completed" | "failed" | "rejected" | "cancelled"))
        | (
            "wait",
            Some("unknown" | "pending" | "accepted" | "running" | "awaiting_user" | "cancelling"),
        ) => Ok(action.to_owned()),
        _ => Err(PluginError::new("stale", "unexpected receipt status")),
    }
}

async fn settle_delivery(
    host: &GuestHostApi,
    d: &PendingDelivery,
    reply: &Value,
    next_retry: i64,
) -> Result<AbiTimerCallbackAction, PluginError> {
    let final_action = classify_receipt(d, reply)?;
    let cancelled = final_action == "send" && d.cancelled && !d.received;
    if final_action == "send" && !cancelled {
        bump_retry_attempt(host, &d.operation_id, next_retry).await;
        return Ok(AbiTimerCallbackAction::Reschedule {
            next_fire_at_ms: next_retry,
            payload: None,
        });
    }
    let confirmed = reply["status"] == "completed";
    let status_str = if cancelled {
        "cancelled"
    } else {
        reply["status"].as_str().unwrap_or("unknown")
    };
    let receipt = json!({
        "code": reply["failure"]["code"],
        "revision": reply["revision"],
        "schedule_id": d.schedule_id,
        "session_id": d.session_id,
        "due_ms": d.due_ms,
        "operation_id": d.operation_id,
        "status": status_str,
    });
    if final_action == "done" || cancelled {
        let committed = mutate_journal(host, PERM_WRITE, |s| {
            let removed = s.pending.remove(&d.operation_id)?;
            if let Some(entry) = s.entries.get_mut(&removed.schedule_id) {
                if entry.pending_operation_id.as_deref() == Some(d.operation_id.as_str()) {
                    entry.pending_operation_id = None;
                }
                entry.failed_due_ms =
                    (!confirmed && status_str != "cancelled").then_some(removed.due_ms);
            }
            s.record_failure(&removed, status_str);
            Some((
                (),
                Some((removed.schedule_id, d.operation_id.clone(), receipt.clone())),
            ))
        })
        .await?;
        if committed.is_some() && final_action == "done" {
            let _ = host
                .events_publish(
                    TOPIC_SCHEDULE_FIRED,
                    json!({
                        "schedule_id": d.schedule_id,
                        "session_id": d.session_id,
                        "title": d.title,
                        "due_ms": d.due_ms,
                        "confirmed": confirmed,
                        "operation_id": d.operation_id,
                    }),
                )
                .await;
        }
        return Ok(AbiTimerCallbackAction::Disarm);
    }
    let _ = mutate_journal(host, PERM_WRITE, |s| {
        let row = s.pending.get_mut(&d.operation_id)?;
        row.received = true;
        row.attempts = row.attempts.saturating_add(1);
        row.retry_at_ms = next_retry;
        Some(((), None))
    })
    .await;
    Ok(AbiTimerCallbackAction::Reschedule {
        next_fire_at_ms: next_retry,
        payload: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InterventionInput {
    pub schedule_id: String,
    pub due_ms: i64,
    pub operation_id: String,
    pub current_operation_id: Option<String>,
    pub supervision: Value,
}

pub(super) fn project_receipt(row: &mut Value, reply: &Value) {
    if row["operation_id"] != reply["operation_id"] || row["session_id"] != reply["session_id"] {
        return;
    }
    row["status"] = reply["status"].clone();
    row["revision"] = reply["revision"].clone();
    row["code"] = reply["failure"]["code"].clone();
    row["actions"] = reply["failure"]["actions"].clone();
    row["supervision_target"] = reply["supervision_target"].clone();
    row["supervision_restriction"] = reply["supervision_restriction"].clone();
    row["reserved_supervision_action"] = reply["reserved_supervision_action"].clone();
    row["current_operation_id"] = reply["current_operation_id"].clone();
}

pub(super) async fn handle_supervision(
    host: &GuestHostApi,
    req: &PluginHttpRequest,
) -> PluginHttpResponse {
    let Ok(input) = serde_json::from_slice::<InterventionInput>(&req.body) else {
        return error_response(400, "invalid intervention");
    };
    if req.body.len() > 32 * 1024
        || !input.supervision.is_object()
        || !host
            .check_principal_permission("agistack.agent-runtime:write")
            .await
            .unwrap_or(false)
    {
        return error_response(403, "schedule review denied");
    }
    let stale = || error_response(409, "check the original schedule occurrence");
    let Ok((_, state)) = load_journal(host, PERM_READ).await else {
        return error_response(503, "schedule journal unavailable");
    };
    let Some(delivery) = state.pending.get(&input.operation_id) else {
        return stale();
    };
    if delivery.schedule_id != input.schedule_id
        || delivery.due_ms != input.due_ms
        || input.supervision["session_id"] != delivery.session_id
    {
        return stale();
    }
    let valid = authorize_session(host, &delivery.session_id, false)
        .await
        .is_ok_and(|auth| auth.session_identity == delivery.session_identity);
    if !valid {
        return stale();
    }
    let Ok(reply) = send_agent_command(host, delivery, None, Some(&input)).await else {
        return stale();
    };
    let now = host.clock_now_ms().await.unwrap_or(0);
    let _ = settle_delivery(host, delivery, &reply, now.saturating_add(3_000)).await;
    let mut row = json!({
        "schedule_id": input.schedule_id,
        "session_id": reply["session_id"],
        "due_ms": input.due_ms,
        "operation_id": input.operation_id,
    });
    project_receipt(&mut row, &reply);
    json_response(200, row)
}
