use super::*;
use agistack_runtime::journal::{JournalBatch, JournalEntry, JournalRetention, ScopedJournal};
use std::sync::Arc;

#[tokio::test]
async fn sqlite_journal_tracks_policy_in_use_and_enforces_2phase_policy_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&tmp.path().join("journal.db")).unwrap();
    let journal = Arc::new(store.journal());
    assert!(journal.supports_policy_retention());
    assert!(!journal.shared_scheduling());

    let writer = ScopedJournal::owned("agistack.workflows", journal.clone());
    let spec = JournalRetention {
        category: "workflow.run.v1".into(),
        project: None,
        active: vec!["running".into(), "awaiting_approval".into()],
        terminal: vec!["completed".into(), "cancelled".into()],
    };
    let art_v1 = "a".repeat(64);
    let art_v2 = "b".repeat(64);

    // 1. First claim under v1 succeeds and pins art_v1.
    let ok = writer
        .compare_and_append(
            "default",
            "user-1",
            JournalBatch {
                policy_admission: Some((None, art_v1.clone())),
                expected_revision: 0,
                body: "{}".into(),
                append: vec![JournalEntry {
                    category: spec.category.clone(),
                    seq: 1,
                    channel: "run-1".into(),
                    item: "s1".into(),
                    body: serde_json::json!({
                        "run_id": "run-1",
                        "status": "awaiting_approval",
                        "checkpoint": { "artifact": art_v1 }
                    })
                    .to_string(),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(ok);
    assert!(journal
        .policy_in_use("agistack.workflows", &spec, &art_v1)
        .await
        .unwrap());
    assert!(!journal
        .policy_in_use("agistack.workflows", &spec, &art_v2)
        .await
        .unwrap());

    // 2. Trying to retire art_v1 while active returns Ok(false).
    let ticket_fail = "1".repeat(64);
    assert!(!journal
        .prepare_policies(
            "agistack.workflows",
            &spec,
            std::slice::from_ref(&art_v1),
            Some(&art_v2),
            &ticket_fail,
        )
        .await
        .unwrap());

    // 3. Complete run-1 -> art_v1 is no longer in use.
    assert!(writer
        .compare_and_append(
            "default",
            "user-1",
            JournalBatch {
                expected_revision: 1,
                body: "{}".into(),
                append: vec![JournalEntry {
                    category: spec.category.clone(),
                    seq: 2,
                    channel: "run-1".into(),
                    item: "s1".into(),
                    body: serde_json::json!({
                        "run_id": "run-1",
                        "status": "completed",
                        "checkpoint": { "artifact": art_v1 }
                    })
                    .to_string(),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap());
    assert!(!journal
        .policy_in_use("agistack.workflows", &spec, &art_v1)
        .await
        .unwrap());

    // 4. Prepare + settle retirement of art_v1 -> new policy_admission for art_v1 is rejected!
    let ticket_ok = "2".repeat(64);
    assert!(journal
        .prepare_policies(
            "agistack.workflows",
            &spec,
            std::slice::from_ref(&art_v1),
            Some(&art_v2),
            &ticket_ok,
        )
        .await
        .unwrap());
    journal
        .settle_policies("agistack.workflows", &spec, &ticket_ok, true)
        .await
        .unwrap();

    let closed_err = writer
        .compare_and_append(
            "default",
            "user-2",
            JournalBatch {
                policy_admission: Some((None, art_v1.clone())),
                expected_revision: 0,
                body: "{}".into(),
                append: vec![],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(closed_err.to_string().contains("policy admission closed"));
}
