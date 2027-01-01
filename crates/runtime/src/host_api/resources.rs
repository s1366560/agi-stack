//! Instance-bound native resources for independent guests. The wire request is
//! the existing host event ABI, but credentials and driver operations must not
//! pass through interceptors, subscriptions, history or another plugin's handler.
mod public_input;
use super::*;
use futures::future::BoxFuture;

pub type ResourceHandler = Arc<
    dyn Fn(
            PrincipalContext,
            Value,
            crate::ResourceOrigin,
        ) -> BoxFuture<'static, RuntimeResult<Value>>
        + Send
        + Sync,
>;
type Mount =
    Arc<dyn Fn(ScopedHostApi) -> BoxFuture<'static, RuntimeResult<ResourceHandler>> + Send + Sync>;

#[derive(Clone)]
struct Port {
    package: &'static str,
    protected: &'static [&'static str],
    mount: Mount,
    after_guest: bool,
}

#[derive(Clone, Default)]
pub(super) struct Ports(Arc<RwLock<BTreeMap<&'static str, Port>>>);

#[derive(Clone, Default)]
pub(crate) struct Resources {
    pub(crate) artifact: Option<String>,
    handlers: BTreeMap<&'static str, ResourceHandler>,
    protected: BTreeSet<&'static str>,
    // Only the private resource clone sees this lease. It expires when the
    // draft's mount future completes, fails or is cancelled.
    mounting_policy: std::sync::Weak<()>,
    pub(crate) preparing: &'static [&'static str],
    pub(crate) port: Option<&'static str>,
    pub(crate) policy:
        Arc<std::sync::OnceLock<std::sync::Weak<dyn crate::scoped_api::guest::GuestCallbacks>>>,
    pub(crate) replies: Arc<crate::scoped_api::resource_ops::Responses>,
    route_claims: Arc<crate::scoped_api::resource_ops::Claims<crate::PluginHttpRequest>>,
    event_claims: Arc<crate::scoped_api::resource_ops::Claims<crate::EventEnvelope>>,
    pub(crate) operations: Option<std::sync::Weak<crate::scoped_api::resource_ops::Operations>>,
}

impl Resources {
    pub(crate) fn is_protected(&self, capability: &str) -> bool {
        self.protected.contains(capability)
    }

    pub(crate) fn mounting_policy(&self) -> bool {
        self.mounting_policy.upgrade().is_some()
    }

    pub(crate) fn preparing(&self, capability: &str) -> bool {
        if self.mounting_policy()
            && self
                .port
                .is_some_and(|port| capability.strip_prefix("event:request:") == Some(port))
        {
            return true;
        }
        self.preparing.contains(&capability)
            && matches!(
                capability,
                "storage:kv:self"
                    | "secret:self"
                    | "sandbox:provider:bind"
                    | "llm:bind"
                    | "llm:use"
            )
    }
}

