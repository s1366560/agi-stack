//! Continuation of an already attached, locally created, tokenless CubeSandbox.
//! A missing Vault record or a remote GET can never establish local ownership.
use std::sync::{Arc, Weak};

use crate::provider::{
    CloudSandboxProvider, SandboxInstance, SandboxProviderError, SandboxProviderResult,
    SandboxState,
};
use crate::session_coordinated::ActiveCoordinatedLease;
use crate::session_coordinated_reconnect::WarmReconnectContext;
use crate::session_fallback::SessionSandboxLease;
use crate::session_manager::SessionSandboxManager;
use crate::workspace_reconcile::{
    META_ACCESS_MODE, META_CREATE_INTENT_ID, META_LEASE_EPOCH, META_PROJECT_ID, META_TENANT_ID,
    META_VOLUME_ID, META_WORKSPACE_ID,
};
use crate::workspace_store_port::{
    WorkspaceCoordinationPort, WorkspaceLeaseGrant, WorkspaceRecord,
};

#[derive(Debug, Clone)]
pub(crate) struct TokenlessCreation {
    origin: uuid::Uuid,
    intent_id: String,
    requested_template: String,
    coordinator: Weak<dyn WorkspaceCoordinationPort>,
}

impl TokenlessCreation {
    pub(crate) fn committed(
        provider: &dyn CloudSandboxProvider,
        created: &SandboxInstance,
        requested_template: Option<String>,
        intent_id: String,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
    ) -> Option<Self> {
        if created.access_token.is_some() {
            return None;
        }
        Some(Self {
            origin: provider.local_tokenless_origin(&created.sandbox_id)?,
            requested_template: requested_template.unwrap_or_else(|| created.template_id.clone()),
            intent_id,
            coordinator: Arc::downgrade(coord),
        })
    }
}

fn stale() -> SandboxProviderError {
    SandboxProviderError::Conflict("cannot verify the original tokenless sandbox attachment".into())
}

impl SessionSandboxManager {
    /// Renew in place. Detach can remove the original entry while the PG calls
    /// are in flight, so never reinstall a proof from the pre-renewal snapshot.
    pub(crate) fn refresh_renewed_lifecycle_lease(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        key: &(String, String),
        ws: &WorkspaceRecord,
        grant: &WorkspaceLeaseGrant,
        cached: Option<&ActiveCoordinatedLease>,
    ) -> SandboxProviderResult<()> {
        let origin = |a: &ActiveCoordinatedLease| a.tokenless_creation.as_ref().map(|p| p.origin);
        let mut leases = self.coordinated_leases.write().map_err(|_| stale())?;
        let active = leases.get_mut(key).ok_or_else(stale)?;
        if active.project_id != ws.project_id
            || active.workspace_id != ws.workspace_id
            || active.lease_owner != grant.lease_owner
            || active.lease_epoch != grant.lease_epoch
            || origin(active) != cached.and_then(origin)
            || active
                .tokenless_creation
                .as_ref()
                .is_some_and(|proof| !proof.coordinator.ptr_eq(&Arc::downgrade(coord)))
        {
            return Err(stale());
        }
        if ws.lifecycle_state != "attached" || ws.active_sandbox_state.as_deref() != Some("running")
        {
            active.tokenless_creation = None;
        }
        active.writeback_mode.clone_from(&ws.writeback_mode);
        Ok(())
    }

    pub(crate) async fn try_local_tokenless_reconnect(
        &self,
        ctx: &WarmReconnectContext<'_>,
        live: &SandboxInstance,
    ) -> SandboxProviderResult<Option<SessionSandboxLease>> {
        let Some(active) = self.active_coordinated_lease(ctx.key) else {
            return Ok(None);
        };
        let Some(proof) = &active.tokenless_creation else {
            return Ok(None);
        };
        if active.lease_owner != ctx.grant.lease_owner
            || active.lease_epoch != ctx.grant.lease_epoch
            || active.workspace_id != ctx.ws.workspace_id
            || active.project_id != ctx.ws.project_id
            || live.sandbox_id != ctx.active_sbx_id
            || live.volume_mounts != ctx.mounts
            || !Self::instance_matches_durable_mounts(live, ctx.mounts)
            // Compare requests to the original selector. The immutable lease
            // independently pins the resolved ID in verify_tokenless_attachment.
            || ctx
                .requested_template
                .is_some_and(|id| !id.is_empty() && proof.requested_template != id)
        {
            return Err(stale());
        }
        self.verify_tokenless_attachment(ctx.coord, ctx.provider.as_ref(), ctx.key, live)
            .await
            .map(Some)
    }

