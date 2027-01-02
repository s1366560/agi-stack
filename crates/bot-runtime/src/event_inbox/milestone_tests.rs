//! Milestone progress from an external peer wakes the coordinator promptly,
//! while ordinary streaming progress stays coalesced.
use super::*;

const NORMAL_COALESCE_MS: i64 = 30_000;

fn coordinator() -> BotDefinition {
    BotDefinition {
        id: "chief".into(),
        version: 1,
        name: "Chief".into(),
        concurrency: 3,
        max_depth: 3,
        targets: vec!["agent:default".into()],
        ..Default::default()
    }
}

/// Parent waits on one running `agent:default` child. The parent observed a
/// moment ago, so ordinary progress must not schedule an Observe right away.
fn waiting_parent(phase: Phase) -> (Account, String, String) {
    let mut acc = Account::default();
    let cfg = coordinator();
    acc.bots.insert("chief".into(), cfg.clone());
    let mut parent = acc.new_job(cfg, Value::Null, "bot:chief".into(), "build".into());
    parent.set(BotState::WaitingChildren, phase);
    parent.last_observed_at = now();
    let parent_id = parent.task.task_id.clone();
    let mut child = acc
        .prepare_child(&parent, "agent:default", "long agent work".into())
        .unwrap();
    child.set(BotState::Running, Phase::Bridge("poll".into()));
    let child_id = child.task.task_id.clone();
    acc.save(parent);
    acc.save(child);
    (acc, parent_id, child_id)
}

fn event(child: &str, parent: &str, key: &str, payload: BotEventPayload) -> BotDomainEvent {
    BotDomainEvent {
        event_id: key.into(),
        seq: 1,
        idempotency_key: key.into(),
        correlation_id: parent.into(),
        causation_id: None,
        conversation_id: "bot:chief".into(),
        task_id: child.into(),
        parent_task_id: Some(parent.into()),
        target: "agent:default".into(),
        source: "bot.agent.v1".into(),
        timestamp_ms: now(),
        payload,
    }
}

fn progress(text: &str, code: Option<&str>) -> BotEventPayload {
    BotEventPayload::TaskProgress {
        text: text.into(),
        progress_code: code.map(String::from),
        announce: false,
    }
}

#[test]
fn ordinary_progress_stays_coalesced() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let before = now();
    assert!(acc.ingest_bridge_event(event(&child, &parent, "p1", progress("Running read", None))));
    let owner = &acc.jobs[&parent];
    assert_eq!(owner.phase, Phase::Observe);
    assert!(owner.due >= before + NORMAL_COALESCE_MS - 1_000);
    assert_eq!(acc.jobs[&child].task.progress, "Running read");
}

#[test]
fn milestone_progress_wakes_idle_coordinator_immediately() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let payload = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "m1", payload)));
    let owner = &acc.jobs[&parent];
    assert_eq!(owner.phase, Phase::Observe);
    assert!(owner.due <= now());
    assert_eq!(acc.jobs[&child].task.progress, "Finished read");
    // A Bot-internal code is display state, never a wakeup protocol fact.
    assert_eq!(acc.jobs[&child].task.progress_code, None);
}

#[test]
fn milestone_pulls_a_scheduled_observe_forward() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    assert!(acc.ingest_bridge_event(event(&child, &parent, "p1", progress("Running read", None))));
    assert!(acc.jobs[&parent].due > now() + 1_000);
    let payload = progress("The file has 3 sections", Some(PROGRESS_PEER_MESSAGE));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "m1", payload)));
    assert!(acc.jobs[&parent].due <= now());
}

#[test]
fn milestone_during_running_observe_requests_one_follow_up() {
    let (mut acc, parent, child) = waiting_parent(Phase::Observe);
    let lease_due = now() + 60_000;
    {
        let owner = acc.jobs.get_mut(&parent).unwrap();
        owner.fence = "observe-lease".into();
        owner.due = lease_due;
    }
    for (key, text) in [("m1", "Finished read"), ("m2", "Finished grep")] {
        let payload = progress(text, Some(PROGRESS_PEER_TOOL_FINISHED));
        assert!(acc.ingest_bridge_event(event(&child, &parent, key, payload)));
    }
    let owner = &acc.jobs[&parent];
    // The running lease keeps its authority; the request is only recorded.
    assert_eq!(owner.fence, "observe-lease");
    assert_eq!(owner.due, lease_due);
    assert!(owner.observe_requested);

    let mut owner = acc.jobs.remove(&parent).unwrap();
    owner.fence.clear();
    acc.observe(&mut owner, &json!({"action":"wait"})).unwrap();
    assert_eq!(owner.task.state, BotState::WaitingChildren);
    assert_eq!(owner.phase, Phase::Observe);
    assert!(owner.due <= now());
    assert!(!owner.observe_requested);

    // The follow-up observes everything so far: no second extra round.
    acc.observe(&mut owner, &json!({"action":"wait"})).unwrap();
    assert_eq!(owner.phase, Phase::Idle);
}

