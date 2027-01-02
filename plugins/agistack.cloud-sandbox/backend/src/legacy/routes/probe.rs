//! A connectivity test never writes the vault, changes providers or creates a sandbox.
use super::*;
use crate::legacy::config::CloudSandboxRuntimeConfig;

pub(super) fn candidate_key(
    live: agistack_sandbox_provider::CubeSandboxConfig,
    cfg: &CloudSandboxRuntimeConfig,
    raw: Option<&str>,
) -> Result<Option<String>, PluginHttpResponse> {
    match raw {
        Some(raw) => Ok((!raw.trim().is_empty()).then(|| raw.trim().to_owned())),
        None if live.api_key.is_none()
            || live.api_url.trim_end_matches('/')
                == cfg.cubesandbox_api_url.trim_end_matches('/') =>
        {
            Ok(live.api_key)
        }
        None => Err(json_err(
            400,
            "provide a new key for the changed CubeAPI endpoint",
        )),
    }
}

// Show only the origin of a validated control endpoint. The provider's free-form
// health message can contain paths, credentials or low-level connection errors.
fn origin(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or_default();
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    if !matches!(scheme, "https" | "http")
        || authority.is_empty()
        || !authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c))
    {
        return "CubeAPI".into();
    }
    format!("{scheme}://{authority}")
}

pub(super) async fn check(st: &CloudSandboxState, raw: &[u8]) -> PluginHttpResponse {
    let draft = !raw.is_empty();
    let mut cfg = st.config.read().unwrap_or_else(|e| e.into_inner()).clone();
    let current = st.cube_provider.config();
    let (provider, target): (Arc<dyn CloudSandboxProvider>, String) = if draft {
        let body: ConfigureCloudSandboxRequest = match serde_json::from_slice(raw) {
            Ok(body) => body,
            Err(_) => return json_err(400, "invalid test configuration"),
        };
        if body.active_provider.is_none() {
            return json_err(400, "missing test provider");
        }
        cfg.apply_configure_request(&body);
        if cfg.fallback_provider.as_ref().is_some_and(|id| {
            matches!(id.as_str(), "local" | "os_local")
                || cfg.fallback_enabled && st.manager.registry().get(id).is_none()
        }) {
            return json_err(400, "invalid fallback provider");
        }
        let key = match candidate_key(current, &cfg, body.cubesandbox_api_key.as_deref()) {
            Ok(key) => key,
            Err(response) => return response,
        };
        let cube = match CubeSandboxProvider::new(CloudSandboxPlugin::build_cube_config(&cfg, key))
        {
            Ok(cube) => cube,
            Err(_) => return json_err(400, "invalid CubeAPI configuration"),
        };
        let docker = CloudSandboxPlugin::build_docker_config(&cfg, &st.docker_hardening);
        if DockerCloudSandboxProvider::validate_config(&docker).is_err() {
            return json_err(400, "invalid Docker configuration");
        }
        match cfg.active_provider.as_str() {
            "cubesandbox" => (Arc::new(cube), origin(&cfg.cubesandbox_api_url)),
            "docker" => (
                Arc::new(DockerCloudSandboxProvider::new(docker)),
                "Docker".into(),
            ),
            id => match st.manager.registry().get(id) {
                Some(provider) => (provider, id.to_owned()),
                None => return json_err(400, "unknown test provider"),
            },
        }
    } else {
        let active = st.manager.active_provider();
        let target = match active.provider_id() {
            "cubesandbox" => origin(&current.api_url),
            "docker" => "Docker".into(),
            id => id.to_owned(),
        };
        (active, target)
    };
    let id = provider.provider_id().to_owned();
    match provider.health_check().await {
        Ok(health) if health.provider_id == id => {
            PluginHttpResponse::ok_json(&TestCloudSandboxResponse {
                provider_id: id,
                draft,
                target,
                healthy: health.healthy,
                latency_ms: health.latency_ms,
                message: if health.healthy {
                    "connected"
                } else {
                    "connection failed"
                }
                .into(),
            })
        }
        _ => json_err(502, "provider health unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_different_control_plane_never_inherits_the_saved_key() {
        let mut cfg = CloudSandboxRuntimeConfig::default();
        let live =
            CloudSandboxPlugin::build_cube_config(&cfg, Some("local-test-placeholder".into()));
        cfg.cubesandbox_api_url = "https://other.invalid".into();
        assert!(candidate_key(live.clone(), &cfg, None).is_err());
        assert!(matches!(
            candidate_key(live.clone(), &cfg, Some("")),
            Ok(None)
        ));
        assert!(matches!(candidate_key(live, &cfg, Some("new")),Ok(Some(k)) if k=="new"));
    }
}
