//! Isolated HTTP routes for standalone `agistack.workflows`:
//! `GET/POST /workflows`, `POST /workflows/{id}/run`, `GET /runs`,
//! and `POST /runs/{id}/cancel`.
use std::collections::{BTreeMap, BTreeSet};

use agistack_plugin_sdk::{
    AbiHostRuntimeInfo, GuestHostApi, PluginHttpRequest, PluginHttpResponse,
};
use agistack_workflows_contracts::{
    CreateWorkflowRequest, RunWorkflowRequest, WorkflowDefinition, WorkflowIssueDto,
};
use serde_json::{json, Value};

use super::catalog::{
    authorize_session, create_global_workflow, error_response, is_superadmin, json_response,
    load_scoped_definitions, map_err_to_http, resolve_session_roots, summary, SessionAuth,
    HOST_TASK,
};
use super::checkpoint::{
    digest, is_approval_gate_expired, mint_hex_32, mint_uuid_v4, retry_index, seal, step_task_id,
    update_summaries, validate_gate, validate_resume_request, RunScope, WorkflowCheckpoint,
    WorkflowRunRecord, RESUME, RUN_LEASE_TTL_MS, WAIT,
};
use super::engine::{
    advance, eval_decision, eval_prepare, ExecCtx, TOPIC_INTERNAL_INTERRUPT, TOPIC_INTERNAL_STEP,
};
use super::journal::{
    commit_run, list_all_recent_runs, list_session_runs, maybe_recover_orphaned, read_run_entry,
    PERM_READ, PERM_WRITE,
};

fn path_param(req: &PluginHttpRequest, key: &str, prefix: &str, suffix: &str) -> String {
    req.path_params
        .get(key)
        .cloned()
        .or_else(|| {
            req.relative_path
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(suffix))
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
}

fn build_scope<'a>(
    req: &'a PluginHttpRequest,
    sid: &'a str,
    root_paths: &'a [String],
    auth: &'a SessionAuth,
    info: &'a AbiHostRuntimeInfo,
) -> RunScope<'a> {
    let instance = match (info.project_id.as_deref(), auth.session_generation) {
        (Some(proj), Some(gen)) if !proj.trim().is_empty() && gen > 0 => {
            Some((auth.tenant_id.as_str(), proj, gen))
        }
        _ => None,
    };
    RunScope {
        tenant: &req.principal.tenant_id,
        user: &req.principal.user_id,
        sid,
        roots: root_paths,
        session_identity: &auth.session_identity,
        instance,
    }
}

pub(super) async fn handle_route(
    req: PluginHttpRequest,
    host: &GuestHostApi,
) -> PluginHttpResponse {
    match (req.method.as_str(), req.relative_path.as_str()) {
        ("GET", "/workflows") => get_workflows(req, host).await,
        ("POST", "/workflows") => post_workflows(req, host).await,
        ("POST", p) if p.starts_with("/workflows/") && p.ends_with("/run") => {
            post_workflow_run(req, host).await
        }
        ("GET", "/runs") => get_runs(req, host).await,
        ("POST", p) if p.starts_with("/runs/") && p.ends_with("/cancel") => {
            post_run_cancel(req, host).await
        }
        _ => PluginHttpResponse::not_found(),
    }
}