#[test]
fn input_request_from_peer_wakes_coordinator() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let payload = BotEventPayload::TaskInputRequired {
        question_id: "q1".into(),
        prompt: "Which branch?".into(),
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "q1", payload)));
    let owner = &acc.jobs[&parent];
    assert_eq!(owner.phase, Phase::Observe);
    assert!(owner.due <= now());
    assert_eq!(owner.coordinator_inbox.len(), 1);
}

#[test]
fn milestone_does_not_wake_a_reviewing_coordinator() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    acc.jobs
        .get_mut(&parent)
        .unwrap()
        .set(BotState::Reviewing, Phase::Review);
    let payload = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "m1", payload)));
    let owner = &acc.jobs[&parent];
    assert_eq!(owner.phase, Phase::Review);
    assert!(!owner.observe_requested);
}

#[test]
fn late_acceptance_and_progress_preserve_the_displayed_approval() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let approval = BotEventPayload::TaskApprovalRequired {
        approval_id: "first".into(),
        text: "Confirm?".into(),
        approval: Some(BotApproval {
            kind: BotApprovalKind::Question,
            target: "agent:default".into(),
            ..Default::default()
        }),
        changes: None,
    };
    // Independent bridge event deliveries can commit after a later approval.
    let accepted = BotEventPayload::TaskAccepted {
        delegation_key: child.clone(),
        worker_owner: None,
    };
    let milestone = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    let mut question = event(&child, &parent, "question", approval);
    question.seq = 3;
    assert!(acc.ingest_bridge_event(question));
    let card = acc.jobs[&child].task.clone();
    acc.jobs.get_mut(&parent).unwrap().due = now() + NORMAL_COALESCE_MS;
    acc.jobs.get_mut(&child).unwrap().due = 0;
    let poll = acc.claim().unwrap().unwrap();
    for (seq, key, payload) in [(1, "accepted", accepted), (2, "progress", milestone)] {
        let cursor = acc.seq;
        let mut push = event(&child, &parent, key, payload);
        push.seq = seq;
        assert!(acc.ingest_bridge_event(push.clone()));
        assert!(!acc.ingest_bridge_event(push));
        let job = &acc.jobs[&child];
        assert!(job.seq > cursor);
        assert_eq!(job.task.approval_id, card.approval_id);
        assert_eq!(job.task.revision, card.revision, "{key}");
        assert!(job.holds(&poll));
    }
    assert!(acc.jobs[&parent].due <= now());
    assert!(acc.jobs[&child].peer_accepted);
    assert_eq!(acc.jobs[&child].task.progress, "Finished read");
}

#[test]
fn terminal_interruption_supersedes_approval_and_ignores_late_milestones() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let approval = BotEventPayload::TaskApprovalRequired {
        approval_id: "first".into(),
        text: "Confirm?".into(),
        approval: None,
        changes: None,
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "approval", approval.clone())));
    acc.jobs.get_mut(&parent).unwrap().due = now() + NORMAL_COALESCE_MS;
    acc.jobs.get_mut(&child).unwrap().due = 0;
    let poll = acc.claim().unwrap().unwrap();
    assert!(acc.jobs[&child].holds(&poll));

    let interrupted = BotEventPayload::TaskOrphaned {
        reason: "Peer disconnected".into(),
        side_effects_possible: true,
        last_heartbeat_ms: None,
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "lost", interrupted)));
    let failed = &acc.jobs[&child];
    assert!(!failed.holds(&poll));
    assert_eq!(failed.task.state, BotState::Failed);
    assert!(failed.task.approval_id.is_none());
    assert!(!failed.can_auto_retry());
    assert!(!acc.jobs[&parent].can_auto_retry());
    assert_eq!(acc.jobs[&parent].phase, Phase::Review);
    let revision = acc.seq;
    let milestone = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(!acc.ingest_bridge_event(event(&child, &parent, "progress", milestone)));
    assert!(!acc.ingest_bridge_event(event(&child, &parent, "late", approval)));
    assert_eq!(acc.seq, revision);
    assert_eq!(acc.jobs.len(), 2);
}

