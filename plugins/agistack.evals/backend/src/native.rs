//! Only the Host selects the project, control origin and service credential.
//! The signed guest can continue declared operations, never a general HTTP call.
mod control;

use std::sync::Arc;

use agistack_evals_contracts::{
    EvalComparisonRequestDto, EvalCreateRunDto, EvalCreateSuiteDto, EvalCredentialDto,
    EvalImportSuiteDto, EvalProvidersDto, EvalRetryDto,
};
use agistack_plugin_sdk::{
    async_trait,
    native::{
        route_handler, PluginFactory, PluginHttpRequest, PluginHttpResponse as Response,
        PluginManifestV2, PrincipalContext, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
    },
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

use self::control::{Control, Credentials, PROVIDERS};

#[derive(Clone)]
pub struct EvalsFactory(Option<Arc<Control>>);

impl EvalsFactory {
    pub fn new(project: String, origin: Option<String>, token: Option<String>) -> Self {
        Self(
            origin
                .zip(token)
                .and_then(|(url, token)| Control::new(project, &url, &token).map(Arc::new)),
        )
    }
}

impl PluginFactory for EvalsFactory {
    fn manifest(&self) -> PluginManifestV2 {
        crate::manifest()
    }

    fn build(&self) -> Arc<dyn ZeroPrivilegePlugin> {
        Arc::new(EvalsPlugin(self.0.clone()))
    }
}

#[derive(Clone)]
struct EvalsPlugin(Option<Arc<Control>>);

#[async_trait]
impl ZeroPrivilegePlugin for EvalsPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        crate::manifest()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        for route in crate::manifest().routes {
            let plugin = self.clone();
            let scoped = host.clone();
            let path = route.path.clone();
            let permission = route.permission.unwrap_or_default();
            host.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let (plugin, host, path, perm) = (
                        plugin.clone(),
                        scoped.clone(),
                        path.clone(),
                        permission.clone(),
                    );
                    async move {
                        let mut response = plugin.dispatch(&host, req, &path, &perm).await;
                        response
                            .headers
                            .insert("cache-control".into(), "no-store".into());
                        response
                    }
                }),
            )?;
        }
        Ok(())
    }
}

fn unavailable() -> Response {
    Response::error(503, "evals_unavailable")
}

fn invalid() -> Response {
    Response::error(400, "invalid_request")
}

fn authorized(host: &ScopedHostApi, caller: &PrincipalContext, permission: &str) -> bool {
    !caller.tenant_id.is_empty()
        && !caller.user_id.is_empty()
        && matches!(
            caller.auth_method.as_str(),
            "jwt" | "api_key" | "device_token"
        )
        && matches!(
            caller.role.as_str(),
            "superadmin" | "owner" | "admin" | "member" | "viewer"
        )
        && !permission.is_empty()
        && host.check_principal_permission(caller, permission).is_ok()
        && host
            .require_capability(&caller.tenant_id, "event:request:host.service.evals")
            .is_ok()
}

fn checked_body<T: Serialize + DeserializeOwned>(body: &[u8]) -> Option<Value> {
    serde_json::to_value(serde_json::from_slice::<T>(body).ok()?).ok()
}

// Re-encode the closed public contract, never forwarding a caller-selected
// principal, target, credentials, headers, query string or command line.
fn payload(route: &str, req: &PluginHttpRequest) -> Option<Value> {
    let body = &req.body;
    match route {
        _ if req.method == "GET" => body.is_empty().then_some(Value::Null),
        "/runs" | "/runs/estimate" => checked_body::<EvalCreateRunDto>(body),
        "/runs/{id}/retry" => checked_body::<EvalRetryDto>(body),
        "/suites" => checked_body::<EvalCreateSuiteDto>(body),
        "/suites/import" => checked_body::<EvalImportSuiteDto>(body),
        "/comparisons" => checked_body::<EvalComparisonRequestDto>(body),
        "/runs/{id}/cancel" | "/suites/{id}/publish" | "/suites/{id}/revoke" => {
            (body.is_empty() || req.json_value().ok()? == json!({})).then(|| json!({}))
        }
        _ => None,
    }
}

