//! Owner-scoped durable journal state, session authorization, scope
//! validation, and HTTP helper utilities for standalone `agistack.orchestration`.
use std::collections::BTreeMap;

use agistack_agent_runtime_contracts::{
    normalize_tenant_id, validate_session_id, AGENT_RUNTIME_PLUGIN_ID, TOPIC_AGENT_CMD_AUTHORIZE,
};
use agistack_orchestration_contracts::ScheduleDto;
use agistack_plugin_sdk::{
    AbiJournalAppendBatch, AbiJournalEntry, GuestHostApi, PluginError, PluginHttpResponse,
};
use agistack_schedule::ScheduleSpec;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const PLUGIN_ID: &str = "agistack.orchestration";
pub(super) const PERM_READ: &str = "agistack.orchestration:read";
pub(super) const PERM_WRITE: &str = "agistack.orchestration:write";
pub(super) const TENANT_SCOPE_PREFIX: &str = "tenant:";
pub(super) const RECEIPT_CATEGORY: &str = "schedule.receipt.v1";
const MAX_CAS_RETRIES: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ScheduleEntry {
    pub id: String,
    pub scope_id: String,
    pub title: String,
    pub prompt: String,
    pub spec: ScheduleSpec,
    pub next_fire_at_ms: Option<i64>,
    pub active: bool,
    #[serde(default)]
    pub prompt_only: bool,
    #[serde(default)]
    pub tenant_wide: bool,
    pub session_id: String,
    pub session_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_due_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_id: Option<String>,
}