#[test]
fn late_approval_cannot_replace_cancellation_or_reach_the_coordinator() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    acc.cancel(&parent);
    let cancel = acc.claim().unwrap().unwrap();
    assert_eq!(cancel.phase, Phase::Bridge("cancel".into()));
    let approval = BotEventPayload::TaskApprovalRequired {
        approval_id: "late".into(),
        text: "Confirm?".into(),
        approval: None,
        changes: None,
    };
    assert!(!acc.ingest_bridge_event(event(&child, &parent, "late", approval)));
    assert!(acc.jobs[&child].holds(&cancel));
    assert_eq!(acc.jobs[&child].task.state, BotState::Cancelling);
    assert!(acc.jobs[&child].task.approval_id.is_none());
    assert_eq!(acc.jobs[&parent].task.state, BotState::Cancelling);
    assert!(acc.jobs[&parent].coordinator_inbox.is_empty());
    acc.complete(&cancel, &Ok((json!({"status":"cancelled"}), vec![])))
        .unwrap();
    assert_eq!(acc.jobs[&child].task.state, BotState::Cancelled);
    assert_eq!(acc.jobs[&parent].task.state, BotState::Cancelled);
}

#[test]
fn milestone_during_cancellation_allows_independent_work_but_not_duplicate_dispatch() {
    let (mut acc, parent, child) = waiting_parent(Phase::Observe);
    let mut owner = acc.jobs.remove(&parent).unwrap();
    acc.observe(
        &mut owner,
        &json!({"action":"cancel_child","task_id":child}),
    )
    .unwrap();
    acc.save(owner);
    let milestone = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "progress", milestone)));
    assert_eq!(acc.jobs[&child].task.progress, "Finished read");
    assert_eq!(acc.jobs[&child].task.state, BotState::Cancelling);
    let mut owner = acc.jobs.remove(&parent).unwrap();
    assert_eq!(owner.phase, Phase::Observe);
    assert!(owner.due <= now());

    let duplicate = json!({
        "action":"spawn_child", "target":"agent:default", "objective":"long agent work"
    });
    assert!(acc.observe(&mut owner, &duplicate).is_err());
    assert!(acc.dispatch_observe_peer(&mut owner, &duplicate).is_err());
    assert_eq!(acc.jobs.len(), 1);
    acc.observe(
        &mut owner,
        &json!({"action":"spawn_child","target":"agent:default","objective":"inspect logs"}),
    )
    .unwrap();
    assert_eq!(acc.jobs.len(), 2);
    acc.save(owner);

    let cancelled = BotEventPayload::TaskCancelled {
        reason: "Stopped".into(),
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "cancelled", cancelled)));
    let mut owner = acc.jobs.remove(&parent).unwrap();
    acc.observe(&mut owner, &duplicate).unwrap();
    assert_eq!(acc.jobs.len(), 3);
}

#[test]
fn thirty_five_tool_updates_share_a_bounded_observer_without_delaying_attention() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    acc.jobs.get_mut(&child).unwrap().due = now() + 600_000;
    let mut starts = 0;
    for n in 0..35 {
        let key = format!("activity-{n}");
        let notice = progress(&key, Some(PROGRESS_PEER_TOOL_FINISHED));
        assert!(acc.ingest_bridge_event(event(&child, &parent, &key, notice)));
        if acc.jobs[&parent].phase == Phase::Observe && acc.jobs[&parent].due <= now() {
            let owner = acc.claim().unwrap().unwrap();
            assert_eq!(owner.task.task_id, parent);
            starts += 1;
            acc.complete(
                &owner,
                &Ok((json!({"arguments":{"action":"wait"},"usage":2473}), vec![])),
            )
            .unwrap();
        }
        // Advance the simulated scheduler by one coalescing window after each burst.
        if n % 5 == 4 {
            let job = acc.jobs.get_mut(&parent).unwrap();
            job.last_observed_at -= NORMAL_COALESCE_MS;
            job.due = 0;
            *job = serde_json::from_value(json!(&job)).unwrap();
        }
    }
    assert_eq!(starts, 6);
    assert_eq!(acc.jobs[&parent].progress_budget()["remaining"], 0);
    assert_eq!(acc.jobs[&parent].phase, Phase::Idle);
    assert_eq!(acc.jobs[&child].task.progress, "activity-34");
    let input = BotEventPayload::TaskInputRequired {
        question_id: "q".into(),
        prompt: "confirm".into(),
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "urgent", input)));
    assert_eq!(acc.jobs[&parent].phase, Phase::Observe);
    assert!(acc.jobs[&parent].due <= now());
    let failed = BotEventPayload::TaskOrphaned {
        reason: "closed".into(),
        side_effects_possible: true,
        last_heartbeat_ms: None,
    };
    assert!(acc.ingest_bridge_event(event(&child, &parent, "end", failed)));
    assert_eq!(acc.jobs[&parent].phase, Phase::Review);
    assert!(acc.jobs[&parent].due <= now());
}

