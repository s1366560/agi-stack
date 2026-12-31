//! 30-second background cluster reconciler for Cloud Agent Workspaces (RFC 0002 Stages 3-4).

use std::sync::Arc;
use std::time::Duration;

use agistack_api::state::ShutdownSignal;
use agistack_runtime::HostKernel;
use agistack_sandbox_provider::workspace_store_port::WorkspaceCoordinationPort;
use agistack_sandbox_provider::{
    reconcile_workspace_attachments, BoundCloudSandboxHandle, CloudSandboxProvider,
    PendingCreateIntent, SandboxProviderError, WorkspacePersistenceMode, WorkspaceReconcileOutcome,
    WorkspaceReconcileRequest,
};

/// Default periodic interval for the Cloud multi-replica workspace & volume GC reconciler.
pub const DEFAULT_WORKSPACE_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

/// Default age threshold before a `provisioning` workspace is probed via `GET /volumes/{id}`.
pub const STALE_PROVISIONING_THRESHOLD_MS: i64 = 60_000;

/// Summary counters returned by a single pass of the background workspace cluster reconciler.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkspaceReconcileReport {
    pub reconciled_cleared: usize,
    pub reconciled_held: usize,
    pub provisioning_recovered_ready: usize,
    pub provisioning_marked_failed: usize,
    pub volumes_gc_deleted: usize,
    pub volumes_gc_retried: usize,
    pub errors: usize,
}

/// Short PG fencing lease TTL acquired by the background cluster reconciler before inspecting
/// or mutating any remote sandbox (NEW-C2).
const RECONCILER_LEASE_TTL_MS: i64 = 30_000;

/// Returns `true` when a queued volume GC entry is eligible for immediate deletion/retry:
/// - Never-attempted rows (`last_attempt_ms == None`) are always immediately due;
/// - Failed rows wait for their capped exponential backoff (`5s -> 300s`);
/// - If `last_attempt_ms` is further in the future than `VOLUME_GC_BACKOFF_MAX_MS` (severe
///   clock skew), treat as due so GC can never stall permanently.
pub(crate) fn is_volume_gc_due(
    entry: &agistack_sandbox_provider::workspace_store_port::WorkspaceVolumeGcRecord,
    now_ms: i64,
) -> bool {
    let Some(last_attempt_ms) = entry.last_attempt_ms else {
        return true;
    };
    if last_attempt_ms > now_ms.saturating_add(agistack_storage_pg::VOLUME_GC_BACKOFF_MAX_MS) {
        return true;
    }
    now_ms
        >= last_attempt_ms.saturating_add(agistack_storage_pg::volume_gc_backoff_ms(
            entry.attempt_count,
        ))
}

