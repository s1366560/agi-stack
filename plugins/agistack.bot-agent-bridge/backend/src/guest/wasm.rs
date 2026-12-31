use super::*;
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AbiJournalAppendBatch, AbiJournalPageQuery, AgiStackPlugin,
    GuestHostApi, PluginManifestV2,
};

const WRITE: &str = "agistack.agent-runtime:write";

#[agistack_plugin(AgentBridgeGuestFactory)]
#[derive(Default)]
pub struct AgentBridgeGuest;

#[async_trait(?Send)]
impl AgiStackPlugin for AgentBridgeGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }
    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }
    async fn handle_event(&self, env: EventEnvelope, host: &GuestHostApi) -> Reply {
        handle(host, env).await
    }
}

impl BridgeHost for GuestHostApi {
    async fn now(&self) -> Result<i64, PluginError> {
        self.clock_now_ms().await
    }
    async fn authorized(&self) -> Result<bool, PluginError> {
        self.check_principal_permission(WRITE).await
    }
    async fn load(&self, key: &str) -> Result<(i64, Option<AbiJournalEntry>), PluginError> {
        let revision = self.journal_load(WRITE).await?.map_or(0, |v| v.revision);
        let latest = if revision == 0 {
            None
        } else {
            self.journal_page(
                WRITE,
                AbiJournalPageQuery {
                    category: "delegation".into(),
                    item: key.into(),
                    through: revision,
                    reverse: true,
                    limit: 1,
                    ..Default::default()
                },
            )
            .await?
            .pop()
        };
        Ok((revision, latest))
    }
    async fn append(&self, expected: i64, row: AbiJournalEntry) -> Result<bool, PluginError> {
        let result = self
            .journal_compare_and_append(
                WRITE,
                AbiJournalAppendBatch {
                    expected_revision: expected,
                    body: "{}".into(),
                    append: vec![row],
                    ..Default::default()
                },
            )
            .await?;
        Ok(result.committed)
    }
    async fn request(&self, topic: &str, payload: Value) -> Reply {
        if topic == TASK {
            self.events_request(topic, payload).await
        } else {
            self.events_request_to(PROVIDER, topic, payload).await
        }
    }
    async fn publish(&self, body: Value) {
        let _ = self
            .events_publish(agistack_bot_bridge::protocol::TOPIC_BRIDGE_EVENT_V2, body)
            .await;
    }
}
