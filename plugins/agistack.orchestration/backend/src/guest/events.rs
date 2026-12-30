//! EventBus interceptors (`tools.catalog`, `prompt.assemble`), tool invocation
//! handlers (`goal_*`, `jobs_list`, `schedule_*`), durable timer callback, and
//! `agent.session.deleted` cleanup for standalone `agistack.orchestration`.
use agistack_agent_runtime_contracts::{
    tool_invoke_topic, validate_session_id, AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_SESSION_DELETED,
    TOPIC_PROMPT_ASSEMBLE, TOPIC_TOOLS_CATALOG,
};
use agistack_plugin_sdk::{EventEnvelope, GuestHostApi, PluginError};
use serde_json::{json, Value};

use super::goals_jobs::{
    clear_session_goals_and_jobs, list_jobs_for_session, read_goal, write_goal,
};
use super::planning::{compute_initial_fire, parse_legacy_payload, PlannedSchedule};
use super::state::{
    authorize_session, is_tenant_schedule_scope, load_journal, mutate_journal, PERM_READ,
    PERM_WRITE, PLUGIN_ID,
};
use super::timer::{
    cancel_schedule_entry, create_schedule_entry, handle_timer_fired, TOPIC_TIMER_FIRED,
};

pub(super) async fn handle_event(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    match env.topic.as_str() {
        TOPIC_TOOLS_CATALOG => Ok(on_tools_catalog(env)),
        TOPIC_PROMPT_ASSEMBLE => on_prompt_assemble(env, host).await,
        TOPIC_TIMER_FIRED => handle_timer_fired(env, host).await,
        TOPIC_AGENT_SESSION_DELETED => on_session_deleted(env, host).await,
        t if t == tool_invoke_topic("goal_set") => on_tool_goal_set(env, host).await,
        t if t == tool_invoke_topic("goal_get") => on_tool_goal_get(env, host).await,
        t if t == tool_invoke_topic("jobs_list") => on_tool_jobs_list(env, host).await,
        t if t == tool_invoke_topic("schedule_create") => on_tool_schedule_create(env, host).await,
        t if t == tool_invoke_topic("schedule_list") => on_tool_schedule_list(env, host).await,
        t if t == tool_invoke_topic("schedule_cancel") => on_tool_schedule_cancel(env, host).await,
        _ => Ok(Value::Null),
    }
}

fn on_tools_catalog(mut env: EventEnvelope) -> Value {
    let mut tools = env.payload["tools"].as_array().cloned().unwrap_or_default();
    tools.extend([
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "goal_set",
            "description": "Set or update the session's active goal and acceptance criteria.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["title"],
                "properties": {
                    "title": { "type": "string", "minLength": 1 },
                    "acceptance_criteria": { "type": "array", "items": { "type": "string" } }
                }
            },
            "read_only": false,
            "mutating": true,
            "elevated": false,
        }),
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "goal_get",
            "description": "Read the session's current active goal.",
            "input_schema": { "type": "object", "additionalProperties": false, "properties": {} },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "jobs_list",
            "description": "List background jobs registered for this session.",
            "input_schema": { "type": "object", "additionalProperties": false, "properties": {} },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "schedule_create",
            "description": "Create a DST-safe reminder or recurring schedule (after/at/every/daily/weekly/cron/rrule).",
            "input_schema": {
                "type": "object",
                "required": ["title", "prompt", "spec"],
                "properties": {
                    "title": { "type": "string", "minLength": 1 },
                    "prompt": { "type": "string", "minLength": 1 },
                    "spec": { "type": "object" }
                }
            },
            "read_only": false,
            "mutating": true,
            "elevated": false,
        }),
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "schedule_list",
            "description": "List active and past schedules for this session.",
            "input_schema": { "type": "object", "additionalProperties": false, "properties": {} },
            "read_only": true,
            "mutating": false,
            "elevated": false,
        }),
        json!({
            "plugin_id": PLUGIN_ID,
            "name": "schedule_cancel",
            "description": "Cancel an active schedule by id.",
            "input_schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["schedule_id"],
                "properties": { "schedule_id": { "type": "string", "minLength": 1 } }
            },
            "read_only": false,
            "mutating": true,
            "elevated": false,
        }),
    ]);
    env.payload["tools"] = Value::Array(tools);
    env.payload
}

async fn on_prompt_assemble(
    mut env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    if env.payload.get("phase").and_then(Value::as_str) != Some("runtime_reminder") {
        return Ok(env.payload);
    }
    let sid = env
        .payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if sid.is_empty() {
        return Ok(env.payload);
    }
    if let Ok(Some(goal)) = read_goal(host, sid).await {
        let reminder = crate::policy::process("goal.reminder", json!(goal))
            .map_err(|reason| PluginError::new("policy", reason))?;
        if reminder.is_string() {
            let mut sections = env
                .payload
                .get("sections")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            sections.push(reminder);
            env.payload["sections"] = Value::Array(sections);
        }
    }
    Ok(env.payload)
}

