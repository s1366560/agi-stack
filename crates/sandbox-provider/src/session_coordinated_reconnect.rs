//! Cross-Pod warm sandbox reconnect and active coordinated lease tracking for
//! [`SessionSandboxManager`] (RFC 0002 Stage 3).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::provider::{
    now_ms, CloudSandboxProvider, SandboxInstance, SandboxProviderResult, SandboxState,
};
use crate::provider_workspace::VolumeMountSpec;
use crate::session_coordinated::ActiveCoordinatedLease;
use crate::session_fallback::SessionSandboxLease;
use crate::session_manager::SessionSandboxManager;
use crate::workspace_store_port::{
    WorkspaceCoordinationPort, WorkspaceLeaseGrant, WorkspaceRecord,
};

type SessionKey = (String, String);

impl SessionSandboxManager {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn try_warm_reconnect_coordinated(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        provider: &Arc<dyn CloudSandboxProvider>,
        key: &SessionKey,
        ws: &WorkspaceRecord,
        active_sbx_id: &str,
        mounts: &[VolumeMountSpec],
        grant: &WorkspaceLeaseGrant,
    ) -> SandboxProviderResult<Option<SessionSandboxLease>> {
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
