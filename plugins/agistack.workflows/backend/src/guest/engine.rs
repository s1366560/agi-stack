//! Dual-slot pinned policy evaluation and workflow step execution engine
//! (`AgentPrompt`, `PtcScript`, `ApprovalGate`, and `host.task` `fan_out` `Parallel`).
use std::future::Future;
use std::pin::Pin;

use agistack_agent_runtime_contracts::{
    tool_invoke_topic, AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_SEND,
};
use agistack_plugin_sdk::{AbiHostRuntimeInfo, GuestHostApi, PluginError};
use agistack_workflows_contracts::{
    WorkflowDefinition, WorkflowIntervention, WorkflowStep, WorkflowStepOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::catalog::{authorize_session, HOST_TASK};
use super::checkpoint::{
    aggregate, compatible, flatten_step, mark_retry, mint_hex_32, mint_uuid_v4, operation_marker,
    seal, step_task_id, summary_json, update_summaries, width, WorkflowCheckpoint,
    WorkflowRunRecord, DEFAULT_APPROVAL_GATE_TTL_MS, RESUME, RUN_LEASE_TTL_MS, WAIT,
};
use super::journal::{commit_run, read_run_entry, PERM_READ, PERM_WRITE};

pub(super) const TOPIC_INTERNAL_STEP: &str = "workflows.internal.step";
pub(super) const TOPIC_INTERNAL_BRANCH: &str = "workflows.internal.branch";
pub(super) const TOPIC_INTERNAL_INTERRUPT: &str = "workflows.internal.interrupt";
const MAX_FAN_OUT_CONCURRENCY: usize = 4;
const FAN_OUT_TIMEOUT_MS: u64 = 28_000;

pub(super) struct ExecCtx<'a> {
    pub info: &'a AbiHostRuntimeInfo,
    pub session_identity: &'a str,
    pub session_generation: Option<i64>,
    pub intervention: Option<&'a WorkflowIntervention>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct BranchTaskPayload {
    pub step: WorkflowStep,
    pub session_id: String,
    pub session_identity: String,
    pub session_generation: Option<i64>,
    pub prior: Vec<WorkflowStepOutcome>,
    pub send: bool,
    pub intervention: Option<WorkflowIntervention>,
    #[serde(default)]
    pub entropy_hex: String,
}

pub(super) async fn eval_prepare(
    host: &GuestHostApi,
    cp: &WorkflowCheckpoint,
) -> Result<WorkflowDefinition, PluginError> {
    let raw = host
        .eval_pinned_policy(
            &cp.artifact,
            "workflow.prepare",
            json!({ "definition": &cp.definition, "input": &cp.input }),
        )
        .await
        .map_err(|_| PluginError::new("storage", "workflow policy unavailable"))?;
    let def: WorkflowDefinition = serde_json::from_value(raw)
        .map_err(|_| PluginError::new("invalid_request", "invalid workflow definition or input"))?;
    if def.id != cp.definition.id || !compatible(&cp.definition.steps, &def.steps) {
        return Err(PluginError::new(
            "conflict",
            "approval unavailable or stale",
        ));
    }
    Ok(def)
}

pub(super) async fn eval_decision(
    host: &GuestHostApi,
    cp: &WorkflowCheckpoint,
    approve: bool,
    siblings: bool,
    more: bool,
) -> Result<String, PluginError> {
    let verdict = if approve { "completed" } else { "rejected" };
    let reply = host
        .eval_pinned_policy(
            &cp.artifact,
            "workflow.decision",
            json!({ "approve": approve, "siblings": siblings, "more": more }),
        )
        .await
        .map_err(|_| PluginError::new("storage", "workflow policy unavailable"))?;
    let status = reply["status"]
        .as_str()
        .ok_or_else(|| PluginError::new("conflict", "approval unavailable or stale"))?;
    let legal = reply["gate"] == verdict
        && match status {
            "rejected" => !approve,
            WAIT => approve && siblings,
            "running" => approve && !siblings && more,
            "completed" => approve && !siblings && !more,
            _ => false,
        };
    if !legal {
        return Err(PluginError::new(
            "conflict",
            "approval unavailable or stale",
        ));
    }
    Ok(status.to_owned())
}