async fn get_workflows(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let admin = is_superadmin(host, &req).await;
    let info = match host.host_runtime_info().await {
        Ok(i) => i,
        Err(err) => return map_err_to_http(&err),
    };
    let run_id = req.query.get("run_id").map(String::as_str);
    let view_attention = req.query.get("view").map(String::as_str) == Some("attention");
    if run_id.is_some() || view_attention {
        let Some(sid) = req.query.get("session_id").map(String::as_str) else {
            return error_response(400, "session_id required");
        };
        let auth = match authorize_session(host, sid, false).await {
            Ok(a) => a,
            Err(err) => return map_err_to_http(&err),
        };
        let roots = match resolve_session_roots(host, sid, &info, admin).await {
            Ok(r) => r,
            Err(err) => return map_err_to_http(&err),
        };
        let root_paths: Vec<String> = roots.iter().map(|(_, p)| p.clone()).collect();
        let scope = build_scope(&req, sid, &root_paths, &auth, &info);
        let now_ms = host.clock_now_ms().await.unwrap_or(0);
        if let Some(id) = run_id {
            let entry = match read_run_entry(host, PERM_READ, id, None).await {
                Ok(Some(e)) => e,
                Ok(None) => return error_response(404, "workflow run unavailable"),
                Err(err) => return map_err_to_http(&err),
            };
            let (_, record) = maybe_recover_orphaned(host, &info, entry.0, entry.1, now_ms).await;
            if scope.verify(&record, id).is_err() {
                return error_response(404, "workflow run unavailable");
            }
            return json_response(200, json!(record.to_public_dto()));
        }
        let rows = match list_session_runs(host, PERM_READ, sid).await {
            Ok(r) => r,
            Err(_) => return error_response(503, "workflow storage unavailable"),
        };
        let mut issues = Vec::new();
        for (seq, rec) in rows {
            let (_, record) = maybe_recover_orphaned(host, &info, seq, rec, now_ms).await;
            if matches!(record.status.as_str(), "failed" | "interrupted" | RESUME)
                && scope.verify(&record, &record.run_id).is_ok()
            {
                issues.push(WorkflowIssueDto {
                    run_id: record.run_id,
                    status: record.status,
                });
            }
        }
        return json_response(200, json!(issues));
    }

    if req.query.get("legacy").map(String::as_str) == Some("1") {
        if !admin {
            return error_response(403, "legacy export requires platform administrator");
        }
        let raw = match host.storage_get("registered_workflows:v1").await {
            Ok(Some(raw)) => raw,
            Ok(None) => return json_response(200, json!([])),
            Err(_) => return error_response(503, "legacy storage unavailable"),
        };
        let Ok(defs) = serde_json::from_value::<BTreeMap<String, WorkflowDefinition>>(raw) else {
            return error_response(503, "invalid legacy workflows");
        };
        let items: Vec<_> = defs.into_values().map(summary).collect();
        return json_response(200, json!(items));
    }

    if let Some(sid) = req.query.get("session_id").map(String::as_str) {
        if let Err(err) = authorize_session(host, sid, false).await {
            return map_err_to_http(&err);
        }
        let roots = match resolve_session_roots(host, sid, &info, admin).await {
            Ok(r) => r,
            Err(err) => return map_err_to_http(&err),
        };
        let defs = load_scoped_definitions(host, Some(sid), &roots, false).await;
        let items: Vec<_> = defs.into_values().map(summary).collect();
        return json_response(200, json!(items));
    }

    let include_active = admin && info.profile != "cloud";
    let defs = load_scoped_definitions(host, None, &[], include_active).await;
    let items: Vec<_> = defs.into_values().map(summary).collect();
    json_response(200, json!(items))
}

async fn post_workflows(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    if !is_superadmin(host, &req).await {
        return error_response(
            403,
            "forbidden: platform superadmin required to register global workflows",
        );
    }
    let body: CreateWorkflowRequest = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => return error_response(400, format!("invalid workflow definition: {e}")),
    };
    let info = match host.host_runtime_info().await {
        Ok(i) => i,
        Err(err) => return map_err_to_http(&err),
    };
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let id = match body.custom_id {
        None => format!(
            "wf-{}",
            mint_uuid_v4(
                now_ms,
                &info.entropy_hex,
                &format!(
                    "def:{}:{}:{}",
                    req.principal.tenant_id, req.principal.user_id, body.name
                ),
            )
        ),
        Some(raw) if !raw.trim().is_empty() => raw,
        Some(_) => return error_response(400, "invalid workflow ID"),
    };
    let def = WorkflowDefinition {
        id,
        name: body.name,
        description: body.description,
        steps: body.steps,
    };
    if let Err(resp) = create_global_workflow(host, &def).await {
        return resp;
    }
    json_response(200, json!(summary(def)))
}

