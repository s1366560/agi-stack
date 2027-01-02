use super::*;
use crate::plugin::llm_secrets::resolve_provider_config_for_probe_via_host;
use agistack_core::{
    agent::{
        loop_driver::{ModelStepOutput, ModelStepRequest, SurfaceModelPort},
        session::{ContentBlock, DerivedModelMessage, DerivedRole},
    },
    ports::{CoreError, CoreResult},
};
use agistack_llm::{policy::ModelPolicy, ModelTargetMeta};
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone)]
struct Generation(&'static str);

#[async_trait::async_trait]
impl ModelPolicy for Generation {
    async fn apply(&self, operation: &str, input: Value) -> CoreResult<Value> {
        assert_eq!(operation, "model.defaults");
        assert_eq!(input[0]["id"], "deepseek");
        assert!(!input.to_string().contains("private-test-input"));
        assert!(!input.to_string().contains("https://"));
        Ok(json!([[self.0]]))
    }
}

#[async_trait::async_trait]
impl ProviderKeys for Generation {
    async fn provider_key(&self, _: &str) -> Option<String> {
        panic!("a supplied credential must not read the vault")
    }
    fn decision_policy(&self) -> Option<Arc<dyn ModelPolicy>> {
        Some(Arc::new(self.clone()))
    }
}

#[tokio::test]
async fn policy_selection_applies_to_config_and_rollback_but_never_overrides_pins() {
    let catalog = ModelsDevCatalog::builtin();
    let resolve = async |choice: &'static str, pinned: &str| {
        resolve_provider_config_for_probe_via_host(
            &Generation(choice),
            "deepseek",
            pinned,
            None,
            Some("private-test-input"),
            &catalog,
            false,
        )
        .await
    };
    for id in ["deepseek-chat", "deepseek-v4-pro", "deepseek-chat"] {
        let (cfg, _, selected, _) = resolve(id, "").await.unwrap();
        assert_eq!(selected, id);
        assert_eq!(cfg.default_model, id);
    }
    assert!(resolve("invented", "").await.is_err());
    let (cfg, _, _, _) = resolve("invented", "deepseek-flash").await.unwrap();
    assert_eq!(cfg.default_model, "deepseek-flash");
}

struct Router;

#[async_trait::async_trait]
impl SurfaceModelPort for Router {
    async fn generate_step(
        &self,
        header: &EpochHeader,
        messages: &[DerivedModelMessage],
    ) -> CoreResult<ModelStepOutput> {
        assert_eq!(header.model, "router");
        assert_eq!(header.max_tokens, Some(81));
        let text = serde_json::to_string(messages).unwrap();
        assert!(text.contains("signed-system"));
        assert!(text.contains("selected-targets"));
        assert!(text.contains("question"));
        assert!(text.contains("abc"));
        assert!(!text.contains("abcd"));
        assert!(!text.contains("excluded"));
        Err(CoreError::Llm("offline".into()))
    }
}

fn targets() -> Vec<ModelTarget> {
    ["fallback", "router", "excluded"]
        .into_iter()
        .map(|v| ModelTarget {
            meta: ModelTargetMeta {
                id: v.into(),
                provider: v.into(),
                model: v.into(),
                description: v.into(),
                supports_tools: true,
                supports_vision: false,
                max_context_tokens: 1000,
            },
            port: Arc::new(Router),
        })
        .collect()
}

fn plan() -> RouterPlan {
    serde_json::from_value(json!({
        "targets":[1,0],"router":1,"fallback":0,"max_tokens":81,
        "prompt":{"system":"signed-system","tool_description":"route",
                  "targets_label":"selected-targets","message_label":"question","snippet_chars":3},
    }))
    .unwrap()
}

#[tokio::test]
async fn broker_executes_only_selected_targets_and_the_package_router_and_fallback() {
    let broker = bind(targets(), plan()).unwrap();
    assert_eq!(broker.targets().len(), 2);
    let req = ModelStepRequest {
        header: &EpochHeader {
            provider: "auto".into(),
            model: "auto-broker".into(),
            reasoning_effort: None,
            max_tokens: None,
            tool_names: vec![],
        },
        messages: &[DerivedModelMessage {
            seq: 0,
            role: DerivedRole::User,
            content: vec![ContentBlock::Text {
                text: "abcd".into(),
            }],
            tool_calls: vec![],
            call_id: None,
            is_error: false,
        }],
        tools: &[],
        cache_hints: vec![],
        turn: 1,
        step: 1,
    };
    let (chosen, record) = broker.select_target(&req).await.unwrap();
    assert_eq!(chosen.meta.id, "fallback");
    assert!(record.rationale.contains("offline"));
}

