//! CubeSandbox authoritative remote state probing, pre-validated resume, and durable
//! post-create volume-mount contract verification with fail-closed cleanup.

use reqwest::StatusCode;
use serde_json::json;

use super::{CubeSandboxProvider, CONTROL_PLANE_TIMEOUT};
use crate::cubesandbox_client::validate_cube_path_id;
use crate::cubesandbox_config::{CubeCreateResponse, CubeVolumeMountDto};
use crate::cubesandbox_http::{
    classify_cube_http_error, read_bounded_err_text, CubeEndpointScope, MAX_CUBE_JSON_BYTES,
};
use crate::provider::{
    now_ms, CloudSandboxProvider, SandboxInstance, SandboxProviderError, SandboxProviderResult,
    SandboxState,
};
use crate::provider_workspace::{verify_durable_volume_mounts_contract, VolumeMountSpec};

impl CubeSandboxProvider {
    /// Merge remote `GET /sandboxes/{id}` snapshot with local-only cached fields
    /// (`access_token`, `created_at_ms`, `workdir`, `endpoint`) while keeping all
    /// remote lifecycle/mount/persistence fields strictly authoritative.
    fn merge_remote_with_cache(
        &self,
        sandbox_id: &str,
        mut remote: SandboxInstance,
    ) -> SandboxInstance {
        if let Some(cached) = self.cached_instance(sandbox_id) {
            remote.access_token = cached.access_token;
            remote.created_at_ms = cached.created_at_ms;
            remote.workdir = cached.workdir;
            if let Some(ep) = cached.endpoint {
                remote.endpoint = Some(ep);
            }
            if !remote.metadata.contains_key("agistack_tenant") {
                remote.tenant_id = cached.tenant_id;
            }
            if !remote.metadata.contains_key("agistack_session") {
                remote.session_id = cached.session_id;
            }
        }
        remote
    }

    pub(super) async fn cube_get_sandbox(
        &self,
        sandbox_id: &str,
    ) -> SandboxProviderResult<Option<SandboxInstance>> {
        let sandbox_id = validate_cube_path_id("sandbox_id", sandbox_id)?;
        match self.fetch_remote_sandbox(sandbox_id).await? {
            Some(remote) => {
                let merged = self.merge_remote_with_cache(sandbox_id, remote);
                if let Ok(mut guard) = self.instances.write() {
                    let cached = guard
                        .entry(sandbox_id.to_string())
                        .or_insert_with(|| merged.clone().into());
                    if cached.instance.sandbox_id != merged.sandbox_id
                        || cached.instance.volume_mounts != merged.volume_mounts
                        || merged.state != SandboxState::Running
                    {
                        cached.tokenless_origin = None;
                    }
                    cached.instance = merged.clone();
                }
                Ok(Some(merged))
            }
            None => {
                if let Ok(mut guard) = self.instances.write() {
                    guard.remove(sandbox_id);
                }
                Ok(None)
            }
        }
    }

