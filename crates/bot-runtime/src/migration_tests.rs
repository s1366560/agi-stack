use super::*;
use crate::{BotDefinition, BotEnvelope, BotKind, BotState, Job, Phase};
use serde_json::{json, Value};

fn legacy_body() -> String {
    let mut a = Account::default();
    let b = BotDefinition {
        id: "guide".into(),
        name: "Guide".into(),
        ..Default::default()
    };
    a.bots.insert(b.id.clone(), b.clone());
    for i in 0..102 {
        let mut job = Job::new(b.clone(), Value::Null, "bot:guide".into(), "test".into());
        job.set(BotState::Completed, Phase::Idle);
        if i != 0 {
            job.audit.push(json!({"action":"status","related":"first"}));
        }
        a.emit(
            &mut job,
            BotKind::Result,
            if i == 0 { "delivered" } else { "control" },
        );
        a.save(job);
    }
    let mut body = serde_json::to_value(a).unwrap();
    for field in ["journal_seq", "routines", "material_versions"] {
        body.as_object_mut().unwrap().remove(field);
    }
    for event in body["events"].as_array_mut().unwrap() {
        for field in ["visible", "audience"] {
            event.as_object_mut().unwrap().remove(field);
        }
    }
    for job in body["jobs"].as_object_mut().unwrap().values_mut() {
        for field in [
            "answer",
            "last_observed_at",
            "peer_accepted",
            "last_message_id",
        ] {
            job.as_object_mut().unwrap().remove(field);
        }
        job["task"].as_object_mut().unwrap().remove("control");
    }
    body.to_string()
}

async fn verify_legacy(store: Store) {
    let key = Owner {
        tenant: "migration".into(),
        user: uuid::Uuid::new_v4().to_string(),
    };
    let body = legacy_body();
    assert!(store
        .0
        .compare_and_append(
            &key.tenant,
            &key.user,
            JournalBatch {
                body,
                ..Default::default()
            }
        )
        .await
        .unwrap());
    let (a, b) = tokio::join!(store.read(&key), store.read(&key));
    for migrated in [a.unwrap(), b.unwrap(), store.read(&key).await.unwrap()] {
        assert_eq!(migrated.seq, migrated.journal_seq);
        assert_eq!(migrated.bots["guide"].autonomous, Some(true));
        assert!(migrated
            .jobs
            .values()
            .all(|j| j.config.autonomous.is_none()));
        assert_eq!(migrated.events.len(), 96);
        assert_eq!(migrated.jobs.len(), 64);
        assert!(migrated.jobs.values().all(|j| j.task.control == Some(true)));
    }
    assert_eq!(
        store
            .page(&key, "event", "bot:guide", "", 0, 200)
            .await
            .unwrap()
            .len(),
        102
    );
    let rows = store
        .page(&key, "delivery", "bot:guide", "", 0, 20)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    let delivery: BotEnvelope = serde_json::from_str(&rows[0]).unwrap();
    assert_eq!(delivery.payload.text, "delivered");
    assert!(delivery.in_chat());
}

#[tokio::test]
async fn sqlite_concurrent_v1_migration() {
    verify_legacy(sqlite::open(std::path::Path::new(":memory:")).unwrap()).await;
}

#[tokio::test]
#[ignore = "requires BOT_TEST_PG"]
async fn postgres_concurrent_v1_migration() {
    verify_legacy(
        postgres::open(&std::env::var("BOT_TEST_PG").unwrap())
            .await
            .unwrap(),
    )
    .await;
}