impl ScheduleEntry {
    pub(super) fn to_dto(&self) -> ScheduleDto {
        ScheduleDto {
            id: self.id.clone(),
            title: self.title.clone(),
            kind: self.spec.kind_name().to_owned(),
            next_fire_at_ms: self.next_fire_at_ms,
            active: self.active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PendingDelivery {
    pub operation_id: String,
    pub schedule_id: String,
    pub session_id: String,
    pub session_identity: String,
    pub due_ms: i64,
    pub title: String,
    pub message: String,
    #[serde(default)]
    pub prompt_only: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub received: bool,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub retry_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct FailureRecord {
    pub schedule_id: String,
    pub session_id: String,
    pub session_identity: String,
    pub due_ms: i64,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct OwnerJournalState {
    #[serde(default)]
    pub entries: BTreeMap<String, ScheduleEntry>,
    #[serde(default)]
    pub pending: BTreeMap<String, PendingDelivery>,
    #[serde(default)]
    pub failures: BTreeMap<String, FailureRecord>,
}

impl OwnerJournalState {
    pub(super) fn record_failure(&mut self, delivery: &PendingDelivery, status: &str) {
        if !delivery.cancelled && matches!(status, "failed" | "rejected" | "dead_letter") {
            self.failures.insert(
                delivery.schedule_id.clone(),
                FailureRecord {
                    schedule_id: delivery.schedule_id.clone(),
                    session_id: delivery.session_id.clone(),
                    session_identity: delivery.session_identity.clone(),
                    due_ms: delivery.due_ms,
                },
            );
        } else {
            self.failures.remove(&delivery.schedule_id);
        }
    }
}

pub(super) async fn load_journal(
    host: &GuestHostApi,
    permission: &str,
) -> Result<(i64, OwnerJournalState), PluginError> {
    match host.journal_load(permission).await? {
        Some(snap) => {
            let state = if snap.body.trim().is_empty() {
                OwnerJournalState::default()
            } else {
                serde_json::from_str(&snap.body)
                    .map_err(|_| PluginError::new("storage", "invalid schedule journal state"))?
            };
            Ok((snap.revision, state))
        }
        None => Ok((0, OwnerJournalState::default())),
    }
}

pub(super) async fn mutate_journal<T>(
    host: &GuestHostApi,
    permission: &str,
    mut edit: impl FnMut(&mut OwnerJournalState) -> Option<(T, Option<(String, String, Value)>)>,
) -> Result<Option<T>, PluginError> {
    for _ in 0..MAX_CAS_RETRIES {
        let (rev, mut state) = load_journal(host, permission).await?;
        let Some((out, receipt)) = edit(&mut state) else {
            return Ok(None);
        };
        let body =
            serde_json::to_string(&state).map_err(|e| PluginError::new("encode", e.to_string()))?;
        let mut append = Vec::new();
        if let Some((schedule_id, op_id, receipt_val)) = receipt {
            let seq = rev
                .checked_add(1)
                .ok_or_else(|| PluginError::new("storage", "journal sequence overflow"))?;
            append.push(AbiJournalEntry {
                category: RECEIPT_CATEGORY.to_owned(),
                channel: schedule_id,
                item: op_id,
                seq,
                body: receipt_val.to_string(),
            });
        }
        let result = host
            .journal_compare_and_append(
                permission,
                AbiJournalAppendBatch {
                    expected_revision: rev,
                    body,
                    append,
                    trim: Vec::new(),
                    admit_policy: false,
                    ..Default::default()
                },
            )
            .await?;
        if result.committed {
            return Ok(Some(out));
        }
    }
    Err(PluginError::new("conflict", "schedule journal contention"))
}

pub(super) struct SessionAuth {
    pub tenant_id: String,
    pub session_identity: String,
    pub session_created_at_ms: Option<u64>,
}

pub(super) async fn authorize_session(
    host: &GuestHostApi,
    sid: &str,
    create_if_missing: bool,
) -> Result<SessionAuth, PluginError> {
    if validate_session_id(sid).is_err() {
        return Err(PluginError::new("invalid_request", "invalid session_id"));
    }
    let reply = host
        .events_request_to(
            AGENT_RUNTIME_PLUGIN_ID,
            TOPIC_AGENT_CMD_AUTHORIZE,
            json!({
                "session_id": sid,
                "create_if_missing": create_if_missing,
            }),
        )
        .await?;
    let returned_sid = reply["session_id"].as_str().unwrap_or("");
    let tenant_id = reply["tenant_id"].as_str().unwrap_or("").to_owned();
    let session_identity = reply["session_identity"].as_str().unwrap_or("").to_owned();
    if returned_sid != sid || tenant_id.is_empty() || session_identity.is_empty() {
        return Err(PluginError::new("not_found", "session unavailable"));
    }
    let created = session_identity
        .rsplit_once(':')
        .and_then(|(_, raw)| raw.parse::<u64>().ok());
    Ok(SessionAuth {
        tenant_id,
        session_identity,
        session_created_at_ms: created,
    })
}

pub(super) async fn probe_schedule_route(host: &GuestHostApi, sid: &str) -> bool {
    host.events_request_to(
        AGENT_RUNTIME_PLUGIN_ID,
        TOPIC_AGENT_CMD_AUTHORIZE,
        json!({
            "session_id": sid,
            "create_if_missing": false,
            "probe_schedule_route": true,
        }),
    )
    .await
    .is_ok_and(|r| r["schedule_local"] == true)
}

pub(super) fn tenant_schedule_scope(tenant_id: &str) -> String {
    format!("{TENANT_SCOPE_PREFIX}{}", normalize_tenant_id(tenant_id))
}

pub(super) fn is_tenant_schedule_scope(scope_id: &str) -> bool {
    scope_id
        .as_bytes()
        .get(..TENANT_SCOPE_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(TENANT_SCOPE_PREFIX.as_bytes()))
}

pub(super) fn validate_schedule_scope(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw != raw.trim() || raw.chars().any(char::is_control) {
        return Err(
            "scope must not be empty, contain control characters, or have leading/trailing whitespace",
        );
    }
    if let Some(inner) = raw.strip_prefix(TENANT_SCOPE_PREFIX) {
        if inner.is_empty() || inner != inner.trim() || inner.chars().any(char::is_control) {
            return Err(
                "tenant schedule scope must have a non-empty, trimmed tenant_id without control characters",
            );
        }
        return Ok(format!("{TENANT_SCOPE_PREFIX}{inner}"));
    }
    if is_tenant_schedule_scope(raw) {
        return Err("tenant schedule scope must use lowercase prefix 'tenant:'");
    }
    validate_session_id(raw)
        .map(str::to_owned)
        .map_err(|_| "invalid schedule scope")
}

/// Due timestamps are persisted at millisecond precision. Advance past the
/// entire claimed millisecond so recurring specs never double-fire on sub-ms anchors.
pub(super) fn next_after_occurrence(spec: &ScheduleSpec, observed_ms: i64) -> Option<Option<i64>> {
    if spec.is_one_shot() {
        return Some(None);
    }
    let observed = DateTime::<Utc>::from_timestamp_millis(observed_ms)?
        .checked_add_signed(Duration::nanoseconds(999_999))?;
    let next = spec
        .next_fire_after(observed)
        .ok()?
        .map(|t| t.timestamp_millis());
    next.is_none_or(|t| t > observed_ms).then_some(next)
}

pub(super) fn json_response(status: u16, value: Value) -> PluginHttpResponse {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    headers.insert("cache-control".to_owned(), "no-store".to_owned());
    PluginHttpResponse {
        status,
        headers,
        body: serde_json::to_vec(&value).unwrap_or_default(),
    }
}

pub(super) fn error_response(status: u16, message: impl Into<String>) -> PluginHttpResponse {
    json_response(status, json!({ "error": message.into() }))
}

pub(super) fn map_auth_err_to_http(err: &PluginError) -> PluginHttpResponse {
    let lower = err.message.to_ascii_lowercase();
    if err.code == "permission_denied" || lower.contains("forbidden") || lower.contains("denied") {
        error_response(403, err.message.clone())
    } else if err.code == "not_found" || lower.contains("not found") || lower.contains("missing") {
        error_response(404, err.message.clone())
    } else if err.code == "invalid_request" || lower.contains("invalid") {
        error_response(400, err.message.clone())
    } else {
        error_response(503, err.message.clone())
    }
}
