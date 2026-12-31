//! Uniform tool discovery, tool output and event delivery for the native and
//! standalone SDK adapters. All registration and calls use live scoped grants.
use crate::{EventEnvelope, PrincipalContext, RuntimeResult, ScopedHostApi};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GuestEventKind {
    Subscribe,
    Request,
    Intercept,
    PurePolicy,
}

#[async_trait]
pub trait GuestCallbacks: Send + Sync {
    async fn tool(
        &self,
        name: &str,
        args: Value,
        principal: PrincipalContext,
    ) -> RuntimeResult<Value>;
    async fn event(&self, kind: GuestEventKind, env: EventEnvelope) -> RuntimeResult<Value>;
}

/// Session delegation is a single, non-transitive hop to the management
/// endpoints. Other calls reconstruct a normal, unprivileged event caller.
pub const MANAGEMENT_DELEGATION: &str = "session:delegate:management";

pub fn guest_principal(host: &ScopedHostApi, env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin
        && host.runtime_profile() != "cloud"
        && env.caller_auth_method == "session_tool"
        && env.tenant_id == "default"
        && env
            .user_id
            .strip_prefix("session:")
            .is_some_and(|s| !s.is_empty())
        && env.topic.starts_with("tools.invoke.")
        && host
            .manifest()
            .permissions
            .required
            .iter()
            .any(|p| p == MANAGEMENT_DELEGATION)
        && host
            .require_capability(&env.tenant_id, MANAGEMENT_DELEGATION)
            .is_ok()
    {
        principal.auth_method = "session_delegate".into();
    }
    principal
}

impl ScopedHostApi {
    pub(crate) fn authorize_delegated_event(&self, env: &EventEnvelope) -> RuntimeResult<()> {
        let Some(grant) = self
            .manifest()
            .delivery
            .as_ref()
            .and_then(|d| d.delegations.get(&env.topic))
        else {
            return Ok(());
        };
        let denied = || crate::RuntimeError::PermissionDenied {
            plugin: self.plugin_id().to_owned(),
            capability: grant.permission.clone(),
            reason: "delegated event authorization failed".into(),
        };
        let p = env.to_principal();
        if env.source_plugin != grant.source
            || env.payload.get("principal").is_some()
            || !self.source_can_request(&grant.source, &p.tenant_id, &env.topic)
        {
            return Err(denied());
        }
        let origin = self
            .execution_principal()
            .filter(|caller| {
                caller.tenant_id == p.tenant_id
                    && caller.user_id == p.user_id
                    && caller.role == p.role
                    && caller.is_platform_superadmin() == p.is_platform_superadmin()
            })
            .ok_or_else(denied)?;
        self.verify_execution_identity(&origin)?;
        self.require_capability(&p.tenant_id, "storage:journal:self")?;
        self.check_provider_permission(&p, &grant.provider, &grant.permission, &grant.topic)
    }

    /// Mint a `ToolRejected` error for a standalone Wasm/process guest ONLY
    /// when the host executor has proven zero host calls (and therefore zero
    /// external side effects) occurred during this invocation.
    pub fn reject_zero_effect_guest_tool(
        &self,
        env: &EventEnvelope,
        reason: impl Into<String>,
    ) -> crate::RuntimeError {
        if self.manifest.runtime.kind == crate::PluginRuntimeKind::WasmModule
            && self.service.is_none()
        {
            env.reject_tool_proven_zero_effect(reason)
        } else {
            crate::RuntimeError::Other(reason.into())
        }
    }
}

fn bind_catalog(host: &ScopedHostApi) -> RuntimeResult<()> {
    let manifest = host.manifest();
    let owner = host.plugin_id();
    let on_tool = manifest.runtime.is_on_tool();
    let priority = if on_tool {
        manifest
            .events
            .intercepts
            .first()
            .filter(|i| i.topic == "tools.catalog" && !i.short_circuit)
            .ok_or_else(|| {
                crate::RuntimeError::Other(
                    "on_tool requires a non-short-circuit tools.catalog interceptor".into(),
                )
            })?
            .priority
    } else {
        50
    };
    let entries: Vec<_> = manifest
        .runtime
        .tools
        .iter()
        .map(|tool| {
            let (read_only, mutating, elevated) = tool.effective_risk_flags();
            let description = if on_tool {
                tool.description.clone()
            } else {
                format!("[plugin:{owner}] {}", tool.description)
            };
            json!({
                "plugin_id": owner,
                "name": tool.name,
                "description": description,
                "input_schema": tool.input_schema,
                "read_only": read_only,
                "mutating": mutating,
                "elevated": elevated,
            })
        })
        .collect();
    host.events_intercept(
        "tools.catalog",
        priority,
        Arc::new(move |mut env, next| {
            let mut tools = env
                .payload
                .get_mut("tools")
                .and_then(Value::as_array_mut)
                .map(std::mem::take)
                .unwrap_or_default();
            tools.extend_from_slice(&entries);
            env.payload["tools"] = Value::Array(tools);
            next(env)
        }),
    )
}

