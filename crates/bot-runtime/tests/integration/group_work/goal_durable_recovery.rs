use super::*;

#[tokio::test]
async fn finishing_repeated_room_relays_schedules_one_active_goal_check() {
    let ports = Arc::new(GroupWorkPorts::default());
    let (_dir, rt) = new_runtime(ports.clone());
    let c = caller();
    let admin = define_bot(&rt, &c, "Lead", false).await;
    let worker = define_bot(&rt, &c, "Worker", false).await;
    let room = create_room(
        &rt,
        &c,
        "DeferredGoalRoom",
        &admin.id,
        vec![admin.id.clone(), worker.id.clone()],
    )
    .await;
    let room_conv = format!("room:{}", room.id);

    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "draft".into(),
            title: Some("Deferred Check Goal".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "start".into(),
            acceptance: Some("Goal checked after final member report".into()),
            stages: Some(vec![BotGoalStage {
                title: "Verify".into(),
                acceptance: "Done".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let room_id_cb = room.id.clone();
    let worker_id_cb = worker.id.clone();
    let admin_dm = format!("bot:{}", admin.id);
    ports.set_handler(move |prompt, _tool, _sys| {
        let name = prompt["identity"]["name"].as_str().unwrap_or_default();
        let req = prompt["request"].as_str().unwrap_or_default();
        if name == "Lead" && req.starts_with("Ping room") {
            let has_post = prompt["updates"]
                .as_array()
                .is_some_and(|u| !u.is_empty());
            if !has_post {
                return Ok(json!({
                    "arguments": {
                        "action": "post_to_group",
                        "text": "Check status",
                        "post_to_group": {
                            "group_id": room_id_cb,
                            "intent": "request",
                            "targets": [worker_id_cb],
                            "report_back": false
                        }
                    }
                }));
            }
            return Ok(json!({
                "arguments": {"action": "answer", "text": "Sent", "verified": true, "verification": "sent"}
            }));
        }
        if name == "Worker" && req == "Check status" {
            return Ok(json!({
                "arguments": {"action": "answer", "text": "status unchanged", "verified": true, "verification": "checked"}
            }));
        }
        if name == "Lead" && req.contains("Goal auto-advance check") {
            let completed = prompt["updates"]
                .as_array()
                .is_some_and(|u| u.iter().any(|x| x["source"] == "tool"));
            if !completed {
                return Ok(json!({
                    "arguments": {
                        "action": "room_action",
                        "text": "",
                        "room_action": {
                            "kind": "goal",
                            "op": "complete",
                            "summary": "Goal completed by deferred check",
                            "evidence": "Member report received"
                        }
                    }
                }));
            }
            return Ok(json!({
                "arguments": {"action": "answer", "text": "Completed", "verified": true, "verification": "done"}
            }));
        }
        Ok(json!({
            "arguments": {"action": "answer", "text": "ok", "verified": true, "verification": "ok"}
        }))
    });

    // Pause goal before starting the worker so the initial auto-advance check
    // enqueued by `start` cannot race to complete the goal before `pause` runs.
    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "pause".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let runner = tokio::spawn({
        let rt = rt.clone();
        async move { rt.serve().await }
    });
    for idx in 1..=2 {
        let dm_job = rt
            .send(&c, msg(&admin_dm, &format!("Ping room {idx}")))
            .await
            .unwrap();
        wait_until(|| {
            let rt = rt.clone();
            let key = c.owner.clone();
            let tid = dm_job.task_id.clone();
            let conv = room_conv.clone();
            Box::pin(async move {
                let snap = rt.snapshot(&key, 0).await.unwrap();
                snap.tasks
                    .iter()
                    .any(|t| t.task_id == tid && t.state == BotState::Completed)
                    && snap
                        .tasks
                        .iter()
                        .filter(|t| t.conversation_id == conv && t.state == BotState::Completed)
                        .count()
                        >= idx
            })
        })
        .await;
    }
    // Resuming while the member works must wait for that member to finish.
    ports.hold_request("Check status");
    rt.send(&c, msg(&admin_dm, "Ping room 3")).await.unwrap();
    ports.wait_hold_entered().await;
    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "resume".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    ports.hold_release.notify_waiters();

    wait_until(|| {
        let rt = rt.clone();
        let key = c.owner.clone();
        let rid = room.id.clone();
        Box::pin(async move {
            let snap = rt.snapshot(&key, 0).await.unwrap();
            snap.rooms
                .iter()
                .find(|r| r.id == rid)
                .and_then(|r| r.goal.as_ref())
                .is_some_and(|g| g.status == BotGoalStatus::Complete)
        })
    })
    .await;

    assert_eq!(
        ports
            .seen_prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| {
                p["request"]
                    .as_str()
                    .is_some_and(|q| q.contains("Goal auto-advance check"))
                    && !p["updates"]
                        .as_array()
                        .is_some_and(|u| u.iter().any(|x| x["source"] == "tool"))
            })
            .count(),
        1
    );
    runner.abort();
}

#[tokio::test]
async fn restarted_worker_drops_obsolete_wakeups_without_model_calls_or_user_prompts() {
    for (case_idx, (pending, in_flight, deadline)) in [
        (true, false, 9_999_999_999_999i64),
        (false, true, 1i64),
        (false, false, 1i64),
    ]
    .into_iter()
    .enumerate()
    {
        let db = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
        let journal =
            agistack_runtime::journal::ScopedJournal::owned("agistack.bot", Arc::new(db.journal()));
        let ports = Arc::new(GroupWorkPorts::default());
        let rt = Runtime::new(Store::new(journal.clone()), ports.clone());
        let c = caller();
        let admin = define_bot(&rt, &c, "Lead", false).await;
        let room = create_room(&rt, &c, "DurableRoom", &admin.id, vec![admin.id.clone()]).await;

        rt.mutate_room_goal(
            &c,
            BotGroupGoalCommand {
                room_id: room.id.clone(),
                action: "draft".into(),
                title: Some(format!("Durable Goal {case_idx}")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        rt.mutate_room_goal(
            &c,
            BotGroupGoalCommand {
                room_id: room.id.clone(),
                action: "start".into(),
                acceptance: Some("Recovered after restart".into()),
                stages: Some(vec![BotGoalStage {
                    title: "Recover".into(),
                    acceptance: "Done".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Cases cover a pending review, an expired claim and an unstarted
        // follow-up check already queued by the old scheduler.
        let (rev, raw) = journal
            .load(&c.owner.tenant, &c.owner.user)
            .await
            .unwrap()
            .expect("account persisted");
        let mut acct: Value = serde_json::from_str(&raw).unwrap();
        if pending || in_flight {
            acct["jobs"] = json!({});
        }
        // Starting the goal can already have cancelled the draft's check.
        let queued = acct["jobs"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, job)| job["room_goal_check"] == true && job["task"]["state"] == "accepted")
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        assert_eq!(queued.is_empty(), pending || in_flight);
        let original_jobs = acct["jobs"].as_object().unwrap().len();
        acct["rooms"][&room.id]["idle_paused"] = json!(true);
        acct["rooms"][&room.id]["idle_pause_reason"] = json!("old pause");
        acct["rooms"][&room.id]["goal"]["waiting_user"] = json!(true);
        let retired = if pending {
            "room_stagnation"
        } else {
            "room_goal_review"
        };
        acct[retired] = json!({
            room.id.clone(): {
                "review_pending": pending,
                "review_in_flight": in_flight,
                "review_epoch": 1,
                "review_deadline": deadline,
                "streak": 2,
                "review_auth": c.auth,
                "recent_checks": []
            }
        });
        let due = if pending { 0 } else { deadline };
        let written = journal
            .compare_and_append(
                &c.owner.tenant,
                &c.owner.user,
                agistack_runtime::journal::JournalBatch {
                    expected_revision: rev,
                    body: acct.to_string(),
                    due: Some(due),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(written);

        let fresh = Runtime::new(Store::new(journal.clone()), ports.clone());
        let runner = tokio::spawn({
            let fresh = fresh.clone();
            async move { fresh.serve().await }
        });
        wait_until(|| {
            let journal = journal.clone();
            Box::pin(async move { journal.due(10, None).await.unwrap().0.is_empty() })
        })
        .await;
        let snap = fresh.snapshot(&c.owner, 0).await.unwrap();
        assert_eq!(
            snap.rooms[0].goal.as_ref().unwrap().status,
            BotGoalStatus::Active
        );
        assert!(snap.inbox.unwrap().items.is_empty());
        assert_eq!(ports.llm_calls.load(Ordering::SeqCst), 0);
        let (_, saved) = journal
            .load(&c.owner.tenant, &c.owner.user)
            .await
            .unwrap()
            .unwrap();
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert!(saved.get(retired).is_none());
        // Keep the history of the queued check, but never run or requeue it.
        assert_eq!(
            saved["jobs"].as_object().map_or(0, |jobs| jobs.len()),
            original_jobs
        );
        for id in queued {
            assert_eq!(saved["jobs"][id]["task"]["state"], "cancelled");
        }
        assert!(saved["rooms"][&room.id].get("idle_paused").is_none());
        assert!(saved["rooms"][&room.id]["goal"]
            .get("waiting_user")
            .is_none());
        runner.abort();
    }
}

#[tokio::test]
async fn starting_draft_goal_in_idle_room_enqueues_admin_check_immediately() {
    let ports = Arc::new(GroupWorkPorts::default());
    let (_dir, rt) = new_runtime(ports.clone());
    let c = caller();
    let admin = define_bot(&rt, &c, "Lead", false).await;
    let room = create_room(&rt, &c, "StartIdleRoom", &admin.id, vec![admin.id.clone()]).await;

    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "draft".into(),
            title: Some("Idle Start Goal".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "start".into(),
            acceptance: Some("Started goal advances without extra message".into()),
            stages: Some(vec![BotGoalStage {
                title: "Execute".into(),
                acceptance: "Verified".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let runner = tokio::spawn({
        let rt = rt.clone();
        async move { rt.serve().await }
    });
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "room_action",
            "text": "",
            "room_action": {
                "kind": "goal",
                "op": "complete",
                "summary": "Completed by Admin check enqueued on user start",
                "evidence": "Start action enqueued Admin check"
            }
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {"action": "answer", "text": "Done", "verified": true, "verification": "ok"}
    })));

    wait_until(|| {
        let rt = rt.clone();
        let key = c.owner.clone();
        let rid = room.id.clone();
        Box::pin(async move {
            let snap = rt.snapshot(&key, 0).await.unwrap();
            snap.rooms
                .iter()
                .find(|r| r.id == rid)
                .and_then(|r| r.goal.as_ref())
                .is_some_and(|g| g.status == BotGoalStatus::Complete)
        })
    })
    .await;

    runner.abort();
}