async fn get_runs(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let admin = is_superadmin(host, &req).await;
    let info = match host.host_runtime_info().await {
        Ok(i) => i,
        Err(err) => return map_err_to_http(&err),
    };
    let limit = req
        .query
        .get("limit")
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let now_ms = host.clock_now_ms().await.unwrap_or(0);

    let single = req.query.get("session_id").cloned();
    if single.is_none() && info.shared_scheduling {
        return error_response(400, "session_id required");
    }

    let sessions: Vec<String> = match single {
        Some(sid) => vec![sid],
        None => {
            let Ok(recent) = list_all_recent_runs(host, PERM_READ, 200).await else {
                return error_response(503, "workflow storage unavailable");
            };
            let mut seen = BTreeSet::new();
            recent
                .into_iter()
                .map(|(_, r)| r.session_id)
                .filter(|sid| seen.insert(sid.clone()))
                .collect()
        }
    };

    let explicit_session = req.query.contains_key("session_id");
    let mut visible = Vec::new();
    for sid in sessions {
        let auth = match authorize_session(host, &sid, false).await {
            Ok(a) => a,
            Err(_) if !explicit_session => continue,
            Err(err) => return map_err_to_http(&err),
        };
        let roots = match resolve_session_roots(host, &sid, &info, admin).await {
            Ok(r) => r,
            Err(_) if !explicit_session => continue,
            Err(err) => return map_err_to_http(&err),
        };
        let root_paths: Vec<String> = roots.iter().map(|(_, p)| p.clone()).collect();
        let scope = build_scope(&req, &sid, &root_paths, &auth, &info);
        let Ok(rows) = list_session_runs(host, PERM_READ, &sid).await else {
            return error_response(503, "workflow storage unavailable");
        };
        let budget = limit.saturating_sub(visible.len());
        let mut active = Vec::new();
        let mut history = Vec::new();
        for (seq, rec) in rows {
            let (_, record) = maybe_recover_orphaned(host, &info, seq, rec, now_ms).await;
            let live = matches!(record.status.as_str(), "running" | WAIT | RESUME);
            if active.len() < budget
                && (live || active.len() + history.len() < budget)
                && scope.verify(&record, &record.run_id).is_ok()
            {
                if live {
                    active.push(record.to_public_dto());
                } else {
                    history.push(record.to_public_dto());
                }
            }
        }
        history.truncate(budget.saturating_sub(active.len()));
        active.extend(history);
        visible.extend(active);
        if visible.len() >= limit {
            break;
        }
    }
    json_response(200, json!(visible))
}

async fn post_run_cancel(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let run_id = path_param(&req, "id", "/runs/", "/cancel");
    if run_id.trim().is_empty() {
        return error_response(404, "workflow run unavailable");
    }
    let admin = is_superadmin(host, &req).await;
    let info = match host.host_runtime_info().await {
        Ok(i) => i,
        Err(err) => return map_err_to_http(&err),
    };
    let entry = match read_run_entry(host, PERM_READ, &run_id, None).await {
        Ok(Some(e)) => e,
        Ok(None) => return error_response(404, "workflow run unavailable"),
        Err(err) => return map_err_to_http(&err),
    };
    if let Some(q_sid) = req.query.get("session_id") {
        if q_sid != &entry.1.session_id {
            return error_response(404, "workflow run unavailable");
        }
    }
    let sid = entry.1.session_id.clone();
    let auth = match authorize_session(host, &sid, false).await {
        Ok(a) => a,
        Err(_) => return error_response(404, "workflow run unavailable"),
    };
    let roots = match resolve_session_roots(host, &sid, &info, admin).await {
        Ok(r) => r,
        Err(_) => return error_response(404, "workflow run unavailable"),
    };
    let root_paths: Vec<String> = roots.iter().map(|(_, p)| p.clone()).collect();
    let scope = build_scope(&req, &sid, &root_paths, &auth, &info);
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let (seq, current) = maybe_recover_orphaned(host, &info, entry.0, entry.1, now_ms).await;
    if scope.verify(&current, &run_id).is_err() {
        return error_response(404, "workflow run unavailable");
    }
    if !matches!(current.status.as_str(), "running" | WAIT | RESUME) {
        return error_response(409, "workflow run changed");
    }
    let cancel_task_id = current
        .active_task_id
        .clone()
        .unwrap_or_else(|| step_task_id(&run_id, 0));
    let mut stopped = current.clone();
    stopped.status = "cancelled".to_owned();
    stopped.owner_boot_id = None;
    stopped.lease_expires_at_ms = None;
    stopped.active_task_id = None;
    if stopped.checkpoint.is_some() && seal(&mut stopped).is_err() {
        return error_response(409, "workflow run changed");
    }
    match commit_run(host, PERM_WRITE, seq, &stopped, None, false).await {
        Ok(_) => {
            let _ = host
                .events_request(
                    HOST_TASK,
                    json!({ "op": "cancel", "task_id": cancel_task_id }),
                )
                .await;
            json_response(200, json!(stopped.to_public_dto()))
        }
        Err(err) if err.code == "conflict" => error_response(409, "workflow run changed"),
        Err(_) => error_response(503, "workflow storage unavailable"),
    }
}

