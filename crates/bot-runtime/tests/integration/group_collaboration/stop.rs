use super::*;

#[tokio::test]
async fn stop_room_halts_all_or_single_member_with_visible_stopped_rows_without_touching_dm() {
    let ports = Arc::new(GroupPorts::default());
    ports.hold_request("HOLD_DM_A");
    ports.hold_request("HOLD_DM_B");
    ports.hold_request("HOLD_R2_A");
    ports.hold_request("@all HOLD_R1");
    let rt = Runtime::new(
        sqlite::open(std::path::Path::new(":memory:")).unwrap(),
        ports.clone(),
    );
    let c = caller();
    let alpha = new_bot(&rt, &c, "Alpha").await;
    let beta = new_bot(&rt, &c, "Beta").await;
    let r1 = rt
        .save_room(
            &c,
            BotRoom {
                name: "Room1".into(),
                host_id: alpha.id.clone(),
                members: vec![alpha.id.clone(), beta.id.clone()],
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let r2 = rt
        .save_room(
            &c,
            BotRoom {
                name: "Room2".into(),
                host_id: alpha.id.clone(),
                members: vec![alpha.id.clone()],
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let r1_conv = format!("room:{}", r1.id);
    let r2_conv = format!("room:{}", r2.id);

    let dm_a = rt
        .send(&c, msg(&format!("bot:{}", alpha.id), "HOLD_DM_A"))
        .await
        .unwrap();
    let dm_b = rt
        .send(&c, msg(&format!("bot:{}", beta.id), "HOLD_DM_B"))
        .await
        .unwrap();
    let r2_a = rt.send(&c, msg(&r2_conv, "HOLD_R2_A")).await.unwrap();
    let _r1_all = rt.send(&c, msg(&r1_conv, "@all HOLD_R1")).await.unwrap();

    // Stop ONLY Beta in Room1.
    let stopped_beta = rt
        .stop_room(
            &c,
            BotRoomStopCommand {
                room_id: r1.id.clone(),
                member_id: Some(beta.id.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(stopped_beta, 1);

    let snap1 = rt.snapshot(&c.owner, 0).await.unwrap();
    assert!(snap1.tasks.iter().any(|t| {
        t.conversation_id == r1_conv && t.bot_id == beta.id && t.state == BotState::Cancelled
    }));
    assert!(snap1
        .tasks
        .iter()
        .any(|t| { t.conversation_id == r1_conv && t.bot_id == alpha.id && !t.state.terminal() }));
    assert!(!snap1
        .tasks
        .iter()
        .find(|t| t.task_id == dm_a.task_id)
        .unwrap()
        .state
        .terminal());
    assert!(!snap1
        .tasks
        .iter()
        .find(|t| t.task_id == dm_b.task_id)
        .unwrap()
        .state
        .terminal());
    assert!(!snap1
        .tasks
        .iter()
        .find(|t| t.task_id == r2_a.task_id)
        .unwrap()
        .state
        .terminal());
    assert!(snap1.messages.iter().any(|e| {
        e.conversation_id == r1_conv
            && e.from == format!("bot:{}", beta.id)
            && e.in_chat()
            && e.room_mode == Some(BotRoomMessageKind::Visible)
            && e.payload.text == "Stopped"
    }));

    // Stop ALL remaining active tasks in Room1 (Alpha).
    let stopped_all = rt
        .stop_room(
            &c,
            BotRoomStopCommand {
                room_id: r1.id.clone(),
                member_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(stopped_all, 1);

    let snap2 = rt.snapshot(&c.owner, 0).await.unwrap();
    assert!(snap2
        .tasks
        .iter()
        .filter(|t| t.conversation_id == r1_conv)
        .all(|t| t.state == BotState::Cancelled));
    assert!(snap2.messages.iter().any(|e| {
        e.conversation_id == r1_conv
            && e.from == format!("bot:{}", alpha.id)
            && e.in_chat()
            && e.room_mode == Some(BotRoomMessageKind::Visible)
            && e.payload.text == "Stopped"
    }));
    for tid in [&dm_a.task_id, &dm_b.task_id, &r2_a.task_id] {
        assert!(
            !snap2
                .tasks
                .iter()
                .find(|t| t.task_id == *tid)
                .unwrap()
                .state
                .terminal(),
            "Task {tid} outside Room1 must remain active"
        );
    }
}

#[tokio::test]
async fn removing_room_member_cancels_its_room_tasks_without_affecting_its_private_dm() {
    let ports = Arc::new(GroupPorts::default());
    let rt = Runtime::new(
        sqlite::open(std::path::Path::new(":memory:")).unwrap(),
        ports.clone(),
    );
    let c = caller();
    let chief = rt
        .define(
            &c.owner,
            BotDefinition {
                name: "Chief".into(),
                is_main: Some(true),
                autonomous: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let bob = new_bot(&rt, &c, "Bob").await;

    let mut r1 = rt
        .save_room(
            &c,
            BotRoom {
                name: "Room1".into(),
                host_id: chief.id.clone(),
                members: vec![chief.id.clone(), bob.id.clone()],
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let r2 = rt
        .save_room(
            &c,
            BotRoom {
                name: "Room2".into(),
                host_id: chief.id.clone(),
                members: vec![chief.id.clone(), bob.id.clone()],
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let r1_conv = format!("room:{}", r1.id);
    let r2_conv = format!("room:{}", r2.id);

    // Queue active tasks for Bob in Room1, Room2, and private DM bot:Bob.
    let dm_bob = rt
        .send(&c, msg(&format!("bot:{}", bob.id), "Private work"))
        .await
        .unwrap();
    let r1_bob = rt.send(&c, msg(&r1_conv, "@Bob room1 task")).await.unwrap();
    let r2_bob = rt.send(&c, msg(&r2_conv, "@Bob room2 task")).await.unwrap();

    // 1) User removes Bob from Room1 via save_room -> cancels ONLY r1_bob!
    r1.members.retain(|m| m != &bob.id);
    rt.save_room(&c, r1, false).await.unwrap();

    let snap1 = rt.snapshot(&c.owner, 0).await.unwrap();
    assert_eq!(
        snap1
            .tasks
            .iter()
            .find(|t| t.task_id == r1_bob.task_id)
            .unwrap()
            .state,
        BotState::Cancelled,
        "Removed member's task in Room1 must be cancelled immediately"
    );
    assert!(
        !snap1
            .tasks
            .iter()
            .find(|t| t.task_id == r2_bob.task_id)
            .unwrap()
            .state
            .terminal(),
        "Member's task in Room2 must remain untouched"
    );
    assert!(
        !snap1
            .tasks
            .iter()
            .find(|t| t.task_id == dm_bob.task_id)
            .unwrap()
            .state
            .terminal(),
        "Member's private DM task must remain untouched"
    );

    // 2) Model removes Bob from Room2 via team_action(update_group) -> cancels ONLY r2_bob, DM untouched!
    ports.hold_request("Private work");
    ports.hold_request("@Bob room2 task");
    let r2_id = r2.id.clone();
    let chief_id = chief.id.clone();
    ports.set_handler(move |prompt, _| {
        if prompt["identity"]["name"] == "Chief" && prompt["request"] == "Remove Bob from Room2" {
            let has_tool = prompt["updates"]
                .as_array()
                .is_some_and(|u| u.iter().any(|row| row["source"] == "tool"));
            if !has_tool {
                return Ok(json!({
                    "arguments": {
                        "action": "team_action",
                        "text": "Removing Bob",
                        "team_action": {
                            "op": "update_group",
                            "room_id": r2_id,
                            "members": [chief_id]
                        }
                    }
                }));
            }
            return Ok(json!({
                "arguments": {
                    "action": "answer",
                    "text": "Removed Bob from Room2",
                    "verified": true,
                    "verification": "updated"
                }
            }));
        }
        Ok(json!({
            "arguments": {
                "action": "answer",
                "text": "ok",
                "verified": true,
                "verification": "ok"
            }
        }))
    });

    let runner = serve(&rt);
    let remove_req = rt
        .send(
            &c,
            msg(&format!("bot:{}", chief.id), "Remove Bob from Room2"),
        )
        .await
        .unwrap();
    let snap2 = wait_until(&rt, &c.owner, |s| {
        s.tasks
            .iter()
            .any(|t| t.task_id == remove_req.task_id && t.state == BotState::Completed)
    })
    .await;
    assert_eq!(
        snap2
            .tasks
            .iter()
            .find(|t| t.task_id == r2_bob.task_id)
            .unwrap()
            .state,
        BotState::Cancelled,
        "Model update_group member removal must cancel Bob's Room2 task"
    );
    assert!(
        !snap2
            .tasks
            .iter()
            .find(|t| t.task_id == dm_bob.task_id)
            .unwrap()
            .state
            .terminal(),
        "Model update_group member removal must NOT affect Bob's private DM"
    );

    ports.hold_release.notify_waiters();
    runner.abort();
}
