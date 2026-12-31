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
            source_failure: None,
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

#[test]
fn nested_review_retains_the_same_agent_cause_for_poll_and_push_after_restart() {
    for push in [false, true] {
        let (mut a, mut root) = coordinator();
        let mut middle = a
            .prepare_child(&root, "bot:worker", "prepare".into())
            .unwrap();
        middle.set(BotState::WaitingChildren, Phase::Idle);
        let mut leaf = a
            .prepare_child(&middle, "agent:default", "run".into())
            .unwrap();
        leaf.set(BotState::Running, Phase::Bridge("poll".into()));
        let key = leaf.task.task_id.clone();
        let source = BotSourceFailure {
            stage: "model".into(),
            code: "PROVIDER_FAILURE".into(),
            diagnostic_id: Some("LLM-0123456789abcdef01234567".into()),
            completed_calls: Some(105),
            step: Some(10),
            ..Default::default()
        };
        if push {
            let event = BotDomainEvent {
                event_id: id(),
                seq: 1,
                idempotency_key: id(),
                correlation_id: root.task.task_id.clone(),
                causation_id: None,
                conversation_id: root.task.conversation_id.clone(),
                task_id: key.clone(),
                parent_task_id: Some(middle.task.task_id.clone()),
                target: leaf.task.target.clone(),
                source: "bot.agent.v1".into(),
                timestamp_ms: now(),
                payload: BotEventPayload::TaskFailed {
                    code: source.code.clone(),
                    message: "error".into(),
                    source_failure: Some(source.clone()),
                    side_effects_possible: true,
                    retryable: false,
                },
            };
            a.save(leaf);
            assert!(a.ingest_bridge_event(event));
        } else {
            a.apply_bridge(
                &mut leaf,
                &json!({"status":"failed","text":"error","source_failure":source}),
            );
            a.save(leaf);
        }
        let task = &a.jobs[&key].task;
        assert_eq!(task.failure.as_ref().unwrap().code, "DELEGATION_FAILED");
        assert_eq!(task.source_failure.as_ref(), Some(&source));
        a.adopt_legacy_reviews(&mut middle);
        assert_eq!(
            a.review_context(&middle)[0]["source_failure"],
            json!(source)
        );
        assert!(a.blocked_review(&mut middle, "answer", ""));
        let middle: Job = serde_json::from_value(json!(middle)).unwrap();
        assert_eq!(
            middle.task.failure.as_ref().unwrap().code,
            "REQUIRED_REVIEW_MISSING"
        );
        assert_eq!(middle.task.source_failure.as_ref(), Some(&source));
        a.save(middle);
        a.adopt_legacy_reviews(&mut root);
        assert!(a.blocked_review(&mut root, "answer", ""));
        assert_eq!(
            root.task.failure.as_ref().unwrap().code,
            "REQUIRED_REVIEW_MISSING"
        );
        assert_eq!(root.task.source_failure.as_ref(), Some(&source));
    }
}

#[test]
fn unverified_delivery_cannot_satisfy_review_or_cross_request_boundaries() {
    for mismatched in [false, true] {
        let (mut a, mut root) = coordinator();
        let mut leaf = a
            .prepare_child(&root, "agent:default", "install".into())
            .unwrap();
        leaf.set(BotState::Running, Phase::Bridge("poll".into()));
        let key = leaf.task.task_id.clone();
        a.apply_bridge(
            &mut leaf,
            &json!({"status":"failed","text":"done","source_failure":{
            "stage":"delivery","code":"DELIVERY_UNVERIFIED","partial":true}}),
        );
        a.save(leaf);
        a.adopt_legacy_reviews(&mut root);
        if mismatched {
            a.jobs.get_mut(&key).unwrap().task.request_id = id();
        }
        let context = a.review_context(&root);
        assert_eq!(context[0]["has_result"], false);
        assert_eq!(context[0]["source_failure"].is_null(), mismatched);
        assert!(a.blocked_review(&mut root, "answer", "completed"));
        assert_eq!(root.task.state, BotState::Failed);
        assert_eq!(root.task.source_failure.is_none(), mismatched);
    }
}