async fn reconcile_leased_workspace(
    coord: &dyn WorkspaceCoordinationPort,
    provider: &dyn CloudSandboxProvider,
    candidate: &agistack_sandbox_provider::WorkspaceRecord,
    grant: &agistack_sandbox_provider::WorkspaceLeaseGrant,
    report: &mut WorkspaceReconcileReport,
) {
    let ws = match coord
        .get_workspace(
            &candidate.tenant_id,
            &candidate.project_id,
            &candidate.workspace_id,
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(err) => {
            report.errors += 1;
            tracing::warn!(
                workspace_id = %candidate.workspace_id,
                error = %err,
                "failed to re-read workspace under reconciler lease"
            );
            return;
        }
    };
    if matches!(ws.lifecycle_state.as_str(), "deleting" | "deleted") {
        return;
    }
    let still_needs_reconcile = ws.lifecycle_state == "reconciling"
        || (ws.pending_create_intent_id.is_some()
            && ws.pending_create_intent_id == candidate.pending_create_intent_id);
    if !still_needs_reconcile {
        return;
    }
    let Some(vol_id) = ws.cube_volume_id.as_deref() else {
        return;
    };
    let pending_intent =
        ws.pending_create_intent_id
            .as_ref()
            .map(|intent_id| PendingCreateIntent {
                intent_id: intent_id.clone(),
                lease_epoch: ws.pending_create_lease_epoch.unwrap_or(0),
                started_at_ms: ws.pending_create_started_at_ms.unwrap_or(0).max(0) as u64,
            });
    let req = WorkspaceReconcileRequest {
        tenant_id: ws.tenant_id.clone(),
        project_id: ws.project_id.clone(),
        workspace_id: ws.workspace_id.clone(),
        volume_id: vol_id.to_string(),
        known_active_sandbox_id: ws.active_sandbox_id.clone(),
        current_lease_epoch: grant.lease_epoch,
        pending_intent,
        provider_enforced_fencing: coord.provider_enforced_fencing(),
        include_readonly_mounts: false,
    };
    match reconcile_workspace_attachments(provider, &req).await {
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
            if let Some(ref prev_sbx) = ws.active_sandbox_id {
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, prev_sbx)
                    .await;
            }
            match coord
                .tx_complete_reconcile_condition_a(
                    agistack_sandbox_provider::CompleteReconcileSpec {
                        tenant_id: ws.tenant_id.clone(),
                        project_id: ws.project_id.clone(),
                        workspace_id: ws.workspace_id.clone(),
                        expected_intent_id: ws.pending_create_intent_id.clone(),
                        caller_lease_owner: Some(grant.lease_owner.clone()),
                        caller_lease_epoch: Some(grant.lease_epoch),
                        preserve_interrupted: false,
                    },
                )
                .await
            {
                Ok(true) => report.reconciled_cleared += 1,
                Ok(false) => {}
                Err(err) => {
                    report.errors += 1;
                    tracing::warn!(
                        workspace_id = %ws.workspace_id,
                        error = %err,
                        "failed to commit Condition A reconcile completion"
                    );
                }
            }
        }
        Ok(WorkspaceReconcileOutcome::HoldReconciling {
            destroyed_sandbox_ids,
            reason,
            ..
        }) => {
            for dead_id in &destroyed_sandbox_ids {
                let _ = coord
                    .token_vault()
                    .delete_token(&ws.tenant_id, dead_id)
                    .await;
            }
            report.reconciled_held += 1;
            tracing::debug!(
                workspace_id = %ws.workspace_id,
                reason = %reason,
                "holding workspace in reconciling state (fail-closed)"
            );
        }
        Err(err) => {
            report.errors += 1;
            tracing::warn!(
                workspace_id = %ws.workspace_id,
                error = %err,
                "reconciling workspace probe failed; keeping fail-closed"
            );
        }
    }
}

