//! Signed workflow checkpoints, deterministic progress/scope hashing, approval
//! gate verification, retry indexing, and pure-Rust RFC-4122 v4 UUID minting.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use agistack_workflows_contracts::{
    WorkflowDecision, WorkflowDefinition, WorkflowIntervention, WorkflowRunDto, WorkflowStep,
    WorkflowStepOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) const WAIT: &str = "awaiting_approval";
pub(super) const RESUME: &str = "resumable";
pub(super) const DEFAULT_APPROVAL_GATE_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
pub(super) const RUN_LEASE_TTL_MS: i64 = 30_000;

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorkflowCheckpoint {
    pub artifact: String,
    pub definition: WorkflowDefinition,
    pub input: BTreeMap<String, Value>,
    pub definition_digest: String,
    pub resolved_digest: String,
    pub binding: String,
    pub progress_digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct WorkflowRunRecord {
    pub run_id: String,
    pub workflow_id: String,
    pub session_id: String,
    pub status: String,
    pub steps: Vec<WorkflowStepOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<WorkflowCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_decision_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_task_id: Option<String>,
}

impl WorkflowRunRecord {
    /// Public HTTP projection: strips private checkpoint, inputs, project, and lease fields.
    pub fn to_public_dto(&self) -> WorkflowRunDto {
        WorkflowRunDto {
            run_id: self.run_id.clone(),
            workflow_id: self.workflow_id.clone(),
            session_id: self.session_id.clone(),
            status: self.status.clone(),
            steps: self.steps.clone(),
        }
    }
}

pub(super) struct RunScope<'a> {
    pub tenant: &'a str,
    pub user: &'a str,
    pub sid: &'a str,
    pub roots: &'a [String],
    pub session_identity: &'a str,
    pub instance: Option<(&'a str, &'a str, i64)>,
}

pub(super) fn digest(value: impl Serialize) -> Result<String, &'static str> {
    let bytes = serde_json::to_vec(&value).map_err(|_| "approval unavailable or stale")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn step_task_id(run_id: &str, step_index: usize) -> String {
    format!("{run_id}:s{step_index}")
}

pub(super) fn run_id_from_task_id(task_id: &str) -> &str {
    task_id.split(':').next().unwrap_or(task_id)
}

pub(super) fn mint_uuid_v4(now_ms: i64, entropy: &str, context: &str) -> String {
    let seq = ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(now_ms.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(entropy.as_bytes());
    hasher.update(b":");
    hasher.update(context.as_bytes());
    let hash = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&hash[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

pub(super) fn mint_hex_32(now_ms: i64, entropy: &str, context: &str) -> String {
    mint_uuid_v4(now_ms, entropy, context).replace('-', "")
}

pub(super) fn is_valid_uuid_v4_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &ch) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

impl RunScope<'_> {
    pub fn binding(&self, id: &str, cp: &WorkflowCheckpoint) -> Result<String, &'static str> {
        if [
            self.tenant,
            self.user,
            self.sid,
            id,
            &cp.artifact,
            self.session_identity,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
            || self
                .instance
                .is_some_and(|(t, p, g)| t.trim().is_empty() || p.trim().is_empty() || g <= 0)
            || digest(&cp.definition)? != cp.definition_digest
        {
            return Err("approval unavailable or stale");
        }
        let base = digest((
            id,
            self.tenant,
            self.user,
            self.instance,
            self.sid,
            self.roots,
            &cp.artifact,
            &cp.definition_digest,
            &cp.resolved_digest,
            &cp.input,
        ))?;
        digest((&base, self.session_identity))
    }

    pub fn verify<'a>(
        &self,
        run: &'a WorkflowRunRecord,
        id: &str,
    ) -> Result<&'a WorkflowCheckpoint, &'static str> {
        let cp = run
            .checkpoint
            .as_ref()
            .ok_or("approval unavailable or stale")?;
        if run.session_id != self.sid
            || run.run_id != id
            || run.workflow_id != cp.definition.id
            || cp.binding != self.binding(id, cp)?
            || cp.progress_digest != progress(run)?
        {
            return Err("approval unavailable or stale");
        }
        Ok(cp)
    }
}

pub(super) fn progress(run: &WorkflowRunRecord) -> Result<String, &'static str> {
    let cp = run
        .checkpoint
        .as_ref()
        .ok_or("approval unavailable or stale")?;
    digest((&cp.binding, &run.status, &run.steps))
}

pub(super) fn seal(run: &mut WorkflowRunRecord) -> Result<(), &'static str> {
    let hash = progress(run)?;
    run.checkpoint
        .as_mut()
        .ok_or("approval unavailable or stale")?
        .progress_digest = hash;
    Ok(())
}