pub fn bind_guest(host: &ScopedHostApi, guest: Arc<dyn GuestCallbacks>) -> RuntimeResult<()> {
    let manifest = host.manifest();
    if manifest.requires_resource_rpc() {
        host.resources
            .policy
            .set(Arc::downgrade(&guest))
            .map_err(|_| crate::RuntimeError::Other("resource guest already bound".into()))?;
    }
    let on_tool = manifest.runtime.is_on_tool();
    if !manifest.runtime.tools.is_empty() {
        bind_catalog(host)?;
    }
    // on_tool handlers receive the original event, including session identity and
    // the full arguments envelope. Do not register the generic tool ABI as well.
    if !on_tool {
        for tool in &manifest.runtime.tools {
            let name = tool.name.clone();
            let handler = guest.clone();
            host.events_handle(
                format!("tools.invoke.{name}"),
                Arc::new(move |env| {
                    let handler = handler.clone();
                    let name = name.clone();
                    Box::pin(async move {
                        let principal = env.to_principal();
                        let args = env.payload.get("arguments").cloned().unwrap_or(env.payload);
                        let output = match handler.tool(&name, args, principal).await? {
                            Value::String(text) => text,
                            value => value.to_string(),
                        };
                        Ok(json!({"output": output}))
                    })
                }),
            )?;
        }
    }
    for spec in &manifest.events.subscribes {
        let handler = guest.clone();
        host.events_subscribe(
            &spec.topic,
            "*",
            Arc::new(move |env| {
                let handler = handler.clone();
                Box::pin(async move {
                    let _ = handler.event(GuestEventKind::Subscribe, env).await;
                })
            }),
        )?;
    }
    for spec in &manifest.events.handles {
        if !on_tool
            && spec
                .topic
                .strip_prefix("tools.invoke.")
                .is_some_and(|name| manifest.runtime.tools.iter().any(|tool| tool.name == name))
        {
            continue;
        }
        if host
            .require_capability(
                host.scope().tenant_id().unwrap_or("*"),
                &format!("event:handle:{}", spec.topic),
            )
            .is_err()
        {
            continue;
        }
        let handler = guest.clone();
        let caller = host.clone();
        // These platform hooks form a chain. A local target must fall through
        // to the next provider instead of consuming the event with JSON null.
        if manifest.delivery.is_some()
            && matches!(
                spec.topic.as_str(),
                "agent.execution.dispatch" | "agent.execution.control"
            )
        {
            host.events_handle_bail(
                &spec.topic,
                50,
                Arc::new(move |env| {
                    let handler = handler.clone();
                    let check = caller.authorize_delegated_event(&env);
                    Box::pin(async move {
                        check?;
                        let value = handler.event(GuestEventKind::Request, env).await?;
                        Ok((!value.is_null()).then_some(value))
                    })
                }),
            )?;
            continue;
        }
        host.events_handle(
            &spec.topic,
            Arc::new(move |env| {
                let handler = handler.clone();
                let check = caller.authorize_delegated_event(&env);
                Box::pin(async move {
                    check?;
                    handler.event(GuestEventKind::Request, env).await
                })
            }),
        )?;
    }
    for spec in &manifest.events.intercepts {
        if spec.topic == "tools.catalog" && !manifest.runtime.tools.is_empty() {
            continue;
        }
        let handler = guest.clone();
        let phase = spec.phase;
        host.events_intercept(
            &spec.topic,
            spec.priority,
            Arc::new(move |mut env, next| {
                let handler = handler.clone();
                Box::pin(async move {
                    if phase == crate::InterceptPhase::Post {
                        let downstream = next(env.clone()).await?;
                        env.payload = downstream;
                        let res = handler
                            .event(GuestEventKind::Intercept, env.clone())
                            .await?;
                        if res.is_null() {
                            return Ok(env.payload);
                        }
                        if let Some(obj) = res.as_object() {
                            if let Some(next_payload) =
                                obj.get("result").or_else(|| obj.get("payload"))
                            {
                                return Ok(next_payload.clone());
                            }
                        }
                        return Ok(res);
                    }
                    let res = handler
                        .event(GuestEventKind::Intercept, env.clone())
                        .await?;
                    if res.is_null() {
                        return next(env).await;
                    }
                    if let Some(obj) = res.as_object() {
                        if obj
                            .get("short_circuit")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            return Ok(obj
                                .get("result")
                                .or_else(|| obj.get("payload"))
                                .cloned()
                                .unwrap_or(Value::Null));
                        }
                        if let Some(next_payload) = obj.get("payload") {
                            env.payload = next_payload.clone();
                            return next(env).await;
                        }
                    }
                    env.payload = res;
                    next(env).await
                })
            }),
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EventInterceptSpec, HostKernel, InterceptPhase, PluginManifestV2, PluginRuntimeKind,
        ZeroPrivilegePlugin,
    };
    use std::sync::Mutex;

    struct PostGuest {
        seen_reject: Arc<Mutex<Vec<bool>>>,
    }

    #[async_trait]
    impl GuestCallbacks for PostGuest {
        async fn tool(
            &self,
            _name: &str,
            _args: Value,
            _principal: PrincipalContext,
        ) -> RuntimeResult<Value> {
            Ok(Value::Null)
        }

        async fn event(&self, _kind: GuestEventKind, env: EventEnvelope) -> RuntimeResult<Value> {
            let rejected = env
                .payload
                .get("reject")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            self.seen_reject.lock().unwrap().push(rejected);
            let mut out = env.payload;
            out["post_seen_reject"] = json!(rejected);
            Ok(out)
        }
    }

    struct WrapperPlugin {
        manifest: PluginManifestV2,
        guest: Arc<dyn GuestCallbacks>,
    }

    #[async_trait]
    impl ZeroPrivilegePlugin for WrapperPlugin {
        fn manifest(&self) -> PluginManifestV2 {
            self.manifest.clone()
        }

        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            bind_guest(host, Arc::clone(&self.guest))
        }
    }

    struct DownstreamRejector;

    #[async_trait]
    impl ZeroPrivilegePlugin for DownstreamRejector {
        fn manifest(&self) -> PluginManifestV2 {
            let mut m = PluginManifestV2::new(
                "demo.rejector",
                "Rejector",
                "0.1.0",
                PluginRuntimeKind::NativeModule,
            );
            m.permissions.required = vec!["event:intercept:agent.pre_step".into()];
            m.events.intercepts.push(EventInterceptSpec {
                short_circuit: false,
                phase: InterceptPhase::Pre,
                topic: "agent.pre_step".into(),
                priority: 50,
                description: "reject downstream".into(),
            });
            m
        }

        async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
            host.events_intercept(
                "agent.pre_step",
                50,
                Arc::new(|mut env, next| {
                    Box::pin(async move {
                        env.payload["reject"] = json!(true);
                        next(env).await
                    })
                }),
            )
        }
    }

    #[test]
    fn post_phase_interceptor_runs_after_downstream_and_sees_reject() {
        futures::executor::block_on(async {
            let kernel = HostKernel::new("desktop");
            let seen = Arc::new(Mutex::new(Vec::new()));
            let mut m = PluginManifestV2::new(
                "demo.post",
                "Post",
                "0.1.0",
                PluginRuntimeKind::NativeModule,
            );
            m.permissions.required = vec!["event:intercept:agent.pre_step".into()];
            m.events.intercepts.push(EventInterceptSpec {
                short_circuit: false,
                phase: InterceptPhase::Post,
                topic: "agent.pre_step".into(),
                priority: 10,
                description: "post hook".into(),
            });
            kernel
                .mount_plugin(
                    Arc::new(WrapperPlugin {
                        manifest: m,
                        guest: Arc::new(PostGuest {
                            seen_reject: Arc::clone(&seen),
                        }),
                    }),
                    None,
                    None,
                )
                .await
                .unwrap();
            kernel
                .mount_plugin(Arc::new(DownstreamRejector), None, None)
                .await
                .unwrap();
            let res = kernel
                .events()
                .run_intercept(
                    EventEnvelope::new(
                        "agent.pre_step",
                        "agistack.agent-runtime",
                        &PrincipalContext::local_desktop(),
                        json!({ "reject": false }),
                    ),
                    Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
                )
                .await
                .unwrap();
            assert_eq!(res["reject"], true);
            assert_eq!(res["post_seen_reject"], true);
            assert_eq!(*seen.lock().unwrap(), vec![true]);
        });
    }
}
