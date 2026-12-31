//! Cross-Pod warm sandbox reconnect, RAII lease heartbeat, post-create Condition A cleanup,
//! and coordinated pause/resume/destroy helpers for [`SessionSandboxManager`] (RFC 0002 Stage 3).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::provider::{
    now_ms, CloudSandboxProvider, SandboxInstance, SandboxProviderError, SandboxProviderResult,
    SandboxState,
};
use crate::provider_workspace::VolumeMountSpec;
use crate::session_coordinated::ActiveCoordinatedLease;
use crate::session_fallback::SessionSandboxLease;
use crate::session_manager::SessionSandboxManager;
use crate::workspace_store_port::{
    CompleteReconcileSpec, UpdateActiveSandboxStateSpec, WorkspaceCoordinationPort,
    WorkspaceLeaseGrant, WorkspaceRecord,
};

type SessionKey = (String, String);

/// Grouped parameters for [`SessionSandboxManager::try_warm_reconnect_coordinated`].
pub(crate) struct WarmReconnectContext<'a> {
    pub coord: &'a Arc<dyn WorkspaceCoordinationPort>,
    pub provider: &'a Arc<dyn CloudSandboxProvider>,
    pub key: &'a SessionKey,
    pub ws: &'a WorkspaceRecord,
    pub active_sbx_id: &'a str,
    pub renewed: bool,
    pub requested_template: Option<&'a str>,
    pub mounts: &'a [VolumeMountSpec],
    pub grant: &'a WorkspaceLeaseGrant,
}

/// Grouped parameters for [`SessionSandboxManager::cleanup_post_create_failure`].
pub(crate) struct PostCreateCleanupContext<'a> {
    pub coord: &'a Arc<dyn WorkspaceCoordinationPort>,
    pub provider: &'a Arc<dyn CloudSandboxProvider>,
    pub ws: &'a WorkspaceRecord,
    pub grant: &'a WorkspaceLeaseGrant,
    pub intent_id: &'a str,
    pub sandbox_id: &'a str,
}

/// RAII guard running a periodic PG single-writer lease renewal heartbeat during long-running
/// `create_sandbox` or `exec` operations; automatically aborts on drop (I4).
pub(crate) struct CoordinatedLeaseHeartbeat {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl CoordinatedLeaseHeartbeat {
    pub(crate) fn spawn(
        coord: Arc<dyn WorkspaceCoordinationPort>,
        tenant_id: String,
        project_id: String,
        workspace_id: String,
        lease_owner: String,
        lease_epoch: i64,
    ) -> Self {
        let ttl_ms = coord.lease_ttl_ms().max(100);
        let interval = Duration::from_millis(((ttl_ms / 3).max(50)) as u64);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match coord
                    .renew_lease(
                        &tenant_id,
                        &project_id,
                        &workspace_id,
                        &lease_owner,
                        lease_epoch,
                        ttl_ms,
                    )
                    .await
                {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(
                            tenant_id = %tenant_id,
                            workspace_id = %workspace_id,
                            lease_epoch = lease_epoch,
                            error = %err,
                            "coordinated workspace lease heartbeat renew failed"
                        );
                    }
                }
            }
        });
        Self {
            handle: Some(handle),
        }
    }
}

impl Drop for CoordinatedLeaseHeartbeat {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl SessionSandboxManager {
    pub(crate) fn spawn_active_coordinated_heartbeat(
        &self,
        key: &SessionKey,
    ) -> Option<CoordinatedLeaseHeartbeat> {
        let coord = self.workspace_coordinator()?;
        let active = self.active_coordinated_lease(key)?;
        Some(CoordinatedLeaseHeartbeat::spawn(
            coord,
            key.0.clone(),
            active.project_id,
            active.workspace_id,
            active.lease_owner,
            active.lease_epoch,
        ))
    }