async fn verify_current_upgrade(store: Store) {
    let key = Owner {
        tenant: "current".into(),
        user: crate::id(),
    };
    let mut old = Account {
        seq: 44,
        journal_seq: 44,
        unread: Some(Unread::default()),
        ..Default::default()
    };
    let cfg = BotDefinition {
        id: "one".into(),
        version: 12,
        name: "Existing".into(),
        role: "reviewer".into(),
        tools: vec!["list".into()],
        workspace: "docs".into(),
        max_depth: 3,
        ..Default::default()
    };
    old.bots.insert(cfg.id.clone(), cfg.clone());
    for id in ["empty", "paused", "retired"] {
        old.bots.insert(
            id.into(),
            BotDefinition {
                id: id.into(),
                disabled: id == "paused",
                archived: id == "retired",
                ..Default::default()
            },
        );
    }
    let mut waiting = Job::new(
        cfg,
        Value::Null,
        "bot:one".into(),
        "original request".into(),
    );
    waiting.set(BotState::WaitingInput, Phase::Idle);
    let id = waiting.task.task_id.clone();
    old.jobs.insert(id.clone(), waiting);
    let mut raw = json!(old);
    raw.as_object_mut().unwrap().remove("policy_version");
    assert!(store
        .0
        .compare_and_append(
            &key.tenant,
            &key.user,
            JournalBatch {
                body: raw.to_string(),
                ..Default::default()
            }
        )
        .await
        .unwrap());
    // An interrupted write cannot advance the policy version or delete any state.
    assert!(store
        .update::<()>(&key, |a| {
            assert_eq!(a.bots["empty"].autonomous, Some(true));
            Err("interrupted".into())
        })
        .await
        .is_err());
    assert_eq!(
        store.load(&key).await.unwrap().1.bots["one"].autonomous,
        None
    );
    let (read, write) = tokio::join!(
        store.read(&key),
        store.update(&key, |a| {
            assert_eq!(a.bots["one"].autonomous, Some(true));
            a.bots.get_mut("empty").unwrap().autonomous = Some(false);
            Ok(())
        })
    );
    read.unwrap();
    write.unwrap();
    for _ in 0..2 {
        let a = store.read(&key).await.unwrap();
        assert_eq!(a.policy_version, crate::autonomy::VERSION);
        assert_eq!(a.seq, 45);
        assert_eq!(a.bots["one"].version, 12);
        assert_eq!(a.bots["one"].role, "reviewer");
        assert_eq!(a.bots["one"].workspace, "docs");
        assert_eq!(a.bots["one"].autonomous, Some(true));
        assert_eq!(a.bots["empty"].autonomous, Some(false));
        assert!(a.bots["paused"].disabled && a.bots["retired"].archived);
        assert_eq!(a.bots["paused"].autonomous, Some(true));
        let old = &a.jobs[&id];
        assert_eq!(old.task.state, BotState::WaitingInput);
        assert!(!old.autonomous());
        assert!(!old.permits_tool(&a.bots["one"], "write"));
        let fresh = a.new_job(
            a.bots["one"].clone(),
            Value::Null,
            "bot:one".into(),
            "next".into(),
        );
        assert_eq!(a.targets(&fresh), ["bot:empty"]);
        assert!(a.events.is_empty());
    }
}

#[tokio::test]
async fn sqlite_policy_upgrade_without_history_changes_or_expanding_running_jobs() {
    verify_current_upgrade(sqlite::open(std::path::Path::new(":memory:")).unwrap()).await;
}

#[tokio::test]
#[ignore = "requires BOT_TEST_PG"]
async fn postgres_policy_upgrade_without_history_changes_or_expanding_running_jobs() {
    verify_current_upgrade(
        postgres::open(&std::env::var("BOT_TEST_PG").unwrap())
            .await
            .unwrap(),
    )
    .await;
}

