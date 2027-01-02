use super::*;

#[test]
fn journal_identity_cannot_be_forwarded_or_serialized() {
    let mut actor = PrincipalContext::anonymous("t");
    actor.user_id = "original-actor".into();
    let mut tool = PrincipalContext::anonymous("t");
    tool.auth_method = "session_tool".into();
    tool.user_id = "session:a".into();
    let mut env = EventEnvelope::new(
        "tools.invoke.run",
        "runner",
        &tool,
        serde_json::json!({"session_id":"a"}),
    );
    env.tool_request = Some(ToolRequest {
        identity: Arc::new(()),
        native_service: true,
        journal_principal: Some(Arc::new(actor.clone())),
    });
    assert_eq!(env.journal_principal(), Some(actor));
    assert!(!format!("{env:?}").contains("original-actor"));
    let wire = serde_json::to_string(&env).unwrap();
    assert!(!wire.contains("original-actor"));
    let guest: EventEnvelope = serde_json::from_str(&wire).unwrap();
    assert_eq!(guest.journal_principal(), None);
    let forwarded = HostEventBus::new().stamp_envelope(env);
    assert_eq!(forwarded.journal_principal(), None);
    assert!(!matches!(
        forwarded.reject_tool("no"),
        RuntimeError::ToolRejected(_)
    ));
}
