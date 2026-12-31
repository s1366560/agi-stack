//! Multi-replica PostgreSQL-coordinated workspace provisioning, auto JuiceFS volume binding,
//! single-writer lease fencing, cross-Pod warm reconnect via encrypted `envdAccessToken`,
//! `TX-Intent` / `TX-Commit`, and fail-closed reconciliation for [`SessionSandboxManager`].

use std::sync::Arc;

use agistack_runtime::SandboxFsOp;

use crate::provider::{
    now_ms, CloudSandboxProvider, SandboxProviderError, SandboxProviderResult, SandboxState,
};
use crate::provider_workspace::{verify_durable_volume_mounts_contract, VolumeMountSpec};
use crate::session_coordinated_reconnect::{
    CoordinatedLeaseHeartbeat, PostCreateCleanupContext, WarmReconnectContext,
};
use crate::session_durable::is_definite_non_creating_error;
use crate::session_fallback::{SessionSandboxConfig, SessionSandboxLease};
use crate::session_manager::{CreateSpecParams, SessionSandboxManager};
use crate::workspace_reconcile::{
    apply_workspace_create_metadata, reconcile_workspace_attachments, PendingCreateIntent,
    WorkspaceReconcileOutcome, WorkspaceReconcileRequest, META_TENANT_ID,
};
use crate::workspace_store_port::{
    CommitSandboxAttachSpec, CompleteReconcileSpec, CreateWorkspaceSpec, PersistenceStatusUpdate,
    WorkspaceCoordinationPort, WorkspaceLeaseAcquireResult, WorkspaceLeaseGrant, WorkspaceRecord,
    WorkspaceSessionBinding,
};

type SessionKey = (String, String);

/// Local mirror of an active PG single-writer workspace lease held by this Pod.
#[derive(Debug, Clone)]
pub(crate) struct ActiveCoordinatedLease {
    pub project_id: String,
    pub workspace_id: String,
    pub writeback_mode: String,
    pub lease_owner: String,
    pub lease_epoch: i64,
    pub tokenless_creation: Option<crate::session_tokenless::TokenlessCreation>,
}

fn sandbox_state_wire_str(state: SandboxState) -> &'static str {
    match state {
        SandboxState::Starting => "starting",
        SandboxState::Running => "running",
        SandboxState::Paused => "paused",
        SandboxState::Stopped => "stopped",
        SandboxState::Failed | SandboxState::Unknown => "unknown",
    }
}

fn normalize_pg_sandbox_backend(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("cubestor") => Some("cubestor".into()),
        Some("jfs") | Some("juicefs") => Some("jfs".into()),
        Some("xfs") => Some("xfs".into()),
        _ => None,
    }
}

/// Generate canonical Host-controlled volume ID `ws-<sha256(tenant_id)[..12]>-<uuid32>`.
pub(crate) fn generate_tenant_volume_id(tenant_id: &str) -> String {
    let trimmed = tenant_id.trim();
    let effective = if trimmed.is_empty() {
        "default"
    } else {
        trimmed
    };
    let hash = agistack_core::fs_port::sha256_hex(effective.as_bytes());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("ws-{}-{suffix}", &hash[..12])
}

impl SessionSandboxManager {
    /// Builder attaching an optional multi-replica [`WorkspaceCoordinationPort`].
    pub fn with_workspace_coordinator(self, coord: Arc<dyn WorkspaceCoordinationPort>) -> Self {
        self.set_workspace_coordinator(Some(coord));
        self
    }

    /// Attach or replace the active [`WorkspaceCoordinationPort`] on a live manager.
    pub fn set_workspace_coordinator(&self, coord: Option<Arc<dyn WorkspaceCoordinationPort>>) {
        if let Ok(mut guard) = self.workspace_coordinator.write() {
            *guard = coord;
        }
    }

