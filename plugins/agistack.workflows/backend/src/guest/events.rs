//! EventBus handlers for standalone `agistack.workflows`:
//! - PurePolicy (`workflow.prepare`, `workflow.decision`, `workflow.advance`)
//!   with ZERO Host imports (for `eval_pinned_policy` dual-slot execution).
//! - Compat `workflows.{mount,unmount}_dir` delegated to `host.plugin_assets`.
//! - Host-task internal callbacks (`workflows.internal.{step,branch,interrupt}`).
//! - `workspace.{switched,reload}` no-op notifications.
use agistack_plugin_sdk::{EventEnvelope, GuestHostApi, PluginError};
use agistack_workflows_contracts::{TOPIC_WORKFLOWS_MOUNT_DIR, TOPIC_WORKFLOWS_UNMOUNT_DIR};
use serde::Deserialize;
use serde_json::{json, Value};

use super::catalog::{authorize_session, resolve_session_roots, HOST_PLUGIN_ASSETS, HOST_TASK};
use super::checkpoint::{
    digest, has_unconfirmed_ptc, is_tracked_operation, run_id_from_task_id, seal, step_task_id,
    RunScope, RESUME,
};
use super::engine::{
    advance_single_step, eval_prepare, execute_step, BranchTaskPayload, ExecCtx, StepAdvance,
    TOPIC_INTERNAL_BRANCH, TOPIC_INTERNAL_INTERRUPT, TOPIC_INTERNAL_STEP,
};
use super::journal::{commit_run, read_run_entry, PERM_READ, PERM_WRITE};

#[derive(Deserialize)]
struct StepTaskPayload {
    run_id: String,
    session_id: String,
    start: usize,
}

#[derive(Deserialize)]
struct InterruptPayload {
    task_id: String,
}

pub(super) async fn handle_event(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    match env.topic.as_str() {
        "workflow.prepare" | "workflow.decision" | "workflow.advance" => {
            crate::policy::process(&env.topic, env.payload)
                .map_err(|reason| PluginError::new("invalid_protocol", reason))
        }
        TOPIC_WORKFLOWS_MOUNT_DIR => on_mount_dir(env, host).await,
        TOPIC_WORKFLOWS_UNMOUNT_DIR => on_unmount_dir(env, host).await,
        TOPIC_INTERNAL_STEP => on_internal_step(env, host).await,
        TOPIC_INTERNAL_BRANCH => on_internal_branch(env, host).await,
        TOPIC_INTERNAL_INTERRUPT => on_internal_interrupt(env, host).await,
        "workspace.switched" | "workspace.reload" => Ok(Value::Null),
        _ => Ok(Value::Null),
    }
}