#[test]
fn reject_invalid_selections_budgets_and_binding_indexes() {
    let catalog = ModelsDevCatalog::builtin();
    let row = project("deepseek", catalog.provider("deepseek"));
    let both = ["deepseek-chat".into(), "deepseek-flash".into()];
    assert!(valid_selection(&row, &both, true));
    assert!(!valid_selection(&row, &both, false));
    assert!(!valid_selection(
        &row,
        &[both[0].clone(), both[0].clone()],
        true
    ));
    for targets_idx in [vec![0], vec![1], vec![1, 0, 0], vec![1, 0, 3]] {
        let mut bad = plan();
        bad.targets = targets_idx;
        assert!(bind(targets(), bad).is_err());
    }
    let mut bad = plan();
    bad.max_tokens = u32::MAX;
    assert!(bind(targets(), bad).is_err());
    let mut bad = plan();
    bad.prompt.snippet_chars = usize::MAX;
    assert!(bind(targets(), bad).is_err());
}

#[tokio::test]
async fn probe_can_only_reorder_public_catalog_rows() {
    #[derive(Clone, Debug)]
    struct Discovery(Value);

    #[async_trait::async_trait]
    impl ModelPolicy for Discovery {
        async fn apply(&self, op: &str, evidence: Value) -> CoreResult<Value> {
            assert_eq!(op, "model.probe");
            assert_eq!(evidence["status"], 405);
            assert!(evidence["models"].as_array().unwrap().iter().all(|m| m
                .as_object()
                .unwrap()
                .len()
                == 2
                && m["id"].is_string()
                && m["chat"].is_boolean()));
            Ok(self.0.clone())
        }
    }
    #[async_trait::async_trait]
    impl ProviderKeys for Discovery {
        async fn provider_key(&self, _: &str) -> Option<String> {
            panic!("an offline catalog decision cannot consult provider keys")
        }
        fn decision_policy(&self) -> Option<Arc<dyn ModelPolicy>> {
            Some(Arc::new(self.clone()))
        }
    }

    let catalog = ModelsDevCatalog::builtin();
    let provider = catalog.provider("deepseek").unwrap();
    let first: Vec<_> = provider
        .models
        .values()
        .take(2)
        .map(|row| row.id.clone())
        .collect();
    assert_eq!(first.len(), 2);
    let choose = async |rows: Value| {
        probe(
            &Discovery(json!({"rows":rows,"fallback":true})),
            Some(provider),
            Some(405),
            &[],
        )
        .await
    };
    assert_eq!(
        choose(json!([1, 0])).await.unwrap(),
        (vec![first[1].clone(), first[0].clone()], true)
    );
    assert_eq!(choose(json!([])).await.unwrap(), (vec![], false));
    for invalid in [
        json!([0, 0]),
        json!([provider.models.len()]),
        json!(["invented"]),
    ] {
        assert!(choose(invalid).await.is_err());
    }
}

#[tokio::test]
async fn live_probe_preserves_row_identity_but_never_projects_private_identifiers() {
    #[derive(Clone, Debug)]
    struct Live(Value);
    #[async_trait::async_trait]
    impl ModelPolicy for Live {
        async fn apply(&self, op: &str, input: Value) -> CoreResult<Value> {
            assert_eq!(op, "model.probe");
            assert_eq!(input["live"], true);
            let rows = input["models"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[1], rows[2]);
            assert!(rows[0]["id"].as_str() > rows[1]["id"].as_str());
            assert!(!input.to_string().contains("private"));
            Ok(json!({"rows":self.0,"fallback":true}))
        }
    }
    #[async_trait::async_trait]
    impl ProviderKeys for Live {
        async fn provider_key(&self, _: &str) -> Option<String> {
            panic!("a completed probe cannot consult credentials")
        }
        fn decision_policy(&self) -> Option<Arc<dyn ModelPolicy>> {
            Some(Arc::new(self.clone()))
        }
    }
    let live = ["private-z", "private-a", "private-a"].map(str::to_owned);
    let choose = async |rows: Value| probe(&Live(rows), None, None, &live).await;
    assert_eq!(
        choose(json!([0])).await.unwrap(),
        (vec![live[0].clone()], false)
    );
    assert_eq!(
        choose(json!([2, 0])).await.unwrap(),
        (vec![live[2].clone(), live[0].clone()], false)
    );
    assert_eq!(choose(json!([])).await.unwrap(), (vec![], false));
    assert!(choose(json!([1, 1])).await.is_err());
    assert!(choose(json!([3])).await.is_err());
}