/// Execute one complete cluster reconciliation pass covering:
/// 1. `reconciling` workspaces (fenced by short PG lease, Condition A via Cube native
///    `GET /sandboxes` + `DELETE`, strictly remaining Fail-Closed when list is empty without
///    Provider-side fencing);
/// 2. stuck `provisioning` workspaces (`GET /volumes/{id}` -> `ready` or `failed`);
/// 3. `workspace_volume_gc_queue` (`DELETE /volumes/{id}`, handling `409 VolumeInUse` by
///    terminating orphan sandboxes before retrying, and calling `confirm_volume_deleted`
///    strictly on confirmed deletion or `404`).
pub async fn run_workspace_reconcile_pass(
    coord: &dyn WorkspaceCoordinationPort,
    provider: &dyn CloudSandboxProvider,
) -> WorkspaceReconcileReport {
    let mut report = WorkspaceReconcileReport::default();

    // 1. Reconcile `reconciling` workspaces (and expired-lease abandoned TX-Intents) strictly
    //    under a short PG fencing lease so a stale reconciler can never destroy a peer Pod's
    //    newly attached sandbox or Vault token (NEW-C2).
    match coord.list_reconciling_workspaces(64).await {
        Ok(workspaces) => {
            for item in workspaces {
                let candidate = item.workspace;
                if candidate.cube_volume_id.is_none() {
                    continue;
                }
                let raw_owner = format!("reconciler:{}", coord.replica_id());
                let mut end = raw_owner.len().min(256);
                while !raw_owner.is_char_boundary(end) {
                    end -= 1;
                }
                let reconciler_owner = raw_owner[..end].to_string();
                let grant = match coord
                    .acquire_lease(
                        &candidate.tenant_id,
                        &candidate.project_id,
                        &candidate.workspace_id,
                        &reconciler_owner,
                        RECONCILER_LEASE_TTL_MS,
                    )
                    .await
                {
                    Ok(agistack_sandbox_provider::WorkspaceLeaseAcquireResult::Acquired(g)) => g,
                    Ok(agistack_sandbox_provider::WorkspaceLeaseAcquireResult::Held { .. }) => {
                        continue;
                    }
                    Err(SandboxProviderError::Conflict(_)) => continue,
                    Err(err) => {
                        report.errors += 1;
                        tracing::warn!(
                            workspace_id = %candidate.workspace_id,
                            error = %err,
                            "failed to acquire reconciler lease"
                        );
                        continue;
                    }
                };
                reconcile_leased_workspace(coord, provider, &candidate, &grant, &mut report).await;
                let _ = coord
                    .release_lease(
                        &candidate.tenant_id,
                        &candidate.project_id,
                        &candidate.workspace_id,
                        &grant.lease_owner,
                        grant.lease_epoch,
                    )
                    .await;
            }
        }
        Err(err) => {
            report.errors += 1;
            tracing::warn!(error = %err, "failed to list reconciling workspaces");
        }
    }

    // 2. Reconcile stuck `provisioning` workspaces.
    match coord
        .list_stale_provisioning_workspaces(STALE_PROVISIONING_THRESHOLD_MS, 64)
        .await
    {
        Ok(stale) => {
            for ws in stale {
                let Some(vol_id) = ws.cube_volume_id.as_deref() else {
                    continue;
                };
                match provider.get_volume(vol_id).await {
                    Ok(Some(_)) => {
                        if coord
                            .mark_workspace_ready(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                            .await
                            .unwrap_or(false)
                        {
                            report.provisioning_recovered_ready += 1;
                        }
                    }
                    Ok(None) => {
                        if coord
                            .mark_workspace_failed(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
                            .await
                            .unwrap_or(false)
                        {
                            report.provisioning_marked_failed += 1;
                        }
                    }
                    Err(err) => {
                        report.errors += 1;
                        tracing::warn!(
                            workspace_id = %ws.workspace_id,
                            volume_id = %vol_id,
                            error = %err,
                            "failed to probe stale provisioning workspace volume"
                        );
                    }
                }
            }
        }
        Err(err) => {
            report.errors += 1;
            tracing::warn!(error = %err, "failed to list stale provisioning workspaces");
        }
    }

    // 3. Drain 3-phase `workspace_volume_gc_queue` (prioritized by next-due time; skip rows
    // whose exponential backoff window has not elapsed yet so persistent failures cannot
    // starve fresh deletions or hammer the provider on every reconcile tick).
    let gc_now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    match coord.list_pending_volume_gc(64).await {
        Ok(entries) => {
            for entry in entries {
                if !is_volume_gc_due(&entry, gc_now_ms) {
                    continue;
                }
                let del_res = provider.delete_volume(&entry.cube_volume_id).await;
                match del_res {
                    Ok(()) | Err(SandboxProviderError::VolumeNotFound(_)) => {
                        if coord
                            .confirm_volume_deleted(
                                &entry.tenant_id,
                                &entry.project_id,
                                &entry.workspace_id,
                                &entry.cube_volume_id,
                            )
                            .await
                            .unwrap_or(false)
                        {
                            report.volumes_gc_deleted += 1;
                        }
                    }
                    Err(SandboxProviderError::VolumeInUse(_)) => {
                        // Scan and terminate every RW/RO orphan mounting this volume, then retry once.
                        let gc_req = WorkspaceReconcileRequest {
                            tenant_id: entry.tenant_id.clone(),
                            project_id: entry.project_id.clone(),
                            workspace_id: entry.workspace_id.clone(),
                            volume_id: entry.cube_volume_id.clone(),
                            known_active_sandbox_id: None,
                            current_lease_epoch: 0,
                            pending_intent: None,
                            provider_enforced_fencing: coord.provider_enforced_fencing(),
                            include_readonly_mounts: true,
                        };
                        if let Ok(
                            WorkspaceReconcileOutcome::Cleared {
                                destroyed_sandbox_ids,
                                ..
                            }
                            | WorkspaceReconcileOutcome::HoldReconciling {
                                destroyed_sandbox_ids,
                                ..
                            },
                        ) = reconcile_workspace_attachments(provider, &gc_req).await
                        {
                            for dead_id in &destroyed_sandbox_ids {
                                let _ = coord
                                    .token_vault()
                                    .delete_token(&entry.tenant_id, dead_id)
                                    .await;
                            }
                        }
                        match provider.delete_volume(&entry.cube_volume_id).await {
                            Ok(()) | Err(SandboxProviderError::VolumeNotFound(_)) => {
                                if coord
                                    .confirm_volume_deleted(
                                        &entry.tenant_id,
                                        &entry.project_id,
                                        &entry.workspace_id,
                                        &entry.cube_volume_id,
                                    )
                                    .await
                                    .unwrap_or(false)
                                {
                                    report.volumes_gc_deleted += 1;
                                }
                            }
                            Err(retry_err) => {
                                let msg = retry_err.to_string();
                                let _ = coord
                                    .record_volume_gc_attempt(
                                        &entry.tenant_id,
                                        &entry.project_id,
                                        &entry.workspace_id,
                                        &entry.cube_volume_id,
                                        Some(&msg),
                                    )
                                    .await;
                                report.volumes_gc_retried += 1;
                            }
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        let _ = coord
                            .record_volume_gc_attempt(
                                &entry.tenant_id,
                                &entry.project_id,
                                &entry.workspace_id,
                                &entry.cube_volume_id,
                                Some(&msg),
                            )
                            .await;
                        report.volumes_gc_retried += 1;
                    }
                }
            }
        }
        Err(err) => {
            report.errors += 1;
            tracing::warn!(error = %err, "failed to list pending volume GC entries");
        }
    }

    report
}

/// Spawn the periodic Cloud workspace cluster reconciler bound to `shutdown_token`.
pub fn spawn_workspace_reconciler(
    coord: Arc<dyn WorkspaceCoordinationPort>,
    kernel: HostKernel,
    shutdown: ShutdownSignal,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let tick = interval.max(Duration::from_millis(250));
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(tick);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip immediate zero-delay tick so startup plugin activation finishes first.
        timer.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = timer.tick() => {
                    let Some((_, handle)) =
                        kernel.active_sandbox_provider_handle::<BoundCloudSandboxHandle>()
                    else {
                        continue;
                    };
                    if handle.0.persistence_mode() != WorkspacePersistenceMode::DurableVolume {
                        continue;
                    }
                    let provider = handle.0.active_provider();
                    if !provider.capabilities().supports_volumes {
                        continue;
                    }
                    let report = run_workspace_reconcile_pass(coord.as_ref(), provider.as_ref()).await;
                    if report.reconciled_cleared > 0
                        || report.provisioning_recovered_ready > 0
                        || report.provisioning_marked_failed > 0
                        || report.volumes_gc_deleted > 0
                        || report.errors > 0
                    {
                        tracing::info!(
                            reconciled_cleared = report.reconciled_cleared,
                            reconciled_held = report.reconciled_held,
                            provisioning_ready = report.provisioning_recovered_ready,
                            provisioning_failed = report.provisioning_marked_failed,
                            volumes_deleted = report.volumes_gc_deleted,
                            volumes_retried = report.volumes_gc_retried,
                            errors = report.errors,
                            "cloud workspace cluster reconcile pass completed"
                        );
                    }
                }
            }
        }
    })
}
