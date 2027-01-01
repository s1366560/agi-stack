//! Real session log and journal, deterministic model and simulated OS checks.
use super::*;
use agistack_core::{
    agent::session::{ContentBlock, DerivedRole},
    ports::{CoreError, CoreResult, ToolHost},
    DerivedModelMessage, EpochHeader, ModelStepOutput, StopReason, ToolCallSpec,
};
use std::sync::atomic::{AtomicUsize, Ordering};

struct DesktopOwner;
impl agistack_runtime::ScopedIdentityPort for DesktopOwner {
    fn principal_for(&self, tenant: &str, user: &str) -> Option<PrincipalContext> {
        let owner = PrincipalContext::local_desktop();
        (owner.tenant_id == tenant && owner.user_id == user).then_some(owner)
    }
}

struct DesktopTools(Arc<[AtomicUsize; 2]>);

#[async_trait::async_trait]
impl ToolHost for DesktopTools {
    fn list_tools(&self) -> Vec<String> {
        vec![
            "fixture_first".into(),
            "fixture_await".into(),
            "fixture_last".into(),
        ]
    }
    async fn call(&self, name: &str, _: &str) -> CoreResult<String> {
        let index = match name {
            "fixture_first" => 0,
            "fixture_last" => 1,
            _ => {
                return Err(CoreError::DesktopPermission {
                    code: "CUA_SCREEN_RECORDING_REQUIRED",
                    target: json!({"pid":123,"app":"org.test.App"}),
                    progress: false,
                })
            }
        };
        self.0[index].fetch_add(1, Ordering::SeqCst);
        Ok("ok".into())
    }
}

struct DesktopModel(AtomicUsize);

#[async_trait::async_trait]
impl SurfaceModelPort for DesktopModel {
    async fn generate_step(
        &self,
        header: &EpochHeader,
        msgs: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        let mut out = LocalEchoModel.generate_step(header, msgs).await?;
        let turn = self.0.fetch_add(1, Ordering::SeqCst);
        let resumed = msgs.iter().any(|msg| {
            msg.role == DerivedRole::System
                && msg.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text { text }
                        if text.contains("Desktop permission rechecked")
                            && text.contains("CUA_SCREEN_RECORDING_REQUIRED"))
                })
        });
        assert_eq!(resumed, turn == 1, "only the first resumed request");
        let updated_receipt = msgs.iter().any(|msg| {
            msg.role == DerivedRole::Tool && msg.is_error && msg.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("Desktop permission rechecked"))
            })
        });
        assert_eq!(
            updated_receipt, resumed,
            "the blocked tool needs the update too"
        );
        let tools = match turn {
            0 => ["fixture_first", "fixture_await", "fixture_last"].as_slice(),
            1 => ["fixture_first", "fixture_last"].as_slice(),
            _ => return Ok(out),
        };
        out.content.clear();
        out.stream.clear();
        out.stop_reason = Some(StopReason::ToolUse);
        out.tool_calls = tools
            .iter()
            .map(|name| ToolCallSpec {
                call_id: format!("call-{turn}-{name}"),
                name: name.to_string(),
                raw_arguments: "{}".into(),
            })
            .collect();
        Ok(out)
    }
}