/// A policy may format prompts. Arbitrary executable edits and extra grants
/// require a newly authorized definition, including inside parallel branches.
pub(super) fn compatible(original: &[WorkflowStep], resolved: &[WorkflowStep]) -> bool {
    use WorkflowStep::{AgentPrompt, ApprovalGate, Parallel};
    original.len() == resolved.len()
        && original.iter().zip(resolved).all(|(a, b)| match (a, b) {
            (
                Parallel { id, branches },
                Parallel {
                    id: other,
                    branches: children,
                },
            ) => id == other && compatible(branches, children),
            (
                AgentPrompt { id, preset_id, .. },
                AgentPrompt {
                    id: other,
                    preset_id: p,
                    ..
                },
            ) => id == other && preset_id == p,
            (ApprovalGate { id, .. }, ApprovalGate { id: other, .. }) => id == other,
            _ => a == b,
        })
}

pub(super) fn width(step: &WorkflowStep) -> usize {
    match step {
        WorkflowStep::Parallel { branches, .. } => 1 + branches.iter().map(width).sum::<usize>(),
        _ => 1,
    }
}

pub(super) fn flatten_step<'a>(
    step: &'a WorkflowStep,
    next: usize,
    prefix: &mut Vec<(usize, &'a WorkflowStep)>,
) {
    if let WorkflowStep::Parallel { branches, .. } = step {
        for branch in branches {
            flatten_step(branch, next, prefix);
        }
    }
    prefix.push((next, step));
}

pub(super) fn aggregate(outcomes: &[WorkflowStepOutcome]) -> &'static str {
    ["failed", "cancelled", "rejected", RESUME, WAIT]
        .into_iter()
        .find(|status| outcomes.iter().any(|s| s.status == *status))
        .unwrap_or("completed")
}

pub(super) fn summary_json(steps: &[WorkflowStepOutcome]) -> Value {
    Value::Array(
        steps
            .iter()
            .map(|o| json!({ "step_id": o.step_id, "status": o.status }))
            .collect(),
    )
}

pub(super) fn update_summaries(run: &mut WorkflowRunRecord) -> Result<(), &'static str> {
    for index in 0..run.steps.len() {
        let (prefix, rest) = run.steps.split_at_mut(index);
        let step = &mut rest[0];
        if step.kind == "parallel" && step.status == WAIT {
            let mut data: Value =
                serde_json::from_str(&step.output).map_err(|_| "approval unavailable or stale")?;
            let count = data["branches"]
                .as_array()
                .ok_or("approval unavailable or stale")?
                .len();
            let start = prefix
                .len()
                .checked_sub(count)
                .ok_or("approval unavailable or stale")?;
            let branches = &prefix[start..];
            step.status = aggregate(branches).into();
            data["branches"] = summary_json(branches);
            step.output = data.to_string();
        }
    }
    Ok(())
}

pub(super) fn validate_gate(
    run: &WorkflowRunRecord,
    def: &WorkflowDefinition,
    sid: &str,
    binding: &str,
    decision: &WorkflowDecision,
) -> Result<(usize, usize), &'static str> {
    let stale = "approval unavailable or stale";
    if run.run_id != decision.run_id || run.session_id != sid || run.workflow_id != def.id {
        return Err(stale);
    }
    let mut found = None;
    for (index, gate) in run
        .steps
        .iter()
        .enumerate()
        .filter(|(_, s)| s.kind == "approval_gate")
    {
        let data: Value = serde_json::from_str(&gate.output).map_err(|_| stale)?;
        if data["approval_call_id"] != decision.approval_call_id {
            continue;
        }
        if found.is_some() || data["binding"] != binding {
            return Err(stale);
        }
        let next = data["next"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i > 0 && i <= def.steps.len())
            .ok_or(stale)?;
        let mut prefix = Vec::new();
        for (top, step) in def.steps[..next].iter().enumerate() {
            flatten_step(step, top + 1, &mut prefix);
        }
        let Some((position, WorkflowStep::ApprovalGate { id, .. })) = prefix.get(index) else {
            return Err(stale);
        };
        if *position != next
            || id != &gate.step_id
            || prefix.len() > run.steps.len()
            || (gate.status == WAIT && prefix.len() != run.steps.len())
        {
            return Err(stale);
        }
        found = Some((index, next));
    }
    found.ok_or(stale)
}

pub(super) fn is_approval_gate_expired(gate: &WorkflowStepOutcome, now_ms: i64) -> bool {
    let Ok(payload) = serde_json::from_str::<Value>(&gate.output) else {
        return false;
    };
    if let Some(expires_at_ms) = payload.get("expires_at_ms").and_then(Value::as_i64) {
        return now_ms > expires_at_ms;
    }
    if let Some(paused_at_ms) = payload.get("paused_at_ms").and_then(Value::as_i64) {
        let ttl_ms = payload
            .get("gate_ttl_ms")
            .and_then(Value::as_i64)
            .filter(|&ms| ms > 0)
            .unwrap_or(DEFAULT_APPROVAL_GATE_TTL_MS);
        return now_ms > paused_at_ms.saturating_add(ttl_ms);
    }
    false
}

pub(super) fn mark_retry(batch: &mut [WorkflowStepOutcome], index: usize, binding: &str) {
    for leaf in batch
        .iter_mut()
        .filter(|s| s.kind == "agent_prompt" && s.status == RESUME)
    {
        if serde_json::from_str::<Value>(&leaf.output)
            .ok()
            .is_some_and(|d| d["operation_id"].is_string())
        {
            continue;
        }
        leaf.output = json!({ "index": index, "binding": binding }).to_string();
    }
}

