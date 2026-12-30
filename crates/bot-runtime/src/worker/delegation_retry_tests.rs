use super::*;

fn coordinator() -> (Account, Job) {
    let mut a = Account::default();
    let config = BotDefinition {
        id: "parent".into(),
        targets: vec!["bot:worker".into(), "agent:default".into()],
        max_depth: 3,
        ..Default::default()
    };
    a.bots.insert("parent".into(), config.clone());
    a.bots.insert(
        "worker".into(),
        BotDefinition {
            id: "worker".into(),
            targets: vec!["agent:default".into()],
            max_depth: 3,
            ..Default::default()
        },
    );
    let mut j = a.new_job(config, Value::Null, "bot:parent".into(), "build".into());
    j.set(BotState::WaitingChildren, Phase::Observe);
    (a, j)
}

#[test]
fn cancelling_an_inflight_write_cannot_replace_the_child() {
    let (mut a, mut parent) = coordinator();
    let mut child = a
        .prepare_child(&parent, "bot:worker", "write file".into())
        .unwrap();
    child.set(BotState::Running, Phase::Tool(json!({"tool":"write"})));
    child.fence = id();
    let key = child.task.task_id.clone();
    a.save(child);
    let result = a.observe(
        &mut parent,
        &json!({"action":"cancel_and_redelegate","task_id":key}),
    );
    assert_eq!(a.jobs[&key].task.state, BotState::Cancelled);
    assert_eq!(a.jobs[&key].task.side_effects_possible, Some(true));
    assert!(result.is_err());
    assert_eq!(a.jobs.len(), 1);
    assert!(!parent.can_auto_retry());
}

#[test]
fn exact_duplicate_spawn_is_blocked_but_independent_assignments_are_allowed() {
    let (mut a, mut parent) = coordinator();
    let mut child = a
        .prepare_child(&parent, "agent:default", "write file".into())
        .unwrap();
    a.fail_interrupted(&mut child, "Worker disconnected");
    a.save(child);
    let duplicate =
        json!({"action":"spawn_child","target":"agent:default","objective":"write file"});
    assert!(a.observe(&mut parent, &duplicate).is_err());
    assert!(a.dispatch_observe_peer(&mut parent, &duplicate).is_err());
    assert_eq!(a.jobs.len(), 1);
    a.observe(
        &mut parent,
        &json!({"action":"spawn_child","target":"agent:default","objective":"inspect file"}),
    )
    .unwrap();
    assert_eq!(a.jobs.len(), 2);
}

#[test]
fn poll_needs_confirmation_of_no_effect_before_automatic_retry() {
    for (reply, retry) in [
        (json!({"status":"failed"}), false),
        (
            json!({"status":"failed","side_effects_possible":true,"retryable":true}),
            false,
        ),
        (
            json!({"status":"failed","side_effects_possible":false,"retryable":false}),
            false,
        ),
        (
            json!({"status":"failed","side_effects_possible":false,"retryable":true}),
            true,
        ),
    ] {
        let (mut a, parent) = coordinator();
        let mut child = a
            .prepare_child(&parent, "agent:default", "build".into())
            .unwrap();
        child.set(BotState::Running, Phase::Bridge("poll".into()));
        a.apply_bridge(&mut child, &reply);
        assert_eq!(child.task.state, BotState::Failed);
        assert_eq!(child.can_auto_retry(), retry, "{reply}");
    }
}

#[test]
fn pushed_failure_disables_repeating_the_parent_even_without_file_changes() {
    for payload in [
        BotEventPayload::TaskFailed {
            code: "failed".into(),
            message: "incomplete".into(),
            side_effects_possible: false,
            retryable: false,
        },
        BotEventPayload::TaskTimedOut {
            elapsed_ms: 1000,
            side_effects_possible: false,
        },
    ] {
        let (mut a, parent) = coordinator();
        let mut worker = a
            .prepare_child(&parent, "bot:worker", "prepare".into())
            .unwrap();
        let child = a
            .prepare_child(&worker, "agent:default", "run".into())
            .unwrap();
        worker.set(BotState::WaitingChildren, Phase::Idle);
        let worker_id = worker.task.task_id.clone();
        let child_id = child.task.task_id.clone();
        let event = BotDomainEvent {
            event_id: id(),
            seq: 1,
            idempotency_key: id(),
            correlation_id: parent.task.task_id.clone(),
            causation_id: None,
            conversation_id: parent.task.conversation_id.clone(),
            task_id: child_id.clone(),
            parent_task_id: Some(worker_id.clone()),
            target: child.task.target.clone(),
            source: "bot.agent.v1".into(),
            timestamp_ms: now(),
            payload,
        };
        a.save(worker);
        a.save(child);
        assert!(a.ingest_bridge_event(event.clone()));
        assert!(!a.ingest_bridge_event(event));
        assert!(!a.jobs[&child_id].can_auto_retry());
        assert_eq!(a.jobs[&child_id].task.side_effects_possible, Some(false));
        let mut worker = a.jobs.remove(&worker_id).unwrap();
        assert_eq!(worker.phase, Phase::Review);
        a.finish(&mut worker, BotState::Failed, "Required review unavailable");
        let restored: Job = serde_json::from_value(json!(worker)).unwrap();
        assert!(!restored.can_auto_retry());
    }
}