#[tokio::test]
async fn desktop_permission_waits_across_restart_and_deduplicates_resume() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("agent.db");
    let principal = PrincipalContext::local_desktop();
    let counters = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let counts = || {
        (
            counters[0].load(Ordering::SeqCst),
            counters[1].load(Ordering::SeqCst),
        )
    };
    let permission = Arc::new(AtomicUsize::new(0));
    for pass in 0..2 {
        let model = Arc::new(DesktopModel(AtomicUsize::new(pass)));
        let (kernel, _pm, rt, sqlite, _factory) =
            boot_stack(dir.path(), &db, model.clone(), false, "desktop", None).await;
        kernel.attach_journal_port(Arc::new(sqlite.journal()));
        kernel.attach_identity_port(Arc::new(DesktopOwner));
        rt.register_dynamic_tool_provider("fixture", Arc::new(DesktopTools(counters.clone())));
        let state = permission.clone();
        let effects = agistack_runtime::EffectStack::new();
        kernel
            .events()
            .handle(
                "agistack.cua",
                "cua.permission.check",
                Arc::new(move |env| {
                    assert_eq!(env.payload["permission"], "screen_recording");
                    let confirm = env.payload["confirm"] == true;
                    if confirm {
                        assert_eq!(env.payload["target"]["pid"], 123);
                    }
                    let ready = state.load(Ordering::SeqCst) >= if confirm { 2 } else { 1 };
                    Box::pin(async move { Ok(json!({"ready":ready})) })
                }),
                &effects,
            )
            .unwrap();
        if pass == 0 {
            let (_, r) = submit(&kernel, &principal, "first, inspect and finish").await;
            assert_eq!(r["failure"]["code"], "CUA_SCREEN_RECORDING_REQUIRED", "{r}");
            assert_eq!(counts(), (1, 0));
            assert_eq!(model.0.load(Ordering::SeqCst), 1);
            kernel.dispose().await;
            continue;
        }
        let (_, paused) = lookup(&kernel, &principal).await;
        assert!(!paused["failure"]["actions"]
            .as_array()
            .unwrap()
            .contains(&json!("resume")));
        permission.store(1, Ordering::SeqCst);
        let (_, ready) = lookup(&kernel, &principal).await;
        assert!(
            ready["failure"]["actions"]
                .as_array()
                .unwrap()
                .contains(&json!("resume")),
            "{ready}"
        );
        assert_eq!(counts(), (1, 0));
        let resume = |nonce: &str| {
            call_route(
                &kernel,
                AGENT_RUNTIME_PLUGIN_ID,
                "POST",
                "/operations/op123/review",
                BTreeMap::from([("action".into(), "resume".into())]),
                principal.clone(),
                Some(json!({
                    "session_id":"demo","expected_revision":ready["revision"],"request_id":nonce
                })),
            )
        };
        assert_eq!(resume("wrong-target").await.0, 409);
        assert_eq!(counts(), (1, 0));
        permission.store(2, Ordering::SeqCst);
        // Lose the reservation acknowledgement before the action is dispatched.
        kernel.attach_journal_port(Arc::new(LostAck {
            inner: sqlite.journal(),
            before_dispatch: true,
        }));
        assert_eq!(resume("click1").await.0, 503);
        assert_eq!(counts(), (1, 0));
        kernel.attach_journal_port(Arc::new(sqlite.journal()));
        let (a, b) = tokio::join!(resume("click1"), resume("click2"));
        assert_eq!(counts(), (1, 1), "{a:?} {b:?}");
        assert_eq!(resume("click1").await.1["status"], "completed");
        assert_eq!(counts(), (1, 1));
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn desktop_system_review_is_explicit_session_bound_and_resumes_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("agent.db");
    let principal = PrincipalContext::local_desktop();
    let counters = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let model = Arc::new(DesktopModel(AtomicUsize::new(0)));
    let (kernel, _pm, rt, sqlite, _factory) =
        boot_stack(dir.path(), &db, model.clone(), false, "desktop", None).await;
    kernel.attach_journal_port(Arc::new(sqlite.journal()));
    kernel.attach_identity_port(Arc::new(DesktopOwner));
    rt.register_dynamic_tool_provider("fixture", Arc::new(DesktopTools(counters.clone())));
    let permissions = Arc::new(AtomicUsize::new(0));
    let questions = Arc::new(AtomicUsize::new(0));
    let effects = agistack_runtime::EffectStack::new();
    let state = permissions.clone();
    kernel
        .events()
        .handle(
            "agistack.cua",
            "cua.permission.check",
            Arc::new(move |_| {
                let ready = state.load(Ordering::SeqCst) > 0;
                Box::pin(async move { Ok(json!({"ready":ready})) })
            }),
            &effects,
        )
        .unwrap();
    let requests = questions.clone();
    let state = permissions.clone();
    kernel.events().handle("agistack.cua", "cua.permission.review", Arc::new(move |env| {
        assert_eq!(env.payload["target"]["app"], "org.test.App");
        assert_eq!(env.payload["session_id"], "demo");
        let active=state.load(Ordering::SeqCst)>0;
        if env.payload["action"]=="request_system" {requests.fetch_add(1,Ordering::SeqCst);}
        Box::pin(async move {Ok(json!({"application_name":"Fixture","application_id":"org.test.App",
          "access":"view","granted":"view","revision":"a","state":if active {"allowed"} else {"system"}}))})
    }),&effects).unwrap();
    submit(&kernel, &principal, "capture").await;
    let (_, paused) = lookup(&kernel, &principal).await;
    assert_eq!(paused["desktop_review"]["state"], "system", "{paused}");
    assert_eq!(questions.load(Ordering::SeqCst), 0);
    let post = |action: &str, sid: &str, nonce: &str| {
        call_route(
            &kernel,
            AGENT_RUNTIME_PLUGIN_ID,
            "POST",
            "/operations/op123/review",
            BTreeMap::from([("action".into(), "desktop".into())]),
            principal.clone(),
            Some(
                json!({"session_id":sid,"expected_revision":paused["revision"],"request_id":nonce,
            "permission_revision":if action=="cancel_auto" {"wait:request"} else {"a"},"action":action}),
            ),
        )
    };
    assert_ne!(post("request_system", "other", "bad").await.0, 200);
    assert_ne!(post("allow", "demo", "wrong").await.0, 200);
    assert_eq!(post("request_system", "demo", "request").await.0, 200);
    assert_eq!(post("request_system", "demo", "request").await.0, 200);
    assert_eq!(questions.load(Ordering::SeqCst), 1);
    assert_eq!(post("cancel_auto", "demo", "cancel").await.0, 200);
    permissions.store(1, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    assert_eq!(counters[1].load(Ordering::SeqCst), 0);
    permissions.store(0, Ordering::SeqCst);
    assert_ne!(post("request_system", "demo", "request").await.0, 200);
    assert_eq!(post("request_system", "demo", "again").await.0, 200);
    assert_ne!(post("cancel_auto", "demo", "cancel").await.0, 200);
    assert_eq!(questions.load(Ordering::SeqCst), 2);
    permissions.store(1, Ordering::SeqCst);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while counters[1].load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(counters[0].load(Ordering::SeqCst), 1);
    assert_eq!(counters[1].load(Ordering::SeqCst), 1);
    kernel.dispose().await;
}
