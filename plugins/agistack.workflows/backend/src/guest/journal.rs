//! Owner-bound journal persistence (`workflow.run.v1` + `workflow.decision.v1`)
//! and boot-ID / lease-based crash recovery for standalone `agistack.workflows`.
use std::collections::BTreeSet;

use agistack_plugin_sdk::{
    AbiHostRuntimeInfo, AbiJournalAppendBatch, AbiJournalEntry, AbiJournalPageQuery, GuestHostApi,
    PluginError,
};

use super::checkpoint::{
    has_unconfirmed_ptc, is_tracked_operation, seal, WorkflowRunRecord, RESUME,
};

pub(super) const PERM_READ: &str = "agistack.workflows:read";
pub(super) const PERM_WRITE: &str = "agistack.workflows:write";
pub(super) const CATEGORY_RUN: &str = "workflow.run.v1";
pub(super) const CATEGORY_DECISION: &str = "workflow.decision.v1";
const PAGE_SIZE: i64 = 200;

fn decode_entry(row: &AbiJournalEntry) -> Result<WorkflowRunRecord, PluginError> {
    let record: WorkflowRunRecord = serde_json::from_str(&row.body)
        .map_err(|_| PluginError::new("storage", "workflow checkpoint unavailable"))?;
    if record.run_id != row.channel {
        return Err(PluginError::new("storage", "workflow checkpoint mismatch"));
    }
    Ok(record)
}

pub(super) async fn read_run_entry(
    host: &GuestHostApi,
    perm: &str,
    run_id: &str,
    call_id: Option<&str>,
) -> Result<Option<(i64, WorkflowRunRecord)>, PluginError> {
    if run_id.trim().is_empty() {
        return Err(PluginError::new(
            "invalid_request",
            "missing workflow run_id",
        ));
    }
    let rows = host
        .journal_page(
            perm,
            AbiJournalPageQuery {
                category: if call_id.is_some() {
                    CATEGORY_DECISION
                } else {
                    CATEGORY_RUN
                }
                .to_owned(),
                second_category: None,
                channel: run_id.to_owned(),
                item: call_id.unwrap_or_default().to_owned(),
                after: 0,
                through: i64::MAX,
                reverse: true,
                limit: 1,
            },
        )
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let record = decode_entry(first)?;
    Ok(Some((first.seq, record)))
}

pub(super) async fn list_session_runs(
    host: &GuestHostApi,
    perm: &str,
    sid: &str,
) -> Result<Vec<(i64, WorkflowRunRecord)>, PluginError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut through = i64::MAX;
    loop {
        let rows = host
            .journal_page(
                perm,
                AbiJournalPageQuery {
                    category: CATEGORY_RUN.to_owned(),
                    second_category: None,
                    channel: String::new(),
                    item: sid.to_owned(),
                    after: 0,
                    through,
                    reverse: true,
                    limit: PAGE_SIZE,
                },
            )
            .await?;
        for row in &rows {
            if row.seq <= 0 || row.seq > through || row.item != sid {
                return Err(PluginError::new(
                    "storage",
                    "workflow journal order invalid",
                ));
            }
            through = row.seq - 1;
            if seen.insert(row.channel.clone()) {
                let rec = decode_entry(row)?;
                if rec.session_id != sid {
                    return Err(PluginError::new("storage", "workflow session mismatch"));
                }
                out.push((row.seq, rec));
            }
        }
        if (rows.len() as i64) < PAGE_SIZE || through == 0 {
            break;
        }
    }
    Ok(out)
}

pub(super) async fn list_all_recent_runs(
    host: &GuestHostApi,
    perm: &str,
    max_runs: usize,
) -> Result<Vec<(i64, WorkflowRunRecord)>, PluginError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut through = i64::MAX;
    while out.len() < max_runs {
        let rows = host
            .journal_page(
                perm,
                AbiJournalPageQuery {
                    category: CATEGORY_RUN.to_owned(),
                    second_category: None,
                    channel: String::new(),
                    item: String::new(),
                    after: 0,
                    through,
                    reverse: true,
                    limit: PAGE_SIZE,
                },
            )
            .await?;
        for row in &rows {
            if row.seq <= 0 || row.seq > through {
                return Err(PluginError::new(
                    "storage",
                    "workflow journal order invalid",
                ));
            }
            through = row.seq - 1;
            if seen.insert(row.channel.clone()) {
                if let Ok(rec) = decode_entry(row) {
                    out.push((row.seq, rec));
                    if out.len() >= max_runs {
                        break;
                    }
                }
            }
        }
        if (rows.len() as i64) < PAGE_SIZE || through == 0 {
            break;
        }
    }
    Ok(out)
}