async fn verify_session_generation(
    host: &GuestHostApi,
    sid: &str,
    expected_identity: &str,
    expected_generation: Option<i64>,
) -> Result<(), PluginError> {
    if expected_generation.is_none() {
        return Ok(());
    }
    let auth = authorize_session(host, sid, false).await?;
    if auth.session_identity != expected_identity || auth.session_generation != expected_generation
    {
        return Err(PluginError::new("conflict", "workflow session changed"));
    }
    Ok(())
}

fn leaf(
    id: &str,
    kind: &str,
    output: Result<String, (&'static str, String)>,
) -> WorkflowStepOutcome {
    let (status, out) = match output {
        Ok(text) => ("completed", text),
        Err(("cancelled", _)) => ("cancelled", "Execution cancelled".to_owned()),
        Err(("resumable", _)) if kind == "agent_prompt" => (RESUME, String::new()),
        Err(_) => ("failed", "Execution failed".to_owned()),
    };
    WorkflowStepOutcome {
        step_id: id.to_owned(),
        kind: kind.to_owned(),
        status: status.to_owned(),
        output: out,
    }
}

#[derive(Clone, Copy)]
struct SessionRef<'a> {
    id: &'a str,
    identity: &'a str,
    generation: Option<i64>,
}

struct AgentStepArgs<'a> {
    session: SessionRef<'a>,
    prior: &'a WorkflowStepOutcome,
    send: bool,
    prompt: &'a str,
    preset_id: Option<&'a str>,
    intervention: Option<&'a WorkflowIntervention>,
    entropy_hex: &'a str,
}

struct ReservePos<'a> {
    index: usize,
    offset: usize,
    binding: &'a str,
    call: Option<&'a str>,
}

async fn run_tracked_agent_step(
    host: &GuestHostApi,
    args: AgentStepArgs<'_>,
) -> WorkflowStepOutcome {
    let AgentStepArgs {
        session,
        prior,
        send,
        prompt,
        preset_id,
        intervention,
        entropy_hex,
    } = args;
    let sid = session.id;
    let Some(mut data) = operation_marker(prior) else {
        return prior.clone();
    };
    if verify_session_generation(host, sid, session.identity, session.generation)
        .await
        .is_err()
    {
        return leaf(
            &prior.step_id,
            "agent_prompt",
            Err(("failed", String::new())),
        );
    }
    let op = data["operation_id"].clone();
    let current = data["current_operation_id"].as_str().or(op.as_str());
    let mut command = json!({
        "session_id": sid,
        "operation_id": op,
        "current_operation_id": current,
        "expected_session_identity": session.identity,
        "require_existing": true,
        "query_only": !send,
    });
    if send {
        command["message"] = json!(prompt);
        command["preset_id"] = json!(preset_id);
    } else if let Some(input) = intervention {
        if current == Some(input.operation_id.as_str()) {
            command["supervision"] = input.supervision.clone();
        }
    } else if data["status"] == "failed"
        && data["actions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v == "resume"))
    {
        let now_ms = host.clock_now_ms().await.unwrap_or(0);
        let req_id = mint_uuid_v4(
            now_ms,
            entropy_hex,
            &format!("resume:{sid}:{}", prior.step_id),
        );
        command["resume"] = json!({
            "session_id": sid,
            "request_id": req_id,
            "expected_revision": data["revision"],
        });
    }
    let reply = host
        .events_request_to(AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_SEND, command)
        .await
        .ok()
        .filter(|v| v["operation_id"] == op && v["session_id"] == sid)
        .unwrap_or(Value::Null);
    let mut status = reply["status"].as_str().unwrap_or("unknown");
    let id = &prior.step_id;
    match status {
        "completed" => {
            if let Some(text) = reply["final_text"].as_str() {
                return leaf(id, "agent_prompt", Ok(text.to_owned()));
            }
            status = "unknown";
        }
        "cancelled" => {
            return leaf(id, "agent_prompt", Err(("cancelled", "agent ended".into())));
        }
        "rejected" | "failed"
            if !reply["failure"]["actions"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "resume")) =>
        {
            return leaf(id, "agent_prompt", Err(("failed", "agent failed".into())));
        }
        _ => {}
    }
    data["status"] = json!(status);
    data["revision"] = reply["revision"].clone();
    data["code"] = reply["failure"]["code"].clone();
    data["actions"] = json!(reply["failure"]["actions"]
        .as_array()
        .cloned()
        .unwrap_or_default());
    data["supervision_target"] = reply["supervision_target"].clone();
    data["supervision_restriction"] = reply["supervision_restriction"].clone();
    data["reserved_supervision_action"] = reply["reserved_supervision_action"].clone();
    data["current_operation_id"] = reply["current_operation_id"].clone();
    WorkflowStepOutcome {
        output: data.to_string(),
        ..prior.clone()
    }
}

