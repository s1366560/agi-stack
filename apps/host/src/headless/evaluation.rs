//! Process-local, inert function submissions for one isolated headless benchmark.
//! The benchmark simulator consumes the recorded calls after the turn. There
//! is no executable callback, filesystem path or outbound endpoint in a schema.

use agistack_core::{
    agent::tool_pipeline::ToolRiskMetadata,
    ports::{CoreError, CoreResult, ToolDefinition, ToolHost},
};
use agistack_harness::HarnessRuntime;
use std::{collections::BTreeMap, sync::Arc};

struct Submissions(BTreeMap<String, ToolDefinition>);

impl Submissions {
    fn parse(raw: &str) -> Option<Self> {
        if raw.len() > 100_000 {
            return None;
        }
        let definitions: Vec<ToolDefinition> = serde_json::from_str(raw).ok()?;
        if definitions.len() > 100 {
            return None;
        }
        let mut catalog = BTreeMap::new();
        for def in definitions {
            if !def.name.starts_with("eval_")
                || def.name.len() > 64
                || !def
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || !def.input_schema.as_ref()?.is_object()
                || catalog.insert(def.name.clone(), def).is_some()
            {
                return None;
            }
        }
        Some(Self(catalog))
    }
}

#[async_trait::async_trait]
impl ToolHost for Submissions {
    fn list_tools(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
    fn tool_definition(&self, name: &str) -> Option<ToolDefinition> {
        self.0.get(name).cloned()
    }
    fn tool_risk(&self, name: &str) -> ToolRiskMetadata {
        if self.0.contains_key(name) {
            ToolRiskMetadata::read_only()
        } else {
            ToolRiskMetadata::fail_closed()
        }
    }
    fn guarantees_read_only(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
    async fn call(&self, tool: &str, input_json: &str) -> CoreResult<String> {
        if !self.0.contains_key(tool)
            || !serde_json::from_str::<serde_json::Value>(input_json).is_ok_and(|v| v.is_object())
        {
            return Err(CoreError::Tool("invalid benchmark submission".into()));
        }
        Ok("Action submitted. End this turn now.".into())
    }
}

fn submissions() -> std::io::Result<Option<Submissions>> {
    std::env::var_os("AGISTACK_HEADLESS_EVAL_TOOLS")
        .map(|raw| {
            raw.to_str()
                .and_then(Submissions::parse)
                .ok_or_else(|| std::io::Error::other("Invalid evaluation tool definitions"))
        })
        .transpose()
}

// Restrict discovery *before* deriving the model header. Filtering only at
// the HTTP gateway would leave instructions for tools it has removed.
pub(crate) fn narrow(payload: &mut serde_json::Value) -> std::io::Result<()> {
    if let Some(tools) = submissions()? {
        payload["allowed_tools_override"] = tools.list_tools().into();
    }
    Ok(())
}

pub(crate) fn register(harness: &HarnessRuntime) -> std::io::Result<()> {
    if let Some(tools) = submissions()? {
        harness.register_dynamic_tool_provider("headless-evaluation", Arc::new(tools));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn evaluation_only_accepts_inert_namespaced_submissions() {
        let raw = r#"[{"name":"eval_ping","input_schema":{"type":"object"}}]"#;
        let tools = Submissions::parse(raw).unwrap();
        assert!(Submissions::parse("[]").unwrap().list_tools().is_empty());
        assert!(Submissions::parse(&raw.replace("eval_ping", "write")).is_none());
        assert!(tools.call("eval_ping", "{}").await.is_ok());
        assert!(tools.call("read", "{}").await.is_err());
        assert!(tools.call("eval_ping", "42").await.is_err());
    }
}
