//! Request-bound operations for native resources. A mount declares a private
//! dispatch table. Only its guest owns public events and HTTP endpoints. The
//! guest selects a semantic operation but cannot supply arguments, substitute
//! a path or principal, replay a write, or bind a journal to a different user.
use super::*;
use crate::host_api::ResourceHandler;
use crate::routes::HostRouteRegistry;
use crate::ResourceOrigin;
use std::collections::BTreeMap;
use std::sync::{Mutex, Weak};

mod events;
mod replies;
pub(crate) use replies::Responses;

type Selector = fn(&str, &str) -> Option<&'static str>;
type Handlers = BTreeMap<String, (String, EventRequestHandler)>;

#[derive(Default)]
pub(crate) struct Operations {
    routes: HostRouteRegistry,
    events: Mutex<Handlers>,
}

fn denied() -> RuntimeError {
    RuntimeError::Other("unavailable or mismatched resource operation".into())
}

/// Keep only weak references to the actual proofs held by concurrent guest
/// invocations. Caller supplied request or trace IDs are not replay guards.
pub(crate) struct Claims<T>(Mutex<Vec<Weak<T>>>);
impl<T> Default for Claims<T> {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

impl<T> Claims<T> {
    pub(crate) fn take(&self, env: &Arc<T>) -> RuntimeResult<()> {
        let mut active = self.0.lock().map_err(|_| denied())?;
        active.retain(|proof| proof.strong_count() != 0);
        let proof = Arc::downgrade(env);
        if active.iter().any(|prior| prior.ptr_eq(&proof)) {
            return Err(denied());
        }
        active.push(proof);
        Ok(())
    }
}

fn select(request: &Value, expected: Option<&str>) -> RuntimeResult<()> {
    if request.as_object().is_none_or(|fields| fields.len() != 1)
        || expected.is_none_or(|op| op.is_empty() || request["operation"] != op)
    {
        return Err(denied());
    }
    Ok(())
}

fn same_caller(p: &PrincipalContext, expected: &PrincipalContext) -> RuntimeResult<()> {
    if p.user_id != expected.user_id || p.tenant_id != expected.tenant_id || p.role != expected.role
    {
        return Err(denied());
    }
    Ok(())
}

impl Operations {
    pub(super) fn routes(&self) -> &HostRouteRegistry {
        &self.routes
    }

    pub(super) fn handle(
        &self,
        topic: String,
        cap: String,
        handler: EventRequestHandler,
    ) -> RuntimeResult<()> {
        let mut events = self.events.lock().map_err(|_| denied())?;
        if topic.is_empty() || topic == "*" || events.contains_key(&topic) {
            return Err(denied());
        }
        events.insert(topic, (cap, handler));
        Ok(())
    }

    fn event(&self, topic: &str) -> RuntimeResult<(String, EventRequestHandler)> {
        let events = self.events.lock().map_err(|_| denied())?;
        if let Some(exact) = events.get(topic) {
            return Ok(exact.clone());
        }
        let mut matching = events
            .iter()
            .filter(|(key, _)| crate::topic_matches(key, topic));
        let (_, found) = matching.next().ok_or_else(denied)?;
        if matching.next().is_some() {
            return Err(denied());
        }
        Ok(found.clone())
    }

    async fn call(
        &self,
        api: &ScopedHostApi,
        selector: Selector,
        caller: PrincipalContext,
        request: Value,
        origin: ResourceOrigin,
    ) -> RuntimeResult<Value> {
        match origin {
            ResourceOrigin::Event(env) => {
                same_caller(&caller, &env.to_principal())?;
                select(&request, selector("EVENT", &env.topic))?;
                let (cap, handler) = self.event(&env.topic)?;
                api.claim_resource_request(&ResourceOrigin::Event(env.clone()))?;
                api.check_operation(&caller, &cap).await?;
                let result = handler(Arc::unwrap_or_clone(env)).await;
                api.require_capability(&caller.tenant_id, &cap)?;
                result
            }
            ResourceOrigin::Route(req) => {
                same_caller(&caller, &req.principal)?;
                if req.plugin_id != api.plugin_id() {
                    return Err(denied());
                }
                let matched = self
                    .routes
                    .match_route(&req.plugin_id, &req.method, &req.relative_path)
                    .ok_or_else(denied)?;
                if req.path_params != matched.path_params {
                    return Err(denied());
                }
                let route = matched.info;
                select(&request, selector(&route.method, &route.relative_path))?;
                api.claim_resource_request(&ResourceOrigin::Route(req.clone()))?;
                let cap = format!("route:register:{}", route.relative_path);
                api.check_operation(&caller, &cap).await?;
                if let Some(permission) = route.permission {
                    api.check_principal_permission(&req.principal, &permission)?;
                }
                let proof = Arc::downgrade(&req);
                let response = (matched.handler)(Arc::unwrap_or_clone(req)).await;
                api.require_capability(&caller.tenant_id, &cap)?;
                let reply = agistack_plugin_abi::PluginHttpResponse::try_from(response)
                    .map_err(|_| denied())?;
                api.resources.replies.encode(&proof, reply)
            }
            ResourceOrigin::None => Err(denied()),
        }
    }
}

impl ScopedHostApi {
    pub(super) fn private_operations(&self) -> RuntimeResult<Option<Arc<Operations>>> {
        self.resources
            .operations
            .as_ref()
            .map(|weak| weak.upgrade().ok_or_else(denied))
            .transpose()
    }