#[tokio::test]
async fn legacy_interrupted_child_closes_once_and_notifies_its_parent() {
    let store = sqlite::open(std::path::Path::new(":memory:")).unwrap();
    let key = Owner {
        tenant: "migration".into(),
        user: crate::id(),
    };
    let mut a = Account::default();
    let config = BotDefinition {
        id: "lead".into(),
        name: "Lead".into(),
        targets: vec!["acp:peer".into()],
        max_depth: 3,
        ..Default::default()
    };
    a.bots.insert(config.id.clone(), config.clone());
    let mut parent = a.new_job(config, Value::Null, "bot:lead".into(), "work".into());
    let root = parent.task.task_id.clone();
    let mut job = a
        .prepare_child(&parent, "acp:peer", "review".into())
        .unwrap();
    let child = job.task.task_id.clone();
    parent.set(BotState::WaitingChildren, Phase::Idle);
    job.set(BotState::Failed, Phase::Idle);
    job.baseline = Some(json!({"temporary":true}));
    job.record(
        crate::context::Kind::Reconciliation,
        None,
        "User evidence (Uncertain): archive reference 42".into(),
    );
    job.room_round_queue.push("next".into());
    job.task.approval_id = Some("expired".into());
    job.task.approval_text = "old approval".into();
    a.save(parent);
    a.save(job);
    a.journal_seq = a.seq;
    let before = a.seq;
    let mut raw = json!(a);
    let task = &mut raw["jobs"][&child]["task"];
    task["state"] = json!("unknown");
    task["tracking_stopped"] = json!(true);
    task["outcome"] = json!("uncertain");
    task["changes"] = json!([{"path": "a.txt", "content": "update", "status": "unknown"}]);
    let mut failure = json!(agistack_contracts::recovery::FailureInfo::new(
        agistack_contracts::recovery::FailureDomain::Coordination,
        "TRANSPORT_FAILED"
    ));
    failure["actions"] = json!(["review_evidence", "stop_tracking", "copy_diagnostic"]);
    let diagnostic = failure["diagnostic_id"].as_str().unwrap().to_owned();
    task["failure"] = failure;
    assert!(store
        .0
        .compare_and_append(
            &key.tenant,
            &key.user,
            JournalBatch {
                body: serde_json::to_string_pretty(&raw).unwrap(),
                ..Default::default()
            }
        )
        .await
        .unwrap());
    let (left, right) = tokio::join!(store.read(&key), store.read(&key));
    for a in [
        left.unwrap(),
        right.unwrap(),
        store.read(&key).await.unwrap(),
    ] {
        let j = &a.jobs[&child];
        assert_eq!(j.task.state, BotState::Failed);
        assert_eq!(j.phase, Phase::Idle);
        assert_eq!(j.task.side_effects_possible, Some(true));
        assert_eq!(j.task.changes.as_ref().unwrap()[0].status, "unknown");
        assert!(j.baseline.is_none() && j.task.approval_id.is_none());
        assert!(j.task.approval_text.is_empty());
        assert!(!j.can_auto_retry());
        assert_eq!(
            j.input.last().unwrap(),
            "User evidence (Uncertain): archive reference 42"
        );
        assert!(!a.jobs[&root].can_auto_retry());
        assert!(j.room_round_queue.is_empty());
        let runnable: Vec<_> = a
            .jobs
            .values()
            .filter(|j| j.runnable())
            .map(|j| &j.task.task_id)
            .collect();
        assert_eq!(runnable, [&root]);
        assert!(j.seq > before);
        let failure = j.task.failure.as_ref().unwrap();
        assert_eq!(failure.code, "DELEGATION_FAILED");
        assert_eq!(failure.diagnostic_id, diagnostic);
        assert_eq!(
            failure.actions,
            [agistack_contracts::recovery::RecoveryAction::CopyDiagnostic]
        );
        assert_eq!(a.jobs[&root].phase, Phase::Review);
        assert_eq!(
            a.events
                .iter()
                .filter(|e| e.kind == BotKind::Failed)
                .count(),
            1
        );
        assert!(!a
            .events
            .iter()
            .any(|e| matches!(e.kind, BotKind::Delegate | BotKind::Result)));
        let dto = json!(j.task);
        assert!(dto.get("tracking_stopped").is_none() && dto.get("outcome").is_none());
    }
    assert_eq!(
        store
            .page(&key, "summary", "", &child, 0, 16)
            .await
            .unwrap()
            .len(),
        1
    );
}