async fn post_workflow_run(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let workflow_id = path_param(&req, "id", "/workflows/", "/run");
    if workflow_id.trim().is_empty() {
        return error_response(400, "workflow id is required");
    }
    let background = matches!(
        req.query.get("background").map(String::as_str),
        Some("1" | "true" | "yes")
    );
    let body: RunWorkflowRequest = if req.body.is_empty() {
        RunWorkflowRequest::default()
    } else {
        match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => return error_response(400, format!("invalid workflow run request: {e}")),
        }
    };
    if body.intervention.is_some() && (body.resume_run_id.is_none() || req.body.len() > 32 * 1024) {
        return error_response(400, "invalid workflow intervention");
    }
    let create = body.session_id.is_none();
    if (create && (body.decision.is_some() || body.resume_run_id.is_some()))
        || (body.decision.is_some() && body.resume_run_id.is_some())
    {
        return error_response(400, "provide session_id and one continuation");
    }
    let admin = is_superadmin(host, &req).await;
    let info = match host.host_runtime_info().await {
        Ok(i) => i,
        Err(err) => return map_err_to_http(&err),
    };
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let sid = body.session_id.clone().unwrap_or_else(|| {
        format!(
            "wf-{workflow_id}-{}",
            mint_hex_32(
                now_ms,
                &info.entropy_hex,
                &format!(
                    "sid:{}:{}:{workflow_id}",
                    req.principal.tenant_id, req.principal.user_id
                ),
            )
        )
    });

    let auth = match authorize_session(host, &sid, create).await {
        Ok(a) => a,
        Err(err) => return map_err_to_http(&err),
    };
    let roots = match resolve_session_roots(host, &sid, &info, admin).await {
        Ok(r) => r,
        Err(err) => return map_err_to_http(&err),
    };
    let root_paths: Vec<String> = roots.iter().map(|(_, p)| p.clone()).collect();
    let scope = build_scope(&req, &sid, &root_paths, &auth, &info);
    let exec_ctx = ExecCtx {
        info: &info,
        session_identity: &auth.session_identity,
        session_generation: auth.session_generation,
        intervention: body.intervention.as_ref(),
    };

    if let Some(resume_id) = body.resume_run_id.as_deref() {
        return handle_resume(host, &workflow_id, &body, resume_id, &scope, &exec_ctx).await;
    }
    if let Some(decision) = body.decision.as_ref() {
        return handle_decision(host, &workflow_id, &body, decision, &scope, &exec_ctx).await;
    }
    handle_start_fresh(
        host,
        StartFreshReq {
            workflow_id: &workflow_id,
            sid: &sid,
            roots: &roots,
            background,
            scope: &scope,
            ctx: &exec_ctx,
        },
        body.input,
    )
    .await
}

