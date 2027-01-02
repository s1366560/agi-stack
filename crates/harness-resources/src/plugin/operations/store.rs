//! Durable single-writer receipt per authenticated user and operation.
//! The input and acceptance share a CAS. No receipt or torn input can
//! authorize a second dispatch. Only a confirmed finish removes the input.
use agistack_contracts::recovery::{OperationReceipt, OperationStatus, RecoveryAction};
use agistack_plugin_sdk::native::{
    journal::{JournalBatch, JournalEntry, JournalQuery, ScopedJournal},
    PrincipalContext, RuntimeError, RuntimeResult,
};
use serde::{Deserialize, Serialize};

const RECEIPT: &str = "operation.v1";
const INPUT: &str = "operation.input.v1";

pub(super) fn input_digest(
    input: &str,
    follow_up: Option<&agistack_harness::runtime::FollowUp>,
) -> RuntimeResult<String> {
    use super::{Digest, Sha256};
    if let Some(follow) = follow_up {
        let protected_input =
            serde_json::to_vec(&(follow, input)).map_err(|_| super::error("INVALID_OPERATION"))?;
        Ok(format!("follow:{:x}", Sha256::digest(protected_input)))
    } else {
        Ok(format!("{:x}", Sha256::digest(input.as_bytes())))
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(default)]
    pub remote: bool,
    #[serde(default)]
    pub answer_only: bool,
    pub receipt: OperationReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub digest: String,
    pub floor: u64,
    pub attempt: String,
    pub session_created: u64,
    pub session_owner: String,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    pub cancel_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_turn: Option<u32>,
}

#[derive(Clone)]
pub(super) struct Store {
    pub host: agistack_plugin_sdk::native::ScopedHostApi,
    pub project: String,
    pub principal: PrincipalContext,
    pub journal: ScopedJournal,
}

// Receipts, recovery indexes and review markers all CAS the owner's head.
// Queue short read-modify-write sections locally, across plugin generations.
// Other replicas still have to win the storage CAS. No turn holds this lock.
fn receipt_writer(
    plugin: &str,
    tenant: &str,
    user: &str,
) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, Weak};
    type Key = (String, String, String);
    type Writers = HashMap<Key, Weak<tokio::sync::Mutex<()>>>;
    static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(Mutex::default);
    let key = (plugin.to_owned(), tenant.to_owned(), user.to_owned());
    let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(writer) = writers.get(&key).and_then(Weak::upgrade) {
        return writer;
    }
    writers.retain(|_, writer| writer.strong_count() != 0);
    let writer = Arc::new(tokio::sync::Mutex::new(()));
    writers.insert(key, Arc::downgrade(&writer));
    writer
}

fn unavailable() -> RuntimeError {
    RuntimeError::Other("OPERATION_STORAGE".into())
}

// Read retired holds as failures without rewriting history or re-dispatching.
fn normalize_legacy_receipt(receipt: &mut OperationReceipt) {
    let Some(failure) = receipt.failure.as_mut() else {
        return;
    };
    if matches!(
        (receipt.status, failure.code.as_str()),
        (OperationStatus::Unknown, "TOOL_OUTCOME_UNKNOWN")
            | (
                OperationStatus::AwaitingUser,
                "LOOP_PAUSED"
                    | "SUPERVISOR_UNAVAILABLE"
                    | "REMOTE_LOOP_PAUSED"
                    | "REMOTE_SUPERVISOR_UNAVAILABLE"
            )
    ) {
        receipt.status = OperationStatus::Failed;
        failure.original_code = Some(std::mem::replace(
            &mut failure.code,
            "AGENT_EXECUTION_FAILED".into(),
        ));
        failure.actions = vec![RecoveryAction::CopyDiagnostic];
    }
}

impl Store {
    pub(super) async fn reserve_writer(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        // Only shared schedulers have independent replicas advancing this
        // owner's head. A local resume may need to settle a different attempt
        // while our read is pending, so leave ordering to its storage CAS.
        if !self.journal.shared_scheduling() {
            return None;
        }
        let queue = receipt_writer(
            self.host.plugin_id(),
            &self.principal.tenant_id,
            &self.principal.user_id,
        );
        Some(queue.lock_owned().await)
    }

    pub(super) fn channel(&self, id: &str) -> String {
        // IDs contain neither colons nor whitespace. The project is host-assigned.
        format!("{}:{id}", self.project)
    }