    pub(super) async fn cube_resume_sandbox(
        &self,
        sandbox_id: &str,
    ) -> SandboxProviderResult<SandboxInstance> {
        let sandbox_id = validate_cube_path_id("sandbox_id", sandbox_id)?;
        // Validate local registration, remote existence, tenant/session identity, and Paused
        // state BEFORE issuing `POST /sandboxes/{id}/resume` so failures never mutate remote state.
        let cached = self
            .cached_instance(sandbox_id)
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;
        let mut live = self
            .cube_get_sandbox(sandbox_id)
            .await?
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;

        if live.tenant_id != cached.tenant_id
            || (!live.session_id.is_empty()
                && !cached.session_id.is_empty()
                && live.session_id != cached.session_id)
        {
            return Err(SandboxProviderError::Conflict(format!(
                "refusing to resume sandbox '{sandbox_id}': remote tenant/session identity does not match local lease"
            )));
        }
        if live.state != SandboxState::Paused {
            return Err(SandboxProviderError::Conflict(format!(
                "cannot resume sandbox '{sandbox_id}' in state {:?}; expected Paused",
                live.state
            )));
        }

        let cfg = self.config();
        let headers = self.control_headers(&cfg)?;
        let (_, virtual_host) = self.envd_route(&cfg, sandbox_id, None);
        let _ = self.envd_headers(&cfg, &virtual_host, live.access_token.as_deref())?;
        let (client, url) = self.prepare_request(
            &self.api_url(&cfg, &format!("/sandboxes/{sandbox_id}/resume")),
            &CubeEndpointScope::from_config(&cfg),
            CONTROL_PLANE_TIMEOUT,
            MAX_CUBE_JSON_BYTES,
        )?;
        let resp = client
            .post(url)
            .headers(headers)
            .json(&json!({ "timeout": cfg.default_timeout_secs }))
            .send()
            .await
            .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let err_body = read_bounded_err_text(resp).await;
            if status == StatusCode::NOT_FOUND {
                if let Ok(mut guard) = self.instances.write() {
                    guard.remove(sandbox_id);
                }
            }
            return Err(classify_cube_http_error(
                &self.provider_id,
                &format!("resume sandbox '{sandbox_id}' failed"),
                status,
                Some(&err_body),
            ));
        }

