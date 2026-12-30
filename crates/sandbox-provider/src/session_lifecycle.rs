//! Lifecycle management helpers (`list_leases`, `pause`, `resume`, `destroy`, `destroy_all`,
//! `detach_local_leases_only`, `reap_idle`, `exec_ephemeral`) for [`crate::SessionSandboxManager`].

use std::sync::Arc;
use std::time::Duration;

use agistack_runtime::{SandboxExecRequest, SandboxExecResult};

use crate::provider::{
    now_ms, CloudSandboxProvider, SandboxCreateSpec, SandboxProviderError, SandboxProviderResult,
    SandboxState,
};
use crate::provider_workspace::WorkspacePersistenceMode;
use crate::session_fallback::{
    combine_dual_failure_error, is_degradable_error, EphemeralSandboxGuard, SessionSandboxConfig,
    SessionSandboxLease,
};
use crate::session_manager::{CreateSpecParams, SessionKey, SessionSandboxManager};

impl SessionSandboxManager {
    pub fn list_leases(&self, tenant_id: Option<&str>) -> Vec<SessionSandboxLease> {
        self.leases
            .read()
            .map(|guard| {
                guard
                    .values()
                    .filter(|l| tenant_id.is_none_or(|t| l.tenant_id == t))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn pause_sandbox_by_id(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<()> {
        let _mode_guard = self.mode_transition_lock.read().await;
        let lease = self.find_lease_by_sandbox_id(tenant_id, sandbox_id)?;
        let key = (lease.tenant_id, lease.session_id);
        let lock = self.session_lock(&key).await;
        let _guard = lock.lock().await;
        let current = self
            .leases
            .read()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|cur| cur.sandbox_id == sandbox_id)
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;
        let provider = self.resolve_provider(Some(&current.provider_id))?;
        let newly_acquired = if let Some(coord) = self.workspace_coordinator() {
            self.acquire_or_renew_coordinated_lease_for_lifecycle(&coord, &key, sandbox_id)
                .await?
                .1
        } else {
            false
        };
        if let Err(err) = provider.pause_sandbox(sandbox_id).await {
            if matches!(err, SandboxProviderError::NotFound(_)) {
                self.mark_lease_missing(&key, &current.provider_id, sandbox_id)
                    .await;
                self.release_coordinated_lease_for_session(&key).await;
            } else if newly_acquired {
                self.release_coordinated_lease_for_session(&key).await;
            }
            return Err(err);
        }
        self.sync_lease_state(&key, sandbox_id, SandboxState::Paused);
        self.sync_coordinated_sandbox_state(&key, sandbox_id, "paused")
            .await;
        self.release_coordinated_lease_for_session(&key).await;
        self.notify_quota_sandbox_state(&current.provider_id, sandbox_id, "paused")
            .await;
        Ok(())
    }

    pub async fn resume_sandbox_by_id(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let _mode_guard = self.mode_transition_lock.read().await;
        let lease = self.find_lease_by_sandbox_id(tenant_id, sandbox_id)?;
        let key = (lease.tenant_id, lease.session_id);
        let lock = self.session_lock(&key).await;
        let _guard = lock.lock().await;
        let current = self
            .leases
            .read()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|cur| cur.sandbox_id == sandbox_id && cur.tenant_id == tenant_id)
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;
        let provider = self.resolve_provider(Some(&current.provider_id))?;
        self.enforce_provider_durability(&provider)?;

        let is_durable = self.persistence_mode() == WorkspacePersistenceMode::DurableVolume;
        let coordinated = self.workspace_coordinator();
        let (coord_ws, newly_acquired) = if let Some(ref coord) = coordinated {
            let (ws, reacq) = self
                .acquire_or_renew_coordinated_lease_for_lifecycle(coord, &key, sandbox_id)
                .await?;
            (Some(ws), reacq)
        } else {
            (None, false)
        };
        let mut not_found_cleaned = false;
        let resume_outcome: SandboxProviderResult<crate::provider::SandboxInstance> = async {
            let mounts = if is_durable {
                if let Some(ref ws) = coord_ws {
                    if self
                        .session_volume_mounts(&current.tenant_id, &current.session_id)
                        .is_empty()
                    {
                        if let Some(ref vol_id) = ws.cube_volume_id {
                            let mount_path = if ws.mount_path.trim().is_empty() {
                                "/workspace".to_string()
                            } else {
                                ws.mount_path.clone()
                            };
                            let _ = self.bind_session_volume_mounts(
                                &current.tenant_id,
                                &current.session_id,
                                vec![crate::provider_workspace::VolumeMountSpec {
                                    volume_id: vol_id.clone(),
                                    mount_path,
                                    read_only: false,
                                }],
                            );
                        }
                    }
                } else if self.has_pending_durable_create(&current.tenant_id, &current.session_id) {
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_RECONCILING: cannot resume sandbox '{sandbox_id}' while a durable create intent is unresolved"
                    )));
                }
                let bound = self.session_volume_mounts(&current.tenant_id, &current.session_id);
                if bound.is_empty() {
                    return Err(SandboxProviderError::DurabilityViolation(format!(
                        "paused sandbox '{sandbox_id}' has no DurableVolume bindings for session ({}, {})",
                        current.tenant_id, current.session_id
                    )));
                }
                bound
            } else {
                Vec::new()
            };

            let live = match provider.get_sandbox(sandbox_id).await? {
                Some(inst) => inst,
                None => {
                    self.mark_lease_missing(&key, &current.provider_id, sandbox_id)
                        .await;
                    not_found_cleaned = true;
                    return Err(SandboxProviderError::NotFound(sandbox_id.to_string()));
                }
            };
            if live.tenant_id != current.tenant_id
                || (!live.session_id.is_empty() && live.session_id != current.session_id)
            {
                return Err(SandboxProviderError::DurabilityViolation(format!(
                    "sandbox '{sandbox_id}' remote tenant/session identity does not match authorized session ({}, {})",
                    current.tenant_id, current.session_id
                )));
            }
            if is_durable {
                if !Self::instance_matches_durable_mounts(&live, &mounts) {
                    return Err(SandboxProviderError::DurabilityViolation(format!(
                        "paused sandbox '{sandbox_id}' mounts do not satisfy DurableVolume bindings for session ({}, {})",
                        current.tenant_id, current.session_id
                    )));
                }
                if coordinated.is_none()
                    && !self.session_owns_writable_mounts(&key, &live.volume_mounts)
                {
                    return Err(SandboxProviderError::Conflict(format!(
                        "WORKSPACE_LEASE_HELD: session ({}, {}) does not hold writer ownership for paused sandbox '{sandbox_id}' writable mounts",
                        current.tenant_id, current.session_id
                    )));
                }
            }
            if live.state != SandboxState::Paused {
                self.sync_lease_state(&key, sandbox_id, live.state);
                if live.state == SandboxState::Stopped {
                    self.notify_quota_sandbox_state(&current.provider_id, sandbox_id, "stopped")
                        .await;
                }
                return Err(SandboxProviderError::Conflict(format!(
                    "cannot resume sandbox '{sandbox_id}' in state {:?}; expected Paused",
                    live.state
                )));
            }

            match provider.resume_sandbox(sandbox_id).await {
                Ok(inst) => Ok(inst),
                Err(err) => {
                    if matches!(err, SandboxProviderError::NotFound(_)) {
                        self.mark_lease_missing(&key, &current.provider_id, sandbox_id)
                            .await;
                        not_found_cleaned = true;
                    }
                    Err(err)
                }
            }
        }
        .await;
        let resumed = match resume_outcome {
            Ok(inst) => inst,
            Err(err) => {
                if not_found_cleaned || newly_acquired {
                    self.release_coordinated_lease_for_session(&key).await;
                }
                return Err(err);
            }
        };
        let updated = SessionSandboxLease::from(&resumed);
        if let Ok(mut leases) = self.leases.write() {
            leases.insert(key.clone(), updated.clone());
        }
        self.sync_coordinated_sandbox_state(&key, &updated.sandbox_id, "running")
            .await;
        self.notify_quota_sandbox_state(&updated.provider_id, &updated.sandbox_id, "running")
            .await;
        Ok(updated)
    }

    pub async fn destroy_sandbox_by_id(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<()> {
        let _mode_guard = self.mode_transition_lock.read().await;
        let lease = self.find_lease_by_sandbox_id(tenant_id, sandbox_id)?;
        let key = (lease.tenant_id, lease.session_id);
        let lock = self.session_lock(&key).await;
        {
            let _guard = lock.lock().await;
            let current = self
                .leases
                .read()
                .ok()
                .and_then(|g| g.get(&key).cloned())
                .filter(|cur| cur.sandbox_id == sandbox_id)
                .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))?;
            if self.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
                // Verify remote absence BEFORE removing the lease or releasing writable-volume
                // writer reservations (fail closed if the sandbox remains attached).
                self.terminate_and_verify_durable_lease(&key, &current, &[])
                    .await?;
            } else {
                let provider = self.resolve_provider(Some(&current.provider_id))?;
                match provider.destroy_sandbox(sandbox_id).await {
                    Ok(()) | Err(SandboxProviderError::NotFound(_)) => {}
                    Err(err) => return Err(err),
                }
                self.notify_quota_sandbox_state(&current.provider_id, sandbox_id, "stopped")
                    .await;
                if let Ok(mut leases) = self.leases.write() {
                    if leases
                        .get(&key)
                        .is_some_and(|cur| cur.sandbox_id == sandbox_id)
                    {
                        leases.remove(&key);
                    }
                }
                if !self.has_pending_durable_create(&key.0, &key.1)
                    && self.leases.read().is_ok_and(|g| !g.contains_key(&key))
                {
                    self.release_unused_writable_volumes_for_session(&key, &[]);
                }
            }
        }
        drop(lock);
        self.prune_session_lock(&key).await;
        Ok(())
    }

    /// Destroy all active per-session sandboxes cleanly during plugin unload/shutdown.
    pub async fn destroy_all_sandboxes(&self) -> usize {
        let _mode_guard = self.mode_transition_lock.read().await;
        if self.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
            let candidates: Vec<SessionSandboxLease> = self
                .leases
                .read()
                .map(|g| g.values().cloned().collect())
                .unwrap_or_default();
            let mut destroyed = 0;
            for lease in candidates {
                let key = (lease.tenant_id.clone(), lease.session_id.clone());
                let lock = self.session_lock(&key).await;
                let _guard = lock.lock().await;
                let current = self
                    .leases
                    .read()
                    .ok()
                    .and_then(|g| g.get(&key).cloned())
                    .filter(|cur| cur.sandbox_id == lease.sandbox_id);
                let Some(current) = current else {
                    continue;
                };
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    self.terminate_and_verify_durable_lease(&key, &current, &[]),
                )
                .await
                {
                    Ok(Ok(())) => destroyed += 1,
                    Ok(Err(err)) => {
                        tracing::warn!(
                            provider = %current.provider_id,
                            sandbox_id = %current.sandbox_id,
                            error = %err,
                            "failed to verify durable sandbox termination on dispose; retaining lease and writer ownership"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            provider = %current.provider_id,
                            sandbox_id = %current.sandbox_id,
                            "timed out verifying durable sandbox termination on dispose; retaining lease and writer ownership"
                        );
                    }
                }
            }
            let all_clean = self.leases.read().is_ok_and(|g| g.is_empty())
                && self
                    .pending_durable_creates
                    .read()
                    .is_ok_and(|g| g.is_empty());
            if all_clean {
                if let Ok(mut mounts) = self.session_volume_mounts.write() {
                    mounts.clear();
                }
                if let Ok(mut owners) = self.writable_volume_owners.write() {
                    owners.clear();
                }
                self.session_locks.lock().await.clear();
            } else {
                self.prune_orphan_session_locks().await;
            }
            return destroyed;
        }

        let drained: Vec<SessionSandboxLease> = self
            .leases
            .write()
            .map(|mut g| std::mem::take(&mut *g).into_values().collect())
            .unwrap_or_default();
        let mut destroyed = 0;
        for lease in drained {
            let Some(provider) = self.registry.get(&lease.provider_id) else {
                self.notify_quota_sandbox_state(&lease.provider_id, &lease.sandbox_id, "stopped")
                    .await;
                continue;
            };
            match tokio::time::timeout(
                Duration::from_secs(5),
                provider.destroy_sandbox(&lease.sandbox_id),
            )
            .await
            {
                Ok(Ok(())) | Ok(Err(SandboxProviderError::NotFound(_))) => {
                    self.notify_quota_sandbox_state(
                        &lease.provider_id,
                        &lease.sandbox_id,
                        "stopped",
                    )
                    .await;
                    destroyed += 1;
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        provider = %lease.provider_id,
                        sandbox_id = %lease.sandbox_id,
                        error = %err,
                        "failed to destroy cloud sandbox on dispose"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        provider = %lease.provider_id,
                        sandbox_id = %lease.sandbox_id,
                        "timed out destroying cloud sandbox on dispose"
                    );
                }
            }
        }
        if let Ok(mut mounts) = self.session_volume_mounts.write() {
            mounts.clear();
        }
        if let Ok(mut pending) = self.pending_durable_creates.write() {
            pending.clear();
        }
        if let Ok(mut owners) = self.writable_volume_owners.write() {
            owners.clear();
        }
        self.session_locks.lock().await.clear();
        destroyed
    }

    /// Drain local in-memory leases and locks during graceful Pod shutdown without destroying
    /// remote persistent MicroVMs or external Volumes (RFC 0002 section 5.1 SIGTERM pre-drain).
    pub async fn detach_local_leases_only(&self) -> Vec<SessionSandboxLease> {
        let _mode_guard = self.mode_transition_lock.read().await;
        self.release_coordinated_leases_on_shutdown().await;
        let drained = self
            .leases
            .write()
            .map(|mut g| std::mem::take(&mut *g).into_values().collect())
            .unwrap_or_default();
        if let Ok(mut mounts) = self.session_volume_mounts.write() {
            mounts.clear();
        }
        if let Ok(mut pending) = self.pending_durable_creates.write() {
            pending.clear();
        }
        if let Ok(mut owners) = self.writable_volume_owners.write() {
            owners.clear();
        }
        self.session_locks.lock().await.clear();
        drained
    }

    /// Reap sandboxes idle longer than `idle_timeout_secs` (pause if supported, else destroy).
    pub async fn reap_idle(&self) -> usize {
        let timeout_ms = self.config().idle_timeout_secs.saturating_mul(1000);
        let cutoff = now_ms().saturating_sub(timeout_ms);
        let candidates: Vec<SessionSandboxLease> = self
            .leases
            .read()
            .map(|g| {
                g.values()
                    .filter(|l| l.state == SandboxState::Running && l.last_used_at_ms < cutoff)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let mut reaped = 0;
        for lease in candidates {
            let _mode_guard = self.mode_transition_lock.read().await;
            let key = (lease.tenant_id.clone(), lease.session_id.clone());
            let lock = self.session_lock(&key).await;
            let _guard = lock.lock().await;
            let current = self
                .leases
                .read()
                .ok()
                .and_then(|g| g.get(&key).cloned())
                .filter(|cur| {
                    cur.sandbox_id == lease.sandbox_id
                        && cur.state == SandboxState::Running
                        && cur.last_used_at_ms < cutoff
                });
            let Some(current) = current else {
                continue;
            };
            let Ok(provider) = self.resolve_provider(Some(&current.provider_id)) else {
                continue;
            };
            let newly_acquired = if let Some(coord) = self.workspace_coordinator() {
                match self
                    .acquire_or_renew_coordinated_lease_for_lifecycle(
                        &coord,
                        &key,
                        &current.sandbox_id,
                    )
                    .await
                {
                    Ok((_, reacq)) => reacq,
                    Err(SandboxProviderError::Conflict(_)) => {
                        self.evict_stale_local_lease_cache(&key, &current.sandbox_id);
                        continue;
                    }
                    Err(err) => {
                        tracing::warn!(
                            sandbox_id = %current.sandbox_id,
                            error = %err,
                            "skipping idle reap due to workspace coordinator error"
                        );
                        continue;
                    }
                }
            } else {
                false
            };
            if provider.capabilities().supports_pause_resume {
                match provider.pause_sandbox(&current.sandbox_id).await {
                    Ok(()) => {
                        if let Ok(mut leases) = self.leases.write() {
                            if let Some(entry) = leases.get_mut(&key) {
                                if entry.sandbox_id == current.sandbox_id {
                                    entry.state = SandboxState::Paused;
                                }
                            }
                        }
                        self.sync_coordinated_sandbox_state(&key, &current.sandbox_id, "paused")
                            .await;
                        self.release_coordinated_lease_for_session(&key).await;
                        self.notify_quota_sandbox_state(
                            &current.provider_id,
                            &current.sandbox_id,
                            "paused",
                        )
                        .await;
                        reaped += 1;
                    }
                    Err(SandboxProviderError::NotFound(_)) => {
                        self.mark_lease_missing(&key, &current.provider_id, &current.sandbox_id)
                            .await;
                        self.release_coordinated_lease_for_session(&key).await;
                        reaped += 1;
                    }
                    Err(_) => {
                        if newly_acquired {
                            self.release_coordinated_lease_for_session(&key).await;
                        }
                    }
                }
            } else if self.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
                if self
                    .terminate_and_verify_durable_lease(&key, &current, &[])
                    .await
                    .is_ok()
                {
                    reaped += 1;
                } else if newly_acquired {
                    self.release_coordinated_lease_for_session(&key).await;
                }
            } else if matches!(
                provider.destroy_sandbox(&current.sandbox_id).await,
                Ok(()) | Err(SandboxProviderError::NotFound(_))
            ) {
                self.notify_quota_sandbox_state(
                    &current.provider_id,
                    &current.sandbox_id,
                    "stopped",
                )
                .await;
                if let Ok(mut leases) = self.leases.write() {
                    if leases
                        .get(&key)
                        .is_some_and(|cur| cur.sandbox_id == current.sandbox_id)
                    {
                        leases.remove(&key);
                    }
                }
                if !self.has_pending_durable_create(&key.0, &key.1) {
                    self.release_unused_writable_volumes_for_session(&key, &[]);
                }
                reaped += 1;
            }
        }
        self.prune_orphan_session_locks().await;
        reaped
    }

    pub(crate) async fn exec_ephemeral_on(
        &self,
        provider: Arc<dyn CloudSandboxProvider>,
        spec: SandboxCreateSpec,
        req: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        let inst = self.create_sandbox_with_quota(&provider, spec).await?;
        let guard = EphemeralSandboxGuard::new(
            Arc::clone(&provider),
            inst.sandbox_id.clone(),
            self.quota_port(),
        );
        let res = provider.exec(&inst.sandbox_id, req).await;
        guard.destroy_now().await;
        res
    }

    pub(crate) async fn exec_ephemeral(
        &self,
        tenant_id: &str,
        effective_session: Option<String>,
        req: SandboxExecRequest,
        _initial_cfg: &SessionSandboxConfig,
    ) -> SandboxProviderResult<SandboxExecResult> {
        let _mode_guard = self.mode_transition_lock.read().await;
        let cfg = self.config();
        let cfg = &cfg;
        if self.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
            return Err(SandboxProviderError::DurabilityViolation(
                "ephemeral execution (anonymous session or SandboxLifecycleMode::Ephemeral) is forbidden under DurableVolume mode to enforce single-writer workspace fencing".into(),
            ));
        }

        let ephemeral_session = effective_session
            .unwrap_or_else(|| format!("ephemeral-{}", uuid::Uuid::new_v4().simple()));

        if req
            .provider
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            let provider = self.resolve_provider(req.provider.as_deref())?;
            let spec = Self::build_create_spec(CreateSpecParams {
                tenant_id,
                session_id: &ephemeral_session,
                template_override: req.template.as_deref(),
                allow_network: req.allow_network,
                cfg,
                is_fallback: false,
                require_durable_volume: false,
                volume_mounts: Vec::new(),
            });
            return self.exec_ephemeral_on(provider, spec, req).await;
        }

        let primary = self.active_provider();
        let primary_id = primary.provider_id().to_string();
        let fallback = self.resolve_fallback_provider(&primary_id, cfg);

        if self.should_fast_path_fallback(cfg) {
            if let Some(fb) = fallback {
                let spec = Self::build_create_spec(CreateSpecParams {
                    tenant_id,
                    session_id: &ephemeral_session,
                    template_override: req.template.as_deref(),
                    allow_network: req.allow_network,
                    cfg,
                    is_fallback: true,
                    require_durable_volume: false,
                    volume_mounts: Vec::new(),
                });
                return self.exec_ephemeral_on(fb, spec, req).await;
            }
        }

        let primary_spec = Self::build_create_spec(CreateSpecParams {
            tenant_id,
            session_id: &ephemeral_session,
            template_override: req.template.as_deref(),
            allow_network: req.allow_network,
            cfg,
            is_fallback: false,
            require_durable_volume: false,
            volume_mounts: Vec::new(),
        });
        match self
            .exec_ephemeral_on(Arc::clone(&primary), primary_spec, req.clone())
            .await
        {
            Ok(out) => {
                self.reset_circuit();
                Ok(out)
            }
            Err(primary_err) if is_degradable_error(&primary_err) => {
                let Some(fb) = fallback else {
                    return Err(primary_err);
                };
                let fallback_id = fb.provider_id().to_string();
                self.trip_circuit(&primary_id, &fallback_id, primary_err.to_string());
                let fb_spec = Self::build_create_spec(CreateSpecParams {
                    tenant_id,
                    session_id: &ephemeral_session,
                    template_override: req.template.as_deref(),
                    allow_network: req.allow_network,
                    cfg,
                    is_fallback: true,
                    require_durable_volume: false,
                    volume_mounts: Vec::new(),
                });
                self.exec_ephemeral_on(fb, fb_spec, req)
                    .await
                    .map_err(|fb_err| {
                        combine_dual_failure_error(&primary_id, &primary_err, &fallback_id, &fb_err)
                    })
            }
            Err(err) => Err(err),
        }
    }

    fn find_lease_by_sandbox_id(
        &self,
        tenant_id: &str,
        sandbox_id: &str,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let guard = self
            .leases
            .read()
            .map_err(|_| SandboxProviderError::Execution("sandbox leases lock poisoned".into()))?;
        guard
            .values()
            .find(|l| l.sandbox_id == sandbox_id && l.tenant_id == tenant_id)
            .cloned()
            .ok_or_else(|| SandboxProviderError::NotFound(sandbox_id.to_string()))
    }

    pub(crate) async fn evict_dead_primary_lease(&self, key: &SessionKey, dead_sandbox_id: &str) {
        let removed = self.leases.write().ok().and_then(|mut g| {
            if g.get(key).is_some_and(|l| l.sandbox_id == dead_sandbox_id) {
                g.remove(key)
            } else {
                None
            }
        });
        self.destroy_superseded_lease(removed).await;
    }

    pub(crate) async fn provision_fallback_after_primary_failure(
        &self,
        params: MidSessionFallbackParams<'_>,
    ) -> SandboxProviderResult<SessionSandboxLease> {
        let _mode_guard = self.mode_transition_lock.read().await;
        if self.persistence_mode() == WorkspacePersistenceMode::DurableVolume {
            return Err(SandboxProviderError::DurabilityViolation(
                "DurableVolume mode forbids mid-session fallback degradation".into(),
            ));
        }
        let fallback_id = params.fallback.provider_id();
        let lock = self.session_lock(params.key).await;
        let _guard = lock.lock().await;
        self.evict_dead_primary_lease(params.key, params.dead_sandbox_id)
            .await;
        self.trip_circuit(
            params.primary_id,
            fallback_id,
            params.primary_err.to_string(),
        );
        self.provision_or_reuse_on_provider(
            params.key,
            params.fallback,
            params.template_override,
            params.cfg,
            true,
        )
        .await
        .map_err(|fb_err| {
            combine_dual_failure_error(params.primary_id, params.primary_err, fallback_id, &fb_err)
        })
    }
}

pub(crate) struct MidSessionFallbackParams<'a> {
    pub(crate) key: &'a SessionKey,
    pub(crate) primary_id: &'a str,
    pub(crate) dead_sandbox_id: &'a str,
    pub(crate) fallback: &'a Arc<dyn CloudSandboxProvider>,
    pub(crate) template_override: Option<&'a str>,
    pub(crate) cfg: &'a SessionSandboxConfig,
    pub(crate) primary_err: &'a SandboxProviderError,
}