async fn run_ptc_step(
    host: &GuestHostApi,
    session: SessionRef<'_>,
    program_id: &str,
    source: &str,
    allowed_tools: &[String],
) -> WorkflowStepOutcome {
    if verify_session_generation(host, session.id, session.identity, session.generation)
        .await
        .is_err()
    {
        return leaf(program_id, "ptc_script", Err(("failed", String::new())));
    }
    let reply = host
        .events_request(
            &tool_invoke_topic("run_code"),
            json!({
                "session_id": session.id,
                "arguments": {
                    "program_id": program_id,
                    "source": source,
                    "allowed_tools": allowed_tools,
                },
            }),
        )
        .await;
    let res = match reply {
        Ok(val) => val
            .get("output")
            .filter(|_| val["is_error"] != true)
            .map(|v| match v {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .ok_or(("failed", "missing or failed program result".to_owned())),
        Err(err) => Err(("failed", err.message)),
    };
    leaf(program_id, "ptc_script", res)
}

pub(super) fn execute_step<'a>(
    host: &'a GuestHostApi,
    payload: BranchTaskPayload,
) -> Pin<Box<dyn Future<Output = Vec<WorkflowStepOutcome>> + 'a>> {
    Box::pin(async move {
        let BranchTaskPayload {
            step,
            session_id,
            session_identity,
            session_generation,
            prior,
            send,
            intervention,
            entropy_hex,
        } = payload;
        if prior.last().is_some_and(|out| {
            out.status != RESUME
                && !(send
                    && matches!(
                        step,
                        WorkflowStep::PtcScript { .. } | WorkflowStep::Parallel { .. }
                    ))
        }) {
            return prior;
        }
        let session = SessionRef {
            id: &session_id,
            identity: &session_identity,
            generation: session_generation,
        };
        match step {
            WorkflowStep::AgentPrompt {
                prompt, preset_id, ..
            } if !prior.is_empty() => vec![
                run_tracked_agent_step(
                    host,
                    AgentStepArgs {
                        session,
                        prior: &prior[0],
                        send,
                        prompt: &prompt,
                        preset_id: preset_id.as_deref(),
                        intervention: intervention.as_ref(),
                        entropy_hex: &entropy_hex,
                    },
                )
                .await,
            ],
            WorkflowStep::AgentPrompt { id, .. } => {
                vec![leaf(
                    &id,
                    "agent_prompt",
                    Err(("failed", "unreserved agent step".into())),
                )]
            }
            WorkflowStep::PtcScript {
                id,
                source,
                allowed_tools,
            } => vec![run_ptc_step(host, session, &id, &source, &allowed_tools).await],
            WorkflowStep::ApprovalGate { id, prompt } => {
                let paused_at_ms = host.clock_now_ms().await.unwrap_or(0);
                let gate_ttl_ms = DEFAULT_APPROVAL_GATE_TTL_MS;
                let expires_at_ms = paused_at_ms.saturating_add(gate_ttl_ms);
                let call_id = format!(
                    "wf-gate-{id}-{}",
                    mint_hex_32(
                        paused_at_ms,
                        &entropy_hex,
                        &format!("gate:{session_id}:{id}")
                    )
                );
                vec![WorkflowStepOutcome {
                    step_id: id,
                    kind: "approval_gate".to_owned(),
                    status: WAIT.to_owned(),
                    output: json!({
                        "approval_call_id": call_id,
                        "prompt": prompt,
                        "paused_at_ms": paused_at_ms,
                        "gate_ttl_ms": gate_ttl_ms,
                        "expires_at_ms": expires_at_ms,
                    })
                    .to_string(),
                }]
            }
            WorkflowStep::Parallel { id, branches } => {
                let combined = execute_parallel_branches(
                    host,
                    session,
                    &branches,
                    &prior,
                    send,
                    intervention.as_ref(),
                    &entropy_hex,
                )
                .await;
                let mut out = combined;
                out.push(WorkflowStepOutcome {
                    step_id: id,
                    kind: "parallel".to_owned(),
                    status: aggregate(&out).to_owned(),
                    output: json!({ "branches": summary_json(&out) }).to_string(),
                });
                out
            }
        }
    })
}