impl HostKernel {
    /// Only host startup can declare a private resource. Mount is invoked with
    /// a restricted host clone in the registry draft. Register any background
    /// work through on_published, and its cleanup through on_dispose_async.
    pub fn register_resource_port<F, Fut>(
        &self,
        package: &'static str,
        topic: &'static str,
        capability: &'static str,
        protected: &'static [&'static str],
        mount: F,
    ) -> RuntimeResult<()>
    where
        F: Fn(ScopedHostApi) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = RuntimeResult<ResourceHandler>> + Send + 'static,
    {
        self.add_port(
            topic,
            capability,
            Port {
                package,
                protected,
                mount: Arc::new(move |api| Box::pin(mount(api))),
                after_guest: false,
            },
        )
    }

    /// Like register_resource_port, but prepare after activation has bound
    /// the signed guest. Only pure no-import callbacks can run in the draft.
    /// A rejected preparation fails activation before publication.
    pub fn register_policy_resource_port<F, Fut>(
        &self,
        package: &'static str,
        topic: &'static str,
        capability: &'static str,
        protected: &'static [&'static str],
        mount: F,
    ) -> RuntimeResult<()>
    where
        F: Fn(ScopedHostApi) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = RuntimeResult<ResourceHandler>> + Send + 'static,
    {
        self.add_port(
            topic,
            capability,
            Port {
                package,
                protected,
                mount: Arc::new(move |api| Box::pin(mount(api))),
                after_guest: true,
            },
        )
    }

    fn add_port(
        &self,
        topic: &'static str,
        capability: &'static str,
        port: Port,
    ) -> RuntimeResult<()> {
        let mut ports = self
            .resource_ports
            .0
            .write()
            .map_err(|_| RuntimeError::Other("resource port registry unavailable".into()))?;
        if !topic.starts_with("host.")
            || topic.contains('*')
            || ports.contains_key(topic)
            || !capability.starts_with("host_port:")
            || port.package.is_empty()
        {
            return Err(RuntimeError::Other(format!(
                "invalid or duplicate host port {topic}"
            )));
        }
        ports.insert(topic, port);
        self.register_host_capability(capability);
        Ok(())
    }

    pub(crate) async fn mount_resources(
        &self,
        api: &mut ScopedHostApi,
    ) -> RuntimeResult<Vec<BoxFuture<'static, RuntimeResult<()>>>> {
        let mut pending: Vec<BoxFuture<'static, RuntimeResult<()>>> = Vec::new();
        let ports = self
            .resource_ports
            .0
            .read()
            .map_err(|_| RuntimeError::Other("resource port registry unavailable".into()))?
            .clone();
        for (topic, port) in ports {
            let grant = format!("event:request:{topic}");
            let required = &api.manifest.permissions.required;
            if !required.contains(&grant) {
                continue;
            }
            let grants = self.permissions.plugin_grants(api.plugin_id());
            // A wildcard grant, an alias, or a matching display/instance name
            // must never be able to acquire a host-owned singleton.
            if port.package != api.package_id()
                || port.package != api.plugin_id()
                || api.manifest.schema_version != crate::PLUGIN_SCHEMA_VERSION_V3
                || api.manifest.runtime.kind != crate::PluginRuntimeKind::WasmModule
                || !grants.contains(&grant)
                || !port.protected.iter().all(|&cap| {
                    required.iter().any(|g| g == cap) && grants.iter().any(|g| g == cap)
                })
            {
                return Err(api.port_denied(topic));
            }
            let mut private = api.clone();
            private.resources = Resources {
                artifact: api.resources.artifact.clone(),
                preparing: port.protected,
                port: Some(topic),
                policy: api.resources.policy.clone(),
                replies: api.resources.replies.clone(),
                ..Default::default()
            };
            let handler = if port.after_guest {
                let slot = Arc::new(std::sync::OnceLock::<ResourceHandler>::new());
                let publish = slot.clone();
                pending.push(Box::pin(async move {
                    let lease = Arc::new(());
                    private.resources.mounting_policy = Arc::downgrade(&lease);
                    let result = (port.mount)(private).await?;
                    drop(lease);
                    publish
                        .set(result)
                        .map_err(|_| RuntimeError::Other("duplicate resource mount".into()))
                }));
                let proxy: ResourceHandler = Arc::new(move |caller, input, origin| {
                    if let Some(ready) = slot.get() {
                        return ready(caller, input, origin);
                    }
                    Box::pin(async { Err(RuntimeError::Other("resource not ready".into())) })
                });
                proxy
            } else {
                (port.mount)(private).await?
            };
            api.resources.handlers.insert(topic, handler);
            api.resources
                .protected
                .extend(port.protected.iter().copied());
        }
        Ok(pending)
    }

    pub(super) fn clear_sandbox_generation(&self, owner: &str, generation: u64) {
        if let Ok(mut binding) = self.active_sandbox_provider.write() {
            if binding
                .as_ref()
                .is_some_and(|b| b.metadata.owner_plugin == owner && b.generation == generation)
            {
                *binding = None;
            }
        }
    }
}

impl ScopedHostApi {
    /// The event bus resolves the caller's pinned generation before the live
    /// registry. Compare the actual effect stack, not the logical package ID:
    /// a retired execution must neither switch generations nor be revived by
    /// a fresh grant after revocation.
    pub fn resource_execution_active(&self) -> bool {
        self.effects.state() == EffectState::Active
            && !self.private_candidate()
            && self
                .kernel
                .events()
                .activation(&self.kernel, self.plugin_id())
                .is_some_and(|(_, selected)| selected.same_stack(&self.effects))
    }

    /// Consume the invocation once before committing a native side effect.
    /// Reads needed to prepare a write can run before this call.
    pub fn claim_resource_request(&self, origin: &crate::ResourceOrigin) -> RuntimeResult<()> {
        let Some(port) = self.resources.port else {
            return Err(self.port_denied("private"));
        };
        if !self.resource_execution_active() {
            return Err(self.port_denied(port));
        }
        match origin {
            crate::ResourceOrigin::Route(req) if req.plugin_id == self.plugin_id() => {
                self.resources.route_claims.take(req)
            }
            crate::ResourceOrigin::Event(env) => self.resources.event_claims.take(env),
            _ => Err(self.port_denied(port)),
        }
    }