async fn handle_resume(
    host: &GuestHostApi,
    workflow_id: &str,
    body: &RunWorkflowRequest,
    resume_id: &str,
    scope: &RunScope<'_>,
    ctx: &ExecCtx<'_>,
) -> PluginHttpResponse {
    if body.input.is_some() || body.decision.is_some() {
        return error_response(409, "approval unavailable or stale");
    }
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let entry = match read_run_entry(host, PERM_READ, resume_id, None).await {
        Ok(Some(e)) => e,
        Ok(None) => return error_response(409, "approval unavailable or stale"),
        Err(_) => return error_response(503, "workflow persistence unavailable"),
    };
    let (seq, current) = maybe_recover_orphaned(host, ctx.info, entry.0, entry.1, now_ms).await;
    let Ok(cp) = scope.verify(&current, resume_id) else {
        return error_response(409, "approval unavailable or stale");
    };
    if current.workflow_id != workflow_id {
        return error_response(409, "approval unavailable or stale");
    }
    let def = match eval_prepare(host, cp).await {
        Ok(d) => d,
        Err(err) if err.code == "storage" => {
            return error_response(503, "workflow persistence unavailable");
        }
        Err(_) => return error_response(409, "approval unavailable or stale"),
    };
    if digest(&def).ok().as_deref() != Some(cp.resolved_digest.as_str()) {
        return error_response(409, "approval unavailable or stale");
    }
    let Ok(start) = retry_index(&current, &def, &cp.binding) else {
        return error_response(409, "approval unavailable or stale");
    };
    if validate_resume_request(&current, ctx.intervention).is_err() {
        return error_response(409, "approval unavailable or stale");
    }
    let mut claimed = current.clone();
    claimed.status = "running".to_owned();
    claimed.owner_boot_id = ctx.info.boot_id.clone();
    claimed.lease_expires_at_ms = Some(now_ms.saturating_add(RUN_LEASE_TTL_MS));
    claimed.active_task_id = None;
    if seal(&mut claimed).is_err() {
        return error_response(409, "approval unavailable or stale");
    }
    let new_seq = match commit_run(host, PERM_WRITE, seq, &claimed, None, false).await {
        Ok(s) => s,
        Err(err) if err.code == "conflict" => {
            return error_response(409, "approval unavailable or stale");
        }
        Err(_) => return error_response(503, "workflow persistence unavailable"),
    };
    match advance(host, ctx, new_seq, claimed, &def, start, None).await {
        Ok(done) => json_response(200, json!(done.to_public_dto())),
        Err(err) if err.code == "storage" => {
            error_response(503, "workflow persistence unavailable")
        }
        Err(_) => error_response(409, "approval unavailable or stale"),
    }
}