    pub(crate) async fn try_warm_reconnect_coordinated(
        &self,
        ctx: WarmReconnectContext<'_>,
    ) -> SandboxProviderResult<Option<SessionSandboxLease>> {
        let WarmReconnectContext {
            coord,
            provider,
            key,
            ws,
            active_sbx_id,
            mounts,
            grant,
            ..
        } = ctx;

        let token = coord
            .token_vault()
            .load_token(&ws.tenant_id, active_sbx_id)
            .await?;

        if let Some(ref tok) = token {
            let hydrated = SandboxInstance {
                sandbox_id: active_sbx_id.to_string(),
                provider_id: provider.provider_id().to_string(),
                tenant_id: key.0.clone(),
                session_id: key.1.clone(),
                template_id: String::new(),
                state: SandboxState::Running,
                workdir: ws.mount_path.clone(),
                access_token: Some(tok.clone()),
                endpoint: None,
                created_at_ms: ws.created_at_ms.max(0) as u64,
                last_used_at_ms: now_ms(),
                volume_mounts: mounts.to_vec(),
                backend: ws.active_sandbox_backend.clone(),
                pause_snapshot_id: ws.active_pause_snapshot_id.clone(),
                pause_remote_status: None,
                metadata: BTreeMap::new(),
            };
            let _ = provider.register_external_instance(hydrated);
        }

        let live_opt = provider.get_sandbox(active_sbx_id).await?;
        if token.is_none() && ctx.renewed {
            if let Some(live) = live_opt
                .as_ref()
                .filter(|live| live.state == SandboxState::Running)
            {
                if let Some(lease) = self.try_local_tokenless_reconnect(&ctx, live).await? {
                    return Ok(Some(lease));
                }
            }
        }
        match live_opt {
            Some(live) if live.state == SandboxState::Running && token.is_some() => {
                if Self::instance_matches_durable_mounts(&live, mounts) {
                    let lease = SessionSandboxLease::from(&live);
                    if let Ok(mut leases) = self.leases.write() {
                        leases.insert(key.clone(), lease.clone());
                    }
                    self.store_coordinated_lease(key, ws, grant, None);
                    return Ok(Some(lease));
                }
                // Incompatible mounts: terminate & clear stale before creating replacement.
                provider.destroy_sandbox(active_sbx_id).await?;
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, active_sbx_id)
                    .await;
                let _ = coord
                    .tx_clear_stale_active_sandbox(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        &grant.lease_owner,
                        grant.lease_epoch,
                        active_sbx_id,
                    )
                    .await?;
                Ok(None)
            }
            Some(live)
                if live.state == SandboxState::Paused
                    && token.is_some()
                    && provider.capabilities().supports_pause_resume
                    && Self::instance_matches_durable_mounts(&live, mounts) =>
            {
                let resumed = provider.resume_sandbox(active_sbx_id).await?;
                let _ = coord
                    .tx_update_active_sandbox_state(UpdateActiveSandboxStateSpec {
                        tenant_id: ws.tenant_id.clone(),
                        project_id: ws.project_id.clone(),
                        workspace_id: ws.workspace_id.clone(),
                        lease_owner: grant.lease_owner.clone(),
                        lease_epoch: grant.lease_epoch,
                        expected_sandbox_id: active_sbx_id.to_string(),
                        sandbox_state: "running".into(),
                    })
                    .await;
                let lease = SessionSandboxLease::from(&resumed);
                if let Ok(mut leases) = self.leases.write() {
                    leases.insert(key.clone(), lease.clone());
                }
                self.store_coordinated_lease(key, ws, grant, None);
                Ok(Some(lease))
            }
            Some(live) => {
                // Stopped, missing token, or unresumable: ensure destroyed before clearing stale ref.
                if live.state != SandboxState::Stopped {
                    provider.destroy_sandbox(active_sbx_id).await?;
                }
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, active_sbx_id)
                    .await;
                let _ = coord
                    .tx_clear_stale_active_sandbox(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        &grant.lease_owner,
                        grant.lease_epoch,
                        active_sbx_id,
                    )
                    .await?;
                Ok(None)
            }
            None => {
                // Sandbox already gone on provider: purge stale token & clear active_sandbox_id.
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, active_sbx_id)
                    .await;
                let _ = coord
                    .tx_clear_stale_active_sandbox(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        &grant.lease_owner,
                        grant.lease_epoch,
                        active_sbx_id,
                    )
                    .await?;
                Ok(None)
            }
        }
    }

    /// Clean up a sandbox created during `TX-Intent` when post-create validation, Vault token
    /// save, or `TX-Commit` fails (I1).
    ///
    /// If `destroy_sandbox` succeeds AND a follow-up `list_remote_sandboxes` confirms the sandbox
    /// is absent (Condition A `ProviderConfirmedTerminal`), transitions the workspace cleanly back
    /// to `'ready'` via intent-fenced `tx_complete_reconcile_condition_a`. Otherwise marks
    /// `'reconciling'` Fail-Closed so the background cluster reconciler completes cleanup safely.
    pub(crate) async fn cleanup_post_create_failure(&self, ctx: PostCreateCleanupContext<'_>) {
        let PostCreateCleanupContext {
            coord,
            provider,
            ws,
            grant,
            intent_id,
            sandbox_id,
        } = ctx;

        let _ = coord
            .token_vault()
            .delete_token(&ws.tenant_id, sandbox_id)
            .await;

        let destroy_ok = matches!(
            provider.destroy_sandbox(sandbox_id).await,
            Ok(()) | Err(SandboxProviderError::NotFound(_))
        );
        let absent_confirmed = if destroy_ok {
            match provider.list_remote_sandboxes().await {
                Ok(remote) => !remote.iter().any(|s| s.sandbox_id == sandbox_id),
                Err(SandboxProviderError::Unsupported(_, _)) => {
                    matches!(provider.get_sandbox(sandbox_id).await, Ok(None))
                }
                Err(_) => false,
            }
        } else {
            false
        };

        if absent_confirmed {
            if let Ok(true) = coord
                .tx_complete_reconcile_condition_a(CompleteReconcileSpec {
                    tenant_id: ws.tenant_id.clone(),
                    project_id: ws.project_id.clone(),
                    workspace_id: ws.workspace_id.clone(),
                    expected_intent_id: Some(intent_id.to_string()),
                    caller_lease_owner: Some(grant.lease_owner.clone()),
                    caller_lease_epoch: Some(grant.lease_epoch),
                    preserve_interrupted: false,
                })
                .await
            {
                return;
            }
        }

        self.mark_reconciling_fenced(coord, ws, grant, Some(intent_id))
            .await;
    }

    /// Transition a workspace to `'reconciling'` fenced by exact `expected_intent_id` and
    /// `(grant.lease_owner, grant.lease_epoch)` (NEW-M2).
    pub(crate) async fn mark_reconciling_fenced(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        ws: &WorkspaceRecord,
        grant: &WorkspaceLeaseGrant,
        expected_intent_id: Option<&str>,
    ) {
        let _ = coord
            .tx_mark_reconciling(crate::workspace_store_port::MarkReconcilingSpec {
                tenant_id: ws.tenant_id.clone(),
                project_id: ws.project_id.clone(),
                workspace_id: ws.workspace_id.clone(),
                expected_intent_id: expected_intent_id.map(str::to_string),
                caller_lease_owner: Some(grant.lease_owner.clone()),
                caller_lease_epoch: Some(grant.lease_epoch),
            })
            .await;
    }

    /// Clear PG `active_sandbox_id`, purge encrypted Vault token strictly when the fenced PG clear
    /// succeeds, and optionally release the PG single-writer lease (I4, NEW-I2).
    pub(crate) async fn clear_coordinated_sandbox_after_termination(
        &self,
        key: &SessionKey,
        sandbox_id: &str,
        release_lease: bool,
    ) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let active = if release_lease {
            self.coordinated_leases
                .write()
                .ok()
                .and_then(|mut g| g.remove(key))
        } else {
            self.active_coordinated_lease(key)
        };
        let Some(active) = active else {
            return;
        };
        let cleared = coord
            .tx_clear_stale_active_sandbox(
                &key.0,
                &active.project_id,
                &active.workspace_id,
                &active.lease_owner,
                active.lease_epoch,
                sandbox_id,
            )
            .await
            .unwrap_or(false);
        if cleared {
            let _ = coord.token_vault().delete_token(&key.0, sandbox_id).await;
        }
        if release_lease {
            let _ = coord
                .release_lease(
                    &key.0,
                    &active.project_id,
                    &active.workspace_id,
                    &active.lease_owner,
                    active.lease_epoch,
                )
                .await;
        }
    }

    /// Update PG `active_sandbox_state` (`"paused"` / `"running"`) under the active coordinated lease.
    pub(crate) async fn sync_coordinated_sandbox_state(
        &self,
        key: &SessionKey,
        sandbox_id: &str,
        sandbox_state: &str,
    ) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let Some(active) = self.active_coordinated_lease(key) else {
            return;
        };
        if let Err(err) = coord
            .tx_update_active_sandbox_state(UpdateActiveSandboxStateSpec {
                tenant_id: key.0.clone(),
                project_id: active.project_id,
                workspace_id: active.workspace_id,
                lease_owner: active.lease_owner,
                lease_epoch: active.lease_epoch,
                expected_sandbox_id: sandbox_id.to_string(),
                sandbox_state: sandbox_state.to_string(),
            })
            .await
        {
            tracing::warn!(
                tenant_id = %key.0,
                session_id = %key.1,
                sandbox_id = %sandbox_id,
                sandbox_state = %sandbox_state,
                error = %err,
                "failed to sync coordinated active_sandbox_state in PG"
            );
        }
    }

    /// Verify or re-acquire a fenced PG single-writer lease prior to remote lifecycle mutations
    /// (`pause`, `resume`, `destroy`, `reap_idle`) (NEW-I2).
    ///
    /// 1. Tries `renew_lease` with the cached `(lease_owner, lease_epoch)` first.
    /// 2. If expired (e.g. >30s idle/paused) or uncached, re-acquires via `acquire_lease`
    ///    (succeeding cleanly if unheld/expired, or failing with `Conflict(WORKSPACE_LEASE_HELD)`
    ///    if another Pod actively owns the workspace).
    /// 3. Re-reads `get_workspace` under the live lease and verifies `active_sandbox_id == Some(sandbox_id)`
    ///    and healthy lifecycle state (releasing a newly re-acquired lease if state moved on).
    pub(crate) async fn acquire_or_renew_coordinated_lease_for_lifecycle(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        key: &SessionKey,
        sandbox_id: &str,
    ) -> SandboxProviderResult<(WorkspaceRecord, bool)> {
        let cached = self.active_coordinated_lease(key);
        let (project_id, workspace_id) = match cached {
            Some(ref active) => (active.project_id.clone(), active.workspace_id.clone()),
            None => {
                let default_proj = coord.default_project_id().to_string();
                let Some((ws, _)) = coord
                    .find_workspace_for_session(&key.0, &default_proj, &key.1)
                    .await?
                else {
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_LEASE_HELD: no coordinated workspace found for session ({}, {}) sandbox '{sandbox_id}'",
                        key.0, key.1
                    )));
                };
                (ws.project_id, ws.workspace_id)
            }
        };

        let expected_owner = format!("{}:{}:{}", coord.replica_id(), key.0, key.1);
        let ttl_ms = coord.lease_ttl_ms().max(100);

        let renewed_epoch = if let Some(ref active) = cached {
            if active.project_id == project_id
                && active.workspace_id == workspace_id
                && active.lease_owner == expected_owner
            {
                coord
                    .renew_lease(
                        &key.0,
                        &project_id,
                        &workspace_id,
                        &active.lease_owner,
                        active.lease_epoch,
                        ttl_ms,
                    )
                    .await?
                    .map(|_| active.lease_epoch)
            } else {
                None
            }
        } else {
            None
        };

        let (grant, reacquired) = if let Some(epoch) = renewed_epoch {
            (
                WorkspaceLeaseGrant {
                    lease_owner: expected_owner,
                    lease_epoch: epoch,
                    lease_expires_at_ms: now_ms() as i64 + ttl_ms,
                    took_over_expired: false,
                    dirty_exec_in_flight: false,
                },
                false,
            )
        } else {
            match coord
                .acquire_lease(&key.0, &project_id, &workspace_id, &expected_owner, ttl_ms)
                .await?
            {
                crate::workspace_store_port::WorkspaceLeaseAcquireResult::Acquired(g) => (g, true),
                crate::workspace_store_port::WorkspaceLeaseAcquireResult::Held {
                    owner,
                    lease_expires_at_ms,
                } => {
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_LEASE_HELD: workspace '{workspace_id}' is actively held by '{owner}' until {lease_expires_at_ms}"
                    )));
                }
            }
        };

        let ws_opt = match coord
            .get_workspace(&key.0, &project_id, &workspace_id)
            .await
        {
            Ok(ws) => ws,
            Err(err) => {
                if reacquired {
                    let _ = coord
                        .release_lease(
                            &key.0,
                            &project_id,
                            &workspace_id,
                            &grant.lease_owner,
                            grant.lease_epoch,
                        )
                        .await;
                }
                return Err(err);
            }
        };
        let validation_err = match ws_opt {
            None => Some(format!(
                "WORKSPACE_LEASE_HELD: workspace '{workspace_id}' no longer exists"
            )),
            Some(ref ws)
                if ws.tenant_id != key.0 || ws.project_id != project_id || ws.workspace_id != workspace_id =>
            {
                Some("WORKSPACE_LEASE_HELD: workspace identity changed during lifecycle check".into())
            }
            Some(ref ws) if matches!(ws.lifecycle_state.as_str(), "deleting" | "deleted") => {
                Some(format!(
                    "WORKSPACE_DELETING: workspace '{}' is in state '{}'",
                    ws.workspace_id, ws.lifecycle_state
                ))
            }
            Some(ref ws)
                if ws.lifecycle_state == "reconciling" || ws.pending_create_intent_id.is_some() =>
            {
                Some(format!(
                    "WORKSPACE_RECONCILING: workspace '{}' is reconciling or has a pending create intent",
                    ws.workspace_id
                ))
            }
            Some(ref ws) if ws.active_sandbox_id.as_deref() != Some(sandbox_id) => Some(format!(
                "WORKSPACE_LEASE_HELD: workspace '{}' active_sandbox_id ({:?}) no longer matches '{sandbox_id}'",
                ws.workspace_id, ws.active_sandbox_id
            )),
            Some(_) => None,
        };

        if let Some(msg) = validation_err {
            if reacquired {
                let _ = coord
                    .release_lease(
                        &key.0,
                        &project_id,
                        &workspace_id,
                        &grant.lease_owner,
                        grant.lease_epoch,
                    )
                    .await;
            }
            return Err(SandboxProviderError::Conflict(msg));
        }

        let ws = ws_opt.expect("validated Some(ws)");
        if reacquired {
            self.store_coordinated_lease(key, &ws, &grant, None);
        } else {
            self.refresh_renewed_lifecycle_lease(coord, key, &ws, &grant, cached.as_ref())?;
        }
        Ok((ws, reacquired))
    }

    /// Remove the locally cached coordinated lease entry for `key` and release it in PG (NEW-R2-I1).
    pub(crate) async fn release_coordinated_lease_for_session(&self, key: &SessionKey) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let active = self
            .coordinated_leases
            .write()
            .ok()
            .and_then(|mut g| g.remove(key));
        if let Some(active) = active {
            let _ = coord
                .release_lease(
                    &key.0,
                    &active.project_id,
                    &active.workspace_id,
                    &active.lease_owner,
                    active.lease_epoch,
                )
                .await;
        }
    }

    /// Evict stale local in-memory lease cache entries without touching any remote sandbox or Vault token.
    pub(crate) fn evict_stale_local_lease_cache(&self, key: &SessionKey, sandbox_id: &str) {
        if let Ok(mut leases) = self.leases.write() {
            if leases
                .get(key)
                .is_some_and(|cur| cur.sandbox_id == sandbox_id)
            {
                leases.remove(key);
            }
        }
        if let Ok(mut coord_leases) = self.coordinated_leases.write() {
            coord_leases.remove(key);
        }
    }

    /// Create a remote external volume idempotently, recovering cleanly from concurrent `409 Conflict`
    /// whenever `get_volume` confirms the volume already exists (NEW-M1).
    pub(crate) async fn create_volume_idempotent(
        provider: &Arc<dyn CloudSandboxProvider>,
        vol_id: &str,
        driver: Option<String>,
    ) -> SandboxProviderResult<()> {
        match provider
            .create_volume(crate::provider_workspace::VolumeCreateSpec {
                name: vol_id.to_string(),
                driver,
                private_data: None,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(SandboxProviderError::Conflict(conflict_msg)) => {
                if provider.get_volume(vol_id).await?.is_some() {
                    Ok(())
                } else {
                    Err(SandboxProviderError::Conflict(conflict_msg))
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Resolve an already-existing running session sandbox strictly without auto-provisioning
    /// a new PG workspace, volume, or MicroVM (NEW-C1).
    pub(crate) async fn resolve_existing_session_sandbox_with_mode_read(
        &self,
        tenant_id: &str,
        session_id: &str,
        provider_override: Option<&str>,
    ) -> SandboxProviderResult<(Arc<dyn CloudSandboxProvider>, SessionSandboxLease)> {
        let key = (tenant_id.to_string(), session_id.to_string());
        let lock = self.session_lock(&key).await;
        let _guard = lock.lock().await;

        let local = self
            .leases
            .read()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|l| {
                provider_override
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .is_none_or(|p| l.provider_id == p)
            });
        if let Some(lease) = local {
            let provider = self.resolve_provider(Some(&lease.provider_id))?;
            if self
                .active_coordinated_lease(&key)
                .is_some_and(|a| a.tokenless_creation.is_some())
                || provider.local_tokenless_origin(&lease.sandbox_id).is_some()
            {
                let lease = self
                    .verify_existing_tokenless(&key, provider.as_ref(), &lease)
                    .await?;
                return Ok((provider, lease));
            }
            return Ok((provider, lease));
        }

        if let Some(coord) = self.workspace_coordinator() {
            let project_id = coord.default_project_id().to_string();
            let Some((ws, _)) = coord
                .find_workspace_for_session(tenant_id, &project_id, session_id)
                .await?
            else {
                return Err(SandboxProviderError::NotFound(format!(
                    "no existing workspace for session ({tenant_id}, {session_id})"
                )));
            };
            if matches!(
                ws.lifecycle_state.as_str(),
                "provisioning" | "failed" | "reconciling" | "deleting" | "deleted"
            ) {
                return Err(SandboxProviderError::NotFound(format!(
                    "workspace '{}' has no readable active sandbox (state='{}')",
                    ws.workspace_id, ws.lifecycle_state
                )));
            }
            let Some(active_sbx_id) = ws.active_sandbox_id.as_deref() else {
                return Err(SandboxProviderError::NotFound(format!(
                    "workspace '{}' has no active sandbox",
                    ws.workspace_id
                )));
            };
            let target_provider = provider_override
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .unwrap_or(&ws.provider_id);
            let provider = self.resolve_provider(Some(target_provider))?;
            let token = coord
                .token_vault()
                .load_token(&ws.tenant_id, active_sbx_id)
                .await?;
            if let Some(ref tok) = token {
                let hydrated = SandboxInstance {
                    sandbox_id: active_sbx_id.to_string(),
                    provider_id: provider.provider_id().to_string(),
                    tenant_id: key.0.clone(),
                    session_id: key.1.clone(),
                    template_id: String::new(),
                    state: SandboxState::Running,
                    workdir: ws.mount_path.clone(),
                    access_token: Some(tok.clone()),
                    endpoint: None,
                    created_at_ms: ws.created_at_ms.max(0) as u64,
                    last_used_at_ms: now_ms(),
                    volume_mounts: Vec::new(),
                    backend: ws.active_sandbox_backend.clone(),
                    pause_snapshot_id: ws.active_pause_snapshot_id.clone(),
                    pause_remote_status: None,
                    metadata: BTreeMap::new(),
                };
                let _ = provider.register_external_instance(hydrated);
            }
            if let Some(live) = provider.get_sandbox(active_sbx_id).await? {
                if live.state == SandboxState::Running && token.is_some() {
                    return Ok((provider, SessionSandboxLease::from(&live)));
                }
            }
        }

        Err(SandboxProviderError::NotFound(format!(
            "no active sandbox exists for session ({tenant_id}, {session_id})"
        )))
    }

    pub(crate) fn store_coordinated_lease(
        &self,
        key: &SessionKey,
        ws: &WorkspaceRecord,
        grant: &WorkspaceLeaseGrant,
        tokenless_creation: Option<crate::session_tokenless::TokenlessCreation>,
    ) {
        if let Ok(mut map) = self.coordinated_leases.write() {
            map.insert(
                key.clone(),
                ActiveCoordinatedLease {
                    tokenless_creation,
                    project_id: ws.project_id.clone(),
                    workspace_id: ws.workspace_id.clone(),
                    writeback_mode: ws.writeback_mode.clone(),
                    lease_owner: grant.lease_owner.clone(),
                    lease_epoch: grant.lease_epoch,
                },
            );
        }
    }
}