    pub(super) fn authorized(&self) -> bool {
        self.journal
            .check(&self.principal.tenant_id, &self.principal.user_id)
            .is_ok()
    }

    pub(super) async fn lookup(&self, id: &str) -> RuntimeResult<Option<Record>> {
        let rows = self
            .journal
            .page(
                &self.principal.tenant_id,
                &self.principal.user_id,
                JournalQuery {
                    category: RECEIPT.into(),
                    channel: self.channel(id),
                    through: i64::MAX,
                    reverse: true,
                    limit: 1,
                    ..Default::default()
                },
            )
            .await?;
        rows.first()
            .map(|row| {
                let mut value: Record =
                    serde_json::from_str(&row.body).map_err(|_| unavailable())?;
                if value.receipt.operation_id != id
                    || value.receipt.revision != Some(row.seq as u64)
                {
                    return Err(unavailable());
                }
                normalize_legacy_receipt(&mut value.receipt);
                Ok(value)
            })
            .transpose()
    }

    /// Reservation and terminal writes share the same authenticated storage
    /// clock and are conditional on the exact attempt. Read the revision
    /// *before* the record so a racing commit either wins or breaks the CAS.
    pub(super) async fn commit(
        &self,
        record: &mut Record,
        input: Option<&str>,
    ) -> RuntimeResult<Option<Record>> {
        let _writer = self.reserve_writer().await;
        let p = &self.principal;
        for _ in 0..32 {
            let (rev, state) = self
                .journal
                .load(&p.tenant_id, &p.user_id)
                .await?
                .unwrap_or((0, "{}".into()));
            let id = &record.receipt.operation_id;
            match (self.lookup(id).await?, input) {
                (Some(old), Some(_)) => {
                    if old.sender != record.sender
                        || old.digest != record.digest
                        || old.session_created != record.session_created
                        || old.session_owner != record.session_owner
                    {
                        return Err(RuntimeError::Other("OPERATION_CONFLICT".into()));
                    }
                    return Ok(Some(old));
                }
                (Some(old), None)
                    if old.remote
                        && record.remote
                        && old.attempt == record.attempt
                        && old.receipt.task_id == record.receipt.task_id =>
                {
                    // Concurrent read-only reconciliation cannot overwrite the first terminal receipt.
                    if !matches!(
                        old.receipt.status,
                        OperationStatus::Accepted
                            | OperationStatus::Unknown
                            | OperationStatus::AwaitingUser
                    ) {
                        return Ok(Some(old));
                    }
                }
                (Some(old), None)
                    if old.attempt == record.attempt
                        && old.receipt.status == OperationStatus::Accepted =>
                {
                    // The durable turn may already have exposed a resumable
                    // failure while this terminal CAS was in flight. Preserve
                    // any child reserved against the earlier receipt.
                    if record.receipt.status == OperationStatus::Failed
                        && super::resume::retryable(&record.receipt)
                    {
                        let child = super::resume::successor(&old.receipt)?;
                        if self
                            .lookup(&child)
                            .await?
                            .is_some_and(|c| c.parent.as_ref() == Some(id))
                        {
                            record.receipt.successor_id = Some(child);
                        }
                    }
                }
                (Some(old), None)
                    if record.parent.is_some()
                        && old.parent == record.parent
                        && old.attempt == record.attempt
                        && old.digest == record.digest
                        && old.session_owner == record.session_owner
                        && old.session_created == record.session_created
                        && old.receipt.session_id == record.receipt.session_id =>
                {
                    // A contender can still hold an Accepted reservation after
                    // the winner has committed and dropped its in-process guard.
                    // Reuse that exact successor without replacing its revision.
                    return Ok(Some(old));
                }
                (None, Some(_)) => {
                    // Conversely, if settlement won the race, an obsolete
                    // pre-settlement key must not create a second child.
                    if let Some(parent) = &record.parent {
                        let current = self
                            .lookup(parent)
                            .await?
                            .ok_or_else(|| super::error("STALE_OPERATION"))?;
                        if current.receipt.successor_id.is_some()
                            || super::resume::successor(&current.receipt)? != *id
                        {
                            return Err(super::error("STALE_OPERATION"));
                        }
                    }
                }
                _ => return Err(unavailable()),
            }
            let seq = rev.checked_add(1).ok_or_else(unavailable)?;
            record.receipt.revision = Some(seq as u64);
            let row = |category: &str, body: String| JournalEntry {
                category: category.into(),
                seq,
                channel: self.channel(&record.receipt.operation_id),
                item: record.receipt.session_id.clone().unwrap_or_default(),
                body,
            };
            let (state, due) = super::recovery::retire(&state, record, &self.project)?;
            let mut batch = JournalBatch {
                due,
                expected_revision: rev,
                body: state,
                append: vec![row(
                    RECEIPT,
                    serde_json::to_string(record).map_err(|_| unavailable())?,
                )],
                ..Default::default()
            };
            if let Some(input) = input {
                batch.append.push(row(INPUT, input.to_owned()));
            } else {
                batch.trim.push((
                    RECEIPT.into(),
                    self.channel(&record.receipt.operation_id),
                    rev,
                ));
                if !matches!(
                    record.receipt.status,
                    OperationStatus::Unknown | OperationStatus::Accepted
                ) {
                    batch.trim.push((
                        INPUT.into(),
                        self.channel(&record.receipt.operation_id),
                        rev,
                    ));
                }
            }
            if self
                .journal
                .compare_and_append(&p.tenant_id, &p.user_id, batch)
                .await?
            {
                return Ok(None);
            }
        }
        Err(unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_contracts::recovery::{FailureDomain, FailureInfo};

    #[tokio::test]
    async fn receipt_writes_queue_only_for_the_same_owner_and_release_on_cancel() {
        let queue = receipt_writer("agent", "tenant", "user");
        let active = queue.lock().await;
        let waiting = receipt_writer("agent", "tenant", "user");
        assert!(waiting.try_lock().is_err());
        for (plugin, tenant, user) in [
            ("other", "tenant", "user"),
            ("agent", "other", "user"),
            ("agent", "tenant", "other"),
        ] {
            assert!(receipt_writer(plugin, tenant, user).try_lock().is_ok());
        }
        {
            let cancelled = waiting.lock();
            tokio::pin!(cancelled);
            tokio::select! {
                biased;
                _ = &mut cancelled => panic!("concurrent owner write"),
                _ = std::future::ready(()) => (),
            }
        }
        drop(active);
        assert!(waiting.try_lock().is_ok());
        let weak = std::sync::Arc::downgrade(&queue);
        drop((queue, waiting));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn stale_holds_close_but_approvals_are_preserved() {
        for code in [
            "LOOP_PAUSED",
            "SUPERVISOR_UNAVAILABLE",
            "REMOTE_LOOP_PAUSED",
            "REMOTE_SUPERVISOR_UNAVAILABLE",
            "REMOTE_AWAITING_HUMAN",
        ] {
            let mut receipt = OperationReceipt::new("op", OperationStatus::AwaitingUser);
            receipt.failure = Some(FailureInfo::new(FailureDomain::Coordination, code));
            let original = receipt.clone();
            normalize_legacy_receipt(&mut receipt);
            if code == "REMOTE_AWAITING_HUMAN" {
                assert_eq!(receipt, original);
            } else {
                assert_eq!(receipt.status, OperationStatus::Failed);
                assert_eq!(
                    receipt.failure.unwrap().actions,
                    [RecoveryAction::CopyDiagnostic]
                );
            }
        }
    }

    #[test]
    fn legacy_tool_pause_closes_without_changing_delivery_recovery() {
        let mut receipt = OperationReceipt::new("op", OperationStatus::Unknown);
        receipt.revision = Some(27);
        receipt.failure = Some(FailureInfo::new(
            FailureDomain::Coordination,
            "OPERATION_UNCONFIRMED",
        ));
        let delivery = receipt.clone();
        normalize_legacy_receipt(&mut receipt);
        assert_eq!(receipt, delivery);

        let failure = FailureInfo::new(FailureDomain::Tool, "TOOL_OUTCOME_UNKNOWN");
        let diagnostic = failure.diagnostic_id.clone();
        receipt.failure = Some(failure);
        normalize_legacy_receipt(&mut receipt);
        normalize_legacy_receipt(&mut receipt);
        assert_eq!(receipt.status, OperationStatus::Failed);
        assert_eq!(receipt.revision, Some(27));
        let failure = receipt.failure.unwrap();
        assert_eq!(failure.code, "AGENT_EXECUTION_FAILED");
        assert_eq!(
            serde_json::to_value(&failure).unwrap()["original_code"],
            "TOOL_OUTCOME_UNKNOWN"
        );
        assert_eq!(failure.diagnostic_id, diagnostic);
        assert_eq!(failure.actions, [RecoveryAction::CopyDiagnostic]);
    }
}
