//! Isolated HTTP routes for standalone `agistack.orchestration`:
//! `GET/POST /legacy`, `GET/POST /schedules`, `DELETE /schedules/{id}`,
//! `GET /jobs`, and `GET /goals/{session_id}`.
use std::collections::BTreeSet;

use agistack_agent_runtime_contracts::{normalize_tenant_id, validate_session_id};
use agistack_orchestration_contracts::ScheduleDeliveryNoticeDto;
use agistack_plugin_sdk::{GuestHostApi, PluginHttpRequest, PluginHttpResponse};
use agistack_schedule::ScheduleSpec;
use serde::Deserialize;
use serde_json::{json, Value};

use super::goals_jobs::{
    list_job_issues_for_session, list_jobs_for_session, read_goal, read_legacy_goal,
};
use super::planning::{
    compute_initial_fire, handle_suggest_title, parse_create_http, parse_legacy_payload,
    PlannedSchedule,
};
use super::state::{
    authorize_session, error_response, is_tenant_schedule_scope, json_response, load_journal,
    map_auth_err_to_http, tenant_schedule_scope, validate_schedule_scope, PERM_READ,
};
use super::timer::{cancel_schedule_entry, create_schedule_entry};

async fn is_superadmin(host: &GuestHostApi, req: &PluginHttpRequest) -> bool {
    req.principal.role.eq_ignore_ascii_case("superadmin")
        || host
            .check_principal_permission("platform:superadmin")
            .await
            .unwrap_or(false)
}