async fn execute_parallel_branches(
    host: &GuestHostApi,
    session: SessionRef<'_>,
    branches: &[WorkflowStep],
    prior: &[WorkflowStepOutcome],
    send: bool,
    intervention: Option<&WorkflowIntervention>,
    entropy_hex: &str,
) -> Vec<WorkflowStepOutcome> {
    let mut items = Vec::with_capacity(branches.len());
    let mut offset = 0usize;
    for (idx, branch) in branches.iter().enumerate() {
        let start = offset;
        offset += width(branch);
        let slice = prior.get(start..offset).unwrap_or_default().to_vec();
        items.push(BranchTaskPayload {
            step: branch.clone(),
            session_id: session.id.to_owned(),
            session_identity: session.identity.to_owned(),
            session_generation: session.generation,
            prior: slice,
            send,
            intervention: intervention.cloned(),
            entropy_hex: format!("{entropy_hex}:b{idx}"),
        });
    }
    if items.len() <= 1 {
        let mut combined = Vec::new();
        for item in items {
            combined.extend(execute_step(host, item).await);
        }
        return combined;
    }
    let max_concurrency = items.len().min(MAX_FAN_OUT_CONCURRENCY);
    let json_items: Vec<Value> = items.iter().map(|i| json!(i)).collect();
    if let Ok(reply) = host
        .events_request(
            HOST_TASK,
            json!({
                "op": "fan_out",
                "topic": TOPIC_INTERNAL_BRANCH,
                "items": json_items,
                "max_concurrency": max_concurrency,
                "timeout_ms": FAN_OUT_TIMEOUT_MS,
            }),
        )
        .await
    {
        if let Some(results) = reply.get("results").and_then(Value::as_array) {
            if results.len() == items.len() {
                let mut combined = Vec::new();
                for (entry, item) in results.iter().zip(&items) {
                    if entry["ok"] == true {
                        if let Ok(outcomes) = serde_json::from_value::<Vec<WorkflowStepOutcome>>(
                            entry["value"].clone(),
                        ) {
                            combined.extend(outcomes);
                            continue;
                        }
                    }
                    combined.extend(fallback_failed_branch(&item.step));
                }
                return combined;
            }
        }
    }
    // Fallback to sequential execution if host.task is unavailable in a minimal harness.
    let mut combined = Vec::new();
    for item in items {
        combined.extend(execute_step(host, item).await);
    }
    combined
}

fn fallback_failed_branch(step: &WorkflowStep) -> Vec<WorkflowStepOutcome> {
    match step {
        WorkflowStep::AgentPrompt { id, .. } => {
            vec![leaf(id, "agent_prompt", Err(("failed", String::new())))]
        }
        WorkflowStep::PtcScript { id, .. } => {
            vec![leaf(id, "ptc_script", Err(("failed", String::new())))]
        }
        WorkflowStep::ApprovalGate { id, .. } => {
            vec![leaf(id, "approval_gate", Err(("failed", String::new())))]
        }
        WorkflowStep::Parallel { id, branches } => {
            let mut out = Vec::new();
            for b in branches {
                out.extend(fallback_failed_branch(b));
            }
            out.push(WorkflowStepOutcome {
                step_id: id.clone(),
                kind: "parallel".to_owned(),
                status: "failed".to_owned(),
                output: json!({ "branches": summary_json(&out) }).to_string(),
            });
            out
        }
    }
}

