use agistack_bot_protocol::*;
use agistack_bot_runtime::*;
use async_trait::async_trait;
use serde_json::{json, Value};

use crate::common::sqlite;

struct Failure;
#[async_trait]
impl Ports for Failure {
    async fn request(&self, _: &Caller, topic: &str, data: Value) -> Result<Value> {
        match topic {
            "tools.catalog" => Ok(json!({"tools":[]})),
            "llm.bot.generate" => {
                let prompt: Value = serde_json::from_str(data["prompt"].as_str().unwrap()).unwrap();
                if prompt["request"] == "delegate"
                    && prompt["reviews"].as_array().is_none_or(Vec::is_empty)
                {
                    Ok(
                        json!({"arguments":{"action":"delegate","text":"Checking","assignments":[{"target":"acp:check","objective":"verify"}]}}),
                    )
                } else {
                    Err("model unavailable".into())
                }
            }
            "bot.acp.v1" => Err("transport interrupted".into()),
            _ => Err("unexpected call".into()),
        }
    }
}

fn caller() -> Caller {
    Caller {
        owner: Owner {
            tenant: "tenant".into(),
            user: "u".into(),
        },
        auth: Value::Null,
    }
}
async fn run(store: Store, request: &str, state: BotState) -> (Runtime, BotTask) {
    let r = Runtime::new(store, std::sync::Arc::new(Failure));
    let c = caller();
    let b = r
        .define(
            &c.owner,
            BotDefinition {
                name: "Lead".into(),
                targets: vec!["acp:check".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    r.send(
        &c,
        BotMessage {
            message_id: "input".into(),
            conversation_id: format!("bot:{}", b.id),
            text: request.into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let worker = tokio::spawn({
        let r = r.clone();
        async move { r.serve().await }
    });
    let task = tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            if let Some(task) = r
                .snapshot(&c.owner, 0)
                .await
                .unwrap()
                .tasks
                .into_iter()
                .find(|t| t.state == state && (request != "delegate" || t.parent_task_id.is_some()))
            {
                return task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    worker.abort();
    let _ = worker.await;
    (r, task)
}
#[tokio::test]
async fn lost_delegation_fails_without_manual_resolution_or_redelivery() {
    let (r, child) = run(
        sqlite::open(":memory:".as_ref()).unwrap(),
        "delegate",
        BotState::Failed,
    )
    .await;
    let c = caller();
    assert!(child.parent_task_id.is_some());
    assert_eq!(child.side_effects_possible, Some(true));
    for action in ["resolve", "stop_tracking"] {
        assert!(r
            .control(
                &c,
                BotControl {
                    task_id: child.task_id.clone(),
                    action: action.into(),
                    text: Some("verified".into()),
                    ..Default::default()
                }
            )
            .await
            .is_err());
    }
    let snap = r.snapshot(&c.owner, 0).await.unwrap();
    assert_eq!(
        snap.tasks
            .iter()
            .filter(|t| t.parent_task_id.is_some())
            .count(),
        1
    );
    assert!(!snap.messages.iter().any(|e| e.kind == BotKind::Result));
}

#[tokio::test]
async fn concurrent_retry_creates_a_single_successor() {
    let (r, failed) = run(
        sqlite::open(":memory:".as_ref()).unwrap(),
        "fail",
        BotState::Failed,
    )
    .await;
    let c = caller();
    let cmd = BotControl {
        task_id: failed.task_id,
        action: "retry".into(),
        ..Default::default()
    };
    let (a, b) = tokio::join!(r.control(&c, cmd.clone()), r.control(&c, cmd));
    a.unwrap();
    b.unwrap();
    assert_eq!(r.snapshot(&c.owner, 0).await.unwrap().tasks.len(), 2);
}

#[tokio::test]
async fn receipt_is_scoped_idempotent_and_survives_restart() {
    use agistack_contracts::recovery::OperationStatus;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("journal.db");
    let (r, failed) = run(sqlite::open(&path).unwrap(), "fail", BotState::Failed).await;
    let c = caller();
    let value = r.operation(&c.owner, "input").await.unwrap();
    assert_eq!(value.status, OperationStatus::Failed);
    assert_eq!(value.task_id.as_ref(), Some(&failed.task_id));
    let mut cmd = BotControl {
        operation_id: Some("retry".into()),
        task_id: failed.task_id.clone(),
        action: "retry".into(),
        expected_revision: failed.revision,
        ..Default::default()
    };
    let created = r.submit_control(&c, cmd.clone()).await.unwrap().unwrap();
    drop(r);
    let r = Runtime::new(sqlite::open(&path).unwrap(), std::sync::Arc::new(Failure));
    assert_eq!(
        r.submit_control(&c, cmd.clone()).await.unwrap().unwrap(),
        created
    );
    cmd.operation_id = Some("retry2".into());
    assert_eq!(
        r.submit_control(&c, cmd.clone())
            .await
            .unwrap()
            .unwrap()
            .task_id,
        created.task_id
    );
    assert_eq!(
        r.operation(&c.owner, "input").await.unwrap().successor_id,
        Some(created.task_id.clone())
    );
    assert_eq!(
        r.operation(&c.owner, "retry").await.unwrap().task_id,
        Some(created.task_id)
    );
    cmd.action = "cancel".into();
    assert!(r.control(&c, cmd).await.unwrap_err().contains("conflict"));
    let mut other = c.owner.clone();
    other.user = "other".into();
    assert_eq!(
        r.operation(&other, "retry").await.unwrap().status,
        OperationStatus::NotFound
    );
    other.tenant = "other".into();
    other.user = c.owner.user;
    assert_eq!(
        r.operation(&other, "input").await.unwrap().status,
        OperationStatus::NotFound
    );
}
