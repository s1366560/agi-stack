//! Package-owned routing, durable scheduler and conversation policy.
//! Resource calls use only the Host's authenticated invocation principal.
use agistack_bot_protocol::{
    BotCapabilities, BotDomainEvent, BotMemoryScope, BotMessage, BotUsageRange,
    TOPIC_BOT_CHANGED_V2, TOPIC_BRIDGE_EVENT_V2, VERSION,
};
use agistack_bot_runtime::{Caller, Invocation, MeteringBinding, Ports, Runtime};
use agistack_plugin_sdk::{
    agistack_plugin, async_trait, AgiStackPlugin, CallContext, EventEnvelope, GuestHostApi,
    PluginError, PluginHttpRequest, PluginHttpResponse, PluginManifestV2,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

mod bot_ports;
mod legacy;
mod providers;
#[path = "plugin/routes.rs"]
mod routes;
use providers::Providers;

const TICK: &str = "bot.worker.tick.v1";

#[agistack_plugin(BotGuestFactory)]
#[derive(Default)]
pub struct BotGuest;

async fn begin(
    host: &GuestHostApi,
    worker: bool,
) -> Result<(Runtime, Arc<Providers>, Invocation), String> {
    Runtime::begin(host, |caller| Providers {
        host: host.clone(),
        worker,
        caller,
    })
    .await
}

#[async_trait(?Send)]
impl AgiStackPlugin for BotGuest {
    fn manifest() -> PluginManifestV2 {
        Self::build_manifest()
    }
    async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
        Ok(())
    }
    async fn handle_event(
        &self,
        env: EventEnvelope,
        host: &GuestHostApi,
    ) -> Result<Value, PluginError> {
        if env.topic == "host.plugin.activated" {
            return Ok(Value::Null);
        }
        let worker = env.topic == TICK && env.source_plugin == "agistack.bot";
        if !worker && env.topic != TOPIC_BRIDGE_EVENT_V2 {
            return Err(PluginError::new(
                "unauthorized",
                "private worker event required",
            ));
        }
        let error = |message: String| PluginError::new("bot", message);
        let (rt, ports, _guard) = begin(host, worker).await.map_err(error)?;
        let c = &ports.caller;
        if c.owner.tenant != env.tenant_id || c.owner.user != env.user_id {
            return Err(error("owner mismatch".into()));
        }
        if worker {
            match rt
                .tick(
                    c,
                    env.payload["reserved"] == true,
                    env.payload["starting"] == true,
                )
                .await
            {
                Ok(()) => return Ok(json!(true)),
                Err(message) if message == "no work" => return Ok(json!(false)),
                Err(message) => return Err(error(message)),
            }
        }
        let (topic, prefix) = match env.source_plugin.as_str() {
            "agistack.bot-agent-bridge" => ("bot.agent.v1", "agent:"),
            "agistack.bot-acp" => ("bot.acp.v1", "acp:"),
            _ => return Err(error("unauthorized event source".into())),
        };
        let event: BotDomainEvent = serde_json::from_value(env.payload)
            .map_err(|_| error("invalid bridge event".into()))?;
        if event.source != topic || !event.target.starts_with(prefix) {
            return Err(error("bridge event source mismatch".into()));
        }
        if rt
            .ingest_bridge_event(&c.owner, event)
            .await
            .map_err(error)?
        {
            if let Ok(status) = rt.status(&c.owner).await {
                ports.changed(c, status.revision).await;
            }
        }
        Ok(Value::Null)
    }

    async fn handle_route(
        &self,
        req: PluginHttpRequest,
        host: &GuestHostApi,
    ) -> Result<PluginHttpResponse, PluginError> {
        let mut reply = match begin(host, false).await {
            Ok((rt, ports, _guard))
                if req.principal.user_id == ports.caller.owner.user
                    && req.principal.tenant_id == ports.caller.owner.tenant =>
            {
                routes::handle(&rt, &ports, req)
                    .await
                    .unwrap_or_else(|e| routes::failure_response(&e))
            }
            Ok(_) => routes::failure_response("Bot access denied"),
            Err(e) => routes::failure_response(&e),
        };
        reply
            .headers
            .insert("cache-control".into(), "no-store".into());
        Ok(reply)
    }
}

trait JsonRequest {
    fn json_body<T: DeserializeOwned>(&self) -> Result<T, String>;
}
impl JsonRequest for PluginHttpRequest {
    fn json_body<T: DeserializeOwned>(&self) -> Result<T, String> {
        serde_json::from_slice(&self.body).map_err(|_| "invalid request".into())
    }
}
trait JsonResponse {
    fn json<T: Serialize>(status: u16, value: &T) -> Self;
    fn ok_json<T: Serialize>(value: &T) -> Self
    where
        Self: Sized,
    {
        Self::json(200, value)
    }
}
impl JsonResponse for PluginHttpResponse {
    fn json<T: Serialize>(status: u16, value: &T) -> Self {
        Self {
            status,
            headers: [("content-type".into(), "application/json".into())].into(),
            body: serde_json::to_vec(value).unwrap_or_default(),
        }
    }
}
