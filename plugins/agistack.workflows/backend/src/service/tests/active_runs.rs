use super::*;

#[tokio::test]
async fn first_receipt_is_the_authorized_checkpoint_even_beyond_history() {
    use agistack_workflows_contracts::RunWorkflowRequest;
    let svc = WorkflowService::new();
    let exec = Recorder::default();
    svc.register(
        serde_json::from_value(json!({
            "id":"gate","name":"Gate","steps":[{"kind":"approval_gate","id":"check","prompt":"Go?"}]
        }))
        .unwrap(),
    );
    let owner = ("t", "a").into();
    let (task, started) = svc.clone().watch_first();
    let gate = task
        .run_as("gate", "s", &[], owner, None, &exec)
        .await
        .unwrap();
    let first = started.await.unwrap();
    assert_eq!(first.run_id, gate.run_id);
    assert_eq!(first.status, "running");
    let signed = svc
        .run_signed(
            ("gate", "s"),
            &[],
            owner,
            RunWorkflowRequest::default(),
            "v1",
            &exec,
        )
        .await
        .unwrap();
    for _ in 0..202 {
        svc.run_as("gate", "other", &[], owner, None, &exec)
            .await
            .unwrap();
    }
    assert!(svc.list_runs(200).iter().all(|run| run.session_id != "s"));
    for id in [&gate.run_id, &signed.run_id] {
        assert!(svc.inspect("s", &[], ("t", "other").into(), id).is_err());
        assert!(svc.inspect("new", &[], owner, id).is_err());
        let current = svc.inspect("s", &[], owner, id).unwrap();
        let stopped = svc.stop_verified(&current).await.unwrap();
        assert_eq!(stopped.status, "cancelled");
        assert_eq!(svc.inspect("s", &[], owner, id).unwrap(), stopped);
        assert!(svc.stop_verified(&current).await.is_err());
        assert!(svc.stop_verified(&stopped).await.is_err());
    }
    assert!(exec.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn in_flight_steps_cannot_overwrite_stop_or_start_the_next_step() {
    let service = WorkflowService::new();
    service.register(
        serde_json::from_value(json!({
            "id":"slow","name":"Slow","steps":[
                {"kind":"agent_prompt","id":"one","prompt":"after"},
                {"kind":"agent_prompt","id":"two","prompt":"must not run"}
            ]
        }))
        .unwrap(),
    );
    let (task, started) = service.clone().watch_first();
    let owner = ("tenant", "actor").into();
    let exec = Recorder::default();
    let pending = task.run_as("slow", "s", &[], owner, None, &exec);
    tokio::pin!(pending);
    let first = tokio::select! {
        biased;
        _ = &mut pending => panic!("returned before the first receipt"),
        first = started => first.unwrap()
    };
    assert_eq!(
        service.visible_runs("s", &[], owner, 20).await.unwrap(),
        std::slice::from_ref(&first)
    );
    let active = service.inspect("s", &[], owner, &first.run_id).unwrap();
    let stopped = service.stop_verified(&active).await.unwrap();
    assert!(pending.await.is_err());
    assert_eq!(
        service.inspect("s", &[], owner, &first.run_id).unwrap(),
        stopped
    );
    assert_eq!(*exec.0.lock().unwrap(), ["after"]);
}

#[tokio::test]
async fn unfinished_run_remains_visible_when_newer_history_fills_the_page() {
    let service = WorkflowService::new();
    let exec = Recorder::default();
    let owner = ("tenant", "caller").into();
    register(&service, "first");
    let waiting = service
        .run_as("approval", "s", &[], owner, None, &exec)
        .await
        .unwrap();
    service.register(serde_json::from_value(json!({
        "id":"done","name":"Short","steps":[{"kind":"agent_prompt","id":"finished","prompt":"done"}]
    })).unwrap());
    for _ in 0..205 {
        service
            .run_signed(
                ("done", "s"),
                &[],
                owner,
                agistack_workflows_contracts::RunWorkflowRequest::default(),
                "v1",
                &exec,
            )
            .await
            .unwrap();
    }
    let visible = service.visible_runs("s", &[], owner, 20).await.unwrap();
    assert!(visible.iter().any(|r| r.run_id == waiting.run_id));
    assert_eq!(visible.len(), 20);
    assert!(service
        .visible_runs("s", &[], ("tenant", "other").into(), 20)
        .await
        .unwrap()
        .is_empty());
    service.stop_verified(&waiting).await.unwrap();
    assert!(service
        .visible_runs("s", &[], owner, 20)
        .await
        .unwrap()
        .iter()
        .all(|r| r.status != "awaiting_approval"));
}