    fn port_denied(&self, topic: &str) -> RuntimeError {
        RuntimeError::PermissionDenied {
            plugin: self.plugin_id.clone(),
            capability: format!("event:request:{topic}"),
            reason: "resource is not granted to this instance".into(),
        }
    }

    /// Only the verified driver may publish a scheduler ticket.
    pub(crate) fn owns_journal_worker(&self) -> bool {
        self.resources.port == Some("host.journal_worker")
            && self.resources.artifact.is_some()
            && self
                .require_capability(self.mount_tenant(), "event:request:host.journal_worker")
                .is_ok()
    }

    /// Only a live guest with an admitted worker receives extra callbacks.
    pub fn has_journal_worker(&self) -> bool {
        matches!(self.resource_handler("host.journal_worker"), Ok(Some(_)))
    }

    pub(crate) fn resource_handler(&self, topic: &str) -> RuntimeResult<Option<ResourceHandler>> {
        if !topic.starts_with("host.") {
            return Ok(None);
        }
        let ports = self
            .kernel
            .resource_ports
            .0
            .read()
            .map_err(|_| self.port_denied(topic))?;
        let Some(port) = ports.get(topic) else {
            if topic != crate::sandbox_duplex::HOST_DUPLEX
                && agistack_plugin_abi::resource_ports::capability(&format!(
                    "event:request:{topic}"
                ))
                .is_some()
            {
                return Err(self.port_denied(topic));
            }
            return Ok(None);
        };
        let grants = self.kernel.permissions().plugin_grants(self.plugin_id());
        if !self.resource_execution_active()
            || !grants.contains(&format!("event:request:{topic}"))
            || !port
                .protected
                .iter()
                .all(|&cap| grants.iter().any(|g| g == cap))
        {
            return Err(self.port_denied(topic));
        }
        self.resources
            .handlers
            .get(topic)
            .cloned()
            .map(Some)
            .ok_or_else(|| self.port_denied(topic))
    }
}

impl ScopedHostApi {
    /// Preserve the unmodified HTTP request solely in the host-held origin.
    /// Private endpoint and credential commands only need an operation selector
    /// in Wasm. Sandbox configuration also needs its non-secret patch.
    pub fn guest_resource_request(
        &self,
        req: &crate::PluginHttpRequest,
    ) -> agistack_plugin_abi::PluginHttpRequest {
        let mut guest = agistack_plugin_abi::PluginHttpRequest::from(req);
        if let Some(schema) = self.public_guest_input(req) {
            public_input::project(&mut guest, schema);
            return guest;
        }
        if self.package_id() == "agistack.evals" {
            // Never expose provider bindings, bearer headers or arbitrary
            // query strings. Large imports stay behind the invocation proof
            // to avoid expanding archives to JSON byte arrays in Wasm.
            guest.headers.clear();
            guest.query.clear();
            guest.full_path.clear();
            if req.relative_path.trim_matches('/') == "credentials" || req.body.len() > 512 * 1024 {
                guest.body.clear();
            }
            return guest;
        }
        if !self.manifest.requires_resource_rpc() || req.body.is_empty() {
            return guest;
        }
        if self.package_id() == "agistack.agent-runtime" {
            // Attachments stay with the original request, outside the guest JSON ABI.
            guest.body.clear();
        }
        if req.method != "POST" {
            return guest;
        }
        match (self.package_id(), req.relative_path.trim_end_matches('/')) {
            ("agistack.cloud-edge", "/cloud/connect")
            | ("agistack.mcp", "/servers" | "/execd/mount")
            | ("agistack.llm-router", "/realtime" | "/test" | "/configure") => guest.body.clear(),
            ("agistack.cloud-sandbox", "/configure" | "/test" | "/settings") => {
                guest.body = redact_driver_patch(&guest.body);
            }
            _ => {}
        }
        guest
    }
}

fn redact_driver_patch(bytes: &[u8]) -> Vec<u8> {
    let Ok(Value::Object(mut patch)) = serde_json::from_slice(bytes) else {
        // A non-empty invalid draft must not accidentally become a live probe.
        return b"[]".to_vec();
    };
    patch.remove("cubesandbox_api_key");
    serde_json::to_vec(&patch).unwrap_or_else(|_| b"[]".to_vec())
}

#[cfg(test)]
#[test]
fn driver_credentials_never_reach_the_guest_patch() {
    let raw = br#"{"cubesandbox_api_key":"private","idle_timeout_secs":60}"#;
    assert_eq!(redact_driver_patch(raw), br#"{"idle_timeout_secs":60}"#);
    assert_eq!(
        redact_driver_patch(br#"{"cubesandbox_api_key":"private""#),
        b"[]"
    );
}