        live.state = SandboxState::Running;
        live.last_used_at_ms = now_ms();
        if let Ok(mut guard) = self.instances.write() {
            guard.insert(sandbox_id.to_string(), live.clone().into());
        }
        Ok(live)
    }

    /// Clean up a newly created durable sandbox that violated the requested mount contract and
    /// verify remote absence. Returns `DurabilityViolation` ONLY when absence is confirmed;
    /// otherwise returns `Unavailable` so callers keep pending-create reconciliation fail-closed.
    async fn cube_cleanup_noncompliant_sandbox(
        &self,
        sandbox_id: &str,
        violation_reason: String,
    ) -> SandboxProviderError {
        if let Ok(mut guard) = self.instances.write() {
            guard.remove(sandbox_id);
        }
        if let Err(del_err) = self.destroy_sandbox(sandbox_id).await {
            return SandboxProviderError::Unavailable(
                self.provider_id.clone(),
                format!(
                    "durable sandbox '{sandbox_id}' violated mount contract ({violation_reason}) and cleanup DELETE failed ({del_err}); reconciliation required"
                ),
            );
        }
        let absence_confirmed = match self.list_remote_sandboxes().await {
            Ok(remote) => remote.iter().all(|s| s.sandbox_id != sandbox_id),
            Err(SandboxProviderError::Unsupported(_, _)) => {
                matches!(self.fetch_remote_sandbox(sandbox_id).await, Ok(None))
            }
            Err(_) => false,
        };
        if absence_confirmed {
            SandboxProviderError::DurabilityViolation(violation_reason)
        } else {
            SandboxProviderError::Unavailable(
                self.provider_id.clone(),
                format!(
                    "durable sandbox '{sandbox_id}' violated mount contract ({violation_reason}) and could not be confirmed absent after DELETE; reconciliation required"
                ),
            )
        }
    }

    /// Verify actual returned/queried volume mounts satisfy the durable creation contract.
    /// Never fabricates mounts from the request when `require_durable_volume == true`.
    async fn cube_verify_durable_creation(
        &self,
        created: &mut CubeCreateResponse,
        requested_template: &str,
        workdir: &str,
        expected_mounts: &[VolumeMountSpec],
    ) -> SandboxProviderResult<Vec<VolumeMountSpec>> {
        let sandbox_id = &created.sandbox_id;
        // CubeAPI v0.9.1 echoes the requested alias in POST.templateID. Pin the
        // resolved ID on the creation GET, before publishing a tokenless lease.
        let tokenless = created.envd_access_token.is_none();
        let resolve_alias = tokenless && created.alias.as_deref() == Some(requested_template);
        if tokenless
            && created
                .template_id
                .as_deref()
                .is_some_and(|id| id != requested_template)
        {
            return Err(self
                .cube_cleanup_noncompliant_sandbox(
                    sandbox_id,
                    "unexpected template ID on create".into(),
                )
                .await);
        }
        if !created.volume_mounts.is_empty() {
            let actual: Vec<VolumeMountSpec> = std::mem::take(&mut created.volume_mounts)
                .into_iter()
                .map(VolumeMountSpec::from)
                .collect();
            match verify_durable_volume_mounts_contract(&actual, expected_mounts, workdir) {
                Ok(verified) if !resolve_alias => return Ok(verified),
                Ok(_) => {}
                Err(err) => {
                    return Err(self
                        .cube_cleanup_noncompliant_sandbox(sandbox_id, err.to_string())
                        .await)
                }
            }
        }

        match self.fetch_remote_with_alias(sandbox_id).await {
            Ok(Some((remote, alias))) => {
                if remote.sandbox_id != *sandbox_id
                    || (resolve_alias && alias.as_deref() != Some(requested_template))
                {
                    return Err(self
                        .cube_cleanup_noncompliant_sandbox(
                            sandbox_id,
                            "sandbox identity or template alias mismatch on confirmation GET"
                                .into(),
                        )
                        .await);
                }
                if resolve_alias {
                    created.template_id = Some(remote.template_id);
                }
                if !matches!(remote.state, SandboxState::Running | SandboxState::Starting) {
                    let reason = format!(
                        "durable sandbox '{sandbox_id}' reported abnormal state {:?} during creation verification",
                        remote.state
                    );
                    return Err(self
                        .cube_cleanup_noncompliant_sandbox(sandbox_id, reason)
                        .await);
                }
                match verify_durable_volume_mounts_contract(
                    &remote.volume_mounts,
                    expected_mounts,
                    workdir,
                ) {
                    Ok(verified) => Ok(verified),
                    Err(err) => Err(self
                        .cube_cleanup_noncompliant_sandbox(sandbox_id, err.to_string())
                        .await),
                }
            }
            Ok(None) => {
                let reason = format!(
                    "durable sandbox '{sandbox_id}' was not found on confirmation GET /sandboxes/{sandbox_id}"
                );
                Err(self
                    .cube_cleanup_noncompliant_sandbox(sandbox_id, reason)
                    .await)
            }
            Err(probe_err) => {
                let reason =
                    format!("durable sandbox '{sandbox_id}' confirmation GET failed: {probe_err}");
                let _ = self.destroy_sandbox(sandbox_id).await;
                Err(SandboxProviderError::Unavailable(
                    self.provider_id.clone(),
                    reason,
                ))
            }
        }
    }

    /// Poll `envd /health` using the pooled HTTP client until `cfg.envd_ready_timeout_ms` expires.
    pub(super) async fn wait_envd_ready(
        &self,
        cfg: &crate::cubesandbox_config::CubeSandboxConfig,
        base_url: &str,
        scope: &CubeEndpointScope,
        headers: &reqwest::header::HeaderMap,
    ) -> SandboxProviderResult<()> {
        let timeout_ms = if cfg.envd_ready_timeout_ms == 0 {
            crate::cubesandbox_config::default_envd_ready_timeout_ms()
        } else {
            cfg.envd_ready_timeout_ms.clamp(50, 120_000)
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let health_url = format!("{}/health", base_url.trim_end_matches('/'));
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            // Fixed per-probe client timeout prevents churning CubeHttpClientPool keys as
            // `remaining` shrinks; the outer `tokio::time::timeout(remaining, ...)` enforces
            // the exact wall-clock deadline.
            let (client, url) = self.prepare_request(
                &health_url,
                scope,
                std::time::Duration::from_secs(2),
                MAX_CUBE_JSON_BYTES,
            )?;
            if let Ok(Ok(resp)) =
                tokio::time::timeout(remaining, client.get(url).headers(headers.clone()).send())
                    .await
            {
                if resp.status().as_u16() == 204 || resp.status().is_success() {
                    return Ok(());
                }
            }
            let after = tokio::time::Instant::now();
            if after >= deadline {
                break;
            }
            tokio::time::sleep(
                std::time::Duration::from_millis(100)
                    .min(deadline.saturating_duration_since(after)),
            )
            .await;
        }
        Err(SandboxProviderError::Unavailable(
            self.provider_id.clone(),
            format!("envd /health probe timed out after {timeout_ms}ms"),
        ))
    }

    /// Best-effort bounded 3s `DELETE /sandboxes/{id}` cleanup when post-create readiness fails,
    /// preventing orphan MicroVM leaks.
    pub(super) async fn cleanup_orphan_sandbox_best_effort(&self, sandbox_id: &str) {
        if let Ok(mut guard) = self.instances.write() {
            guard.remove(sandbox_id);
        }
        let Ok(sandbox_id) = validate_cube_path_id("sandbox_id", sandbox_id) else {
            return;
        };
        let cfg = self.config();
        let Ok(headers) = self.control_headers(&cfg) else {
            return;
        };
        let Ok((client, url)) = self.prepare_request(
            &self.api_url(&cfg, &format!("/sandboxes/{sandbox_id}")),
            &CubeEndpointScope::from_config(&cfg),
            std::time::Duration::from_secs(3),
            MAX_CUBE_JSON_BYTES,
        ) else {
            return;
        };
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.delete(url).headers(headers).send(),
        )
        .await;
        match res {
            Ok(Ok(resp))
                if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND => {}
            Ok(Ok(resp)) => {
                tracing::warn!(
                    sandbox_id = %sandbox_id,
                    status = %resp.status(),
                    "best-effort orphan CubeSandbox DELETE returned non-success status"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    sandbox_id = %sandbox_id,
                    error = %err,
                    "best-effort orphan CubeSandbox DELETE failed"
                );
            }
            Err(_) => {
                tracing::warn!(
                    sandbox_id = %sandbox_id,
                    "best-effort orphan CubeSandbox DELETE timed out after 3s"
                );
            }
        }
    }

    pub(super) async fn cube_create_sandbox(
        &self,
        spec: crate::provider::SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        let validated_mounts =
            crate::provider_workspace::validate_volume_mounts(&spec.volume_mounts)?;
        let cfg = self.config();
        let workdir = spec.workdir.unwrap_or_else(|| cfg.default_workdir.clone());
        if spec.require_durable_volume {
            crate::provider_workspace::ensure_durable_workdir_mount(&validated_mounts, &workdir)?;
        }
        let template_id = spec
            .template_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cfg.default_template_id.clone());
        let timeout = spec.timeout_secs.unwrap_or(cfg.default_timeout_secs);
        let mut metadata = spec.metadata.clone();
        metadata.insert("agistack_tenant".into(), spec.tenant_id.clone());
        metadata.insert("agistack_session".into(), spec.session_id.clone());

        let mut payload = serde_json::Map::new();
        payload.insert("templateID".into(), json!(template_id));
        payload.insert("timeout".into(), json!(timeout));
        payload.insert("metadata".into(), json!(metadata));
        payload.insert("envVars".into(), json!(spec.env_vars));
        payload.insert(
            "allowInternetAccess".into(),
            json!(spec.allow_internet_access || cfg.allow_internet_access),
        );
        if !validated_mounts.is_empty() {
            let wire_mounts: Vec<CubeVolumeMountDto> = validated_mounts
                .iter()
                .map(|m| CubeVolumeMountDto {
                    name: m.volume_id.clone(),
                    path: m.mount_path.clone(),
                    read_only: m.read_only,
                })
                .collect();
            payload.insert("volumeMounts".into(), json!(wire_mounts));
        }

        let headers = self.control_headers(&cfg)?;
        let scope = CubeEndpointScope::from_config(&cfg);
        let (client, url) = self.prepare_request(
            &self.api_url(&cfg, "/sandboxes"),
            &scope,
            CONTROL_PLANE_TIMEOUT,
            MAX_CUBE_JSON_BYTES,
        )?;
        // Non-idempotent POST /sandboxes MUST NEVER be blindly retried.
        let resp = client
            .post(url)
            .headers(headers)
            .json(&serde_json::Value::Object(payload))
            .send()
            .await
            .map_err(|e| SandboxProviderError::Transport(e.to_string()))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_bounded_err_text(resp).await;
            if status == StatusCode::CONFLICT {
                return Err(SandboxProviderError::Conflict(format!(
                    "POST /sandboxes conflict ({status}): {text}"
                )));
            }
            return Err(SandboxProviderError::Unavailable(
                self.provider_id.clone(),
                format!("POST /sandboxes failed ({status}): {text}"),
            ));
        }

        let mut created: CubeCreateResponse =
            agistack_net_guard::read_response_json_strict(resp, MAX_CUBE_JSON_BYTES)
                .await
                .map_err(crate::cubesandbox_http::map_net_guard_err)?;
        if created.sandbox_id.trim().is_empty() {
            return Err(SandboxProviderError::Transport(
                "POST /sandboxes returned empty sandboxID".into(),
            ));
        }
        validate_cube_path_id("sandbox_id", &created.sandbox_id)?;

        let response_mounts = if spec.require_durable_volume {
            self.cube_verify_durable_creation(
                &mut created,
                &template_id,
                &workdir,
                &validated_mounts,
            )
            .await?
        } else if created.volume_mounts.is_empty() {
            validated_mounts
        } else {
            created
                .volume_mounts
                .into_iter()
                .map(VolumeMountSpec::from)
                .collect()
        };

        let (envd_base, virtual_host) =
            self.envd_route(&cfg, &created.sandbox_id, created.domain.as_deref());
        // In non-durable mode there is no pending-create reconciler, so immediately delete
        // the newly provisioned MicroVM on header/readiness failure to prevent orphan leaks.
        // In durable volume mode (`require_durable_volume == true`), SessionSandboxManager owns
        // single-writer Condition A reconciliation (`GET /sandboxes` -> `DELETE` -> confirm absent)
        // and relies on observing the failed create before clearing `pending_durable_create`.
        let envd_headers =
            match self.envd_headers(&cfg, &virtual_host, created.envd_access_token.as_deref()) {
                Ok(h) => h,
                Err(err) => {
                    if !spec.require_durable_volume {
                        self.cleanup_orphan_sandbox_best_effort(&created.sandbox_id)
                            .await;
                    }
                    return Err(err);
                }
            };
        if let Err(err) = self
            .wait_envd_ready(&cfg, &envd_base, &scope, &envd_headers)
            .await
        {
            if !spec.require_durable_volume {
                self.cleanup_orphan_sandbox_best_effort(&created.sandbox_id)
                    .await;
            }
            return Err(err);
        }

        let merged_meta = if created.metadata.is_empty() {
            metadata
        } else {
            created.metadata
        };
        let now = now_ms();
        let instance = SandboxInstance {
            sandbox_id: created.sandbox_id.clone(),
            provider_id: self.provider_id.clone(),
            tenant_id: spec.tenant_id,
            session_id: spec.session_id,
            template_id: created.template_id.unwrap_or(template_id),
            state: SandboxState::Running,
            workdir,
            access_token: created.envd_access_token,
            endpoint: Some(envd_base),
            created_at_ms: now,
            last_used_at_ms: now,
            volume_mounts: response_mounts,
            backend: created.backend,
            pause_snapshot_id: None,
            pause_remote_status: None,
            metadata: merged_meta,
        };
        let current = self.config.read().ok();
        if let Ok(mut guard) = self.instances.write() {
            let tokenless_origin = (spec.require_durable_volume
                && instance.access_token.is_none()
                && current.as_deref() == Some(&cfg))
            .then(uuid::Uuid::new_v4);
            guard.insert(
                created.sandbox_id,
                super::CachedInstance {
                    instance: instance.clone(),
                    tokenless_origin,
                },
            );
        }
        Ok(instance)
    }
}