pub(super) async fn commit_run(
    host: &GuestHostApi,
    perm: &str,
    expected_seq: i64,
    record: &WorkflowRunRecord,
    call_id: Option<&str>,
    admit_policy: bool,
) -> Result<i64, PluginError> {
    let payload = serde_json::to_string(record)
        .map_err(|_| PluginError::new("storage", "failed to encode workflow checkpoint"))?;
    let expires_at_ms = (record.status == "running")
        .then_some(record.lease_expires_at_ms)
        .flatten();
    let mut claim = crate::contention::CheckpointRetry::new(expected_seq);
    loop {
        let loaded = host.journal_load(perm).await?;
        let channel_compare = loaded.as_ref().is_some_and(|head| head.channel_compare);
        let (rev, state_body) = match loaded {
            Some(l) => (l.revision, l.body),
            None => (0, "{}".to_owned()),
        };
        let current_seq = read_run_entry(host, perm, &record.run_id, None)
            .await?
            .map_or(0, |(s, _)| s);
        claim.validate_claim(current_seq)?;
        let seq = rev
            .checked_add(1)
            .ok_or_else(|| PluginError::new("storage", "workflow journal sequence overflow"))?;
        let mut append = vec![AbiJournalEntry {
            category: CATEGORY_RUN.to_owned(),
            channel: record.run_id.clone(),
            item: record.session_id.clone(),
            seq,
            body: payload.clone(),
        }];
        if let Some(call) = call_id {
            append.push(AbiJournalEntry {
                category: CATEGORY_DECISION.to_owned(),
                channel: record.run_id.clone(),
                item: call.to_owned(),
                seq,
                body: payload.clone(),
            });
        }
        let res = host
            .journal_compare_and_append(
                perm,
                AbiJournalAppendBatch {
                    expected_revision: rev,
                    expected_channel_seq: channel_compare.then_some(expected_seq),
                    body: state_body,
                    append,
                    trim: Vec::new(),
                    admit_policy,
                    expires_at_ms,
                },
            )
            .await?;
        if res.committed {
            if channel_compare {
                return res
                    .committed_revision
                    .filter(|actual| *actual >= seq)
                    .ok_or_else(|| PluginError::new("storage", "missing checkpoint revision"));
            }
            return Ok(seq);
        }
        claim.after_miss(host.clock_now_ms().await?, expires_at_ms)?;
    }
}

pub(super) fn is_orphaned_running(
    record: &WorkflowRunRecord,
    info: &AbiHostRuntimeInfo,
    now_ms: i64,
) -> bool {
    if record.status != "running" {
        return false;
    }
    if !info.shared_scheduling {
        match (&record.owner_boot_id, &info.boot_id) {
            (Some(owner), Some(current)) => owner != current,
            _ => record.lease_expires_at_ms.is_some_and(|exp| now_ms >= exp),
        }
    } else {
        record.lease_expires_at_ms.is_some_and(|exp| now_ms >= exp)
    }
}

/// If a `"running"` checkpoint belonged to a dead Host process (or expired lease
/// in multi-replica Cloud), transition it to `"resumable"` (when tracked with no
/// unconfirmed PTC steps) or `"interrupted"`. Attempts atomic persistence when
/// the caller holds write permission; otherwise returns the projected state.
pub(super) async fn maybe_recover_orphaned(
    host: &GuestHostApi,
    info: &AbiHostRuntimeInfo,
    seq: i64,
    mut record: WorkflowRunRecord,
    now_ms: i64,
) -> (i64, WorkflowRunRecord) {
    if !is_orphaned_running(&record, info, now_ms) {
        return (seq, record);
    }
    let next_status = if is_tracked_operation(&record) && !has_unconfirmed_ptc(&record) {
        RESUME
    } else {
        "interrupted"
    };
    record.status = next_status.to_owned();
    record.owner_boot_id = None;
    record.lease_expires_at_ms = None;
    record.active_task_id = None;
    if record.checkpoint.is_some() && seal(&mut record).is_err() {
        return (seq, record);
    }
    let call = record.last_decision_call_id.clone();
    match commit_run(host, PERM_WRITE, seq, &record, call.as_deref(), false).await {
        Ok(new_seq) => (new_seq, record),
        Err(_) => {
            if let Ok(Some((latest_seq, latest))) =
                read_run_entry(host, PERM_READ, &record.run_id, None).await
            {
                if latest.status != "running" {
                    return (latest_seq, latest);
                }
            }
            (seq, record)
        }
    }
}