fn path_param(req: &PluginHttpRequest, key: &str, prefix: &str) -> String {
    req.path_params
        .get(key)
        .cloned()
        .or_else(|| {
            req.relative_path
                .strip_prefix(prefix)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default()
}

pub(super) async fn handle_route(
    req: PluginHttpRequest,
    host: &GuestHostApi,
) -> PluginHttpResponse {
    match (req.method.as_str(), req.relative_path.as_str()) {
        ("GET", "/legacy") => get_legacy(req, host).await,
        ("POST", "/legacy") => post_legacy(req, host).await,
        ("GET", "/schedules") => get_schedules(req, host).await,
        ("POST", "/schedules") => post_schedules(req, host).await,
        ("DELETE", path) if path.starts_with("/schedules/") => delete_schedule(req, host).await,
        ("GET", "/jobs") => get_jobs(req, host).await,
        ("GET", path) if path.starts_with("/goals/") => get_goal(req, host).await,
        _ => PluginHttpResponse::not_found(),
    }
}

async fn get_schedules(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    if req.query.get("unconfirmed").map(String::as_str) == Some("1") {
        let attention = req.query.get("view").map(String::as_str) == Some("attention");
        return list_unconfirmed(host, &req, attention).await;
    }
    // Older clients would interpret ordinary schedules as pending decisions.
    if req.query.get("review").map(String::as_str) == Some("1") {
        return json_response(200, json!([]));
    }

    let caller_tenant = normalize_tenant_id(&req.principal.tenant_id);
    let caller_ns = tenant_schedule_scope(&caller_tenant);
    let admin = is_superadmin(host, &req).await;
    let scope = match req.query.get("scope").map(String::as_str) {
        None => None,
        Some(raw) if admin && raw.trim().is_empty() => None,
        Some(raw) => match validate_schedule_scope(raw) {
            Ok(v) => Some(v),
            Err(e) => return error_response(400, e),
        },
    };
    if let Some(s) = scope.as_deref() {
        if !admin && s != caller_tenant && s != caller_ns {
            if is_tenant_schedule_scope(s) {
                return error_response(403, "cross-tenant access denied for schedule scope");
            }
            match authorize_session(host, s, false).await {
                Ok(auth) if auth.tenant_id == caller_tenant => {}
                Ok(_) => {
                    return error_response(403, "cross-tenant access denied for schedule scope");
                }
                Err(err) => return map_auth_err_to_http(&err),
            }
        }
    }

    let (_, state) = match load_journal(host, PERM_READ).await {
        Ok(v) => v,
        Err(err) => return map_auth_err_to_http(&err),
    };
    let mut visible = Vec::new();
    for entry in state.entries.into_values() {
        if let Some(ref requested) = scope {
            let matches_scope = if requested == &caller_tenant {
                entry.scope_id == *requested || entry.scope_id == caller_ns
            } else {
                entry.scope_id == *requested
            };
            if !matches_scope {
                continue;
            }
        }
        let ok = authorize_session(host, &entry.session_id, false)
            .await
            .is_ok_and(|auth| auth.session_identity == entry.session_identity);
        if ok {
            visible.push(entry.to_dto());
        }
    }
    json_response(200, json!(visible))
}

async fn list_unconfirmed(
    host: &GuestHostApi,
    req: &PluginHttpRequest,
    attention: bool,
) -> PluginHttpResponse {
    let admin = is_superadmin(host, req).await;
    if !attention && !admin {
        return error_response(403, "schedule recovery requires platform administrator");
    }
    let (_, state) = match load_journal(host, PERM_READ).await {
        Ok(v) => v,
        Err(err) => return map_auth_err_to_http(&err),
    };
    let mut rows = Vec::new();
    let mut pending_sched_ids = BTreeSet::new();
    for delivery in state.pending.values() {
        let valid = authorize_session(host, &delivery.session_id, false)
            .await
            .is_ok_and(|auth| auth.session_identity == delivery.session_identity);
        if !valid {
            continue;
        }
        pending_sched_ids.insert(delivery.schedule_id.clone());
        rows.push(json!(ScheduleDeliveryNoticeDto {
            schedule_id: delivery.schedule_id.clone(),
            session_id: delivery.session_id.clone(),
            due_ms: delivery.due_ms,
            failed: None,
        }));
    }
    if attention {
        for fail in state.failures.values() {
            if pending_sched_ids.contains(&fail.schedule_id) {
                continue;
            }
            let valid = authorize_session(host, &fail.session_id, false)
                .await
                .is_ok_and(|auth| auth.session_identity == fail.session_identity);
            if !valid {
                continue;
            }
            rows.push(json!(ScheduleDeliveryNoticeDto {
                schedule_id: fail.schedule_id.clone(),
                session_id: fail.session_id.clone(),
                due_ms: fail.due_ms,
                failed: Some(true),
            }));
        }
    }
    if admin {
        let Ok(keys) = host.storage_list("schedule_unconfirmed:").await else {
            return error_response(503, "schedule recovery data unavailable");
        };
        for key in keys {
            match host.storage_get(&key).await {
                Ok(Some(raw)) => match serde_json::from_value::<ScheduleDeliveryNoticeDto>(raw) {
                    Ok(notice) => rows.push(json!(notice)),
                    Err(_) => return error_response(503, "schedule recovery data unavailable"),
                },
                Ok(None) => continue,
                Err(_) => return error_response(503, "schedule recovery data unavailable"),
            }
        }
    }
    json_response(200, json!(rows))
}

async fn post_schedules(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    if req.query.get("action").map(String::as_str) == Some("suggest_title") {
        return handle_suggest_title(host, &req).await;
    }
    let now_ms = match host.clock_now_ms().await {
        Ok(now) => now,
        Err(err) => return error_response(503, err.message),
    };
    let caller_tenant = normalize_tenant_id(&req.principal.tenant_id);
    let planned = match parse_create_http(host, &req, &caller_tenant, now_ms).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match create_schedule_entry(host, planned, None).await {
        Ok(dto) => json_response(200, json!(dto)),
        Err(err) if err.code == "conflict" => error_response(409, err.message),
        Err(err) => map_auth_err_to_http(&err),
    }
}

async fn delete_schedule(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let id = path_param(&req, "id", "/schedules/");
    let id = id.trim();
    if id.is_empty() {
        return error_response(400, "schedule id is required");
    }
    match cancel_schedule_entry(host, id, None).await {
        Ok(cancelled) => json_response(200, json!({ "id": id, "cancelled": cancelled })),
        Err(err) if err.code == "conflict" => error_response(409, err.message),
        Err(err) => map_auth_err_to_http(&err),
    }
}

async fn get_jobs(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let admin = is_superadmin(host, &req).await;
    let sid = match req.query.get("session_id").map(String::as_str) {
        Some(raw) => raw,
        None if admin => "default",
        None => return error_response(400, "session_id query parameter is required"),
    };
    if let Err(err) = authorize_session(host, sid, false).await {
        let resp = map_auth_err_to_http(&err);
        if resp.status == 404
            && admin
            && req.query.get("view").map(String::as_str) != Some("attention")
        {
            return json_response(200, json!([]));
        }
        return resp;
    }
    if req.query.get("view").map(String::as_str) == Some("attention") {
        return match list_job_issues_for_session(host, sid).await {
            Ok(rows) => json_response(200, json!(rows)),
            Err(_) => error_response(503, "job state unavailable"),
        };
    }
    match list_jobs_for_session(host, sid).await {
        Ok(rows) => json_response(200, json!(rows)),
        Err(_) => error_response(503, "job state unavailable"),
    }
}

async fn get_goal(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    let sid = path_param(&req, "session_id", "/goals/");
    let auth = match authorize_session(host, &sid, false).await {
        Ok(a) => a,
        Err(err) => return map_auth_err_to_http(&err),
    };
    if req.query.get("legacy").map(String::as_str) == Some("1") {
        if !is_superadmin(host, &req).await
            || auth.tenant_id != normalize_tenant_id(&req.principal.tenant_id)
        {
            return error_response(
                403,
                "legacy export requires administrator in current tenant",
            );
        }
        return match read_legacy_goal(host, &sid).await {
            Ok(Some(goal)) => json_response(200, json!(goal)),
            Ok(None) => error_response(404, "legacy goal not found"),
            Err(_) => error_response(503, "legacy storage unavailable"),
        };
    }
    match read_goal(host, &sid).await {
        Ok(goal) => json_response(200, json!(goal)),
        Err(err) => map_auth_err_to_http(&err),
    }
}

async fn get_legacy(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    if !is_superadmin(host, &req).await {
        return error_response(
            403,
            "legacy schedule review requires platform administrator",
        );
    }
    match host.storage_get("schedules:v1").await {
        Ok(Some(Value::Array(rows))) => json_response(200, Value::Array(rows)),
        Ok(None) => json_response(200, json!([])),
        _ => error_response(503, "legacy schedules unavailable"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyClaim {
    id: String,
    session_id: String,
    created_at_ms: i64,
    activate: bool,
}

async fn post_legacy(req: PluginHttpRequest, host: &GuestHostApi) -> PluginHttpResponse {
    if !is_superadmin(host, &req).await {
        return error_response(
            403,
            "legacy schedule review requires platform administrator",
        );
    }
    let rows = match host.storage_get("schedules:v1").await {
        Ok(Some(Value::Array(rows))) => rows,
        Ok(None) => Vec::new(),
        _ => return error_response(503, "legacy schedules unavailable"),
    };
    let claim: LegacyClaim = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => return error_response(400, "invalid legacy schedule confirmation"),
    };
    let scope = claim.session_id.as_str();
    if !claim.activate
        || claim.id.is_empty()
        || validate_session_id(scope).is_err()
        || is_tenant_schedule_scope(scope)
    {
        return error_response(400, "confirm activation for an existing session");
    }
    let mut matches = rows.iter().filter(|row| row["id"] == claim.id);
    let Some(row) = matches.next() else {
        return error_response(404, "legacy schedule unavailable");
    };
    if matches.next().is_some()
        || row["created_at_ms"] != claim.created_at_ms
        || row["enabled"] != true
    {
        return error_response(409, "stale or inactive legacy schedule");
    }
    let caller_tenant = normalize_tenant_id(&req.principal.tenant_id);
    if (row["scope_id"] != "default" && row["scope_id"] != scope)
        || (row["owner_tenant_id"] != "default" && row["owner_tenant_id"] != caller_tenant)
        || !authorize_session(host, scope, false)
            .await
            .is_ok_and(|auth| auth.tenant_id == caller_tenant)
    {
        return error_response(403, "session unavailable for this legacy schedule");
    }
    let Some(payload) = legacy_payload(row) else {
        return error_response(422, "review and recreate unsupported legacy schedule");
    };
    let now_ms = match host.clock_now_ms().await {
        Ok(now) => now,
        Err(err) => return error_response(503, err.message),
    };
    let (title, prompt, mut spec) = match parse_legacy_payload(payload, now_ms) {
        Ok(v) => v,
        Err(_) => return error_response(422, "review and recreate unsupported legacy schedule"),
    };
    let next_fire_at_ms = match compute_initial_fire(&mut spec, now_ms, None) {
        Ok(v) => v,
        Err(_) => return error_response(422, "review and recreate unsupported legacy schedule"),
    };
    let planned = PlannedSchedule {
        scope_id: scope.to_owned(),
        tenant_wide: false,
        prompt_only: false,
        title,
        prompt,
        spec,
        next_fire_at_ms,
        expected_session_stamp: None,
    };
    match create_schedule_entry(host, planned, Some(claim.id)).await {
        Ok(dto) => json_response(200, json!(dto)),
        Err(_) => error_response(409, "legacy schedule unavailable or already assigned"),
    }
}

fn legacy_payload(row: &Value) -> Option<Value> {
    let name = row["name"].as_str().filter(|s| !s.trim().is_empty())?;
    let prompt = row["prompt"].as_str().filter(|s| !s.trim().is_empty())?;
    let spec = &row["spec"];
    if serde_json::from_value::<ScheduleSpec>(spec.clone()).is_ok() {
        return Some(json!({ "title": name, "prompt": prompt, "spec": spec }));
    }
    let (kind, key) = match spec["kind"].as_str()? {
        "after" => ("after", "after_seconds"),
        "every" => ("every", "every_seconds"),
        _ => return None,
    };
    let seconds = spec[key]
        .as_u64()
        .filter(|n| *n > 0 && *n <= i32::MAX as u64)?;
    Some(json!({ "title": name, "prompt": prompt, "kind": kind, (key): seconds }))
}
