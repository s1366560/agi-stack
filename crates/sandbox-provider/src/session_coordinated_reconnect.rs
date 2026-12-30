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
        match live_opt {
            Some(live) if live.state == SandboxState::Running && token.is_some() => {
                if Self::instance_matches_durable_mounts(&live, mounts) {
                    let lease = SessionSandboxLease::from(&live);
                    if let Ok(mut leases) = self.leases.write() {
                        leases.insert(key.clone(), lease.clone());
                    }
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
                    preserve_interrupted: false,
                })
                .await
            {
                return;
            }
        }

        let _ = coord
            .tx_mark_reconciling(
                &ws.tenant_id,
                &ws.project_id,
                &ws.workspace_id,
                Some(intent_id),
            )
            .await;
    }

    /// Purge encrypted Vault token, clear PG `active_sandbox_id`, and optionally release the PG
    /// single-writer lease after a coordinated sandbox has been destroyed or disappeared (I4).
    pub(crate) async fn clear_coordinated_sandbox_after_termination(
        &self,
        key: &SessionKey,
        sandbox_id: &str,
        release_lease: bool,
    ) {
        let Some(coord) = self.workspace_coordinator() else {
            return;
        };
        let _ = coord.token_vault().delete_token(&key.0, sandbox_id).await;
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
        let _ = coord
            .tx_clear_stale_active_sandbox(
                &key.0,
                &active.project_id,
                &active.workspace_id,
                &active.lease_owner,
                active.lease_epoch,
                sandbox_id,
            )
            .await;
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
        let _ = coord
            .tx_update_active_sandbox_state(UpdateActiveSandboxStateSpec {
                tenant_id: key.0.clone(),
                project_id: active.project_id,
                workspace_id: active.workspace_id,
                lease_owner: active.lease_owner,
                lease_epoch: active.lease_epoch,
                expected_sandbox_id: sandbox_id.to_string(),
                sandbox_state: sandbox_state.to_string(),
            })
            .await;
    }

    /// Verify and renew PG single-writer lease ownership prior to `resume_sandbox_by_id` (I4).
    pub(crate) async fn verify_coordinated_resume_ownership(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        key: &SessionKey,
        sandbox_id: &str,
    ) -> SandboxProviderResult<()> {
        let Some(active) = self.active_coordinated_lease(key) else {
            return Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_LEASE_HELD: session ({}, {}) does not hold a coordinated workspace lease for paused sandbox '{sandbox_id}'",
                key.0, key.1
            )));
        };
        let ttl_ms = coord.lease_ttl_ms().max(100);
        let renewed = coord
            .renew_lease(
                &key.0,
                &active.project_id,
                &active.workspace_id,
                &active.lease_owner,
                active.lease_epoch,
                ttl_ms,
            )
            .await?;
        if renewed.is_none() {
            return Err(SandboxProviderError::Conflict(format!(
                "WORKSPACE_LEASE_HELD: coordinated lease lost for workspace '{}' while resuming sandbox '{sandbox_id}'",
                active.workspace_id
            )));
        }
        if let Some(ws) = coord
            .get_workspace(&key.0, &active.project_id, &active.workspace_id)
            .await?
        {
            if ws.lifecycle_state == "reconciling" || ws.pending_create_intent_id.is_some() {
                return Err(SandboxProviderError::Conflict(format!(
                    "WORKSPACE_RECONCILING: cannot resume sandbox '{sandbox_id}' while workspace '{}' is reconciling",
                    ws.workspace_id
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn store_coordinated_lease(
        &self,
        key: &SessionKey,
        ws: &WorkspaceRecord,
        grant: &WorkspaceLeaseGrant,
    ) {
        if let Ok(mut map) = self.coordinated_leases.write() {
            map.insert(
                key.clone(),
                ActiveCoordinatedLease {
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
