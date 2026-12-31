use super::*;
use futures::FutureExt;
pub(super) struct Providers {
    pub host: GuestHostApi,
    pub caller: Caller,
    pub worker: bool,
}
impl Providers {
    pub fn principal(&self, c: &Caller) -> Result<(), String> {
        if self.caller.owner != c.owner
            || !crate::policy::same_actor(&c.auth, &self.caller.auth)
            || c.auth["user_id"] != self.caller.owner.user
            || c.auth["tenant_id"] != self.caller.owner.tenant
        {
            return Err("owner mismatch".into());
        }
        Ok(())
    }
    pub(super) async fn capabilities(&self, c: &Caller) -> BotCapabilities {
        let catalog = self
            .request(c, "tools.catalog", json!({}))
            .await
            .unwrap_or_default();
        let mut endpoints = None;
        let mut targets = Vec::new();
        for topic in ["bot.agent.v1", "bot.acp.v1"] {
            if let Ok(v) = self.request(c, topic, json!({"action":"list"})).await {
                if topic == "bot.acp.v1" {
                    endpoints = serde_json::from_value(v["endpoints"].clone()).ok();
                }
                targets.extend(
                    v["targets"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| t.as_str().map(String::from)),
                );
            }
        }
        let models = self
            .request(c, bot_ports::MODELS, json!({}))
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok());
        BotCapabilities {
            batch_model_patch: Some(true),
            system_folders: catalog["system_folders"].as_bool(),
            endpoints,
            models,
            targets,
            root: catalog["root"].as_str().unwrap_or_default().into(),
            tools: catalog["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(String::from))
                .collect(),
        }
    }
}
#[async_trait]
impl Ports for Providers {
    fn is_current(&self) -> bool {
        self.host
            .events_request("host.journal_worker", json!({"op":"current"}))
            .now_or_never()
            .and_then(Result::ok)
            == Some(json!(true))
    }
    async fn route(&self, c: &Caller, conversation: &str) -> Result<(String, String), String> {
        self.principal(c)?;
        let value = crate::policy::process("bot.receive", json!({"conversation_id":conversation}))?;
        serde_json::from_value(value).map_err(|_| "invalid conversation".into())
    }
    async fn decision_policy(
        &self,
        c: &Caller,
        observe: bool,
        direct: bool,
        report: bool,
    ) -> Result<(String, Value), String> {
        self.principal(c)?;
        let value = crate::policy::process(
            "bot.execute",
            json!({"observe":observe,"direct":direct,"report":report}),
        )?;
        let (system, contract): (String, Value) =
            serde_json::from_value(value).map_err(|_| "invalid Bot policy")?;
        if contract != agistack_bot_contracts::decisions::contract(observe, direct)
            || system.is_empty()
            || system.len() > 4096
        {
            return Err("invalid Bot policy".into());
        }
        Ok((system, contract))
    }
    async fn delegation_topic(&self, c: &Caller, target: &str) -> Result<String, String> {
        self.principal(c)?;
        let value = crate::policy::process("bot.route", json!({"target":target}))?;
        serde_json::from_value(value).map_err(|_| "invalid Bot transport".into())
    }
    async fn metering_binding(
        &self,
        c: &Caller,
        provider: &str,
        model: &str,
    ) -> Result<MeteringBinding, String> {
        let snapshot = self
            .request(
                c,
                bot_ports::MODELS,
                json!({"metering":true,"provider":provider,"model":model}),
            )
            .await?;
        let field = |key: &str| {
            snapshot[key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "Model unavailable".to_string())
        };
        let limit = |key: &str| {
            snapshot["limits"][key]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
        };
        Ok(MeteringBinding {
            provider: field("provider")?,
            model: field("model")?,
            context_limit: limit("context"),
            input_limit: limit("input"),
            output_limit: limit("output"),
        })
    }