    pub(crate) async fn verify_existing_tokenless(
        &self,
        key: &(String, String),
        provider: &dyn CloudSandboxProvider,
        lease: &SessionSandboxLease,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let coord = self.workspace_coordinator().ok_or_else(stale)?;
        if coord
            .token_vault()
            .load_token(&key.0, &lease.sandbox_id)
            .await?
            .is_some()
        {
            return Err(stale());
        }
        let live = provider
            .get_sandbox(&lease.sandbox_id)
            .await?
            .ok_or_else(stale)?;
        self.verify_tokenless_attachment(&coord, provider, key, &live)
            .await
    }

    /// Requires an existing local lease and a fresh authoritative GET. The final
    /// renewal is fenced by the exact original owner and epoch; never reacquire.
    async fn verify_tokenless_attachment(
        &self,
        coord: &Arc<dyn WorkspaceCoordinationPort>,
        provider: &dyn CloudSandboxProvider,
        key: &(String, String),
        live: &SandboxInstance,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let active = self.active_coordinated_lease(key).ok_or_else(stale)?;
        let proof = active.tokenless_creation.as_ref().ok_or_else(stale)?;
        let lease = self
            .leases
            .read()
            .ok()
            .and_then(|map| map.get(key).cloned())
            .ok_or_else(stale)?;
        let (ws, binding) = coord
            .find_workspace_for_session(&key.0, &active.project_id, &key.1)
            .await?
            .ok_or_else(stale)?;
        let [mount] = live.volume_mounts.as_slice() else {
            return Err(stale());
        };
        if !proof.coordinator.ptr_eq(&Arc::downgrade(coord))
            || active.lease_owner != format!("{}:{}:{}", coord.replica_id(), key.0, key.1)
            || active.project_id != coord.default_project_id()
            || binding.tenant_id != key.0
            || binding.session_id != key.1
            || binding.project_id != active.project_id
            || binding.workspace_id != active.workspace_id
            || binding.access_mode != "read_write"
            || ws.tenant_id != key.0
            || ws.project_id != active.project_id
            || ws.workspace_id != active.workspace_id
            || ws.provider_id != provider.provider_id()
            || ws.lifecycle_state != "attached"
            || ws.persistence_mode != "durable_volume"
            || ws.pending_create_intent_id.is_some()
            || ws.active_sandbox_id.as_deref() != Some(live.sandbox_id.as_str())
            || ws.active_sandbox_state.as_deref() != Some("running")
            || ws.cube_volume_id.as_deref() != Some(mount.volume_id.as_str())
            || mount.read_only
            || mount.mount_path != ws.mount_path
            || live.workdir != ws.mount_path
            || lease.provider_id != ws.provider_id
            || lease.sandbox_id != live.sandbox_id
            || lease.state != SandboxState::Running
            || lease.template_id != live.template_id
            || lease.tenant_id != key.0
            || lease.session_id != key.1
            || lease.workdir != ws.mount_path
            || lease.created_at_ms != live.created_at_ms
            || live.provider_id != lease.provider_id
            || live.tenant_id != key.0
            || live.session_id != key.1
            || live.state != SandboxState::Running
            || live.access_token.is_some()
        {
            return Err(stale());
        }
        // tenant_id/session_id on SandboxInstance may fall back to cached values.
        // These raw metadata fields must all be present in the control-plane response.
        let epoch = active.lease_epoch.to_string();
        for (field, expected) in [
            (META_TENANT_ID, key.0.as_str()),
            ("agistack_session", &key.1),
            (META_PROJECT_ID, &ws.project_id),
            (META_WORKSPACE_ID, &ws.workspace_id),
            (META_VOLUME_ID, &mount.volume_id),
            (META_CREATE_INTENT_ID, &proof.intent_id),
            (META_LEASE_EPOCH, &epoch),
            (META_ACCESS_MODE, "read_write"),
        ] {
            if live.metadata.get(field).map(String::as_str) != Some(expected) {
                return Err(stale());
            }
        }
        let renewed = coord
            .renew_lease(
                &key.0,
                &active.project_id,
                &active.workspace_id,
                &active.lease_owner,
                active.lease_epoch,
                coord.lease_ttl_ms().max(100),
            )
            .await?;
        if renewed.is_none()
            || provider.local_tokenless_origin(&lease.sandbox_id) != Some(proof.origin)
        {
            return Err(stale());
        }
        Ok(lease)
    }
}
