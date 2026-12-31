use super::*;

#[tokio::test]
async fn idle_goal_checks_stop_without_a_stage_change_and_resume_on_user_action() {
    let ports = Arc::new(GroupWorkPorts::default());
    let (_dir, rt) = new_runtime(ports.clone());
    let c = caller();

    let chief = define_bot(&rt, &c, "Chief", true).await;
    let admin = define_bot(&rt, &c, "Lead", false).await;
    let coder = define_bot(&rt, &c, "Coder", false).await;
    let room = create_room(
        &rt,
        &c,
        "AutoRoom",
        &admin.id,
        vec![admin.id.clone(), coder.id.clone()],
    )
    .await;
    let room_conv = format!("room:{}", room.id);

    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "draft".into(),
            title: Some("Auto Ship".into()),
            objective: Some("Deliver feature".into()),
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
            acceptance: Some("CI green".into()),
            stages: Some(vec![
                BotGoalStage {
                    title: "Stage 1".into(),
                    acceptance: "Built".into(),
                    ..Default::default()
                },
                BotGoalStage {
                    title: "Stage 2".into(),
                    acceptance: "Tested".into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Review Focus #3: whitespace-only evidence fails closed with zero mutation.
    assert!(rt
        .mutate_room_goal(
            &c,
            BotGroupGoalCommand {
                room_id: room.id.clone(),
                action: "pass".into(),
                evidence: Some("   ".into()),
                ..Default::default()
            },
        )
        .await
        .is_err());

    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "Coder checked code",
            "verified": true,
            "verification": "checked"
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "Still reviewing stage 1",
            "verified": true,
            "verification": "review 1"
        }
    })));

    rt.send(&c, msg(&room_conv, "@Coder inspect repo"))
        .await
        .unwrap();
    let runner = tokio::spawn({
        let rt = rt.clone();
        async move { rt.serve().await }
    });

    wait_for_goal_reply(&rt, &c.owner, &room.id, "Still reviewing stage 1").await;
    assert_eq!(ports.llm_calls.load(Ordering::SeqCst), 2);

    // New room activity permits a single fresh check. [PASS] leaves no inbox prompt.
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "Got user clarification",
            "verified": true,
            "verification": "clarified"
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "[PASS]",
            "verified": true,
            "verification": "pass"
        }
    })));

    let calls_before = ports.llm_calls.load(Ordering::SeqCst);
    rt.send(&c, msg(&room_conv, "@Coder proceed with option A"))
        .await
        .unwrap();

    wait_for_goal_reply(&rt, &c.owner, &room.id, "[PASS]").await;
    assert_eq!(ports.llm_calls.load(Ordering::SeqCst), calls_before + 2);
    let snap = rt.snapshot(&c.owner, 0).await.unwrap();
    assert!(snap.inbox.unwrap().items.is_empty());

    // An explicit revision and a successful stage transition each permit one check.
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "room_action",
            "text": "",
            "room_action": {
                "kind": "goal",
                "op": "pass",
                "evidence": "Stage 1 build green"
            }
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "Advanced to Stage 2",
            "verified": true,
            "verification": "stage 1 passed"
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "room_action",
            "text": "",
            "room_action": {
                "kind": "goal",
                "op": "complete",
                "summary": "Auto Ship finished",
                "evidence": "Stage 2 integration green"
            }
        }
    })));
    ports.push_llm(Ok(json!({
        "arguments": {
            "action": "answer",
            "text": "Goal done",
            "verified": true,
            "verification": "completed"
        }
    })));

    let revised = rt
        .mutate_room_goal(
            &c,
            BotGroupGoalCommand {
                room_id: room.id.clone(),
                action: "revise".into(),
                constraints: Some(vec!["Follow option A".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(revised.status, BotGoalStatus::Active);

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

    let snap = rt.snapshot(&c.owner, 0).await.unwrap();
    let chief_dm = format!("bot:{}", chief.id);
    assert!(snap.messages.iter().any(|m| {
        m.conversation_id == chief_dm
            && m.payload.text.contains("Auto Ship")
            && m.payload.text.contains("Auto Ship finished")
    }));

    runner.abort();
}

#[tokio::test]
async fn goal_completion_skips_main_bot_dm_summary_when_already_awaited_by_post_to_group_report_back(
) {
    let ports = Arc::new(GroupWorkPorts::default());
    let (_dir, rt) = new_runtime(ports.clone());
    let c = caller();

    let chief = define_bot(&rt, &c, "Chief", true).await;
    let admin = define_bot(&rt, &c, "Lead", false).await;
    let room = create_room(&rt, &c, "Ops", &admin.id, vec![admin.id.clone()]).await;

    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "draft".into(),
            title: Some("ReportBack Goal".into()),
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
            acceptance: Some("Verified".into()),
            stages: Some(vec![BotGoalStage {
                title: "Execute".into(),
                acceptance: "Done".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let chief_name = chief.name.clone();
    let room_id = room.id.clone();
    let chief_step = Arc::new(AtomicUsize::new(0));
    let lead_step = Arc::new(AtomicUsize::new(0));
    ports.set_handler(move |prompt, _tool, _sys| {
        let who = prompt["identity"]["name"].as_str().unwrap_or_default();
        if who == chief_name {
            let n = chief_step.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(json!({
                    "arguments": {
                        "action": "post_to_group",
                        "text": "Dispatching Ops",
                        "post_to_group": {
                            "group_id": room_id,
                            "intent": "request",
                            "text": "Complete the Ops goal now",
                            "report_back": true
                        }
                    }
                }));
            }
            return Ok(json!({
                "arguments": {
                    "action": "answer",
                    "text": "Received Ops report back",
                    "verified": true,
                    "verification": "post_to_group report_back"
                }
            }));
        }
        if prompt["request"]
            .as_str()
            .unwrap_or_default()
            .contains("Goal auto-advance check")
        {
            return Ok(json!({
                "arguments": {
                    "action": "answer",
                    "text": "[PASS]",
                    "verified": true,
                    "verification": "wait for dispatch"
                }
            }));
        }
        let n = lead_step.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Ok(json!({
                "arguments": {
                    "action": "room_action",
                    "text": "",
                    "room_action": {
                        "kind": "goal",
                        "op": "complete",
                        "summary": "Ops completed via report_back",
                        "evidence": "All checks verified"
                    }
                }
            }));
        }
        Ok(json!({
            "arguments": {
                "action": "answer",
                "text": "Ops goal complete",
                "verified": true,
                "verification": "completed"
            }
        }))
    });

    let runner = tokio::spawn({
        let rt = rt.clone();
        async move { rt.serve().await }
    });

    let chief_dm = format!("bot:{}", chief.id);
    let r = rt
        .send(&c, msg(&chief_dm, "Ask Ops to finish goal and report back"))
        .await
        .unwrap();
    wait_task(&rt, &c.owner, &r.task_id, BotState::Completed).await;

    let snap = rt.snapshot(&c.owner, 0).await.unwrap();
    let ops = snap.rooms.iter().find(|rm| rm.id == room.id).unwrap();
    assert_eq!(
        ops.goal.as_ref().map(|g| g.status),
        Some(BotGoalStatus::Complete)
    );
    // Chief DM should NOT have received a duplicate synthetic goal-completion DM notice!
    let extra_summary = snap.messages.iter().any(|m| {
        m.conversation_id == chief_dm
            && m.kind == BotKind::Message
            && m.from != "user"
            && m.payload.text.contains("ReportBack Goal")
    });
    assert!(
        !extra_summary,
        "must skip synthetic Main Bot DM summary when already awaited by post_to_group report_back"
    );

    runner.abort();
}

#[tokio::test]
async fn reading_a_file_during_goal_check_does_not_schedule_another_check() {
    let ports = Arc::new(GroupWorkPorts::default());
    ports.set_catalog_tools(vec![json!({
        "name": "read",
        "description": "Read a file",
        "binding": "b-read",
        "parameters": {
            "type": "object",
            "required": ["path"],
            "properties": {"path": {"type": "string"}}
        }
    })]);
    let (_dir, rt) = new_runtime(ports.clone());
    let c = caller();

    let admin = rt
        .define(
            &c.owner,
            BotDefinition {
                name: "Lead".into(),
                role: "Lead".into(),
                workspace: ".".into(),
                tools: vec!["read".into()],
                autonomous: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let room = create_room(&rt, &c, "ToolRoom", &admin.id, vec![admin.id.clone()]).await;
    let room_conv = format!("room:{}", room.id);

    rt.mutate_room_goal(
        &c,
        BotGroupGoalCommand {
            room_id: room.id.clone(),
            action: "draft".into(),
            title: Some("Tool Progress Goal".into()),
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
            acceptance: Some("Read verified".into()),
            stages: Some(vec![BotGoalStage {
                title: "Inspect".into(),
                acceptance: "Files read".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    ports.push_llm(Ok(json!({
        "arguments": {"action": "answer", "text": "Starting", "verified": true, "verification": "t0"}
    })));
    ports.push_llm(Ok(json!({
        "arguments": {"action": "tool", "text": "Reading README", "tool": "read", "arguments": {"path": "README.md"}}
    })));
    ports.push_llm(Ok(json!({
        "arguments": {"action": "answer", "text": "Read README", "verified": true, "verification": "read ok"}
    })));
    rt.send(&c, msg(&room_conv, "Begin inspecting"))
        .await
        .unwrap();
    let runner = tokio::spawn({
        let rt = rt.clone();
        async move { rt.serve().await }
    });

    wait_for_goal_reply(&rt, &c.owner, &room.id, "Read README").await;
    assert_eq!(ports.tool_invocations.lock().unwrap().len(), 1);
    assert_eq!(ports.llm_calls.load(Ordering::SeqCst), 3);
    runner.abort();
}
