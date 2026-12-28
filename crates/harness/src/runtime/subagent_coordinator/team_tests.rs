//! A real managed child, replayed task journal and in-memory model.
//! The first attempt fails before any tool. The replacement waits to be stopped.
use super::*;
use crate::runtime::HarnessConfig;
use agistack_adapters_mem::InMemorySessionPersistence;
use agistack_core::agent::session::TeamTaskSnapshot;
use agistack_core::{DerivedModelMessage, EpochHeader, ModelStepOutput, SurfaceModelPort};
use std::sync::atomic::{AtomicBool, Ordering};
struct FailingOnce(AtomicBool);

#[async_trait::async_trait]
impl SurfaceModelPort for FailingOnce {
    async fn generate_step(
        &self,
        _: &EpochHeader,
        _: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        if self.0.swap(false, Ordering::SeqCst) {
            return Err(CoreError::Llm("AUTH_ERROR: unavailable".into()));
        }
        std::future::pending().await
    }
}

#[tokio::test]
async fn controlled_retry_is_bound_to_the_exact_original_failed_child() {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let model = Arc::new(FailingOnce(AtomicBool::new(true)));
        let rt = HarnessRuntime::new(
            HarnessConfig::default(),
            Arc::new(InMemorySessionPersistence::new()),
            model.clone(),
        )
        .into_arc();
        rt.rebind_model("local", "test", model, true);
        rt.create_session_header_if_absent_for_tenant("parent", "a", None, None, None)
            .await
            .unwrap();
        let mut req = SubagentSpawnRequest::simple("parent", "verify", None, 1);
        req.mode = SubagentMode::Spawn;
        let failed = rt.spawn_subagent_managed(req, Some("a")).await.unwrap();
        assert_eq!(failed.reason, "error");
        let child = failed.child_session_id;
        let mut parent = rt.load_session("parent").await.unwrap();
        let snapshot = TeamTaskSnapshot {
            id: "work".into(),
            subject: "Verify".into(),
            description: String::new(),
            revision: 1,
            owner_id: Some(child.clone()),
            owner_name: None,
            status: TeamTaskStatus::Pending,
            blocked_by: vec![],
            write_scopes: vec![],
        };
        let event = parent
            .append(
                SessionEventPayload::TeamTaskUpdated { snapshot },
                1,
                None,
                vec![],
                "test",
                false,
            )
            .unwrap();
        rt.persistence
            .append_events_for_tenant("parent", "a", &[event])
            .await
            .unwrap();
        let mut cmd = TeamActionRequest {
            session_id: "parent".into(),
            owner_id: child.clone(),
            task_id: "work".into(),
            revision: 1,
            action: TeamAction::Inspect,
            expected_attempt: None,
            expected_descendants: None,
        };
        assert!(rt.control_team_task("b", &cmd, || true).await.is_err());
        assert!(rt.control_team_task("a", &cmd, || false).await.is_err());
        let observed = rt.control_team_task("a", &cmd, || true).await.unwrap();
        assert_eq!(observed.status, Status::Failed);
        assert!(observed.can_retry);
        cmd.action = TeamAction::Retry;
        cmd.expected_attempt = Some(child.clone());
        cmd.expected_descendants = Some(0);
        let (a, b) = tokio::join!(
            rt.control_team_task("a", &cmd, || true),
            rt.control_team_task("a", &cmd, || true)
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let launched = a.or(b).unwrap();
        assert_ne!(launched.attempt_id, child);
        assert_eq!(launched.status, Status::Running);
        assert!(launched.can_cancel);
        cmd.action = TeamAction::Cancel;
        assert!(rt.control_team_task("a", &cmd, || true).await.is_err());
        cmd.expected_attempt = Some(launched.attempt_id.clone());
        let receipt = rt.control_team_task("a", &cmd, || true).await.unwrap();
        assert!(matches!(
            receipt.status,
            Status::Cancelling | Status::Cancelled
        ));
        let settled = rt
            .wait_subagent_for_tenant("parent", &launched.attempt_id, None, Some("a"))
            .await
            .unwrap();
        assert_eq!(settled.stop_reason, "aborted");
        cmd.action = TeamAction::Inspect;
        let final_state = rt.control_team_task("a", &cmd, || true).await.unwrap();
        assert_eq!(final_state.status, Status::Cancelled);
        assert!(!final_state.can_cancel && !final_state.can_retry);
    })
    .await
    .unwrap();
}
