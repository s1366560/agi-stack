//! No schedule is created or executed by this endpoint. Probing never contacts the model.
use super::{Arc, HarnessResources, RuntimeError, RuntimeResult, ScopedHostApi};
use serde_json::json;

const TITLE_TOPIC: &str = "agent.command.suggest_schedule_title";

impl HarnessResources {
    pub(super) fn register_schedule_title(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        if !host
            .manifest()
            .events
            .handles
            .iter()
            .any(|h| h.topic == TITLE_TOPIC)
        {
            return Ok(());
        }
        let harness = self.harness.clone();
        let api = host.clone();
        let result = host.events_handle(
            TITLE_TOPIC,
            Arc::new(move |env| {
                let rt = harness.clone();
                let scoped = api.clone();
                Box::pin(async move {
                    if env.source_plugin != "agistack.orchestration"
                        || env.payload.get("principal").is_some()
                    {
                        return Err(RuntimeError::Other("unauthorized caller".into()));
                    }
                    let mut caller = env.to_principal();
                    if env.caller_auth_method == "session_tool" {
                        if env.caller_superadmin
                            || env.caller_role != "member"
                            || !env
                                .user_id
                                .strip_prefix("session:")
                                .is_some_and(|s| !s.is_empty())
                        {
                            return Err(RuntimeError::Other("unauthorized caller".into()));
                        }
                        caller.auth_method = "session_tool".into();
                    }
                    scoped.check_principal_permission(&caller, "agistack.orchestration:write")?;
                    scoped.check_principal_permission(&caller, "agistack.agent-runtime:write")?;
                    scoped.require_capability(&caller.tenant_id, "llm:use")?;
                    let available = rt
                        .execution_model_metadata()
                        .is_some_and(|m| m.llm_intelligence);
                    if env.payload["probe"] == true {
                        return Ok(json!({"available":available}));
                    }
                    let prompt = env.payload["prompt"].as_str().unwrap_or_default();
                    let locale = env.payload["locale"].as_str().unwrap_or("en");
                    if !available || prompt.trim().is_empty() {
                        return Err(RuntimeError::Other("title unavailable".into()));
                    }
                    // Only the locale crosses the policy boundary. Preserve the caller's
                    // exact instruction, structured tool and output limits in the driver.
                    let task = if scoped.manifest().delivery.is_some() {
                        let answer = scoped
                            .resource_policy(
                                &caller,
                                "agent.schedule_title",
                                json!({"locale":locale}),
                            )
                            .await?;
                        answer
                            .as_str()
                            .ok_or_else(|| RuntimeError::Other("invalid title instruction".into()))?
                            .to_owned()
                    } else {
                        #[cfg(any(feature = "legacy-services", test))]
                        {
                            crate::legacy_policy::schedule_title(locale).to_owned()
                        }
                        #[cfg(not(any(feature = "legacy-services", test)))]
                        return Err(RuntimeError::Other("title policy unavailable".into()));
                    };
                    scoped.check_principal_permission(&caller, "agistack.orchestration:write")?;
                    scoped.check_principal_permission(&caller, "agistack.agent-runtime:write")?;
                    scoped.require_capability(&caller.tenant_id, "llm:use")?;
                    let title = rt
                        .suggest_schedule_title(prompt, &task)
                        .await
                        .ok_or_else(|| RuntimeError::Other("title unavailable".into()))?;
                    scoped.check_principal_permission(&caller, "agistack.orchestration:write")?;
                    scoped.check_principal_permission(&caller, "agistack.agent-runtime:write")?;
                    scoped.require_capability(&caller.tenant_id, "llm:use")?;
                    Ok(json!({"title":title}))
                })
            }),
        );
        match result {
            Err(RuntimeError::PermissionDenied { capability, .. })
                if capability == format!("event:handle:{TITLE_TOPIC}") =>
            {
                Ok(())
            }
            other => other,
        }
    }
}
