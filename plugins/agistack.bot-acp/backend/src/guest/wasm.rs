use super::*;
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AbiJournalAppendBatch, AbiJournalPageQuery, AgiStackPlugin,
    GuestHostApi, PluginManifestV2,
};

const WRITE: &str = "agistack.bot-acp:use";

#[agistack_plugin(AcpBridgeGuestFactory)]
#[derive(Default)]
pub struct AcpBridgeGuest;

#[async_trait(?Send)]
impl AgiStackPlugin for AcpBridgeGuest {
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
    async fn authorized_revision(&self) -> Result<i64, PluginError> {
        Ok(self.journal_load(WRITE).await?.map_or(0, |v| v.revision))
    }
    async fn latest(
        &self,
        key: &str,
        through: i64,
    ) -> Result<Option<AbiJournalEntry>, PluginError> {
        Ok(self
            .journal_page(
                WRITE,
                AbiJournalPageQuery {
                    category: "delegation".into(),
                    item: key.into(),
                    through,
                    reverse: true,
                    limit: 1,
                    ..Default::default()
                },
            )
            .await?
            .pop())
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
    async fn port(&self, value: Value) -> Reply {
        self.events_request(DUPLEX, value).await
    }
    async fn publish(&self, body: Value) {
        let _ = self
            .events_publish(agistack_bot_bridge::protocol::TOPIC_BRIDGE_EVENT_V2, body)
            .await;
    }
}