    /// Return the currently configured [`WorkspaceCoordinationPort`], if any.
    pub fn workspace_coordinator(&self) -> Option<Arc<dyn WorkspaceCoordinationPort>> {
        self.workspace_coordinator
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(Arc::clone))
    }

    pub(crate) fn active_coordinated_lease(
        &self,
        key: &SessionKey,
    ) -> Option<ActiveCoordinatedLease> {
        self.coordinated_leases
            .read()
            .ok()
            .and_then(|g| g.get(key).cloned())
    }

    /// Release all locally tracked PG `workspace_leases` cleanly during graceful Pod shutdown
    /// without destroying healthy warm/paused sandboxes or deleting encrypted Vault tokens.
    pub(crate) async fn release_coordinated_leases_on_shutdown(&self) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let drained: Vec<(SessionKey, ActiveCoordinatedLease)> = self
            .coordinated_leases
            .write()
            .map(|mut g| std::mem::take(&mut *g).into_iter().collect())
            .unwrap_or_default();
        for ((tenant_id, _session_id), active) in drained {
            if let Err(err) = coord
                .release_lease(
                    &tenant_id,
                    &active.project_id,
                    &active.workspace_id,
                    &active.lease_owner,
                    active.lease_epoch,
                )
                .await
            {
                tracing::warn!(
                    tenant_id = %tenant_id,
                    workspace_id = %active.workspace_id,
                    error = %err,
                    "failed to release workspace lease during graceful shutdown"
                );
            }
        }
    }

    pub(crate) async fn set_coordinated_dirty_exec(&self, key: &SessionKey, dirty: bool) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let Some(active) = self.active_coordinated_lease(key) else {
            return;
        };
        let _ = coord
            .set_dirty_exec(
                &key.0,
                &active.project_id,
                &active.workspace_id,
                &active.lease_owner,
                active.lease_epoch,
                dirty,
            )
            .await;
    }

    pub(crate) async fn record_coordinated_fs_write_outcome(
        &self,
        key: &SessionKey,
        op: SandboxFsOp,
    ) {
        if !matches!(
            op,
            SandboxFsOp::WriteFile | SandboxFsOp::Delete | SandboxFsOp::Mkdir
        ) {
            return;
        }
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let Some(active) = self.active_coordinated_lease(key) else {
            return;
        };
        let next_status = if active.writeback_mode == "async_buffered" {
            "buffered_pending_flush"
        } else {
            "durable_confirmed"
        };
        let _ = coord
            .update_persistence_status(PersistenceStatusUpdate {
                tenant_id: key.0.clone(),
                project_id: active.project_id,
                workspace_id: active.workspace_id,
                lease_owner: active.lease_owner,
                lease_epoch: active.lease_epoch,
                persistence_status: next_status.into(),
                active_pause_snapshot_id: None,
                active_pause_remote_status: None,
                flushed_on_unmount: false,
            })
            .await;
    }

    async fn ensure_existing_workspace_volume_ready(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        provider: &Arc<dyn CloudSandboxProvider>,
        mut ws: WorkspaceRecord,
    ) -> SandboxProviderResult<(WorkspaceRecord, String)> {
        if matches!(ws.lifecycle_state.as_str(), "deleting" | "deleted") {
            return Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_DELETING: workspace '{}' is in state '{}'",
                ws.workspace_id, ws.lifecycle_state
            )));
        }
        let vol_id = ws.cube_volume_id.clone().ok_or_else(|| {
            SandboxProviderError::DurabilityViolation(format!(
                "workspace '{}' has no cube_volume_id bound",
                ws.workspace_id
            ))
        })?;
        if ws.lifecycle_state == "provisioning" {
            if provider.get_volume(&vol_id).await?.is_none() {
                Self::create_volume_idempotent(provider, &vol_id, ws.volume_driver.clone()).await?;
            }
            let _ = coord
                .mark_workspace_ready(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                .await?;
            ws.lifecycle_state = "ready".into();
        }
        Ok((ws, vol_id))
    }

    /// Ensure the session has a bound durable JuiceFS workspace + Volume in PostgreSQL.
    async fn ensure_coordinated_workspace_and_volume(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        provider: &Arc<dyn CloudSandboxProvider>,
        key: &SessionKey,
    ) -> SandboxProviderResult<(WorkspaceRecord, String)> {
        let project_id = coord.default_project_id().to_string();
        if let Some((ws, _binding)) = coord
            .find_workspace_for_session(&key.0, &project_id, &key.1)
            .await?
        {
            return self
                .ensure_existing_workspace_volume_ready(coord, provider, ws)
                .await;
        }

        // Auto-create durable workspace + JuiceFS Volume for first-time Cloud session.
        let workspace_id = format!("ws-sess-{}", uuid::Uuid::new_v4().simple());
        let cube_volume_id = generate_tenant_volume_id(&key.0);
        let driver = coord.default_volume_driver().to_string();
        let created_ws = coord
            .create_workspace(CreateWorkspaceSpec {
                tenant_id: key.0.clone(),
                project_id: project_id.clone(),
                workspace_id: workspace_id.clone(),
                owner_user_id: format!("session:{}", key.1),
                name: format!("Session {} Workspace", key.1),
                visibility: "private".into(),
                provider_id: provider.provider_id().to_string(),
                persistence_mode: "durable_volume".into(),
                cube_volume_id: Some(cube_volume_id.clone()),
                volume_driver: Some(driver.clone()),
                mount_path: "/workspace".into(),
                writeback_mode: "sync_on_close".into(),
                lifecycle_state: "provisioning".into(),
                persistence_status: "unavailable".into(),
                quota_max_bytes: None,
            })
            .await?;
        let vol_id = created_ws.cube_volume_id.clone().unwrap_or(cube_volume_id);

        // Claim the initial session binding BEFORE calling `POST /volumes` so concurrent
        // first requests for the same session can never orphan a remote JuiceFS volume (M1).
        let (winning_binding, claimed) = coord
            .claim_initial_session_binding(WorkspaceSessionBinding {
                tenant_id: key.0.clone(),
                project_id: project_id.clone(),
                session_id: key.1.clone(),
                workspace_id: workspace_id.clone(),
                access_mode: "read_write".into(),
                task_state: "idle".into(),
                updated_at_ms: now_ms() as i64,
            })
            .await?;

        if !claimed {
            let _ = coord
                .mark_workspace_failed(&key.0, &project_id, &workspace_id)
                .await;
            let winner = coord
                .get_workspace(&key.0, &project_id, &winning_binding.workspace_id)
                .await?
                .ok_or_else(|| {
                    SandboxProviderError::NotFound(format!(
                        "winning workspace '{}' for session '{}'",
                        winning_binding.workspace_id, key.1
                    ))
                })?;
            return self
                .ensure_existing_workspace_volume_ready(coord, provider, winner)
                .await;
        }

        if let Err(err) = Self::create_volume_idempotent(provider, &vol_id, Some(driver)).await {
            if is_definite_non_creating_error(&err) {
                let _ = coord
                    .mark_workspace_failed(&key.0, &project_id, &workspace_id)
                    .await;
            }
            return Err(err);
        }

        coord
            .mark_workspace_ready(&key.0, &project_id, &workspace_id)
            .await?;

        let refreshed = coord
            .get_workspace(&key.0, &project_id, &workspace_id)
            .await?
            .unwrap_or(created_ws);
        Ok((refreshed, vol_id))
    }

    async fn acquire_or_renew_coordinated_lease(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        key: &SessionKey,
        ws: &WorkspaceRecord,
    ) -> SandboxProviderResult<(WorkspaceLeaseGrant, bool)> {
        let lease_owner = format!("{}:{}:{}", coord.replica_id(), key.0, key.1);
        let ttl_ms = coord.lease_ttl_ms().max(100);
        if let Some(existing) = self.active_coordinated_lease(key) {
            if existing.workspace_id == ws.workspace_id && existing.lease_owner == lease_owner {
                if let Some(exp) = coord
                    .renew_lease(
                        &ws.tenant_id,
                        &ws.project_id,
                        &ws.workspace_id,
                        &existing.lease_owner,
                        existing.lease_epoch,
                        ttl_ms,
                    )
                    .await?
                {
                    return Ok((
                        WorkspaceLeaseGrant {
                            lease_owner: existing.lease_owner,
                            lease_epoch: existing.lease_epoch,
                            lease_expires_at_ms: exp,
                            took_over_expired: false,
                            dirty_exec_in_flight: false,
                        },
                        false,
                    ));
                }
            }
        }
        match coord
            .acquire_lease(
                &ws.tenant_id,
                &ws.project_id,
                &ws.workspace_id,
                &lease_owner,
                ttl_ms,
            )
            .await?
        {
            WorkspaceLeaseAcquireResult::Acquired(grant) => Ok((grant, true)),
            WorkspaceLeaseAcquireResult::Held {
                owner,
                lease_expires_at_ms,
            } => Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_LEASE_HELD: workspace '{}' is currently leased by '{}' until {lease_expires_at_ms}",
                ws.workspace_id, owner
            ))),
        }
    }

    /// Full multi-replica coordinated DurableVolume provisioning & cross-Pod warm reconnect.
    pub(crate) async fn provision_or_reuse_coordinated(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        key: &SessionKey,
        provider: &Arc<dyn CloudSandboxProvider>,
        template_override: Option<&str>,
        cfg: &SessionSandboxConfig,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let (ws_initial, vol_id) = self
            .ensure_coordinated_workspace_and_volume(coord, provider, key)
            .await?;

        let (grant, newly_acquired) = self
            .acquire_or_renew_coordinated_lease(coord, key, &ws_initial)
            .await?;
        let mut should_release_on_err = newly_acquired;

        let outcome: SandboxProviderResult<SessionSandboxLease> = async {
            // Re-read latest authoritative row after acquiring the PG single-writer lease.
            let mut ws = coord
            .get_workspace(
                &ws_initial.tenant_id,
                &ws_initial.project_id,
                &ws_initial.workspace_id,
            )
            .await?
            .ok_or_else(|| {
                SandboxProviderError::NotFound(format!("workspace '{}'", ws_initial.workspace_id))
            })?;

        let mount_path = if ws.mount_path.trim().is_empty() {
            "/workspace".to_string()
        } else {
            ws.mount_path.clone()
        };
        let mounts = vec![VolumeMountSpec {
            volume_id: vol_id.clone(),
            mount_path: mount_path.clone(),
            read_only: false,
        }];
        let _ = self.bind_session_volume_mounts(&key.0, &key.1, mounts.clone());

        // Step A: Reconcile any pending create intent, reconciling state, or dirty crash takeover.
        let must_reconcile = ws.lifecycle_state == "reconciling"
            || ws.pending_create_intent_id.is_some()
            || (grant.took_over_expired && grant.dirty_exec_in_flight);
        if must_reconcile {
            should_release_on_err = true;
            let pending_intent =
                ws.pending_create_intent_id
                    .as_ref()
                    .map(|id| PendingCreateIntent {
                        intent_id: id.clone(),
                        lease_epoch: ws.pending_create_lease_epoch.unwrap_or(0),
                        started_at_ms: ws.pending_create_started_at_ms.unwrap_or(0).max(0) as u64,
                    });
            let req = WorkspaceReconcileRequest {
                tenant_id: ws.tenant_id.clone(),
                project_id: ws.project_id.clone(),
                workspace_id: ws.workspace_id.clone(),
                volume_id: vol_id.clone(),
                known_active_sandbox_id: ws.active_sandbox_id.clone(),
                current_lease_epoch: grant.lease_epoch,
                pending_intent,
                provider_enforced_fencing: coord.provider_enforced_fencing(),
                include_readonly_mounts: false,
            };
            match reconcile_workspace_attachments(provider.as_ref(), &req).await {
                Ok(WorkspaceReconcileOutcome::Cleared {
                    destroyed_sandbox_ids,
                    ..
                }) => {
                    for dead_id in &destroyed_sandbox_ids {
                        let _ = coord
                            .token_vault()
                            .delete_token(&ws.tenant_id, dead_id)
                            .await;
                    }
                    if let Some(ref old_id) = ws.active_sandbox_id {
                        let _ = coord
                            .token_vault()
                            .delete_token(&ws.tenant_id, old_id)
                            .await;
                    }
                    coord
                        .tx_complete_reconcile_condition_a(CompleteReconcileSpec {
                            tenant_id: ws.tenant_id.clone(),
                            project_id: ws.project_id.clone(),
                            workspace_id: ws.workspace_id.clone(),
                            expected_intent_id: ws.pending_create_intent_id.clone(),
                            caller_lease_owner: Some(grant.lease_owner.clone()),
                            caller_lease_epoch: Some(grant.lease_epoch),
                            preserve_interrupted: grant.dirty_exec_in_flight,
                        })
                        .await?;
                    ws = coord
                        .get_workspace(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                        .await?
                        .unwrap_or(ws);
                }
                Ok(WorkspaceReconcileOutcome::HoldReconciling {
                    reason,
                    destroyed_sandbox_ids,
                    ..
                }) => {
                    for dead_id in &destroyed_sandbox_ids {
                        let _ = coord
                            .token_vault()
                            .delete_token(&ws.tenant_id, dead_id)
                            .await;
                    }
                    self.mark_reconciling_fenced(
                        coord,
                        &ws,
                        &grant,
                        ws.pending_create_intent_id.as_deref(),
                    )
                    .await;
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_RECONCILING: {reason}"
                    )));
                }
                Err(err) => {
                    self.mark_reconciling_fenced(
                        coord,
                        &ws,
                        &grant,
                        ws.pending_create_intent_id.as_deref(),
                    )
                    .await;
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_RECONCILING: reconciliation probe failed: {err}"
                    )));
                }
            }
        }

        // Step B: Cross-Pod warm reconnect if PG already records an active_sandbox_id.
        if let Some(ref active_sbx_id) = ws.active_sandbox_id {
            if let Some(reused) = self
                .try_warm_reconnect_coordinated(WarmReconnectContext {
                    coord,
                    provider,
                    key,
                    ws: &ws,
                    active_sbx_id,
                    renewed: !newly_acquired && !must_reconcile,
                    requested_template: template_override.or(cfg.default_template_id.as_deref()),
                    mounts: &mounts,
                    grant: &grant,
                })
                .await?
            {
                return Ok(reused);
            }
        }

        // Step C: TX-Intent -> POST /sandboxes -> save encrypted token -> TX-Commit.
        should_release_on_err = true;
        let mut spec = Self::build_create_spec(CreateSpecParams {
            tenant_id: &key.0,
            session_id: &key.1,
            template_override,
            allow_network: false,
            cfg,
            is_fallback: false,
            require_durable_volume: true,
            volume_mounts: mounts.clone(),
        });
        spec.workdir = Some(mount_path.clone());
        let intent_id = format!("ws-intent-{}", uuid::Uuid::new_v4().simple());
        spec.metadata
            .insert(META_TENANT_ID.into(), ws.tenant_id.clone());
        apply_workspace_create_metadata(
            &mut spec,
            &ws.project_id,
            &ws.workspace_id,
            &vol_id,
            &intent_id,
            grant.lease_epoch,
            false,
        );

        let reserved_quota = self
            .reserve_sandbox_quota_for_spec(provider.provider_id(), &spec)
            .await?;

        // Persist TX-Intent BEFORE calling POST /sandboxes (zero envd calls before TX-Commit!).
        if let Err(err) = coord
            .tx_record_create_intent(
                &ws.tenant_id,
                &ws.project_id,
                &ws.workspace_id,
                &grant.lease_owner,
                grant.lease_epoch,
                &intent_id,
            )
            .await
        {
            self.release_sandbox_quota(reserved_quota).await;
            return Err(err);
        }

        let create_heartbeat = CoordinatedLeaseHeartbeat::spawn(
            Arc::clone(coord),
            ws.tenant_id.clone(),
            ws.project_id.clone(),
            ws.workspace_id.clone(),
            grant.lease_owner.clone(),
            grant.lease_epoch,
        );
        let create_res = provider.create_sandbox(spec.clone()).await;
        drop(create_heartbeat);

        match create_res {
            Ok(created) => {
                // Verify durable mount contract & Running state before committing.
                let contract_err = if created.state != SandboxState::Running {
                    Some(format!(
                        "durable sandbox '{}' created in non-Running state {:?}",
                        created.sandbox_id, created.state
                    ))
                } else {
                    verify_durable_volume_mounts_contract(
                        &created.volume_mounts,
                        &spec.volume_mounts,
                        &created.workdir,
                    )
                    .err()
                    .map(|e| e.to_string())
                };
                if let Some(reason) = contract_err {
                    self.release_sandbox_quota(reserved_quota).await;
                    self.cleanup_post_create_failure(PostCreateCleanupContext {
                        coord,
                        provider,
                        ws: &ws,
                        grant: &grant,
                        intent_id: &intent_id,
                        sandbox_id: &created.sandbox_id,
                    })
                    .await;
                    return Err(SandboxProviderError::DurabilityViolation(reason));
                }

                // Store envdAccessToken strictly encrypted in Vault/PG secrets BEFORE TX-Commit.
                if let Some(ref token) = created.access_token {
                    if let Err(tok_err) = coord
                        .token_vault()
                        .save_token(&ws.tenant_id, &created.sandbox_id, token)
                        .await
                    {
                        self.release_sandbox_quota(reserved_quota).await;
                        self.cleanup_post_create_failure(PostCreateCleanupContext {
                            coord,
                            provider,
                            ws: &ws,
                            grant: &grant,
                            intent_id: &intent_id,
                            sandbox_id: &created.sandbox_id,
                        })
                        .await;
                        return Err(tok_err);
                    }
                }

                // TX-Commit: fenced by live (lease_owner, lease_epoch) + matching intent_id.
                let commit_res = coord
                    .tx_commit_sandbox_attach(CommitSandboxAttachSpec {
                        tenant_id: ws.tenant_id.clone(),
                        project_id: ws.project_id.clone(),
                        workspace_id: ws.workspace_id.clone(),
                        lease_owner: grant.lease_owner.clone(),
                        lease_epoch: grant.lease_epoch,
                        intent_id: intent_id.clone(),
                        sandbox_id: created.sandbox_id.clone(),
                        sandbox_state: sandbox_state_wire_str(created.state).into(),
                        sandbox_backend: normalize_pg_sandbox_backend(created.backend.as_deref()),
                    })
                    .await;
                if let Err(commit_err) = commit_res {
                    // Lease preempted or commit rejected: destroy, verify absence, and recover
                    // via intent-fenced Condition A (or hold reconciling fail-closed if delete failed).
                    self.release_sandbox_quota(reserved_quota).await;
                    self.cleanup_post_create_failure(PostCreateCleanupContext {
                        coord,
                        provider,
                        ws: &ws,
                        grant: &grant,
                        intent_id: &intent_id,
                        sandbox_id: &created.sandbox_id,
                    })
                    .await;
                    return Err(commit_err);
                }

                if let Err(quota_err) = self
                    .commit_created_sandbox_only(&created, reserved_quota)
                    .await
                {
                    tracing::warn!(
                        sandbox_id = %created.sandbox_id,
                        error = %quota_err,
                        "sandbox attached in PG workspace store, but quota commit returned an error"
                    );
                }

                let lease = SessionSandboxLease::from(&created);
                if let Ok(mut leases) = self.leases.write() {
                    leases.insert(key.clone(), lease.clone());
                }
                let local = crate::session_tokenless::TokenlessCreation::committed(
                    provider.as_ref(), &created, spec.template_id, intent_id, coord,
                );
                self.store_coordinated_lease(key, &ws, &grant, local);
                Ok(lease)
            }
            Err(err) => {
                self.release_sandbox_quota(reserved_quota).await;
                if is_definite_non_creating_error(&err) {
                    let _ = coord
                        .tx_clear_create_intent_on_definite_rejection(
                            &ws.tenant_id,
                            &ws.project_id,
                            &ws.workspace_id,
                            &grant.lease_owner,
                            grant.lease_epoch,
                            &intent_id,
                        )
                        .await;
                    return Err(err);
                }
                // Ambiguous transport/timeout/5xx error: reconcile via Cube-native GET /sandboxes.
                // On empty list without Provider-side fencing, strictly mark reconciling Fail-Closed!
                let rec_req = WorkspaceReconcileRequest {
                    tenant_id: ws.tenant_id.clone(),
                    project_id: ws.project_id.clone(),
                    workspace_id: ws.workspace_id.clone(),
                    volume_id: vol_id.clone(),
                    known_active_sandbox_id: None,
                    current_lease_epoch: grant.lease_epoch,
                    pending_intent: Some(PendingCreateIntent {
                        intent_id: intent_id.clone(),
                        lease_epoch: grant.lease_epoch,
                        started_at_ms: now_ms(),
                    }),
                    provider_enforced_fencing: coord.provider_enforced_fencing(),
                    include_readonly_mounts: false,
                };
                match reconcile_workspace_attachments(provider.as_ref(), &rec_req).await {
                    Ok(WorkspaceReconcileOutcome::Cleared {
                        destroyed_sandbox_ids,
                        ..
                    }) => {
                        for dead_id in &destroyed_sandbox_ids {
                            let _ = coord
                                .token_vault()
                                .delete_token(&ws.tenant_id, dead_id)
                                .await;
                        }
                        let _ = coord
                            .tx_complete_reconcile_condition_a(CompleteReconcileSpec {
                                tenant_id: ws.tenant_id.clone(),
                                project_id: ws.project_id.clone(),
                                workspace_id: ws.workspace_id.clone(),
                                expected_intent_id: Some(intent_id.clone()),
                                caller_lease_owner: Some(grant.lease_owner.clone()),
                                caller_lease_epoch: Some(grant.lease_epoch),
                                preserve_interrupted: false,
                            })
                            .await;
                        Err(err)
                    }
                    Ok(WorkspaceReconcileOutcome::HoldReconciling {
                        reason,
                        destroyed_sandbox_ids,
                        ..
                    }) => {
                        for dead_id in &destroyed_sandbox_ids {
                            let _ = coord
                                .token_vault()
                                .delete_token(&ws.tenant_id, dead_id)
                                .await;
                        }
                        self.mark_reconciling_fenced(coord, &ws, &grant, Some(&intent_id))
                            .await;
                        Err(SandboxProviderError::Conflict(format!(
                            "WORKSPACE_RECONCILING: ambiguous create_sandbox failure ({err}); {reason}"
                        )))
                    }
                    Err(rec_err) => {
                        self.mark_reconciling_fenced(coord, &ws, &grant, Some(&intent_id))
                            .await;
                        Err(SandboxProviderError::Conflict(format!(
                            "WORKSPACE_RECONCILING: ambiguous create_sandbox failure ({err}) and reconciliation error ({rec_err})"
                        )))
                    }
                }
            }
        }
        }
        .await;

        if outcome.is_err() && should_release_on_err {
            if let Ok(mut map) = self.coordinated_leases.write() {
                if map
                    .get(key)
                    .is_some_and(|cur| cur.lease_epoch == grant.lease_epoch)
                {
                    map.remove(key);
                }
            }
            let _ = coord
                .release_lease(
                    &ws_initial.tenant_id,
                    &ws_initial.project_id,
                    &ws_initial.workspace_id,
                    &grant.lease_owner,
                    grant.lease_epoch,
                )
                .await;
        }
        outcome
    }
}
