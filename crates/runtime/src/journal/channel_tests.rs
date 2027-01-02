//! Deterministically interleave writes between a guest's read and the storage CAS.
use super::*;
use agistack_plugin_abi::{AbiJournalAppendBatch, AbiJournalAppendResult, AbiJournalEntry};
use futures::executor::block_on;
use std::{collections::VecDeque, sync::Mutex};

const BODY: &str = r#"{"cursor":7}"#;

#[derive(Clone, Copy)]
enum Race {
    OtherChannel,
    SameChannel,
}

struct State {
    revision: i64,
    channel_seq: i64,
    races: VecDeque<Race>,
    attempts: Vec<i64>,
    request: AbiJournalAppendBatch,
}

struct Port(Mutex<State>);

#[async_trait]
impl ScopedJournalPort for Port {
    async fn load(&self, _: JournalScope) -> RuntimeResult<Option<(i64, String)>> {
        let state = self.0.lock().unwrap();
        assert!(state.request.expected_channel_seq.is_some());
        Ok((state.revision > 0).then(|| (state.revision, BODY.into())))
    }

    async fn page(&self, _: JournalScope, query: JournalQuery) -> RuntimeResult<Vec<JournalEntry>> {
        let state = self.0.lock().unwrap();
        assert_eq!(query.category, "record");
        assert_eq!(query.channel, "a");
        assert!(query.item.is_empty());
        assert!(query.reverse);
        assert_eq!(query.limit, 1);
        if state.channel_seq == 0 {
            return Ok(vec![]);
        }
        Ok(vec![JournalEntry {
            category: query.category,
            channel: query.channel,
            seq: state.channel_seq,
            item: "previous".into(),
            body: "previous value".into(),
        }])
    }

    async fn due(&self, _: &str, _: i64, _: Option<DueKey>) -> RuntimeResult<Vec<DueKey>> {
        unreachable!()
    }

    async fn compare_and_append(
        &self,
        scope: JournalScope,
        batch: JournalBatch,
    ) -> RuntimeResult<bool> {
        assert!((scope.check)());
        assert_eq!(scope.plugin, "plugin");
        assert_eq!(scope.tenant, "tenant");
        assert_eq!(scope.user, "owner");
        let mut state = self.0.lock().unwrap();
        assert_eq!(batch.body, BODY);
        assert!(batch.trim.is_empty());
        assert_eq!(batch.expires_at, state.request.expires_at_ms);
        assert_eq!(batch.append.len(), state.request.append.len());
        for (entry, original) in batch.append.iter().zip(&state.request.append) {
            assert_eq!(entry.seq, batch.expected_revision + 1);
            assert_eq!(entry.category, original.category);
            assert_eq!(entry.channel, original.channel);
            assert_eq!(entry.item, original.item);
            assert_eq!(entry.body, original.body);
        }
        state.attempts.push(batch.expected_revision);
        if let Some(race) = state.races.pop_front() {
            state.revision += 1;
            if matches!(race, Race::SameChannel) {
                state.channel_seq = state.revision;
            }
        }
        // Simulate storage time under the lock, independent of wall time.
        if batch.expected_revision != state.revision || batch.expires_at.is_some_and(|t| t <= 10) {
            return Ok(false);
        }
        state.revision += 1;
        state.channel_seq = state.revision;
        Ok(true)
    }
}

fn request(seq: Option<i64>) -> AbiJournalAppendBatch {
    AbiJournalAppendBatch {
        expected_revision: 3,
        expected_channel_seq: seq,
        body: BODY.into(),
        append: ["record", "decision"]
            .into_iter()
            .map(|category| AbiJournalEntry {
                category: category.into(),
                channel: "a".into(),
                seq: 4,
                item: format!("{category}-key"),
                body: format!("{category}-value"),
            })
            .collect(),
        expires_at_ms: Some(100),
        ..Default::default()
    }
}

fn submit(
    batch: AbiJournalAppendBatch,
    channel_seq: i64,
    races: &[Race],
) -> (RuntimeResult<AbiJournalAppendResult>, State) {
    // Two unrelated writes have already advanced the owner's revision.
    submit_at(5, batch, channel_seq, races)
}

