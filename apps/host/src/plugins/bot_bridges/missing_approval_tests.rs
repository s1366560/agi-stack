use super::*;

#[tokio::test]
async fn missing_approval_fails_without_inventing_an_approval_or_new_call() {
    for code in [Some("LOOP_PAUSED"), Some("SUPERVISOR_UNAVAILABLE"), None] {
        let k = HostKernel::new("test");
        let effects = EffectStack::new();
        for topic in agistack_bot_agent_bridge::TOPICS {
            k.events()
                .handle(
                    "agistack.agent-runtime",
                    topic,
                    Arc::new(move |env| {
                        Box::pin(async move {
                            Ok(match env.topic.as_str() {
                                "agent.command.open_private" => json!({"opened":true}),
                                "agent.command.targets" => json!({"targets":["agent:default"]}),
                                // A legacy peer can retain a perfectly valid-looking
                                // approval from an earlier call alongside the pause.
                                "agent.session.events" if code.is_some() => json!({
                                    "events":[], "pending_approvals":[{
                                        "kind":"tool_approval","call_id":"stale",
                                        "tool_name":"edit","reason":"modify file"
                                    }]
                                }),
                                "agent.session.events" => {
                                    json!({"events":[],"pending_approvals":[]})
                                }
                                "agent.command.send_message" => {
                                    json!({"reason":"awaiting_human","pause_code":code})
                                }
                                _ => panic!("no approval or follow-up message is valid"),
                            })
                        })
                    }),
                    &effects,
                )
                .unwrap();
        }
        k.mount_plugin(Arc::new(AgentBridge), None, None)
            .await
            .unwrap();
        let target = "agent:default";
        k.events()
            .request(request(AGENT, "start", target))
            .await
            .unwrap();
        let failed = poll(&k, AGENT, target, "failed").await;
        assert!(failed.get("approval_id").is_none());
        assert!(failed.get("handling_location").is_none());
        assert_eq!(failed["side_effects_possible"], true);
        assert_eq!(failed["retryable"], false);
        effects.dispose_sync();
        k.dispose().await;
    }
}