pub(super) fn operation_marker(step: &WorkflowStepOutcome) -> Option<Value> {
    if step.kind != "agent_prompt" || step.status != RESUME {
        return None;
    }
    let data: Value = serde_json::from_str(&step.output).ok()?;
    let raw_uuid = data["operation_id"].as_str()?.strip_prefix("wfstep-")?;
    is_valid_uuid_v4_str(raw_uuid).then_some(data)
}

pub(super) fn is_tracked_operation(run: &WorkflowRunRecord) -> bool {
    run.steps.iter().any(|s| operation_marker(s).is_some())
}

pub(super) fn has_unconfirmed_ptc(run: &WorkflowRunRecord) -> bool {
    run.steps.iter().any(|s| s.status == "unconfirmed")
}

pub(super) fn validate_resume_request(
    current: &WorkflowRunRecord,
    intervention: Option<&WorkflowIntervention>,
) -> Result<(), &'static str> {
    let stale = "approval unavailable or stale";
    let markers: Vec<_> = current.steps.iter().filter_map(operation_marker).collect();
    if let Some(request) = intervention {
        if !request.supervision.is_object()
            || request.supervision["session_id"] != current.session_id
            || markers
                .iter()
                .filter(|m| {
                    m["current_operation_id"]
                        .as_str()
                        .or(m["operation_id"].as_str())
                        == Some(request.operation_id.as_str())
                        && m["revision"].is_u64()
                        && m["revision"] == request.supervision["expected_revision"]
                        && m["status"] == "awaiting_user"
                })
                .count()
                != 1
        {
            return Err(stale);
        }
    }
    let expected = current
        .steps
        .iter()
        .filter(|s| s.kind == "agent_prompt" && s.status == RESUME)
        .count();
    if markers.len() != expected || markers.is_empty() {
        return Err(stale);
    }
    Ok(())
}

fn verify_batch(step: &WorkflowStep, batch: &[WorkflowStepOutcome]) -> Result<(), &'static str> {
    let stale = "approval unavailable or stale";
    let (result, children) = batch.split_last().ok_or(stale)?;
    let (id, kind, allowed) = match step {
        WorkflowStep::AgentPrompt { id, .. } => (id, "agent_prompt", result.status == RESUME),
        WorkflowStep::PtcScript { id, .. } => (id, "ptc_script", false),
        WorkflowStep::ApprovalGate { id, .. } => (id, "approval_gate", result.status == WAIT),
        WorkflowStep::Parallel { id, branches } => {
            let mut offset = 0;
            for branch in branches {
                let end = offset + width(branch);
                verify_batch(branch, children.get(offset..end).ok_or(stale)?)?;
                offset = end;
            }
            if result.status != aggregate(children) {
                return Err(stale);
            }
            (id, "parallel", true)
        }
    };
    if &result.step_id != id || result.kind != kind || (!allowed && result.status != "completed") {
        return Err(stale);
    }
    Ok(())
}

pub(super) fn retry_index(
    run: &WorkflowRunRecord,
    def: &WorkflowDefinition,
    binding: &str,
) -> Result<usize, &'static str> {
    let stale = "approval unavailable or stale";
    if !(run.status == RESUME || (run.status == "running" && is_tracked_operation(run)))
        || run.workflow_id != def.id
        || aggregate(&run.steps) != RESUME
    {
        return Err(stale);
    }
    let mut offset = 0;
    for (index, step) in def.steps.iter().enumerate() {
        let end = offset + width(step);
        let batch = run.steps.get(offset..end).ok_or(stale)?;
        verify_batch(step, batch)?;
        if end == run.steps.len() {
            let mut markers = batch
                .iter()
                .filter(|s| s.status == RESUME && s.kind == "agent_prompt")
                .peekable();
            if markers.peek().is_none() {
                return Err(stale);
            }
            for leaf in markers {
                let data: Value = serde_json::from_str(&leaf.output).map_err(|_| stale)?;
                if data["index"] != index || data["binding"] != binding {
                    return Err(stale);
                }
            }
            return Ok(index);
        }
        if batch.iter().any(|s| s.status != "completed") {
            return Err(stale);
        }
        offset = end;
    }
    Err(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mint_uuid_uses_host_entropy_and_step_task_id_roundtrips() {
        let a = mint_uuid_v4(
            1_700_000_000_000,
            "00112233445566778899aabbccddeeff",
            "same",
        );
        let b = mint_uuid_v4(
            1_700_000_000_000,
            "ffeeddccbbaa99887766554433221100",
            "same",
        );
        assert!(is_valid_uuid_v4_str(&a));
        assert!(is_valid_uuid_v4_str(&b));
        assert_ne!(a, b);
        let task = step_task_id("wf-abc123", 2);
        assert_eq!(task, "wf-abc123:s2");
        assert_eq!(run_id_from_task_id(&task), "wf-abc123");
        assert_eq!(run_id_from_task_id("wf-abc123"), "wf-abc123");
    }
}