fn submit_at(
    revision: i64,
    batch: AbiJournalAppendBatch,
    channel_seq: i64,
    races: &[Race],
) -> (RuntimeResult<AbiJournalAppendResult>, State) {
    let port = Arc::new(Port(Mutex::new(State {
        revision,
        channel_seq,
        races: races.iter().copied().collect(),
        attempts: vec![],
        request: batch.clone(),
    })));
    let journal = ScopedJournal::owned("plugin", port.clone());
    let result = block_on(journal.compare_and_append_guest("tenant", "owner", batch, None));
    drop(journal);
    (
        result,
        Arc::into_inner(port).unwrap().0.into_inner().unwrap(),
    )
}

#[test]
fn unrelated_writes_rebase_all_entries_and_return_the_committed_revision() {
    let (result, state) = submit(request(Some(2)), 2, &[Race::OtherChannel; 3]);
    let result = result.unwrap();
    assert!(result.committed);
    assert_eq!(result.committed_revision, Some(9));
    assert_eq!(state.attempts, [5, 6, 7, 8]);
    assert_eq!(state.channel_seq, 9);
}

#[test]
fn stale_claims_cannot_overwrite_a_newer_record_even_during_retry() {
    let (result, state) = submit(request(Some(1)), 2, &[]);
    let result = result.unwrap();
    assert!(!result.committed);
    assert_eq!(result.committed_revision, None);
    assert!(state.attempts.is_empty());
    assert_eq!(state.channel_seq, 2);

    for seq in [0, 2] {
        let (result, state) = submit(
            request(Some(seq)),
            seq,
            &[Race::OtherChannel, Race::SameChannel],
        );
        let result = result.unwrap();
        assert!(!result.committed);
        assert_eq!(result.committed_revision, None);
        assert_eq!(state.attempts, [5, 6]);
        assert_eq!(state.channel_seq, 7);
    }
}

#[test]
fn expired_write_stops_when_the_owner_revision_has_not_advanced() {
    let mut batch = request(Some(2));
    batch.expires_at_ms = Some(10);
    let (result, state) = submit(batch, 2, &[]);
    let result = result.unwrap();
    assert!(!result.committed);
    assert_eq!(result.committed_revision, None);
    assert_eq!(state.attempts, [5]);
    assert_eq!(state.revision, 5);
}

#[test]
fn legacy_owner_cas_uses_the_supplied_revision_once() {
    let (result, state) = submit(request(None), 2, &[]);
    let result = result.unwrap();
    assert!(!result.committed);
    assert_eq!(result.committed_revision, None);
    assert_eq!(state.attempts, [3]);
    assert_eq!(state.channel_seq, 2);
}

#[test]
fn changed_owner_state_cannot_be_overwritten_by_a_channel_append() {
    let mut batch = request(Some(2));
    batch.body = r#"{"cursor":6}"#.into();
    let (result, state) = submit(batch, 2, &[]);
    let result = result.unwrap();
    assert!(!result.committed);
    assert_eq!(result.committed_revision, None);
    assert!(state.attempts.is_empty());
}

#[test]
fn a_channel_claim_cannot_initialize_an_absent_owner() {
    let mut batch = request(Some(0));
    batch.expected_revision = 0;
    batch.body = "{}".into();
    for entry in &mut batch.append {
        entry.seq = 1;
    }
    let (result, state) = submit_at(0, batch, 0, &[]);
    let result = result.unwrap();
    assert!(!result.committed);
    assert_eq!(result.committed_revision, None);
    assert!(state.attempts.is_empty());
    assert_eq!(state.revision, 0);
}

#[test]
fn malformed_channel_batches_never_reach_the_storage_cas() {
    fn rejected(change: impl FnOnce(&mut AbiJournalAppendBatch)) {
        let mut batch = request(Some(2));
        change(&mut batch);
        let (result, state) = submit(batch, 2, &[]);
        assert!(result.is_err());
        assert!(state.attempts.is_empty());
    }

    rejected(|b| b.append.clear());
    rejected(|b| b.append[0].category.clear());
    rejected(|b| b.append.iter_mut().for_each(|entry| entry.channel.clear()));
    rejected(|b| b.append[1].channel = "b".into());
    rejected(|b| b.append[1].seq += 1);
    rejected(|b| b.trim.push(("record".into(), "a".into(), 1)));
    rejected(|b| b.expected_channel_seq = Some(-1));
    rejected(|b| b.expected_channel_seq = Some(b.expected_revision + 1));
}