async fn reserve_operations(
    host: &GuestHostApi,
    ctx: &ExecCtx<'_>,
    seq: &mut i64,
    current: &mut WorkflowRunRecord,
    step: &WorkflowStep,
    pos: ReservePos<'_>,
) -> Result<bool, PluginError> {
    let ReservePos {
        index,
        offset,
        binding,
        call,
    } = pos;
    if current.steps.len() != offset {
        return Ok(false);
    }
    let mut flattened = Vec::new();
    flatten_step(step, index + 1, &mut flattened);
    if !flattened
        .iter()
        .any(|(_, s)| matches!(s, WorkflowStep::AgentPrompt { .. }))
    {
        return Ok(false);
    }
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let mut prepared = current.clone();
    for (slot, (_, child)) in flattened.into_iter().enumerate() {
        let (id, kind, status, output) = match child {
            WorkflowStep::AgentPrompt { id, .. } => {
                let op_uuid = mint_uuid_v4(
                    now_ms,
                    &ctx.info.entropy_hex,
                    &format!("op:{}:{}:{}:{slot}", current.run_id, current.session_id, id),
                );
                (
                    id.clone(),
                    "agent_prompt",
                    RESUME,
                    json!({
                        "index": index,
                        "binding": binding,
                        "operation_id": format!("wfstep-{op_uuid}"),
                        "status": "pending",
                        "actions": [],
                    }),
                )
            }
            WorkflowStep::ApprovalGate { id, prompt } => {
                let call_id = format!(
                    "wf-gate-{id}-{}",
                    mint_hex_32(
                        now_ms,
                        &ctx.info.entropy_hex,
                        &format!("gate:{}:{}:{slot}", current.run_id, id),
                    )
                );
                (
                    id.clone(),
                    "approval_gate",
                    WAIT,
                    json!({
                        "approval_call_id": call_id,
                        "prompt": prompt,
                        "paused_at_ms": now_ms,
                        "gate_ttl_ms": DEFAULT_APPROVAL_GATE_TTL_MS,
                        "expires_at_ms": now_ms.saturating_add(DEFAULT_APPROVAL_GATE_TTL_MS),
                        "binding": binding,
                        "next": index + 1,
                    }),
                )
            }
            WorkflowStep::PtcScript { id, .. } => {
                (id.clone(), "ptc_script", "unconfirmed", Value::Null)
            }
            WorkflowStep::Parallel { id, .. } => {
                let start = prepared.steps.len() + 1 - width(child);
                let children = &prepared.steps[start..];
                (
                    id.clone(),
                    "parallel",
                    aggregate(children),
                    json!({ "branches": summary_json(children) }),
                )
            }
        };
        prepared.steps.push(WorkflowStepOutcome {
            step_id: id,
            kind: kind.to_owned(),
            status: status.to_owned(),
            output: output.to_string(),
        });
    }
    prepared.owner_boot_id = ctx.info.boot_id.clone();
    prepared.lease_expires_at_ms = Some(now_ms.saturating_add(RUN_LEASE_TTL_MS));
    prepared.last_decision_call_id = call.map(str::to_owned);
    seal(&mut prepared).map_err(|m| PluginError::new("conflict", m))?;
    *seq = commit_run(host, PERM_WRITE, *seq, &prepared, call, false).await?;
    *current = prepared;
    Ok(true)
}

pub(super) struct StepAdvance<'a> {
    pub seq: i64,
    pub current: WorkflowRunRecord,
    pub index: usize,
    pub call: Option<&'a str>,
    pub background_chained: bool,
}

