//! Signed evaluation UI and command admission. The transport can only
//! consume the original request for an operation selected by this release.
use agistack_evals_contracts::operations::{operation, public_body, valid_id, ID, MANAGE};
use agistack_plugin_sdk::{PluginHttpRequest, PluginHttpResponse};

pub fn manifest() -> agistack_plugin_sdk::PluginManifestV2 {
    agistack_plugin_sdk::plugin_manifest!()
}

fn reject(status: u16, reason: &str) -> PluginHttpResponse {
    PluginHttpResponse {
        status,
        headers: [
            ("cache-control".into(), "no-store".into()),
            ("content-type".into(), "application/json".into()),
        ]
        .into(),
        body: serde_json::json!({"error":reason}).to_string().into_bytes(),
    }
}

/// A release can decline a command locally. The Host always repeats the
/// transport checks on the original bytes, including large suite imports.
pub fn plan(req: &PluginHttpRequest) -> Result<&'static str, PluginHttpResponse> {
    let invalid = || reject(400, "invalid_request");
    if req.plugin_id != ID {
        return Err(reject(403, "forbidden"));
    }
    let path = req.relative_path.trim_end_matches('/');
    let pattern = match (
        path.split('/').collect::<Vec<_>>().as_slice(),
        req.path_params.get("id"),
    ) {
        (["", "runs", item], Some(id)) if id.as_str() == *item => "/runs/{id}",
        (["", "trials", item], Some(id)) if id.as_str() == *item => "/trials/{id}",
        (["", "runs", item, "export"], Some(id)) if id.as_str() == *item => "/runs/{id}/export",
        (["", "runs", item, "cancel"], Some(id)) if id.as_str() == *item => "/runs/{id}/cancel",
        (["", "runs", item, "retry"], Some(id)) if id.as_str() == *item => "/runs/{id}/retry",
        (["", "suites", item, "publish"], Some(id)) if id.as_str() == *item => {
            "/suites/{id}/publish"
        }
        (["", "suites", item, "revoke"], Some(id)) if id.as_str() == *item => "/suites/{id}/revoke",
        (_, None) if !path.contains('{') => path,
        _ => return Err(invalid()),
    };
    if req.path_params.get("id").is_some_and(|id| !valid_id(id)) {
        return Err(invalid());
    }
    let (command, permission) =
        operation(&req.method, pattern).ok_or_else(PluginHttpResponse::not_found)?;
    if permission == MANAGE {
        if !matches!(
            req.principal.role.as_str(),
            "owner" | "admin" | "superadmin"
        ) {
            return Err(reject(403, "forbidden"));
        }
        // Fail closed if a Host exposes private input to the guest ABI.
        if !req.body.is_empty() {
            return Err(reject(503, "evals_unavailable"));
        }
    } else if !req.body.is_empty() && public_body(command, &req.body).is_none() {
        return Err(invalid());
    }
    Ok(command)
}

#[cfg(target_arch = "wasm32")]
mod guest {
    use agistack_evals_contracts::operations::PORT;
    use agistack_plugin_sdk::{
        agistack_plugin, async_trait, AgiStackPlugin, GuestHostApi, PluginError, PluginHttpRequest,
        PluginHttpResponse, PluginManifestV2,
    };

    #[agistack_plugin(EvalsGuestFactory)]
    #[derive(Default)]
    pub struct EvalsGuest;

    #[async_trait(?Send)]
    impl AgiStackPlugin for EvalsGuest {
        fn manifest() -> PluginManifestV2 {
            Self::build_manifest()
        }

        async fn activate(&mut self, _: &GuestHostApi) -> Result<(), PluginError> {
            Ok(())
        }

        async fn handle_route(
            &self,
            req: PluginHttpRequest,
            host: &GuestHostApi,
        ) -> Result<PluginHttpResponse, PluginError> {
            match super::plan(&req) {
                Ok(command) => host.resource_route(PORT, command).await,
                Err(reply) => Ok(reply),
            }
        }
    }
}

#[cfg(test)]
mod tests;