    fn authorized(&self, c: &Caller, topic: &str) -> bool {
        self.principal(c).is_ok()
            && (topic.is_empty() || bot_ports::provider(&self.host, topic)["authorized"] == true)
    }
    fn ready(&self, c: &Caller, topic: &str) -> bool {
        self.principal(c).is_ok() && bot_ports::provider(&self.host, topic)["provider"].is_string()
    }
    async fn changed(&self, c: &Caller, revision: i64) {
        if self.principal(c).is_ok() {
            let payload = json!({"version":VERSION,"revision":revision});
            for topic in ["bot.v1.changed", TOPIC_BOT_CHANGED_V2] {
                let _ = self.host.events_publish(topic, payload.clone()).await;
            }
        }
    }
    async fn resolve_folder(&self, c: &Caller, path: &str) -> Option<String> {
        self.principal(c).ok()?;
        if let Ok(v) = bot_ports::tool(
            &self.host,
            "folder",
            json!({"workspace":path,"resolve_only":true}),
        )
        .await
        {
            if let Some(path) = v["path"].as_str().filter(|s| !s.trim().is_empty()) {
                return Some(path.to_owned());
            }
        }
        let v = self
            .request(c, "tools.catalog", json!({"workspace":path}))
            .await
            .ok()?;
        v["root"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
    }
    async fn request(&self, c: &Caller, topic: &str, input: Value) -> Result<Value, String> {
        self.principal(c)?;
        match topic {
            bot_ports::GENERATE | bot_ports::MODELS | bot_ports::REFERENCE | "bot.agent.v1" => {
                let access = bot_ports::provider(&self.host, topic);
                if access["authorized"] != true {
                    return Err("provider access denied".into());
                }
                let owner = access["provider"].as_str().ok_or("provider unavailable")?;
                if topic == bot_ports::GENERATE {
                    return self.generate(owner, input).await;
                }
                self.host
                    .events_request_to(owner, topic, input)
                    .await
                    .map_err(|e| e.message)
            }
            "tools.invoke" | "bot.acp.v1" if self.worker => self.call_worker(topic, input).await,
            "workspace.snapshot" | "tools.catalog" | "tools.inventory" | "tools.invoke"
            | "bot.acp.v1" | "acp.preview" => bot_ports::tool(&self.host, topic, input).await,
            _ => Err("unknown Bot operation".into()),
        }
    }
}

impl Providers {
    async fn call_worker(&self, topic: &str, input: Value) -> Result<Value, String> {
        let mut request = json!({"op":"worker_start","request":{"op":topic,"input":input}});
        loop {
            let mut reply = self
                .host
                .events_request("host.tool_access", request)
                .await
                .map_err(|_| format!("Provider unavailable or permission denied for {topic}"))?;
            if reply["pending"] != true {
                return reply
                    .get_mut("reply")
                    .map(Value::take)
                    .ok_or_else(|| "Missing provider reply".into());
            }
            agistack_bot_runtime::check_worker_lease().await?;
            request = json!({"op":"worker_poll"});
        }
    }

    async fn generate(&self, owner: &str, input: Value) -> Result<Value, String> {
        let context = self
            .host
            .events_request("host.journal_worker", json!({"op":"context"}))
            .await
            .map_err(|_| "worker unavailable")?;
        let task = context["seed"].as_str().ok_or("missing worker context")?;
        let request = |op: &str| {
            self.host
                .events_request("host.task", json!({"op":op,"task_id":task}))
        };
        let mut result = self
            .host
            .events_request(
                "host.task",
                json!({
                    "op":"request_start","task_id":task,"target_plugin_id":owner,
                    "topic":bot_ports::GENERATE,"payload":input,"timeout_ms":125000
                }),
            )
            .await
            .map_err(|e| e.message)?;
        let mut delay = 20;
        while result["status"] == "running" {
            self.host
                .events_request("host.journal_worker", json!({"op":"sleep","wait_ms":delay}))
                .await
                .map_err(|_| "worker unavailable")?;
            delay = (delay * 2).min(1400);
            if let Err(e) = agistack_bot_runtime::check_worker_lease().await {
                let _ = request("cancel").await;
                return Err(e);
            }
            result = request("request_poll").await.map_err(|e| e.message)?;
        }
        let _ = request("request_ack").await;
        if result["status"] == "completed" {
            Ok(result["reply"].take())
        } else {
            Err("Model unavailable".into())
        }
    }
}