fn resolve_path(route: &str, req: &PluginHttpRequest) -> Option<String> {
    if !route.contains("{id}") {
        return Some(route.into());
    }
    let id = req.param("id")?;
    if !(1..=160).contains(&id.len())
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        || id.starts_with('.')
        || id.contains("..")
    {
        return None;
    }
    Some(route.replace("{id}", id))
}

impl EvalsPlugin {
    async fn dispatch(
        &self,
        host: &ScopedHostApi,
        req: PluginHttpRequest,
        route: &str,
        permission: &str,
    ) -> Response {
        let caller = &req.principal;
        if !authorized(host, caller, permission) {
            return Response::error(403, "forbidden");
        }
        if req.body.len() > 8 * 1024 * 1024 {
            return Response::error(413, "payload_too_large");
        }
        let Some(control) = &self.0 else {
            return unavailable();
        };
        if route == "/credentials" {
            if !matches!(caller.role.as_str(), "owner" | "admin" | "superadmin") {
                return Response::error(403, "forbidden");
            }
            let Ok(input) = req.json_body::<EvalCredentialDto>() else {
                return invalid();
            };
            return update_credential(host, control, caller, input).await;
        }
        let (Some(path), Some(body)) = (resolve_path(route, &req), payload(route, &req)) else {
            return invalid();
        };
        let mut credentials = Credentials::default();
        if matches!(
            (req.method.as_str(), route),
            ("GET", "/catalog") | ("POST", "/runs" | "/runs/estimate" | "/runs/{id}/retry")
        ) {
            let bindings = match control.bindings(caller, None).await {
                Ok(bindings) => bindings,
                Err(response) => return response,
            };
            let Some(keys) = Credentials::read(host, &caller.tenant_id, &bindings).await else {
                return unavailable();
            };
            credentials = keys;
        }
        control
            .send(caller, &req.method, &path, body, &credentials)
            .await
    }
}

async fn update_credential(
    host: &ScopedHostApi,
    control: &Control,
    caller: &PrincipalContext,
    input: EvalCredentialDto,
) -> Response {
    let provider = input.provider.as_str();
    if !PROVIDERS.contains(&provider)
        || input
            .api_key
            .as_deref()
            .is_some_and(|key| !control::valid_key(key))
    {
        return invalid();
    }
    let tenant = &caller.tenant_id;
    let active = match control.bindings(caller, None).await {
        Ok(bindings) => bindings,
        Err(response) => return response,
    };
    let previous = active.id(provider);
    // Store the candidate under a fresh immutable name before the service
    // atomically swaps its active pointer and cancels jobs using the old one.
    let binding = if let Some(value) = input.api_key {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let key = format!("providers.{provider}.{id}");
        if host.secret_set(tenant, &key, &value).await.is_err() {
            return unavailable();
        }
        Some(id)
    } else {
        None
    };
    let change = json!({"provider":provider, "previous":previous, "binding":binding});
    let activated = match control.bindings(caller, Some(change)).await {
        Ok(active) if active.id(provider) == binding.as_deref() => active,
        Err(response) if response.status == 409 => {
            // A definitive CAS conflict means this generation was never live.
            if let Some(id) = binding {
                let _ = host
                    .secret_delete(tenant, &format!("providers.{provider}.{id}"))
                    .await;
            }
            return response;
        }
        // A lost reply could hide a successful commit. Retain both records.
        _ => return unavailable(),
    };
    if let Some(id) = previous {
        // Cleanup is best effort. An inactive generation is never selected.
        let _ = host
            .secret_delete(tenant, &format!("providers.{provider}.{id}"))
            .await;
    }
    Response::ok_json(&EvalProvidersDto {
        providers: activated.names(),
    })
}

#[cfg(test)]
mod tests;