async fn handle_decision(
    host: &GuestHostApi,
    workflow_id: &str,
    body: &RunWorkflowRequest,
    decision: &agistack_workflows_contracts::WorkflowDecision,
    scope: &RunScope<'_>,
    ctx: &ExecCtx<'_>,
) -> PluginHttpResponse {
    if decision.run_id.trim().is_empty() || decision.approval_call_id.trim().is_empty() {
        return error_response(409, "approval unavailable or stale");
    }
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    for _ in 0..2 {
        let entry = match read_run_entry(host, PERM_READ, &decision.run_id, None).await {
            Ok(Some(e)) => e,
            Ok(None) => return error_response(409, "approval unavailable or stale"),
            Err(_) => return error_response(503, "workflow persistence unavailable"),
        };
        let (seq, current) = maybe_recover_orphaned(host, ctx.info, entry.0, entry.1, now_ms).await;
        let Ok(cp) = scope.verify(&current, &decision.run_id) else {
            return error_response(409, "approval unavailable or stale");
        };
        if current.workflow_id != workflow_id || body.input.as_ref().is_some_and(|v| v != &cp.input)
        {
            return error_response(409, "approval unavailable or stale");
        }
        let Ok((gate, next)) =
            validate_gate(&current, &cp.definition, scope.sid, &cp.binding, decision)
        else {
            return error_response(409, "approval unavailable or stale");
        };
        let verdict = if decision.approve {
            "completed"
        } else {
            "rejected"
        };
        let call_id = decision.approval_call_id.as_str();
        if current.steps[gate].status == verdict {
            let Ok(Some((_, receipt))) =
                read_run_entry(host, PERM_READ, &decision.run_id, Some(call_id)).await
            else {
                return error_response(409, "approval unavailable or stale");
            };
            let Ok(saved) = scope.verify(&receipt, &decision.run_id) else {
                return error_response(409, "approval unavailable or stale");
            };
            let Ok((index, _)) =
                validate_gate(&receipt, &cp.definition, scope.sid, &cp.binding, decision)
            else {
                return error_response(409, "approval unavailable or stale");
            };
            if saved.binding != cp.binding
                || receipt.status == "running"
                || receipt.steps[index].status != verdict
            {
                return error_response(409, "approval unavailable or stale");
            }
            return json_response(200, json!(receipt.to_public_dto()));
        }
        if current.status != WAIT || current.steps[gate].status != WAIT {
            return error_response(409, "approval unavailable or stale");
        }
        if is_approval_gate_expired(&current.steps[gate], now_ms) {
            return error_response(409, "approval gate expired");
        }
        let def = match eval_prepare(host, cp).await {
            Ok(d) => d,
            Err(err) if err.code == "storage" => {
                return error_response(503, "workflow persistence unavailable");
            }
            Err(_) => return error_response(409, "approval unavailable or stale"),
        };
        if digest(&def).ok().as_deref() != Some(cp.resolved_digest.as_str()) {
            return error_response(409, "approval unavailable or stale");
        }
        let mut claimed = current.clone();
        claimed.steps[gate].status = verdict.to_owned();
        if update_summaries(&mut claimed).is_err() {
            return error_response(409, "approval unavailable or stale");
        }
        let siblings = claimed.steps.iter().any(|s| s.status == WAIT);
        let more = next < def.steps.len();
        let status = match eval_decision(host, cp, decision.approve, siblings, more).await {
            Ok(s) => s,
            Err(err) if err.code == "storage" => {
                return error_response(503, "workflow persistence unavailable");
            }
            Err(_) => return error_response(409, "approval unavailable or stale"),
        };
        claimed.status = status.clone();
        if status == "running" {
            claimed.owner_boot_id = ctx.info.boot_id.clone();
            claimed.lease_expires_at_ms = Some(now_ms.saturating_add(RUN_LEASE_TTL_MS));
        } else {
            claimed.owner_boot_id = None;
            claimed.lease_expires_at_ms = None;
        }
        claimed.active_task_id = None;
        claimed.last_decision_call_id = Some(call_id.to_owned());
        if seal(&mut claimed).is_err() {
            return error_response(409, "approval unavailable or stale");
        }
        match commit_run(host, PERM_WRITE, seq, &claimed, Some(call_id), false).await {
            Ok(new_seq) => {
                if status != "running" {
                    return json_response(200, json!(claimed.to_public_dto()));
                }
                return match advance(host, ctx, new_seq, claimed, &def, next, Some(call_id)).await {
                    Ok(done) => json_response(200, json!(done.to_public_dto())),
                    Err(err) if err.code == "storage" => {
                        error_response(503, "workflow persistence unavailable")
                    }
                    Err(_) => error_response(409, "approval unavailable or stale"),
                };
            }
            Err(err) if err.code == "conflict" => continue,
            Err(_) => return error_response(503, "workflow persistence unavailable"),
        }
    }
    error_response(409, "approval unavailable or stale")
}

struct StartFreshReq<'a> {
    workflow_id: &'a str,
    sid: &'a str,
    roots: &'a [(usize, String)],
    background: bool,
    scope: &'a RunScope<'a>,
    ctx: &'a ExecCtx<'a>,
}