pub(super) async fn advance_single_step(
    host: &GuestHostApi,
    ctx: &ExecCtx<'_>,
    def: &WorkflowDefinition,
    args: StepAdvance<'_>,
) -> Result<(i64, WorkflowRunRecord), PluginError> {
    let StepAdvance {
        mut seq,
        mut current,
        index,
        call,
        background_chained,
    } = args;
    let Some(step) = def.steps.get(index) else {
        return Ok((seq, current));
    };
    let offset: usize = def.steps[..index].iter().map(width).sum();
    if let Ok(Some((latest_seq, latest))) =
        read_run_entry(host, PERM_READ, &current.run_id, None).await
    {
        if latest_seq != seq || latest.status == "cancelled" {
            return Ok((latest_seq, latest));
        }
    }
    let binding = current
        .checkpoint
        .as_ref()
        .ok_or_else(|| PluginError::new("conflict", "approval unavailable or stale"))?
        .binding
        .clone();
    let send = reserve_operations(
        host,
        ctx,
        &mut seq,
        &mut current,
        step,
        ReservePos {
            index,
            offset,
            binding: &binding,
            call,
        },
    )
    .await?;
    let cp = current
        .checkpoint
        .as_ref()
        .ok_or_else(|| PluginError::new("conflict", "approval unavailable or stale"))?;
    let saved = current
        .steps
        .get(offset..)
        .ok_or_else(|| PluginError::new("conflict", "approval unavailable or stale"))?
        .to_vec();
    let mut batch = execute_step(
        host,
        BranchTaskPayload {
            step: step.clone(),
            session_id: current.session_id.clone(),
            session_identity: ctx.session_identity.to_owned(),
            session_generation: ctx.session_generation,
            prior: saved,
            send,
            intervention: ctx.intervention.cloned(),
            entropy_hex: ctx.info.entropy_hex.clone(),
        },
    )
    .await;
    mark_retry(&mut batch, index, &cp.binding);
    let more = index + 1 < def.steps.len();
    let policy_reply = host
        .eval_pinned_policy(
            &cp.artifact,
            "workflow.advance",
            json!({
                "states": batch.iter().map(|s| &s.status).collect::<Vec<_>>(),
                "more": more,
            }),
        )
        .await;
    let expected = match aggregate(&batch) {
        "completed" if more => "running",
        other => other,
    };
    let status = if policy_reply.as_ref().ok().and_then(Value::as_str) == Some(expected) {
        expected
    } else {
        for gate in batch
            .iter_mut()
            .filter(|s| s.kind == "approval_gate" && s.status == WAIT)
        {
            gate.status = "failed".to_owned();
        }
        "failed"
    };
    for gate in batch.iter_mut().filter(|s| s.kind == "approval_gate") {
        let mut payload: Value = serde_json::from_str(&gate.output)
            .map_err(|_| PluginError::new("conflict", "approval unavailable or stale"))?;
        payload["binding"] = json!(cp.binding);
        payload["next"] = json!(index + 1);
        gate.output = payload.to_string();
    }
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let mut updated = current.clone();
    updated.steps.truncate(offset);
    updated.steps.extend(batch);
    updated.status = status.to_owned();
    if status == "running" {
        updated.owner_boot_id = ctx.info.boot_id.clone();
        updated.lease_expires_at_ms = Some(now_ms.saturating_add(RUN_LEASE_TTL_MS));
        updated.active_task_id =
            (background_chained && more).then(|| step_task_id(&updated.run_id, index + 1));
    } else {
        updated.owner_boot_id = None;
        updated.lease_expires_at_ms = None;
        updated.active_task_id = None;
    }
    updated.last_decision_call_id = call.map(str::to_owned);
    if status == "failed" {
        update_summaries(&mut updated).map_err(|m| PluginError::new("conflict", m))?;
    }
    seal(&mut updated).map_err(|m| PluginError::new("conflict", m))?;
    let next_seq = commit_run(host, PERM_WRITE, seq, &updated, call, false).await?;
    Ok((next_seq, updated))
}

pub(super) async fn advance(
    host: &GuestHostApi,
    ctx: &ExecCtx<'_>,
    mut seq: i64,
    mut current: WorkflowRunRecord,
    def: &WorkflowDefinition,
    start: usize,
    call: Option<&str>,
) -> Result<WorkflowRunRecord, PluginError> {
    for index in start..def.steps.len() {
        let (next_seq, updated) = advance_single_step(
            host,
            ctx,
            def,
            StepAdvance {
                seq,
                current,
                index,
                call,
                background_chained: false,
            },
        )
        .await?;
        seq = next_seq;
        current = updated;
        if current.status != "running" {
            break;
        }
    }
    Ok(current)
}