async fn on_mount_dir(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    let dir = env
        .payload
        .get("dir")
        .or_else(|| env.payload.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if dir.trim().is_empty() || env.source_plugin.trim().is_empty() {
        return Err(PluginError::new("invalid_request", "missing mount dir"));
    }
    host.events_request(
        HOST_PLUGIN_ASSETS,
        json!({
            "op": "register_compat_mount",
            "kind": "workflows",
            "owner_plugin": env.source_plugin,
            "dir": dir,
        }),
    )
    .await?;
    Ok(json!({ "mounted": true }))
}

async fn on_unmount_dir(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    if env.source_plugin.trim().is_empty() {
        return Err(PluginError::new("invalid_request", "missing source plugin"));
    }
    host.events_request(
        HOST_PLUGIN_ASSETS,
        json!({
            "op": "unregister_compat_mount",
            "kind": "workflows",
            "owner_plugin": env.source_plugin,
        }),
    )
    .await?;
    Ok(json!({ "unmounted": true }))
}

async fn on_internal_step(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    if env.source_plugin != "host" {
        return Err(PluginError::new(
            "permission_denied",
            "internal workflow task requires host caller",
        ));
    }
    let payload: StepTaskPayload = serde_json::from_value(env.payload)
        .map_err(|_| PluginError::new("invalid_request", "invalid step task payload"))?;
    let Some((seq, current)) = read_run_entry(host, PERM_READ, &payload.run_id, None).await? else {
        return Ok(json!({ "status": "missing" }));
    };
    if current.status != "running" || current.session_id != payload.session_id {
        return Ok(json!({ "status": current.status }));
    }
    let info = host.host_runtime_info().await?;
    let admin = env.caller_superadmin
        || host
            .check_principal_permission("platform:superadmin")
            .await
            .unwrap_or(false);
    let auth = authorize_session(host, &payload.session_id, false).await?;
    let roots = resolve_session_roots(host, &payload.session_id, &info, admin).await?;
    let root_paths: Vec<String> = roots.iter().map(|(_, p)| p.clone()).collect();
    let instance = match (info.project_id.as_deref(), auth.session_generation) {
        (Some(proj), Some(gen)) if !proj.trim().is_empty() && gen > 0 => {
            Some((auth.tenant_id.as_str(), proj, gen))
        }
        _ => None,
    };
    let scope = RunScope {
        tenant: &env.tenant_id,
        user: &env.user_id,
        sid: &payload.session_id,
        roots: &root_paths,
        session_identity: &auth.session_identity,
        instance,
    };
    let cp = scope
        .verify(&current, &payload.run_id)
        .map_err(|msg| PluginError::new("conflict", msg))?;
    let def = eval_prepare(host, cp).await?;
    if digest(&def).ok().as_deref() != Some(cp.resolved_digest.as_str()) {
        return Err(PluginError::new("conflict", "workflow digest mismatch"));
    }
    let ctx = ExecCtx {
        info: &info,
        session_identity: &auth.session_identity,
        session_generation: auth.session_generation,
        intervention: None,
    };
    let (new_seq, mut settled) = advance_single_step(
        host,
        &ctx,
        &def,
        StepAdvance {
            seq,
            current,
            index: payload.start,
            call: None,
            background_chained: true,
        },
    )
    .await?;
    let next = payload.start + 1;
    if settled.status == "running" && next < def.steps.len() {
        let next_task = step_task_id(&settled.run_id, next);
        let spawn = host
            .events_request(
                HOST_TASK,
                json!({
                    "op": "spawn",
                    "task_id": next_task,
                    "topic": TOPIC_INTERNAL_STEP,
                    "payload": {
                        "run_id": settled.run_id,
                        "session_id": payload.session_id,
                        "start": next,
                    },
                    "on_cancel_topic": TOPIC_INTERNAL_INTERRUPT,
                }),
            )
            .await;
        if spawn.is_err() {
            settled.status = "interrupted".to_owned();
            settled.owner_boot_id = None;
            settled.lease_expires_at_ms = None;
            settled.active_task_id = None;
            if settled.checkpoint.is_some() {
                let _ = seal(&mut settled);
            }
            let call = settled.last_decision_call_id.clone();
            let _ = commit_run(host, PERM_WRITE, new_seq, &settled, call.as_deref(), false).await;
            return Err(PluginError::new(
                "unavailable",
                "workflow background step spawn failed",
            ));
        }
    }
    Ok(json!(settled.to_public_dto()))
}

async fn on_internal_branch(env: EventEnvelope, host: &GuestHostApi) -> Result<Value, PluginError> {
    if env.source_plugin != "host" {
        return Err(PluginError::new(
            "permission_denied",
            "internal workflow branch requires host caller",
        ));
    }
    let payload: BranchTaskPayload = serde_json::from_value(env.payload)
        .map_err(|_| PluginError::new("invalid_request", "invalid branch payload"))?;
    let outcomes = execute_step(host, payload).await;
    Ok(json!(outcomes))
}

async fn on_internal_interrupt(
    env: EventEnvelope,
    host: &GuestHostApi,
) -> Result<Value, PluginError> {
    if env.source_plugin != "host" {
        return Err(PluginError::new(
            "permission_denied",
            "internal workflow interrupt requires host caller",
        ));
    }
    let payload: InterruptPayload = serde_json::from_value(env.payload)
        .map_err(|_| PluginError::new("invalid_request", "invalid interrupt payload"))?;
    let run_id = run_id_from_task_id(&payload.task_id);
    let Some((seq, mut record)) = read_run_entry(host, PERM_READ, run_id, None).await? else {
        return Ok(json!({ "interrupted": false }));
    };
    if record.status != "running" {
        return Ok(json!({ "interrupted": false, "status": record.status }));
    }
    let next = if is_tracked_operation(&record) && !has_unconfirmed_ptc(&record) {
        RESUME
    } else {
        "interrupted"
    };
    record.status = next.to_owned();
    record.owner_boot_id = None;
    record.lease_expires_at_ms = None;
    record.active_task_id = None;
    if record.checkpoint.is_some() {
        let _ = seal(&mut record);
    }
    let call = record.last_decision_call_id.clone();
    let _ = commit_run(host, PERM_WRITE, seq, &record, call.as_deref(), false).await;
    Ok(json!({ "interrupted": true, "status": record.status }))
}
