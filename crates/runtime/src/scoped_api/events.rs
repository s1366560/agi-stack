//! Event operations use the mount's scope, never the caller's payload.
use super::*;
use crate::event_bus::{EventBailHandler, Registration, SubscriptionOptions};
use crate::{topic_matches, DispatchMode, PLUGIN_SCHEMA_VERSION_V2};

impl ScopedHostApi {
    pub fn on_execution_end(&self, callback: impl FnOnce() + Send + 'static) -> RuntimeResult<()> {
        self.kernel.events().on_execution_end(callback)
    }

    pub fn execution_principal(&self) -> Option<PrincipalContext> {
        self.kernel.events().execution_principal()
    }

    pub fn execution_identity(&self) -> Option<crate::event_bus::ExecutionIdentity> {
        self.kernel.events().execution_identity()
    }

    pub fn same_execution(&self, owner: &crate::event_bus::ExecutionIdentity) -> bool {
        owner.matches(self.kernel.events())
    }

    pub fn require_execution_capability(&self, capability: &str) -> RuntimeResult<()> {
        let tenant = self.kernel.events().execution_tenant();
        self.require_capability(
            tenant.as_deref().unwrap_or_else(|| self.mount_tenant()),
            capability,
        )
    }

    /// Recheck a grant on a blocking worker, including after waiting for a
    /// file lock. The callback cannot extend the originating execution.
    pub fn capability_check(
        &self,
        tenant: &str,
        capability: &str,
    ) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let host = self.clone();
        let tenant = tenant.to_owned();
        let capability = capability.to_owned();
        self.kernel
            .events()
            .execution_check(move || host.require_capability(&tenant, &capability).is_ok())
    }

    fn publisher(
        &self,
        principal: &PrincipalContext,
        topic: String,
        payload: Value,
    ) -> RuntimeResult<EventEnvelope> {
        self.require_capability(&principal.tenant_id, &format!("event:publish:{topic}"))?;
        Ok(EventEnvelope::new(
            topic,
            self.plugin_id.clone(),
            principal,
            payload,
        ))
    }

    pub async fn events_publish(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<usize> {
        let env = self.publisher(principal, topic.into(), payload)?;
        let mode = self
            .manifest
            .events
            .publishes
            .iter()
            .find(|entry| topic_matches(&entry.topic, &env.topic))
            .and_then(|entry| self.manifest.publish_mode(&entry.topic))
            .unwrap_or(DispatchMode::Serial);
        self.kernel
            .events()
            .dispatch_in(self.scope(), env, mode)
            .await
    }

    pub fn events_emit(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<usize> {
        let env = self.publisher(principal, topic.into(), payload)?;
        self.kernel.events().emit_in(self.scope(), env)
    }

    pub async fn events_parallel(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<usize> {
        let env = self.publisher(principal, topic.into(), payload)?;
        self.kernel
            .events()
            .publish_parallel_in(self.scope(), env)
            .await
    }

    pub async fn events_serial(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<usize> {
        let env = self.publisher(principal, topic.into(), payload)?;
        self.kernel
            .events()
            .publish_serial_in(self.scope(), env)
            .await
    }

    pub fn events_subscribe(
        &self,
        pattern: impl Into<String>,
        tenant_scope: impl Into<String>,
        handler: EventSubscriber,
    ) -> RuntimeResult<()> {
        self.events_subscribe_ordered(pattern, tenant_scope, 0, handler)
    }

    pub fn events_subscribe_ordered(
        &self,
        pattern: impl Into<String>,
        tenant_scope: impl Into<String>,
        priority: i32,
        handler: EventSubscriber,
    ) -> RuntimeResult<()> {
        let pattern = pattern.into();
        let mut tenant_scope = tenant_scope.into();
        if tenant_scope == "*" {
            tenant_scope = self.mount_tenant().into();
        }
        let cap = format!("event:subscribe:{pattern}");
        self.require_capability(&tenant_scope, &cap)?;
        if let Some(table) = self.private_operations()? {
            return table.handle(
                pattern,
                cap,
                Arc::new(move |env| {
                    let handler = handler.clone();
                    let allowed = tenant_scope == "*" || tenant_scope == env.tenant_id;
                    Box::pin(async move {
                        if !allowed {
                            return Err(RuntimeError::Other("subscription tenant mismatch".into()));
                        }
                        handler(env).await;
                        Ok(Value::Null)
                    })
                }),
            );
        }
        let api = self.clone();
        self.kernel.events().subscribe_ordered_in(
            self.scope(),
            self.plugin_id.clone(),
            pattern,
            SubscriptionOptions {
                tenant_scope,
                priority,
            },
            Arc::new(move |env| {
                let (api, cap, handler) = (api.clone(), cap.clone(), handler.clone());
                Box::pin(async move {
                    let Ok(_invocation) = api.effects.admissions.enter() else {
                        return;
                    };
                    if api
                        .check_operation(&env.to_principal(), &cap)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    handler(env).await
                })
            }),
            &self.effects,
        );
        Ok(())
    }

    pub fn events_handle(
        &self,
        topic: impl Into<String>,
        handler: EventRequestHandler,
    ) -> RuntimeResult<()> {
        let topic = topic.into();
        let cap = format!("event:handle:{topic}");
        self.require_capability(self.mount_tenant(), &cap)?;
        if let Some(table) = self.private_operations()? {
            return table.handle(topic, cap, handler);
        }
        let owner = Arc::new(self.clone());
        let api = owner.clone();
        self.kernel.events().handle_scoped(
            &owner,
            topic,
            Arc::new(move |mut env| {
                let (api, cap, handler) = (api.clone(), cap.clone(), handler.clone());
                Box::pin(async move {
                    let principal = env.to_principal();
                    let _invocation = api.effects.admissions.enter()?;
                    api.check_operation(&principal, &cap).await?;
                    env.bind_native_service(api.service.is_some());
                    let result = handler(env).await;
                    if api.manifest.runtime.parallel {
                        api.require_capability(&principal.tenant_id, &cap)?;
                    }
                    result
                })
            }),
        )
    }

    pub fn events_handle_bail(
        &self,
        topic: impl Into<String>,
        priority: i32,
        handler: EventBailHandler,
    ) -> RuntimeResult<()> {
        let topic = topic.into();
        let cap = format!("event:handle:{topic}");
        self.require_capability(self.mount_tenant(), &cap)?;
        let api = self.clone();
        self.kernel.events().handle_bail_in(
            self.scope(),
            self.plugin_id.clone(),
            topic,
            priority,
            Arc::new(move |env| {
                let (api, cap, handler) = (api.clone(), cap.clone(), handler.clone());
                Box::pin(async move {
                    let principal = env.to_principal();
                    let _invocation = api.effects.admissions.enter()?;
                    api.check_operation(&principal, &cap).await?;
                    let result = handler(env).await;
                    if api.manifest.runtime.parallel {
                        api.require_capability(&principal.tenant_id, &cap)?;
                    }
                    result
                })
            }),
            &self.effects,
        )
    }

    fn request_envelope(
        &self,
        principal: &PrincipalContext,
        topic: String,
        payload: Value,
    ) -> RuntimeResult<EventEnvelope> {
        // A Wasm request may choose a payload. Desktop decisions must use
        // the failed operation's server-side target and reviewed revision.
        if topic == super::desktop::REVIEW_TOPIC {
            return Err(RuntimeError::PermissionDenied {
                plugin: self.plugin_id.clone(),
                capability: format!("event:request:{topic}"),
                reason: "desktop review requires an authenticated receipt".into(),
            });
        }
        self.require_capability(&principal.tenant_id, &format!("event:request:{topic}"))?;
        Ok(EventEnvelope::new(
            topic,
            self.plugin_id.clone(),
            principal,
            payload,
        ))
    }

    pub async fn events_bail(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<Option<Value>> {
        let env = self.request_envelope(principal, topic.into(), payload)?;
        self.kernel
            .events()
            .request_bail_in(self.scope(), env)
            .await
    }

    pub async fn events_request(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<Value> {
        self.events_request_with_origin(principal, topic, payload, crate::ResourceOrigin::None)
            .await
    }

    pub async fn events_request_with_origin(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
        origin: crate::ResourceOrigin,
    ) -> RuntimeResult<Value> {
        let env = self.request_envelope(principal, topic.into(), payload)?;
        let topic = env.topic.clone();
        let result = if let Some(resource) = self.resource_handler(&topic)? {
            let reply = resource(principal.clone(), env.payload, origin).await;
            self.resource_handler(&topic)?;
            reply
        } else if topic == crate::sandbox_duplex::HOST_DUPLEX {
            self.sandbox_duplex_call(principal, env.payload, &origin)
                .await
        } else {
            self.kernel.events().request_in(self.scope(), env).await
        };
        if self.manifest.runtime.parallel {
            self.require_capability(&principal.tenant_id, &format!("event:request:{topic}"))?;
        }
        result
    }

    /// Acquire a resource and bind its one-shot release to this instance.
    /// Arm cleanup before the first await so a timed-out activation can undo
    /// work performed by a provider that has not yet returned a reply.
    pub async fn events_request_with_cleanup(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
        cleanup_topic: impl Into<String>,
        cleanup_payload: Value,
    ) -> RuntimeResult<Value> {
        let request = self.request_envelope(principal, topic.into(), payload)?;
        let cleanup = self.request_envelope(principal, cleanup_topic.into(), cleanup_payload)?;
        let bus = self.kernel.events().clone();
        let scope = self.scope().clone();
        let (open, close) = bus.request_pair_ids(&scope, &request, &cleanup.topic)?;
        let permissions = self.kernel.permissions().clone();
        let handle = self
            .effects
            .try_push_async(move || async move {
                // Only this pre-authorized envelope can run while Disposing.
                // Revocation still takes effect before dispatch.
                let cap = format!("event:request:{}", cleanup.topic);
                if permissions
                    .check_plugin_capability(&cleanup.source_plugin, &cleanup.tenant_id, &cap)
                    .is_ok()
                {
                    let _ = bus.request_bound(&scope, cleanup, close).await;
                }
            })
            .ok_or_else(|| RuntimeError::Other("plugin is already disposing".into()))?;
        let result = self
            .kernel
            .events()
            .request_bound(self.scope(), request, open)
            .await;
        if result.is_err() {
            // A rejected acquisition must not release an existing resource.
            handle.unlink();
        }
        result
    }

    /// Stamp a successful targeted request with its host-owned activation.
    /// Never accept a source label from the payload or expose it on denial.
    pub async fn events_request_bound(
        &self,
        principal: &PrincipalContext,
        target: &str,
        topic: &str,
        payload: Value,
    ) -> RuntimeResult<(String, Value)> {
        self.stamped_request(principal, target, topic, payload, None)
            .await
    }

    /// Resolve a public dependency in the calling execution. The reply carries
    /// only the provider's activation ID, never a guest-selected source label.
    pub async fn events_request_capability_bound(
        &self,
        principal: &PrincipalContext,
        capability: &str,
        topic: &str,
        payload: Value,
    ) -> RuntimeResult<(String, Value)> {
        let denied = || RuntimeError::Other("bound event source unavailable".into());
        let concrete = |s: &str| {
            !s.is_empty()
                && s.len() <= 512
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        if !capability.strip_prefix("capability:").is_some_and(concrete)
            || !concrete(topic)
            || topic == "host"
            || topic.starts_with("host.")
            || self.execution_principal().as_ref() != Some(principal)
        {
            return Err(denied());
        }
        let dependency = self
            .manifest
            .dependencies
            .iter()
            .find(|d| d.target == capability)
            .ok_or_else(denied)?;
        let grant = format!("event:request:{topic}");
        let permissions = &self.manifest.permissions;
        if !permissions.required.contains(&grant) && !permissions.optional.contains(&grant) {
            return Err(denied());
        }
        self.require_capability(&principal.tenant_id, &grant)?;
        let bus = self.kernel.events();
        let snapshot = match self.scope() {
            crate::ScopePath::Global => bus.request_snapshot(principal),
            scope => bus.request_snapshot_in(scope, principal),
        };
        let (owner, registration) = snapshot
            .provider_registration(self.scope(), topic, dependency, &self.manifest)
            .ok_or_else(denied)?;
        let response = self
            .stamped_request(principal, &owner, topic, payload, Some(registration))
            .await?;
        self.require_capability(&principal.tenant_id, &grant)?;
        if snapshot
            .provider_registration(self.scope(), topic, dependency, &self.manifest)
            .is_none_or(|(current, _)| current != owner)
        {
            return Err(denied());
        }
        Ok(response)
    }

    async fn stamped_request(
        &self,
        principal: &PrincipalContext,
        target: &str,
        topic: &str,
        payload: Value,
        registration: Option<Registration>,
    ) -> RuntimeResult<(String, Value)> {
        self.require_capability(&principal.tenant_id, &format!("event:request:{topic}"))?;
        let unavailable = || RuntimeError::Other("bound event source unavailable".into());
        let source = self.execution_activation(target).ok_or_else(unavailable)?;
        let reply = if let Some(registration) = registration {
            let env = self.request_envelope(principal, topic.into(), payload)?;
            self.kernel
                .events()
                .request_bound(self.scope(), env, registration)
                .await?
        } else {
            self.events_request_to(principal, target, topic, payload)
                .await?
        };
        if self.execution_activation(target) != Some(source) {
            return Err(unavailable());
        }
        Ok((source.to_string(), reply))
    }

    /// Fail closed when the nearest provider is not the requested owner.
    pub async fn events_request_to(
        &self,
        principal: &PrincipalContext,
        expected_plugin_id: &str,
        topic: impl Into<String>,
        payload: Value,
    ) -> RuntimeResult<Value> {
        let env = self.request_envelope(principal, topic.into(), payload)?;
        let topic = env.topic.clone();
        let result = self
            .kernel
            .events()
            .request_to_in(self.scope(), expected_plugin_id, env)
            .await;
        if self.manifest.runtime.parallel {
            self.require_capability(&principal.tenant_id, &format!("event:request:{topic}"))?;
        }
        result
    }

    pub fn events_intercept(
        &self,
        topic: impl Into<String>,
        priority: i32,
        middleware: EventInterceptor,
    ) -> RuntimeResult<()> {
        let topic = topic.into();
        let cap = format!("event:intercept:{topic}");
        self.require_capability(self.mount_tenant(), &cap)?;
        if let Some(table) = self.private_operations()? {
            return table.handle(
                topic,
                cap,
                Arc::new(move |env| {
                    middleware(
                        env,
                        Box::new(|next| Box::pin(async move { Ok(next.payload) })),
                    )
                }),
            );
        }
        // Plan Mode is a property of an Agent session. This must happen
        // before resolving its pinned document, including for older guests.
        let session_plan = topic == "tools.pipeline"
            && self
                .manifest
                .provides
                .iter()
                .any(|p| p == "capability:plan-mode");
        let short_circuit = self.manifest.schema_version == PLUGIN_SCHEMA_VERSION_V2
            || self
                .manifest
                .events
                .intercepts
                .iter()
                .any(|entry| entry.topic == topic && entry.short_circuit);
        let api = self.clone();
        self.kernel.events().intercept_checked_in(
            self.scope(),
            topic,
            priority,
            short_circuit,
            Arc::new(move |env, next| {
                let (api, cap, handler) = (api.clone(), cap.clone(), middleware.clone());
                Box::pin(async move {
                    if session_plan && env.task_policy {
                        return next(env).await;
                    }
                    let principal = env.to_principal();
                    let _invocation = match api.effects.admissions.enter() {
                        Ok(invocation) => invocation,
                        // Draining a tool removes it from discovery without
                        // interrupting other providers or nested calls.
                        Err(_) if cap == "event:intercept:tools.catalog" => return next(env).await,
                        Err(error) => return Err(error),
                    };
                    api.check_operation(&principal, &cap).await?;
                    let result = handler(env, next).await;
                    if api.manifest.runtime.parallel {
                        api.require_capability(&principal.tenant_id, &cap)?;
                    }
                    result
                })
            }),
            &self.effects,
        );
        Ok(())
    }

    pub async fn events_run_intercept(
        &self,
        principal: &PrincipalContext,
        topic: impl Into<String>,
        payload: Value,
        terminal: WaterfallTerminal<EventEnvelope, Value, RuntimeError>,
    ) -> RuntimeResult<Value> {
        let env = self.request_envelope(principal, topic.into(), payload)?;
        self.kernel
            .events()
            .run_intercept_in(self.scope(), env, terminal)
            .await
    }

    /// Native task adapters have no Agent session. Retain the authenticated
    /// sender, execution scope, grants, auditing and every non-session guard.
    pub async fn events_run_task_policy(
        &self,
        principal: &PrincipalContext,
        payload: Value,
    ) -> RuntimeResult<Value> {
        if matches!(self.scope(), crate::ScopePath::Session { .. })
            || matches!(
                principal.auth_method.as_str(),
                "session_tool" | "session_delegate"
            )
            || crate::current_session_invocation().is_some()
            || payload.get("session_id").is_some()
            || payload["task_id"].as_str().is_none_or(str::is_empty)
        {
            return Err(RuntimeError::Other(
                "invalid independent task context".into(),
            ));
        }
        let mut env = self.request_envelope(principal, "tools.pipeline".into(), payload)?;
        env.task_policy = true;
        self.kernel
            .events()
            .run_intercept_in(
                self.scope(),
                env,
                Arc::new(|env| Box::pin(async move { Ok(env.payload) })),
            )
            .await
    }
}

impl ScopedHostApi {
    /// Recheck the live grant for the authenticated sender of a long-lived
    /// delegation. A receiver cannot inspect unrelated topics.
    pub fn source_can_request(&self, source: &str, tenant: &str, topic: &str) -> bool {
        self.manifest
            .events
            .handles
            .iter()
            .any(|e| topic_matches(&e.topic, topic))
            && self
                .require_capability(tenant, &format!("event:handle:{topic}"))
                .is_ok()
            && self.kernel.active_manifest(source).is_some()
            && self
                .kernel
                .permissions()
                .check_plugin_capability(source, tenant, &format!("event:request:{topic}"))
                .is_ok()
    }

    /// Select the nearest handler from this execution. Never skip a shadowing
    /// handler or accept an owner supplied in a tool description.
    pub fn request_provider(
        &self,
        tenant: &str,
        capability: &str,
        topic: &str,
    ) -> RuntimeResult<String> {
        let denied = || RuntimeError::Other("no matching provider".into());
        self.require_capability(tenant, &format!("event:request:{topic}"))?;
        let id = self
            .kernel
            .events()
            .handler_owner(self.scope(), topic)
            .ok_or_else(denied)?;
        let provider = self.kernel.active_manifest(&id).ok_or_else(denied)?;
        let accepts = self.manifest.dependencies.iter().any(|d| {
            (d.target == capability || d.target == id)
                && self.manifest.accepts_protocol(&d.target, &provider)
                && d.version_range.as_ref().is_none_or(|range| {
                    crate::dependency_version_satisfies(&provider.version, range)
                })
        });
        if !accepts
            || !provider.provides.iter().any(|item| item == capability)
            || !provider
                .events
                .handles
                .iter()
                .any(|e| topic_matches(&e.topic, topic))
            || self.execution_activation(&id).is_none()
            || self
                .kernel
                .permissions()
                .check_plugin_capability(&id, tenant, &format!("event:handle:{topic}"))
                .is_err()
        {
            return Err(denied());
        }
        Ok(id)
    }

    // Only the signed delegation for this exact requester and handler can
    // borrow a v3 provider's user permission. Legacy bridges used capabilities.
    pub(crate) fn permits_bridge_dependency(
        bridge: &PluginManifestV2,
        provider: &PluginManifestV2,
        requester: &str,
        handler: &str,
        permission: &str,
    ) -> bool {
        if let Some(delivery) = &bridge.delivery {
            let Some(grant) = delivery.delegations.get(handler) else {
                return false;
            };
            if grant.source != requester
                || grant.provider != provider.id
                || grant.permission != permission
                || !bridge
                    .permissions
                    .required
                    .contains(&format!("event:request:{}", grant.topic))
                || !provider
                    .events
                    .handles
                    .iter()
                    .any(|h| topic_matches(&h.topic, &grant.topic))
            {
                return false;
            }
        }
        bridge.dependencies.iter().any(|d| {
            let matches = if bridge.delivery.is_some() {
                d.target == provider.id
            } else {
                provider.provides.contains(&d.target)
            };
            matches
                && bridge.accepts_protocol(&d.target, provider)
                && d.version_range.as_deref().is_none_or(|range| {
                    crate::dependency_version_satisfies(&provider.version, range)
                })
        })
    }

    pub fn check_provider_permission(
        &self,
        principal: &PrincipalContext,
        provider: &str,
        permission: &str,
        topic: &str,
    ) -> RuntimeResult<()> {
        let denied = || RuntimeError::PermissionDenied {
            plugin: self.plugin_id.clone(),
            capability: permission.into(),
            reason: "provider permission unavailable".into(),
        };
        let target = self.kernel.active_manifest(provider).ok_or_else(denied)?;
        // A bridge may guard its operation with the permission of the service
        // it delegates to. Only a directly declared, live dependency qualifies.
        let declares = |m: &PluginManifestV2| {
            m.permissions
                .declares
                .iter()
                .any(|decl| decl.id == permission)
        };
        let permitted = declares(&target)
            || (!target.dependencies.is_empty()
                && self.kernel.active_manifests().iter().any(|m| {
                    declares(m)
                        && Self::permits_bridge_dependency(
                            &target,
                            m,
                            &self.plugin_id,
                            topic,
                            permission,
                        )
                        && self.execution_activation(&m.id).is_some()
                }));
        if !permitted
            || !target.provides.iter().any(|cap| {
                self.request_provider(&principal.tenant_id, cap, topic)
                    .is_ok_and(|p| p == provider)
            })
        {
            return Err(denied());
        }
        self.kernel
            .permissions()
            .check_principal_permission(principal, permission)
            .map_err(|_| denied())?;
        self.require_capability(&principal.tenant_id, &format!("event:request:{topic}"))
    }
}