    /// Available exclusively inside a host-owned v3 resource mount. Registration
    /// uses the normal capability and journal checks without publishing handlers.
    pub fn resource_operations(
        &self,
        declare: impl FnOnce(&ScopedHostApi) -> RuntimeResult<()>,
        selector: Selector,
    ) -> RuntimeResult<ResourceHandler> {
        if self.resources.port.is_none() || self.resources.operations.is_some() {
            return Err(denied());
        }
        let table = Arc::new(Operations::default());
        let mut private = self.clone();
        private.resources.operations = Some(Arc::downgrade(&table));
        declare(&private)?;
        Ok(Arc::new(move |caller, request, origin| {
            let table = table.clone();
            let private = private.clone();
            Box::pin(async move {
                table
                    .call(&private, selector, caller, request, origin)
                    .await
            })
        }))
    }

    /// A host resource may have an admitted session turn but no public user
    /// principal. Authorize its import-free callback in the admitted tenant
    /// without projecting session identifiers or user metadata to the guest.
    pub async fn execution_resource_policy(&self, op: &str, input: Value) -> RuntimeResult<Value> {
        let mut caller = PrincipalContext::system();
        if let Some(tenant) = self
            .kernel
            .events()
            .execution_tenant()
            .or_else(|| self.scope().tenant_id().map(str::to_owned))
        {
            caller.tenant_id = tenant;
        }
        self.resource_policy(&caller, op, input).await
    }

    /// Evaluate a pure decision in the same generation, with no host imports.
    /// The private API never discovers a newer release by logical package ID.
    pub async fn resource_policy(
        &self,
        caller: &PrincipalContext,
        op: &str,
        input: Value,
    ) -> RuntimeResult<Value> {
        let port = self.resources.port.ok_or_else(denied)?;
        let cap = format!("event:request:{port}");
        let check = || {
            let active = self.resource_execution_active();
            let mounting = self.resources.mounting_policy();
            if !active && !mounting {
                return Err(denied());
            }
            self.require_capability(&caller.tenant_id, &cap)?;
            // A staged, import-free policy only inspects the grants. It
            // cannot invoke the underlying resources before publication.
            let probe = mounting && !active && self.private_candidate();
            for grant in self.resources.preparing {
                self.check_grant(&caller.tenant_id, grant, probe)?;
            }
            Ok(())
        };
        check()?;
        let guest = self
            .resources
            .policy
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(denied)?;
        let event = EventEnvelope::new(op, "host", caller, input);
        let result = guest.event(guest::GuestEventKind::PurePolicy, event).await;
        check()?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn operation_selection_cannot_replace_arguments_or_replay_the_same_proof() {
        let expected = Some("session.cancel");
        assert!(select(&json!({"operation":"session.cancel"}), expected).is_ok());
        for request in [
            json!({"operation":"session.cancel","session_id":"other"}),
            json!({"operation":"session.cancel","principal":{"role":"owner"}}),
            json!({"operation":"session.fork"}),
            json!({}),
        ] {
            assert!(select(&request, expected).is_err());
        }
        let claims = Claims::default();
        let proof = Arc::new(());
        claims.take(&proof).unwrap();
        assert!(claims.take(&proof.clone()).is_err());
        drop(proof);
        claims.take(&Arc::new(())).unwrap();
        assert_eq!(claims.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn resource_dispatch_prefers_exact_matches_and_rejects_ambiguous_wildcards() {
        let ops = Operations::default();
        let add = |topic: &str| {
            ops.handle(
                topic.into(),
                topic.into(),
                Arc::new(|_| Box::pin(async { Ok(Value::Null) })),
            )
        };
        add("tools.invoke.ns.*").unwrap();
        assert_eq!(
            ops.event("tools.invoke.ns.one").unwrap().0,
            "tools.invoke.ns.*"
        );
        assert!(ops.event("tools.invoke.other.one").is_err());
        add("tools.invoke.*").unwrap();
        assert!(ops.event("tools.invoke.ns.one").is_err());
        add("tools.invoke.ns.one").unwrap();
        assert_eq!(
            ops.event("tools.invoke.ns.one").unwrap().0,
            "tools.invoke.ns.one"
        );
        assert!(add("*").is_err());
    }
}

#[cfg(test)]
mod integration;
