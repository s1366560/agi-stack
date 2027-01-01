//! Fixed Cloud evaluation transport. A signed guest selects a command and
//! cannot provide an origin, authority, credentials or replacement request.
mod control;
#[cfg(feature = "legacy")]
mod legacy;

use std::sync::Arc;

use agistack_evals_contracts::{
    operations::{operation, public_body, valid_id, ID, MAX_BODY, PORT},
    EvalCredentialDto, EvalProvidersDto,
};
use agistack_runtime::{
    manifest::resource_ports::CAP_EVAL_TRANSPORT, route_handler, HostKernel, PluginHttpRequest,
    PluginHttpResponse as Response, PrincipalContext, RouteAuthMode, RuntimeError, RuntimeResult,
    ScopedHostApi,
};
use serde_json::{json, Value};

use self::control::{Control, Credentials, PROVIDERS};

/// Keep the HTTP pool private across compatible releases. Each activation
/// gets its own one-shot route proofs and an independently checked grant set.
pub fn register(
    kernel: &HostKernel,
    project: String,
    origin: Option<String>,
    token: Option<String>,
) -> RuntimeResult<()> {
    let pool = std::sync::OnceLock::new();
    let load = Arc::new(move || {
        pool.get_or_init(|| {
            let control = origin
                .as_deref()
                .zip(token.as_deref())
                .and_then(|(url, token)| Control::new(project.clone(), url, token))
                .map(Arc::new);
            Transport(control)
        })
        .clone()
    });
    #[cfg(feature = "legacy")]
    {
        let factory = load.clone();
        kernel.register_guest_adapter(legacy::manifest(), move || {
            Arc::new(legacy::Adapter(factory()))
        })?;
    }
    kernel.register_resource_port(
        ID,
        PORT,
        CAP_EVAL_TRANSPORT,
        &["evals:transport", "secret:self"],
        move |host| {
            let transport = load();
            async move {
                host.resource_operations(
                    |private| transport.bind(private),
                    |method, path| operation(method, path).map(|(op, _)| op),
                )
            }
        },
    )
}

#[derive(Clone)]
struct Transport(Option<Arc<Control>>);

impl Transport {
    fn bind(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        for route in &host.manifest().routes {
            let unsupported = || RuntimeError::Other("invalid evaluation operation".into());
            let Some((op, permission)) = operation(&route.method, &route.path) else {
                // Guest-only endpoints never register a privileged handler.
                // A v2 adapter has no guest implementation for unknown paths.
                if host.manifest().delivery.is_some() && route.auth == RouteAuthMode::Required {
                    continue;
                }
                return Err(unsupported());
            };
            if route.auth != RouteAuthMode::Required
                || route.permission.as_deref() != Some(permission)
            {
                return Err(unsupported());
            }
            let api = host.clone();
            let transport = self.clone();
            let pattern = route.path.clone();
            host.routes_register(
                &route.method,
                &route.path,
                route_handler(move |req| {
                    let host = api.clone();
                    let transport = transport.clone();
                    let route = pattern.clone();
                    async move {
                        let mut response =
                            transport.dispatch(&host, req, &route, op, permission).await;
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
    let grants: &[&str] = &[
        "event:request:host.eval_transport",
        "evals:transport",
        "secret:self",
    ];
    #[cfg(feature = "legacy")]
    let grants = if host.manifest().schema_version == "2.1" {
        &["event:request:host.service.evals", "secret:self"][..]
    } else {
        grants
    };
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
        && grants
            .iter()
            .all(|grant| host.require_capability(&caller.tenant_id, grant).is_ok())
}

fn resolve_path(route: &str, req: &PluginHttpRequest) -> Option<String> {
    if !route.contains("{id}") {
        return Some(route.into());
    }
    let id = req.param("id")?;
    if !valid_id(id) {
        return None;
    }
    Some(route.replace("{id}", id))
}

impl Transport {
    async fn dispatch(
        &self,
        host: &ScopedHostApi,
        req: PluginHttpRequest,
        route: &str,
        op: &str,
        permission: &str,
    ) -> Response {
        let caller = &req.principal;
        if !authorized(host, caller, permission) {
            return Response::error(403, "forbidden");
        }
        if req.body.len() > MAX_BODY {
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
        let (Some(path), Some(body)) = (resolve_path(route, &req), public_body(op, &req.body))
        else {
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