async fn handle_start_fresh(
    host: &GuestHostApi,
    req: StartFreshReq<'_>,
    input: Option<BTreeMap<String, Value>>,
) -> PluginHttpResponse {
    let StartFreshReq {
        workflow_id,
        sid,
        roots,
        background,
        scope,
        ctx,
    } = req;
    let defs = load_scoped_definitions(host, Some(sid), roots, false).await;
    let Some(definition) = defs.get(workflow_id).cloned() else {
        return error_response(400, "workflow unavailable");
    };
    let Some(artifact) = ctx.info.artifact.clone().filter(|a| !a.is_empty()) else {
        return error_response(503, "workflow policy unavailable");
    };
    let now_ms = host.clock_now_ms().await.unwrap_or(0);
    let run_id = format!(
        "wf-{}",
        mint_hex_32(
            now_ms,
            &ctx.info.entropy_hex,
            &format!("run:{}:{}:{sid}:{workflow_id}", scope.tenant, scope.user),
        )
    );
    let Ok(definition_digest) = digest(&definition) else {
        return error_response(400, "invalid workflow definition");
    };
    let mut cp = WorkflowCheckpoint {
        artifact,
        definition,
        input: input.unwrap_or_default(),
        definition_digest,
        resolved_digest: String::new(),
        binding: String::new(),
        progress_digest: String::new(),
    };
    let def = match eval_prepare(host, &cp).await {
        Ok(d) => d,
        Err(err) if err.code == "storage" => {
            return error_response(503, "workflow persistence unavailable");
        }
        Err(err) => return error_response(400, err.message),
    };
    let Ok(resolved_digest) = digest(&def) else {
        return error_response(400, "invalid workflow definition");
    };
    cp.resolved_digest = resolved_digest;
    let Ok(binding) = scope.binding(&run_id, &cp) else {
        return error_response(400, "invalid workflow context");
    };
    cp.binding = binding;

    let initial_status = if def.steps.is_empty() {
        "completed"
    } else {
        "running"
    };
    let initial_task =
        (background && initial_status == "running").then(|| step_task_id(&run_id, 0));
    let mut first = WorkflowRunRecord {
        run_id: run_id.clone(),
        workflow_id: workflow_id.to_owned(),
        session_id: sid.to_owned(),
        status: initial_status.to_owned(),
        steps: Vec::new(),
        checkpoint: Some(cp),
        project: ctx.info.project_id.clone(),
        owner_boot_id: (initial_status == "running")
            .then(|| ctx.info.boot_id.clone())
            .flatten(),
        lease_expires_at_ms: (initial_status == "running")
            .then(|| now_ms.saturating_add(RUN_LEASE_TTL_MS)),
        last_decision_call_id: None,
        active_task_id: initial_task.clone(),
    };
    if seal(&mut first).is_err() {
        return error_response(400, "invalid workflow context");
    }
    let seq = match commit_run(host, PERM_WRITE, 0, &first, None, true).await {
        Ok(s) => s,
        Err(err) if err.code == "permission_denied" || err.code == "conflict" => {
            return error_response(409, "workflow version changed");
        }
        Err(_) => return error_response(503, "workflow persistence unavailable"),
    };
    if initial_status != "running" {
        return json_response(200, json!(first.to_public_dto()));
    }
    if background {
        let task_id = initial_task.unwrap_or_else(|| step_task_id(&run_id, 0));
        let spawn = host
            .events_request(
                HOST_TASK,
                json!({
                    "op": "spawn",
                    "task_id": task_id,
                    "topic": TOPIC_INTERNAL_STEP,
                    "payload": {
                        "run_id": first.run_id,
                        "session_id": sid,
                        "start": 0,
                    },
                    "on_cancel_topic": TOPIC_INTERNAL_INTERRUPT,
                }),
            )
            .await;
        if spawn.is_err() {
            first.status = "interrupted".to_owned();
            first.owner_boot_id = None;
            first.lease_expires_at_ms = None;
            first.active_task_id = None;
            let _ = seal(&mut first);
            let _ = commit_run(host, PERM_WRITE, seq, &first, None, false).await;
            return error_response(503, "workflow background task unavailable");
        }
        return json_response(200, json!(first.to_public_dto()));
    }
    match advance(host, ctx, seq, first, &def, 0, None).await {
        Ok(done) => json_response(200, json!(done.to_public_dto())),
        Err(err) if err.code == "storage" => {
            error_response(503, "workflow persistence unavailable")
        }
        Err(err) => error_response(400, err.message),
    }
}
