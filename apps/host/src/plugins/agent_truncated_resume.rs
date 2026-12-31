//! Confirm continuation against the actual operation lease, journal and SQLite store.
use super::*;
use agistack_core::{
    ports::{CoreError, CoreResult},
    DerivedModelMessage, EpochHeader, ModelStepOutput,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn truncated_answer_and_empty_limit_resume_once_after_sqlite_reopen() {
    struct Capped(bool);
    #[async_trait::async_trait]
    impl SurfaceModelPort for Capped {
        async fn generate_step(
            &self,
            _: &EpochHeader,
            _: &[DerivedModelMessage],
        ) -> CoreResult<ModelStepOutput> {
            if !self.0 {
                return Err(CoreError::Llm("OUTPUT_LIMIT: hidden".into()));
            }
            Ok(ModelStepOutput {
                content: vec![agistack_core::ContentBlock::Text {
                    text: "partial".into(),
                }],
                stop_reason: Some(agistack_core::StopReason::MaxTokens),
                ..Default::default()
            })
        }
    }
    #[derive(Default)]
    struct Resume(AtomicUsize);
    #[async_trait::async_trait]
    impl SurfaceModelPort for Resume {
        async fn generate_step(
            &self,
            _: &EpochHeader,
            messages: &[DerivedModelMessage],
        ) -> CoreResult<ModelStepOutput> {
            let context = serde_json::to_string(messages).unwrap();
            assert!(context.contains("OUTPUT_LIMIT") && !context.contains("hidden"));
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ModelStepOutput {
                content: vec![agistack_core::ContentBlock::Text {
                    text: "rest".into(),
                }],
                stop_reason: Some(agistack_core::StopReason::EndTurn),
                ..Default::default()
            })
        }
    }
    let p = make_principal("tenant-a", "member");
    for visible in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("agent.db");
        {
            let (kernel, _pm, _rt, sqlite) =
                boot_agent_with_model(dir.path(), &db, Arc::new(Capped(visible))).await;
            kernel.attach_journal_port(Arc::new(sqlite.journal()));
            kernel.attach_identity_port(Arc::new(Members));
            let (_, receipt) = submit(&kernel, &p, "first").await;
            assert_eq!(receipt["status"], "failed", "{receipt}");
            assert_eq!(receipt["failure"]["code"], "OUTPUT_LIMIT");
            kernel.dispose().await;
        }
        let model = Arc::new(Resume::default());
        let (kernel, _pm, _rt, sqlite) =
            boot_agent_with_model(dir.path(), &db, model.clone()).await;
        kernel.attach_journal_port(Arc::new(sqlite.journal()));
        kernel.attach_identity_port(Arc::new(Members));
        let (_, parent) = lookup(&kernel, &p).await;
        assert!(
            parent["failure"]["actions"]
                .as_array()
                .unwrap()
                .contains(&json!("resume")),
            "{parent}"
        );
        let resume = |id: &str| {
            call_route(
                &kernel,
                AGENT_RUNTIME_PLUGIN_ID,
                "POST",
                "/operations/op123/review",
                BTreeMap::from([("action".into(), "resume".into())]),
                p.clone(),
                Some(
                    json!({"session_id":"demo","request_id":id,"expected_revision":parent["revision"]}),
                ),
            )
        };
        let (code, child) = resume("continue-a").await;
        assert_eq!(code, 200, "{child}");
        assert_eq!(child["status"], "completed", "{child}");
        assert_eq!(
            resume("continue-b").await.1["operation_id"],
            child["operation_id"]
        );
        assert_eq!(model.0.load(Ordering::SeqCst), 1);
        kernel.dispose().await;
    }
}
