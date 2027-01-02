use super::*;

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

pub(super) fn status(raw: Value) -> Outcome<Response> {
    let cfg: Configuration = decode(raw["config"].clone())?;
    let caps: SandboxProviderCapabilitiesDto = decode(raw["capabilities"].clone())?;
    let dto = CloudSandboxStatusDto {
        active_provider: cfg.active_provider,
        effective_provider: decode(raw["effective_provider"].clone())?,
        fallback_provider: decode(raw["fallback_provider"].clone())?,
        fallback_enabled: decode(raw["fallback_enabled"].clone())?,
        degraded: decode(raw["degraded"].clone())?,
        fallback_reason: decode(raw["fallback_reason"].clone())?,
        display_name: decode(raw["display_name"].clone())?,
        lifecycle: cfg.lifecycle,
        durable_workspace_supported: cfg.persistence_mode == "durable_volume"
            && caps.supports_durable_workspace,
        persistence_mode: cfg.persistence_mode,
        idle_timeout_secs: cfg.idle_timeout_secs,
        allow_internet_access: cfg.allow_internet_access,
        remote_fs_enabled: caps.supports_remote_fs,
        cubesandbox_api_url: cfg.cubesandbox_api_url,
        cubesandbox_domain: cfg.cubesandbox_domain,
        cubesandbox_proxy_node_ip: cfg.cubesandbox_proxy_node_ip,
        cubesandbox_proxy_port: cfg.cubesandbox_proxy_port,
        cubesandbox_template_id: cfg.cubesandbox_template_id,
        cubesandbox_has_api_key: decode(raw["has_key"].clone())?,
        docker_image: cfg.docker_image,
        active_sandbox_count: decode(raw["count"].clone())?,
        capabilities: caps,
    };
    Ok(response(200, dto))
}

fn candidate(
    mut cfg: Configuration,
    patch: &ConfigureCloudSandboxRequest,
) -> Outcome<Configuration> {
    cfg.apply_request(patch);
    if matches!(cfg.fallback_provider.as_deref(), Some("local" | "os_local")) {
        return Err(error(400, "invalid fallback provider"));
    }
    match cfg.persistence_mode.as_str() {
        "durable_volume" => {
            if patch.fallback_enabled == Some(true)
                || patch
                    .fallback_provider
                    .as_deref()
                    .is_some_and(|v| !v.trim().is_empty())
            {
                return Err(error(400, "durable_volume mode forbids automatic fallback"));
            }
            if cfg.lifecycle != "per_session" {
                return Err(error(
                    400,
                    "durable_volume mode requires lifecycle 'per_session'",
                ));
            }
            cfg.fallback_enabled = false;
            cfg.fallback_provider = None;
        }
        "ephemeral_local_dev" => {}
        _ => return Err(error(400, "invalid persistence_mode")),
    }
    Ok(cfg)
}

pub(super) async fn configure(req: &Request, host: &impl Port) -> Outcome<Response> {
    let patch: ConfigureCloudSandboxRequest = body(req)?;
    let raw = host.call(Operation::ReadConfiguration).await?;
    let revision = decode(raw["revision"].clone())?;
    let config = candidate(decode(raw["config"].clone())?, &patch)?;
    let next = host
        .call(Operation::Transition { revision, config })
        .await?;
    let caps: SandboxProviderCapabilitiesDto = decode(next["capabilities"].clone())?;
    host.rebound(json!({
        "provider_id":next["provider_id"],"display_name":next["display_name"],
        "persistence_mode":next["persistence_mode"],
    }))
    .await;
    Ok(response(
        200,
        json!({
            "ok":true, "active_provider":next["provider_id"],"display_name":next["display_name"],
            "persistence_mode":next["persistence_mode"],
            "durable_workspace_supported": next["persistence_mode"]=="durable_volume" && caps.supports_durable_workspace,
        }),
    ))
}

pub(super) async fn probe(req: &Request, host: &impl Port) -> Outcome<Response> {
    let draft = !req.body.is_empty();
    let op = if draft {
        let patch: ConfigureCloudSandboxRequest = body(req)?;
        if patch.active_provider.is_none() {
            return Err(error(400, "missing test provider"));
        }
        let raw = host.call(Operation::ReadConfiguration).await?;
        let cfg = candidate(decode(raw["config"].clone())?, &patch)?;
        Operation::Probe { draft: Some(cfg) }
    } else {
        Operation::Probe { draft: None }
    };
    let raw = host.call(op).await?;
    let provider_id: String = decode(raw["provider_id"].clone())?;
    let target = match provider_id.as_str() {
        "cubesandbox" => origin(raw["api_url"].as_str().unwrap_or_default()),
        "docker" => "Docker".to_owned(),
        id => id.to_owned(),
    };
    let healthy = decode(raw["healthy"].clone())?;
    Ok(response(
        200,
        TestCloudSandboxResponse {
            provider_id,
            draft,
            target,
            healthy,
            latency_ms: decode(raw["latency_ms"].clone())?,
            message: if healthy {
                "connected"
            } else {
                "connection failed"
            }
            .into(),
        },
    ))
}
