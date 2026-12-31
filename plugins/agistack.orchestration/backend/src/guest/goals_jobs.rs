//! Session-scoped goals (`goal:v2:{sid}` validated against `session_identity`
//! plus legacy `goal:{sid}` superadmin read) and bounded background jobs
//! (`MAX_JOBS = 1024`) over plugin KV storage.
use agistack_orchestration_contracts::{BackgroundJobInfo, JobIssueDto, JobStatus, SessionGoal};
use agistack_plugin_sdk::{GuestHostApi, PluginError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::state::authorize_session;

pub(super) const MAX_JOBS: usize = 1024;
const JOBS_KV_KEY: &str = "jobs:v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredGoal {
    session_identity: String,
    goal: SessionGoal,
}

fn goal_v2_key(sid: &str) -> String {
    format!("goal:v2:{sid}")
}

fn legacy_goal_key(sid: &str) -> String {
    format!("goal:{sid}")
}

pub(super) async fn read_goal(
    host: &GuestHostApi,
    sid: &str,
) -> Result<Option<SessionGoal>, PluginError> {
    let auth = authorize_session(host, sid, false).await?;
    let Some(raw) = host.storage_get(&goal_v2_key(sid)).await? else {
        return Ok(None);
    };
    let Ok(stored) = serde_json::from_value::<StoredGoal>(raw) else {
        return Ok(None);
    };
    if stored.session_identity != auth.session_identity {
        return Ok(None);
    }
    Ok(Some(stored.goal))
}

pub(super) async fn read_legacy_goal(
    host: &GuestHostApi,
    sid: &str,
) -> Result<Option<SessionGoal>, PluginError> {
    let Some(raw) = host.storage_get(&legacy_goal_key(sid)).await? else {
        return Ok(None);
    };
    serde_json::from_value::<SessionGoal>(raw)
        .map(Some)
        .map_err(|_| PluginError::new("storage", "invalid legacy goal"))
}

pub(super) async fn write_goal(
    host: &GuestHostApi,
    sid: &str,
    args: Value,
) -> Result<SessionGoal, PluginError> {
    let auth = authorize_session(host, sid, false).await?;
    let now_ms = host.clock_now_ms().await?;
    let proposed = crate::policy::process("goal.set", json!({ "args": args, "now_ms": now_ms }))
        .map_err(|reason| PluginError::new("tool_rejected", reason))?;
    let goal: SessionGoal = serde_json::from_value(proposed)
        .map_err(|_| PluginError::new("tool_rejected", "invalid goal"))?;
    let stored = StoredGoal {
        session_identity: auth.session_identity,
        goal: goal.clone(),
    };
    host.storage_set(&goal_v2_key(sid), json!(stored)).await?;
    Ok(goal)
}

pub(super) async fn load_jobs(host: &GuestHostApi) -> Result<Vec<BackgroundJobInfo>, PluginError> {
    let Some(raw) = host.storage_get(JOBS_KV_KEY).await? else {
        return Ok(Vec::new());
    };
    serde_json::from_value::<Vec<BackgroundJobInfo>>(raw)
        .map_err(|_| PluginError::new("storage", "invalid job state"))
}

pub(super) async fn list_jobs_for_session(
    host: &GuestHostApi,
    sid: &str,
) -> Result<Vec<BackgroundJobInfo>, PluginError> {
    let mut rows: Vec<BackgroundJobInfo> = load_jobs(host)
        .await?
        .into_iter()
        .filter(|j| j.session_id == sid)
        .collect();
    rows.sort_by_key(|a| std::cmp::Reverse(a.updated_at_ms));
    Ok(rows)
}

pub(super) async fn list_job_issues_for_session(
    host: &GuestHostApi,
    sid: &str,
) -> Result<Vec<JobIssueDto>, PluginError> {
    let rows = list_jobs_for_session(host, sid).await?;
    Ok(rows
        .into_iter()
        .filter(|j| j.status == JobStatus::Failed)
        .map(|j| JobIssueDto {
            job_id: j.job_id,
            session_id: j.session_id,
            status: "failed".to_owned(),
            created_at_ms: j.created_at_ms,
        })
        .collect())
}

pub(super) async fn clear_session_goals_and_jobs(host: &GuestHostApi, sid: &str) {
    let _ = host.storage_delete(&goal_v2_key(sid)).await;
    if let Ok(mut jobs) = load_jobs(host).await {
        let before = jobs.len();
        jobs.retain(|j| j.session_id != sid);
        if jobs.len() != before {
            if jobs.len() > MAX_JOBS {
                jobs.truncate(MAX_JOBS);
            }
            let _ = host.storage_set(JOBS_KV_KEY, json!(jobs)).await;
        }
    }
}
