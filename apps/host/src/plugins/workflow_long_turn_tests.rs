//! An approved gate and its original Agent input survive a process change.
use super::*;

const PATH: &str = "/workflows/long-turn/run";

async fn register(first: &Instance, p: &PrincipalContext) {
    let (status, result) = first
        .post(
            WF,
            "/workflows",
            make_principal(&p.tenant_id, "superadmin"),
            json!({
                "id":"long-turn","name":"Long turn","steps":[
                    {"kind":"approval_gate","id":"approval","prompt":"Begin?"},
                    {"kind":"agent_prompt","id":"effect","prompt":"go"},
                    {"kind":"approval_gate","id":"later","prompt":"Next?"}
                ]
            }),
        )
        .await;
    assert_eq!(status, 200, "{result}");
}

async fn paused(first: &Instance, p: &PrincipalContext) -> Value {
    register(first, p).await;
    let (status, run) = first.post(WF, PATH, p.clone(), json!({})).await;
    assert_eq!(status, 200, "{run}");
    assert_eq!(run["status"], "awaiting_approval");
    let gate: Value = serde_json::from_str(run["steps"][0]["output"].as_str().unwrap()).unwrap();
    json!({
        "session_id":run["session_id"],
        "decision":{"run_id":run["run_id"],"approval_call_id":gate["approval_call_id"],"approve":true}
    })
}

async fn continue_once(node: &Instance, p: &PrincipalContext, req: &Value) {
    let model = bind_long_turn(node);
    let (status, r) = node.post(WF, PATH, p.clone(), req.clone()).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["status"], "awaiting_approval", "{r}");
    assert_eq!(r["steps"][0]["status"], "completed");
    assert_eq!(r["steps"][1]["status"], "completed");
    assert_eq!(r["steps"][2]["step_id"], "later");
    assert_eq!(r["run_id"], req["decision"]["run_id"]);
    assert_eq!(node.post(WF, PATH, p.clone(), req.clone()).await.1, r);
    assert_eq!(model.0.load(std::sync::atomic::Ordering::SeqCst), 10);
    let log = node
        .runtime
        .load_session(req["session_id"].as_str().unwrap())
        .await
        .unwrap();
    let inputs=log.iter_events().filter(|e|matches!(&e.payload,
        agistack_core::agent::session::SessionEventPayload::UserMessage{message_id,..} if message_id.starts_with("op-wfstep-"))).count();
    assert_eq!(inputs, 1);
}

#[tokio::test]
async fn sqlite_workflow_approvals_surround_a_long_turn_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let p = make_principal("team", "member");
    let first = sqlite_instance(dir.path()).await;
    let request = paused(&first, &p).await;
    first.kernel.dispose().await;
    drop(first);
    let next = sqlite_instance(dir.path()).await;
    continue_once(&next, &p, &request).await;
    next.kernel.dispose().await;
}

#[tokio::test]
#[ignore = "requires disposable AGISTACK_AGENT_TEST_DATABASE_URL"]
async fn postgres_workflow_approvals_surround_a_long_turn_after_restart() {
    let pg = PgStore::connect(
        &std::env::var("AGISTACK_AGENT_TEST_DATABASE_URL").unwrap(),
        8,
    )
    .await
    .unwrap();
    pg.migrate().await.unwrap();
    let project = format!("test-{}", uuid::Uuid::new_v4().simple());
    let dir = tempfile::tempdir().unwrap();
    let p = make_principal(&project, "member");
    let first = Instance::new(&pg, &project, dir.path()).await;
    let request = paused(&first, &p).await;
    let other = Instance::new(&pg, &project, dir.path()).await;
    // These standalone hosts normally discover the same workspace definition.
    register(&other, &p).await;
    first.kernel.dispose().await;
    drop(first);
    continue_once(&other, &p, &request).await;
    other.kernel.dispose().await;
    pg.pool().close().await;
}
