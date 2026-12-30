use super::*;
use crate::runtime::HarnessConfig;
use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::{
    enqueue_session_input, DerivedModelMessage, EpochHeader, ModelStepOutput,
    SessionPersistencePort, SurfaceModelPort,
};

struct NoGeneration;
#[async_trait]
impl SurfaceModelPort for NoGeneration {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        panic!("Reading a child receipt must not start a model turn");
    }
}

#[tokio::test]
async fn child_history_preserves_approvals_and_closes_old_reviews_without_dispatch() {
    for reason in ["awaiting_human", "SUPERVISOR_UNAVAILABLE", "LOOP_PAUSED"] {
        let db = Arc::new(InMemorySessionPersistence::new());
        let boot = || {
            HarnessRuntime::new(HarnessConfig::default(), db.clone(), Arc::new(NoGeneration))
                .into_arc()
        };
        let rt = boot();
        for (parent, tenant) in [("parent", "a"), ("other", "a"), ("foreign", "b")] {
            rt.create_session_header_if_absent_for_tenant(parent, tenant, None, None, None)
                .await
                .unwrap();
        }
        let child = "child";
        let notice = SubagentRecordSummary {
            path: "lead/child".into(),
            child_session_id: child.into(),
            parent_path: "lead".into(),
            parent_session_id: "parent".into(),
            label: "child".into(),
            mode: SubagentMode::Spawn,
            status: SubagentStatus::AwaitingHuman,
            depth: 1,
            inherited_event_count: 0,
            preset_id: None,
            external_backend: None,
            summary: None,
            stop_reason: Some(reason.into()),
        };
        let mut log = SessionLog::new("parent");
        enqueue_session_input(
            &mut log,
            InboxTarget::NextTurn,
            QueuedInput {
                message_id: format!("sub-pause-v1:{}", serde_json::to_string(&notice).unwrap()),
                source: MessageSource::injected("runtime-subagent"),
                content: vec![],
            },
            1,
        )
        .unwrap();
        db.append_events_for_tenant("parent", "a", log.events())
            .await
            .unwrap();
        drop(rt);
        let rt = boot();
        assert!(rt
            .list_subagents_with_pauses("parent", Some("b"))
            .await
            .unwrap()
            .is_empty());
        for (who, tenant) in [("other", "a"), ("foreign", "b"), ("parent", "b")] {
            assert!(rt
                .wait_subagent_for_tenant(who, child, None, Some(tenant))
                .await
                .is_err());
            assert!(rt
                .cancel_subagent_for_tenant(who, child, Some(tenant))
                .await
                .is_err());
        }
        let owned = rt
            .list_subagents_with_pauses("parent", Some("a"))
            .await
            .unwrap();
        assert_eq!(owned.len(), 1);
        let receipt = rt
            .wait_subagent_for_tenant("parent", child, None, Some("a"))
            .await
            .unwrap();
        if reason == "awaiting_human" {
            assert_eq!(owned[0].status, SubagentStatus::AwaitingHuman);
            assert!(receipt.waiting());
        } else {
            assert_eq!(owned[0].status, SubagentStatus::Failed);
            assert!(receipt.failed);
            assert_eq!(receipt.stop_reason, "aborted");
            assert!(!receipt.waiting());
        }
        assert_eq!(db.load_events("parent").await.unwrap(), log.events());
    }
}