#[test]
fn approval_and_tool_failure_bypass_the_exhausted_progress_budget() {
    for payload in [
        BotEventPayload::TaskApprovalRequired {
            approval_id: "a".into(),
            text: "Confirm?".into(),
            approval: None,
            changes: None,
        },
        progress("Failed web_fetch", Some(PROGRESS_PEER_TOOL_FAILED)),
    ] {
        let (mut acc, parent, child) = waiting_parent(Phase::Idle);
        acc.jobs.get_mut(&parent).unwrap().observation_starts = u8::MAX;
        assert!(acc.ingest_bridge_event(event(
            &child,
            &parent,
            "ordinary",
            progress("Running", None)
        )));
        assert_eq!(acc.jobs[&parent].phase, Phase::Idle);
        assert!(acc.ingest_bridge_event(event(&child, &parent, "urgent", payload)));
        assert_eq!(acc.jobs[&parent].phase, Phase::Observe);
        assert!(acc.jobs[&parent].due <= now());
    }
}

#[test]
fn progress_received_during_inference_waits_for_the_next_window() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    acc.jobs.get_mut(&child).unwrap().due = now() + 600_000;
    let first = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "first", first)));
    let lease = acc.claim().unwrap().unwrap();
    for key in ["second", "third"] {
        assert!(acc.ingest_bridge_event(event(
            &child,
            &parent,
            key,
            progress(key, Some(PROGRESS_PEER_MESSAGE))
        )));
    }
    assert!(acc.jobs[&parent].holds(&lease));
    acc.complete(
        &lease,
        &Ok((json!({"arguments":{"action":"wait"}}), vec![])),
    )
    .unwrap();
    assert_eq!(acc.jobs[&parent].phase, Phase::Observe);
    assert!(acc.jobs[&parent].due > now());
    assert!(matches!(acc.claim(),Err(e) if e=="no work"));
}

fn heartbeat() -> BotEventPayload {
    BotEventPayload::TaskHeartbeat {
        delegation_key: "active-agent".into(),
        lease_until_ms: now() + 25_000,
        summary: String::new(),
    }
}

#[test]
fn a_running_peer_progress_event_keeps_the_next_receipt_poll_prompt() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let poll = acc.claim().unwrap().unwrap();
    assert_eq!(poll.task.task_id, child);
    let payload = progress("Finished read", Some(PROGRESS_PEER_TOOL_FINISHED));
    assert!(acc.ingest_bridge_event(event(&child, &parent, "read", payload)));
    let running = json!({"status":"running","text":"","accepted":true});
    acc.complete(&poll, &Ok((running, vec![]))).unwrap();
    let job = &acc.jobs[&child];
    assert_eq!(job.task.state, BotState::Running);
    assert_eq!(job.phase, Phase::Bridge("poll".into()));
    assert!(job.due <= now() + 1_000);
}

#[test]
fn a_heartbeat_cannot_defer_a_due_receipt_or_consume_its_lease() {
    let (mut acc, parent, child) = waiting_parent(Phase::Idle);
    let due = acc.jobs[&child].due;
    assert!(acc.ingest_bridge_event(event(&child, &parent, "ready", heartbeat())));
    assert_eq!(acc.jobs[&child].due, due);
    let poll = acc.claim().unwrap().unwrap();
    assert_eq!(poll.task.task_id, child);
    assert!(acc.ingest_bridge_event(event(&child, &parent, "leased", heartbeat())));
    assert!(acc.jobs[&child].holds(&poll));
    let result = json!({"status":"completed","text":"Verified delivery"});
    acc.complete(&poll, &Ok((result, vec![]))).unwrap();
    assert_eq!(acc.jobs[&child].task.state, BotState::Completed);
    assert_eq!(acc.jobs[&parent].phase, Phase::Review);
}
