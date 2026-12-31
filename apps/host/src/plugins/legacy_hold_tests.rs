use super::*;

#[tokio::test]
async fn old_progress_holds_close_without_replaying_and_cannot_be_guided() {
    use agistack_core::agent::session::{
        MessageSource, SessionEventPayload as Event, SessionLog, SurfaceOp, TurnEndReason,
    };
    for (kind, decision, permission) in [
        ("attempt", None, false),
        ("review", Some("paused"), false),
        ("review", Some("paused"), true),
        ("review", Some("unavailable"), false),
    ] {
        let p = make_principal("tenant-a", "member");
        let dir = tempfile::tempdir().unwrap();
        let (kernel, _pm, rt, sqlite) =
            boot_cloud_agent_stack(dir.path(), &dir.path().join("agent.db")).await;
        kernel.attach_identity_port(Arc::new(Members));
        kernel.attach_journal_port(Arc::new(LostAck {
            inner: sqlite.journal(),
            before_dispatch: true,
        }));
        assert_eq!(submit(&kernel, &p, "hello").await.0, 503);
        kernel.attach_journal_port(Arc::new(sqlite.journal()));
        let mut log = SessionLog::new("demo");
        let mut events = vec![
            Event::TurnStart { turn: 1 },
            Event::UserMessage {
                message_id: "op-op123".into(),
                content: vec![],
                source: MessageSource::User,
            },
            Event::PluginCustom {
                plugin_id: AGENT_RUNTIME_PLUGIN_ID.into(),
                event_type: format!("supervisor.{kind}.v1"),
                payload: json!({"turn":1,"step":8,"decision":decision,"trigger":"progress_check"}),
            },
        ];
        if decision.is_some() {
            events.push(Event::TurnEnd {
                turn: 1,
                reason: TurnEndReason::AwaitingHuman,
            });
        }
        for payload in events {
            let surface = payload.is_surface_event().then_some(SurfaceOp::Append);
            log.append(payload, 1, surface, vec![], "legacy", false)
                .unwrap();
        }
        sqlite
            .sessions()
            .append_events("demo", log.events())
            .await
            .unwrap();
        if permission {
            rt.approvals()
                .record_pending(agistack_harness::guards::PendingApproval {
                    call_id: "call-bash-1".into(),
                    session_id: "demo".into(),
                    tool_name: "bash".into(),
                    kind: "tool_approval".into(),
                    reason: "needs approval".into(),
                    raw_arguments: r#"{"command":"echo hi"}"#.into(),
                    options: vec![],
                    created_at_ms: 1,
                });
            let (status, receipt) = lookup(&kernel, &p).await;
            assert_eq!(status, 200, "{receipt}");
            assert_eq!(receipt["status"], "awaiting_user", "{receipt}");
            let (status, snap) = call_route(
                &kernel,
                AGENT_RUNTIME_PLUGIN_ID,
                "GET",
                "/sessions/demo",
                BTreeMap::new(),
                p.clone(),
                None,
            )
            .await;
            assert_eq!(status, 200, "{snap}");
            assert_eq!(snap["last_turn_end_reason"], "awaiting_human");
            assert_eq!(snap["pending_hitl_calls"], json!(["call-bash-1"]));
            kernel.dispose().await;
            continue;
        }
        let (status, receipt) = lookup(&kernel, &p).await;
        assert_eq!(status, 200);
        assert_eq!(receipt["status"], "failed", "{receipt}");
        assert_eq!(receipt["failure"]["actions"], json!(["copy_diagnostic"]));
        if decision.is_some() {
            let (status, snap) = call_route(
                &kernel,
                AGENT_RUNTIME_PLUGIN_ID,
                "GET",
                "/sessions/demo",
                BTreeMap::new(),
                p.clone(),
                None,
            )
            .await;
            assert_eq!(status, 200, "{snap}");
            assert_eq!(snap["last_turn_end_reason"], "error", "{snap}");
            let (status, page) = call_route(
                &kernel,
                AGENT_RUNTIME_PLUGIN_ID,
                "GET",
                "/sessions/demo/events",
                BTreeMap::from([("limit".into(), "1".into())]),
                p.clone(),
                None,
            )
            .await;
            assert_eq!(status, 200, "{page}");
            assert_eq!(page[0]["payload"]["data"]["reason"], "error", "{page}");
            let replay = kernel
                .events()
                .request(EventEnvelope::new(
                    TOPIC_AGENT_SESSION_EVENTS,
                    "host.ws",
                    &p,
                    json!({"session_id":"demo","after_seq":log.next_seq()-2,"wire_dtos":true}),
                ))
                .await
                .unwrap();
            assert_eq!(replay["events"], page);
            let raw = rt.load_events_range("demo", 0, None).await.unwrap();
            assert!(matches!(
                raw.last().unwrap().payload,
                Event::TurnEnd {
                    reason: TurnEndReason::AwaitingHuman,
                    ..
                }
            ));
        }
        for action in ["supervision", "supervision_retry"] {
            let reply=call_route(&kernel,AGENT_RUNTIME_PLUGIN_ID,"POST","/operations/op123/review",
                BTreeMap::from([("action".into(),action.into())]),p.clone(),
                Some(json!({"session_id":"demo","request_id":"original","expected_revision":receipt["revision"],"action":"end_task"}))).await;
            assert_eq!(reply.0, 400);
        }
        assert_eq!(submit(&kernel, &p, "hello").await.1, receipt);
        assert_eq!(
            rt.load_events_range("demo", 0, None).await.unwrap().len(),
            log.events().len()
        );
        kernel.dispose().await;
    }
}