#[test]
fn independent_coordinator_failure_keeps_required_peer_cause() {
    let (mut a, mut parent) = coordinator();
    let mut leaf = a
        .prepare_child(&parent, "agent:default", "read".into())
        .unwrap();
    leaf.set(BotState::Running, Phase::Bridge("poll".into()));
    a.apply_bridge(
        &mut leaf,
        &json!({"status":"failed","source_failure":{
        "stage":"tool","tool":"run_code","code":"EXECUTION_FAILED","completed_calls":2}}),
    );
    a.save(leaf);
    a.adopt_legacy_reviews(&mut parent);
    a.finish_decision_failure(&mut parent, "history selection failed");
    assert_eq!(parent.task.failure.unwrap().code, "DECISION_FAILED");
    assert_eq!(
        parent.task.source_failure.unwrap().tool.as_deref(),
        Some("run_code")
    );
}

#[test]
fn failed_peer_reports_offered_tools_separately_from_network_settings_and_targets() {
    let (mut a, mut parent) = coordinator();
    let mut child = a
        .prepare_child(&parent, "bot:worker", "research".into())
        .unwrap();
    child.config.allow_network = true;
    child.config.tools = vec!["unavailable".into()];
    child.record_offered_capabilities(&json!({"tools":[],"targets":[{"target":"agent:default"}]}));
    let first = child.task.offered_capabilities.as_ref().unwrap();
    assert_eq!((first.direct_tools, first.delegation_targets), (0, 1));
    assert!(!first.workspace_bound);
    let mut bound = child.clone();
    bound.config.workspace = "private-path".into();
    bound.record_offered_capabilities(&json!({"tools":[
        {"name":"read","binding":"private-key"},{"name":"mcp__private__endpoint"}],"targets":[]}));
    let info = bound.task.offered_capabilities.as_ref().unwrap();
    assert!(info.workspace_bound);
    assert_eq!(info.workspace_tools, ["read"]);
    assert_eq!(info.direct_tools, 2);
    assert!(!json!(info).to_string().contains("private"));
    a.finish_decision_failure(&mut child, "blocked");
    a.save(child);
    a.adopt_legacy_reviews(&mut parent);
    let receipt = &a.review_context(&parent)[0];
    assert_eq!(receipt["offered_capabilities"]["direct_tools"], 0);
    assert_eq!(receipt["offered_capabilities"]["delegation_targets"], 1);
    assert_eq!(receipt["failure_code"], "DECISION_FAILED");
    assert_eq!(receipt["has_result"], false);
}

#[test]
fn agent_reassignment_shares_only_the_scoped_receipt_and_never_grants_retry() {
    let (mut a, mut parent) = coordinator();
    let mut old = a
        .prepare_child(&parent, "agent:default", "collect".into())
        .unwrap();
    old.set(BotState::Running, Phase::Bridge("poll".into()));
    a.apply_bridge(&mut old,&json!({"status":"failed","text":"First reference available","source_failure":{
        "stage":"tool","tool":"web_fetch","code":"EXECUTION_FAILED","completed_calls":1,"partial":true}}));
    assert!(!old.can_auto_retry());
    a.save(old.clone());
    assert!(a
        .observe(
            &mut parent,
            &json!({"action":"retry_child","task_id":old.task.task_id})
        )
        .is_err());
    a.adopt_legacy_reviews(&mut parent);
    let mut next = a
        .prepare_review_child(
            &parent,
            Some(&old),
            "agent:default",
            "check other sources".into(),
        )
        .unwrap();
    next.task.retry_of = Some(old.task.task_id.clone());
    let root = parent.task.task_id.clone();
    a.save(parent);
    let message = a.agent_retry_message(&next).unwrap();
    assert!(message.contains("web_fetch") && message.contains("EXECUTION_FAILED"));
    assert!(message.contains("First reference available"));
    assert_eq!(next.task.objective, "check other sources");
    assert!(!a.jobs[&old.task.task_id].can_auto_retry());
    a.jobs.get_mut(&old.task.task_id).unwrap().task.result = "token=redacted_fixture_only".into();
    assert!(!a
        .agent_retry_message(&next)
        .unwrap()
        .contains("redacted_fixture_only"));
    let mut wrong = next.clone();
    wrong.task.request_id = id();
    assert!(a.agent_retry_message(&wrong).is_none());
    wrong = next.clone();
    wrong.task.target = "agent:other".into();
    assert!(a.agent_retry_message(&wrong).is_none());
    wrong = next.clone();
    wrong.config.workspace = "/other".into();
    assert!(a.agent_retry_message(&wrong).is_none());
    a.jobs.get_mut(&root).unwrap().context.guarded = true;
    assert!(a.agent_retry_message(&next).is_none());
}