async fn on_session_deleted(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    if env.source_plugin != AGENT_RUNTIME_PLUGIN_ID {
        return Ok(Value::Null);
    }
    let Some(sid) = env
        .payload
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Value::Null);
    };
    let _ = host.timer_cancel_by_session(sid).await;
    clear_session_goals_and_jobs(host, sid).await;
    let _ = mutate_journal(host, PERM_WRITE, |state| {
        let mut changed = false;
        for entry in state.entries.values_mut() {
            if !entry.tenant_wide && entry.scope_id == sid && entry.active {
                entry.active = false;
                entry.next_fire_at_ms = None;
                changed = true;
            }
        }
        for pending in state.pending.values_mut() {
            if pending.session_id == sid && !pending.cancelled {
                pending.cancelled = true;
                changed = true;
            }
        }
        changed.then_some(((), None))
    })
    .await;
    Ok(Value::Null)
}

fn tool_session_id(env: &EventEnvelope) -> Result<&str, PluginError> {
    let sid = env
        .payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("default");
    if validate_session_id(sid).is_err() || is_tenant_schedule_scope(sid) {
        return Err(PluginError::new("tool_rejected", "invalid schedule scope"));
    }
    if env.caller_auth_method == "session_tool"
        && (env.source_plugin != AGENT_RUNTIME_PLUGIN_ID || env.user_id != format!("session:{sid}"))
    {
        return Err(PluginError::new(
            "tool_rejected",
            "schedule operation requires an authenticated session tool caller",
        ));
    }
    Ok(sid)
}

async fn on_tool_goal_set(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let args = env
        .payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let goal = write_goal(host, sid, args).await?;
    Ok(json!({ "output": serde_json::to_string(&goal).unwrap_or_default() }))
}

async fn on_tool_goal_get(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let goal = read_goal(host, sid).await?;
    Ok(json!({ "output": serde_json::to_string(&goal).unwrap_or_else(|_| "null".into()) }))
}

async fn on_tool_jobs_list(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let _ = authorize_session(host, sid, false).await?;
    let jobs = list_jobs_for_session(host, sid).await?;
    Ok(json!({ "output": serde_json::to_string(&jobs).unwrap_or_else(|_| "[]".into()) }))
}

async fn on_tool_schedule_create(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let args = env
        .payload
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let now_ms = host.clock_now_ms().await?;
    let (title, prompt, mut spec) =
        parse_legacy_payload(args, now_ms).map_err(|msg| PluginError::new("tool_rejected", msg))?;
    let next_fire_at_ms = compute_initial_fire(&mut spec, now_ms, None)
        .map_err(|msg| PluginError::new("tool_rejected", msg))?;
    let planned = PlannedSchedule {
        scope_id: sid.to_owned(),
        tenant_wide: false,
        prompt_only: false,
        title,
        prompt,
        spec,
        next_fire_at_ms,
        expected_session_stamp: None,
    };
    let dto = create_schedule_entry(host, planned, None).await?;
    Ok(json!({ "output": serde_json::to_string(&dto).unwrap_or_default() }))
}

async fn on_tool_schedule_list(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let auth = authorize_session(host, sid, false).await?;
    let (_, state) = load_journal(host, PERM_READ).await?;
    let list: Vec<_> = state
        .entries
        .into_values()
        .filter(|e| {
            !e.tenant_wide && e.scope_id == sid && e.session_identity == auth.session_identity
        })
        .map(|e| e.to_dto())
        .collect();
    Ok(json!({ "output": serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()) }))
}

async fn on_tool_schedule_cancel(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    let sid = tool_session_id(&env)?;
    let auth = authorize_session(host, sid, false).await?;
    let schedule_id = env
        .payload
        .get("arguments")
        .and_then(|a| a.get("schedule_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PluginError::new("tool_rejected", "missing schedule_id"))?;
    let (_, state) = load_journal(host, PERM_READ).await?;
    let matched = state.entries.get(schedule_id).is_some_and(|e| {
        !e.tenant_wide && e.scope_id == sid && e.session_identity == auth.session_identity
    });
    if !matched {
        return Err(PluginError::new("tool_rejected", "invalid schedule scope"));
    }
    let cancelled = cancel_schedule_entry(host, schedule_id, Some(sid)).await?;
    Ok(json!({ "output": json!({ "cancelled": cancelled }).to_string() }))
}
