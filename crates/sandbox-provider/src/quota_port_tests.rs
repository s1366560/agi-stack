//! Unit tests covering Engineering Call #2 (`SandboxQuotaPort` reserve-then-commit,
//! create failure rollback, commit failure destroy+rollback, pause/resume/destroy/ephemeral
//! state transitions, and zero fallback degradation on quota denial).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use agistack_runtime::{SandboxExecRequest, SandboxExecResult, SandboxFsRequest, SandboxFsResult};
use async_trait::async_trait;

use crate::mock_provider::MockCloudSandboxProvider;
use crate::provider::{
    CloudSandboxProvider, ProviderHealth, SandboxCreateSpec, SandboxInstance,
    SandboxProviderCapabilities, SandboxProviderError, SandboxProviderRegistry,
    SandboxProviderResult,
};
use crate::quota_port::{
    SandboxInstanceRecord, SandboxQuotaLease, SandboxQuotaPort, SandboxQuotaReserveRequest,
};
use crate::session_fallback::{SandboxLifecycleMode, SessionSandboxConfig};
use crate::session_manager::SessionSandboxManager;

#[derive(Default)]
struct MockSandboxQuotaState {
    max_sandboxes: Option<u64>,
    max_vcpu_millis: Option<u64>,
    max_memory_mb: Option<u64>,
    fail_commit: bool,
    active_res: BTreeMap<String, (String, u64, u64)>,
    instances: BTreeMap<String, SandboxInstanceRecord>,
    releases: usize,
    commits: usize,
    seq: u64,
}

#[derive(Default)]
struct MockSandboxQuotaPort {
    state: Mutex<MockSandboxQuotaState>,
}

impl MockSandboxQuotaPort {
    fn with_caps(max_sandboxes: u64, max_vcpu_millis: u64, max_memory_mb: u64) -> Self {
        Self {
            state: Mutex::new(MockSandboxQuotaState {
                max_sandboxes: Some(max_sandboxes),
                max_vcpu_millis: Some(max_vcpu_millis),
                max_memory_mb: Some(max_memory_mb),
                ..Default::default()
            }),
        }
    }
}

#[async_trait]
impl SandboxQuotaPort for MockSandboxQuotaPort {
    async fn reserve_sandbox(
        &self,
        req: SandboxQuotaReserveRequest,
    ) -> SandboxProviderResult<Option<SandboxQuotaLease>> {
        let mut g = self.state.lock().unwrap();
        let active_insts: Vec<&SandboxInstanceRecord> = g
            .instances
            .values()
            .filter(|i| {
                i.tenant_id == req.tenant_id
                    && matches!(i.state.as_str(), "starting" | "running" | "paused")
            })
            .collect();
        let live_sbx = active_insts.len() as u64;
        let live_vcpu: u64 = active_insts.iter().map(|i| i.vcpu_millis).sum();
        let live_mem: u64 = active_insts.iter().map(|i| i.memory_mb).sum();
        let inflight_sbx = g
            .active_res
            .values()
            .filter(|(t, _, _)| t == &req.tenant_id)
            .count() as u64;
        let inflight_vcpu: u64 = g
            .active_res
            .values()
            .filter(|(t, _, _)| t == &req.tenant_id)
            .map(|(_, v, _)| *v)
            .sum();
        let inflight_mem: u64 = g
            .active_res
            .values()
            .filter(|(t, _, _)| t == &req.tenant_id)
            .map(|(_, _, m)| *m)
            .sum();

        if let Some(cap) = g.max_sandboxes {
            if live_sbx + inflight_sbx + 1 > cap {
                return Err(SandboxProviderError::QuotaExceeded(format!(
                    "concurrent_sandboxes limit {cap} exceeded"
                )));
            }
        }
        if let Some(cap) = g.max_vcpu_millis {
            if live_vcpu + inflight_vcpu + req.vcpu_millis > cap {
                return Err(SandboxProviderError::QuotaExceeded(format!(
                    "sandbox_vcpu_millis limit {cap} exceeded"
                )));
            }
        }
        if let Some(cap) = g.max_memory_mb {
            if live_mem + inflight_mem + req.memory_mb > cap {
                return Err(SandboxProviderError::QuotaExceeded(format!(
                    "sandbox_memory_mb limit {cap} exceeded"
                )));
            }
        }
        g.seq += 1;
        let id = format!("sbxres-{}", g.seq);
        g.active_res
            .insert(id.clone(), (req.tenant_id, req.vcpu_millis, req.memory_mb));
        Ok(Some(SandboxQuotaLease {
            reservation_ids: vec![id],
        }))
    }

    async fn commit_sandbox_created(
        &self,
        lease: SandboxQuotaLease,
        instance: SandboxInstanceRecord,
    ) -> SandboxProviderResult<()> {
        let mut g = self.state.lock().unwrap();
        if g.fail_commit {
            return Err(SandboxProviderError::Unavailable(
                "quota".into(),
                "simulated commit failure".into(),
            ));
        }
        for id in &lease.reservation_ids {
            g.active_res.remove(id);
        }
        g.instances
            .insert(instance.external_sandbox_id.clone(), instance);
        g.commits += 1;
        Ok(())
    }

    async fn release_sandbox_reservation(&self, lease: SandboxQuotaLease) {
        let mut g = self.state.lock().unwrap();
        for id in &lease.reservation_ids {
            if g.active_res.remove(id).is_some() {
                g.releases += 1;
            }
        }
    }

    async fn mark_sandbox_state(&self, _provider_id: &str, external_sandbox_id: &str, state: &str) {
        let mut g = self.state.lock().unwrap();
        if let Some(inst) = g.instances.get_mut(external_sandbox_id) {
            inst.state = state.to_string();
        }
    }
}

struct FailingCreateProvider;

#[async_trait]
impl CloudSandboxProvider for FailingCreateProvider {
    fn provider_id(&self) -> &str {
        "failing"
    }
    fn display_name(&self) -> &str {
        "Failing"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities::default()
    }
    async fn health_check(&self) -> SandboxProviderResult<ProviderHealth> {
        Ok(ProviderHealth {
            provider_id: "failing".into(),
            healthy: true,
            latency_ms: 1,
            message: "ok".into(),
        })
    }
    async fn create_sandbox(
        &self,
        _spec: SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        Err(SandboxProviderError::Execution("create boom".into()))
    }
    async fn get_sandbox(&self, _id: &str) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(None)
    }
    async fn list_sandboxes(
        &self,
        _tenant_id: Option<&str>,
    ) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(Vec::new())
    }
    async fn exec(
        &self,
        _id: &str,
        _req: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        Err(SandboxProviderError::Execution("noop".into()))
    }
    async fn fs_op(
        &self,
        _id: &str,
        _req: SandboxFsRequest,
    ) -> SandboxProviderResult<SandboxFsResult> {
        Err(SandboxProviderError::Execution("noop".into()))
    }
    async fn pause_sandbox(&self, _id: &str) -> SandboxProviderResult<()> {
        Ok(())
    }
    async fn resume_sandbox(&self, _id: &str) -> SandboxProviderResult<SandboxInstance> {
        Err(SandboxProviderError::Execution("noop".into()))
    }
    async fn destroy_sandbox(&self, _id: &str) -> SandboxProviderResult<()> {
        Ok(())
    }
}

#[tokio::test]
async fn sandbox_quota_enforces_caps_tracks_pause_resume_destroy_and_no_fallback_on_quota_err() {
    let dir = tempfile::tempdir().unwrap();
    let fb_dir = tempfile::tempdir().unwrap();
    let primary = Arc::new(MockCloudSandboxProvider::with_id(
        "primary",
        "Primary",
        dir.path().to_path_buf(),
    ));
    let fallback = Arc::new(MockCloudSandboxProvider::with_id(
        "docker",
        "Docker",
        fb_dir.path().to_path_buf(),
    ));
    let registry = SandboxProviderRegistry::new();
    registry.register(fallback);
    let quota = Arc::new(MockSandboxQuotaPort::with_caps(1, 1_000, 512));
    let mgr =
        SessionSandboxManager::new(registry, primary.clone(), SessionSandboxConfig::default())
            .with_quota_port(quota.clone());

    // 1. First sandbox succeeds and commits into instance table as `running`.
    let (_, lease1) = mgr
        .ensure_session_sandbox("acme", "s-1", None, None)
        .await
        .unwrap();
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.commits, 1);
        assert!(g.active_res.is_empty());
        assert_eq!(g.instances[&lease1.sandbox_id].state, "running");
    }

    // 2. Second sandbox exceeds ConcurrentSandboxes(1) -> QuotaExceeded, NEVER degrades to fallback!
    let Err(err) = mgr.ensure_session_sandbox("acme", "s-2", None, None).await else {
        panic!("expected QuotaExceeded error");
    };
    assert!(matches!(err, SandboxProviderError::QuotaExceeded(_)));
    assert!(!mgr.fallback_status().degraded);

    // 3. Pause -> state "paused", Resume -> state "running", Destroy -> state "stopped" freeing quota.
    mgr.pause_sandbox_by_id("acme", &lease1.sandbox_id)
        .await
        .unwrap();
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease1.sandbox_id].state,
        "paused"
    );
    mgr.resume_sandbox_by_id("acme", &lease1.sandbox_id)
        .await
        .unwrap();
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease1.sandbox_id].state,
        "running"
    );
    mgr.destroy_sandbox_by_id("acme", &lease1.sandbox_id)
        .await
        .unwrap();
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease1.sandbox_id].state,
        "stopped"
    );

    // 4. Now second session succeeds using the freed slot!
    let (_, lease2) = mgr
        .ensure_session_sandbox("acme", "s-2", None, None)
        .await
        .unwrap();
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease2.sandbox_id].state,
        "running"
    );
}

#[tokio::test]
async fn sandbox_quota_releases_on_create_fail_destroys_on_commit_fail_and_tracks_ephemeral() {
    // 1. Provider create failure releases reservation cleanly.
    {
        let registry = SandboxProviderRegistry::new();
        let quota = Arc::new(MockSandboxQuotaPort::with_caps(1, 1_000, 512));
        let mgr = SessionSandboxManager::new(
            registry,
            Arc::new(FailingCreateProvider),
            SessionSandboxConfig {
                fallback_enabled: false,
                ..Default::default()
            },
        )
        .with_quota_port(quota.clone());

        assert!(mgr
            .ensure_session_sandbox("acme", "s-fail", None, None)
            .await
            .is_err());
        let g = quota.state.lock().unwrap();
        assert_eq!(g.releases, 1);
        assert!(g.active_res.is_empty());
    }

    // 2. Commit failure destroys the newly created sandbox and releases reservation.
    {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockCloudSandboxProvider::with_id(
            "primary",
            "Primary",
            dir.path().to_path_buf(),
        ));
        let registry = SandboxProviderRegistry::new();
        let quota = Arc::new(MockSandboxQuotaPort::with_caps(1, 1_000, 512));
        quota.state.lock().unwrap().fail_commit = true;
        let mgr = SessionSandboxManager::new(
            registry,
            provider.clone(),
            SessionSandboxConfig {
                fallback_enabled: false,
                ..Default::default()
            },
        )
        .with_quota_port(quota.clone());

        assert!(mgr
            .ensure_session_sandbox("acme", "s-commit-fail", None, None)
            .await
            .is_err());
        assert!(provider.list_sandboxes(None).await.unwrap().is_empty());
        let g = quota.state.lock().unwrap();
        assert_eq!(g.releases, 1);
        assert!(g.active_res.is_empty());
    }

    // 3. Ephemeral execution reserves, commits, and marks "stopped" on teardown.
    {
        let dir = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockCloudSandboxProvider::with_id(
            "primary",
            "Primary",
            dir.path().to_path_buf(),
        ));
        let registry = SandboxProviderRegistry::new();
        let quota = Arc::new(MockSandboxQuotaPort::with_caps(1, 1_000, 512));
        let mgr = SessionSandboxManager::new(
            registry,
            provider,
            SessionSandboxConfig {
                lifecycle: SandboxLifecycleMode::Ephemeral,
                fallback_enabled: false,
                ..Default::default()
            },
        )
        .with_quota_port(quota.clone());

        let out = mgr
            .exec_for_session(
                "acme",
                None,
                SandboxExecRequest {
                    command: "echo".into(),
                    args: vec!["hi".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        let g = quota.state.lock().unwrap();
        assert_eq!(g.commits, 1);
        assert_eq!(g.instances.len(), 1);
        assert!(g.instances.values().all(|i| i.state == "stopped"));
    }
}

struct DurableStubProvider {
    id: String,
    fail_destroy: std::sync::atomic::AtomicBool,
    seq: std::sync::atomic::AtomicU64,
    instances: Mutex<BTreeMap<String, SandboxInstance>>,
}

impl DurableStubProvider {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            fail_destroy: std::sync::atomic::AtomicBool::new(false),
            seq: std::sync::atomic::AtomicU64::new(0),
            instances: Mutex::new(BTreeMap::new()),
        }
    }
}

#[async_trait]
impl CloudSandboxProvider for DurableStubProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }
    fn display_name(&self) -> &str {
        "DurableStub"
    }
    fn capabilities(&self) -> SandboxProviderCapabilities {
        SandboxProviderCapabilities {
            supports_persistent_session: true,
            supports_volumes: true,
            supports_durable_workspace: true,
            ..Default::default()
        }
    }
    async fn health_check(&self) -> SandboxProviderResult<ProviderHealth> {
        Ok(ProviderHealth {
            provider_id: self.id.clone(),
            healthy: true,
            latency_ms: 1,
            message: "ok".into(),
        })
    }
    async fn create_sandbox(
        &self,
        spec: SandboxCreateSpec,
    ) -> SandboxProviderResult<SandboxInstance> {
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let sid = format!("durable-{n}");
        let inst = SandboxInstance {
            sandbox_id: sid.clone(),
            provider_id: self.id.clone(),
            tenant_id: spec.tenant_id,
            session_id: spec.session_id,
            template_id: spec.template_id.unwrap_or_else(|| "default".into()),
            state: crate::provider::SandboxState::Running,
            workdir: spec.workdir.unwrap_or_else(|| "/workspace".into()),
            access_token: None,
            endpoint: None,
            created_at_ms: 1_000,
            last_used_at_ms: 1_000,
            volume_mounts: spec.volume_mounts,
            backend: None,
            pause_snapshot_id: None,
            pause_remote_status: None,
            metadata: spec.metadata,
        };
        self.instances.lock().unwrap().insert(sid, inst.clone());
        Ok(inst)
    }
    async fn get_sandbox(&self, id: &str) -> SandboxProviderResult<Option<SandboxInstance>> {
        Ok(self.instances.lock().unwrap().get(id).cloned())
    }
    async fn list_sandboxes(
        &self,
        tenant_id: Option<&str>,
    ) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self
            .instances
            .lock()
            .unwrap()
            .values()
            .filter(|i| tenant_id.is_none_or(|t| i.tenant_id == t))
            .cloned()
            .collect())
    }
    async fn list_remote_sandboxes(&self) -> SandboxProviderResult<Vec<SandboxInstance>> {
        Ok(self.instances.lock().unwrap().values().cloned().collect())
    }
    async fn exec(
        &self,
        _id: &str,
        _req: SandboxExecRequest,
    ) -> SandboxProviderResult<SandboxExecResult> {
        Err(SandboxProviderError::Execution("noop".into()))
    }
    async fn fs_op(
        &self,
        _id: &str,
        _req: SandboxFsRequest,
    ) -> SandboxProviderResult<SandboxFsResult> {
        Err(SandboxProviderError::Execution("noop".into()))
    }
    async fn pause_sandbox(&self, id: &str) -> SandboxProviderResult<()> {
        let mut g = self.instances.lock().unwrap();
        let inst = g
            .get_mut(id)
            .ok_or_else(|| SandboxProviderError::NotFound(id.to_string()))?;
        inst.state = crate::provider::SandboxState::Paused;
        Ok(())
    }
    async fn resume_sandbox(&self, id: &str) -> SandboxProviderResult<SandboxInstance> {
        let mut g = self.instances.lock().unwrap();
        let inst = g
            .get_mut(id)
            .ok_or_else(|| SandboxProviderError::NotFound(id.to_string()))?;
        inst.state = crate::provider::SandboxState::Running;
        Ok(inst.clone())
    }
    async fn destroy_sandbox(&self, id: &str) -> SandboxProviderResult<()> {
        if self.fail_destroy.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SandboxProviderError::Unavailable(
                self.id.clone(),
                "remote destroy timed out".into(),
            ));
        }
        self.instances
            .lock()
            .unwrap()
            .remove(id)
            .ok_or_else(|| SandboxProviderError::NotFound(id.to_string()))?;
        Ok(())
    }
}

#[tokio::test]
async fn durable_volume_quota_exceeded_rolls_back_writable_volume_ownership() {
    let provider = Arc::new(DurableStubProvider::new("cubesandbox"));
    let registry = SandboxProviderRegistry::new();
    let quota = Arc::new(MockSandboxQuotaPort::with_caps(0, 1_000, 512));
    let mgr = SessionSandboxManager::new_durable(
        registry,
        provider.clone(),
        SessionSandboxConfig::default(),
    )
    .unwrap()
    .with_quota_port(quota.clone());

    let mount = crate::provider_workspace::VolumeMountSpec {
        volume_id: "vol-rw-1".into(),
        mount_path: "/workspace".into(),
        read_only: false,
    };
    mgr.bind_session_volume_mounts("acme", "s-1", vec![mount.clone()])
        .unwrap();
    let Err(err) = mgr.ensure_session_sandbox("acme", "s-1", None, None).await else {
        panic!("expected QuotaExceeded");
    };
    assert!(matches!(err, SandboxProviderError::QuotaExceeded(_)));
    assert!(!mgr.has_pending_durable_create("acme", "s-1"));

    // Raising quota lets another session bind and acquire the same writable volume without WORKSPACE_LEASE_HELD!
    quota.state.lock().unwrap().max_sandboxes = Some(1);
    mgr.bind_session_volume_mounts("acme", "s-2", vec![mount])
        .unwrap();
    let (_, lease) = mgr
        .ensure_session_sandbox("acme", "s-2", None, Some("custom-tpl"))
        .await
        .expect("volume ownership must have been rolled back on QuotaExceeded");
    assert_eq!(lease.session_id, "s-2");
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease.sandbox_id].template_id,
        "custom-tpl"
    );
}

#[tokio::test]
async fn durable_volume_commit_failure_preserves_single_writer_fencing_when_destroy_fails() {
    let mount = crate::provider_workspace::VolumeMountSpec {
        volume_id: "vol-rw-fence".into(),
        mount_path: "/workspace".into(),
        read_only: false,
    };

    // Case A: commit fails AND remote destroy fails -> MUST fail closed into reconciliation
    // (keep pending_durable_creates & writable_volume_owners intact so another writer cannot steal volume).
    {
        let provider = Arc::new(DurableStubProvider::new("cubesandbox"));
        provider
            .fail_destroy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let registry = SandboxProviderRegistry::new();
        let quota = Arc::new(MockSandboxQuotaPort::with_caps(2, 2_000, 1_024));
        quota.state.lock().unwrap().fail_commit = true;
        let mgr = SessionSandboxManager::new_durable(
            registry,
            provider.clone(),
            SessionSandboxConfig::default(),
        )
        .unwrap()
        .with_quota_port(quota.clone());

        mgr.bind_session_volume_mounts("acme", "s-1", vec![mount.clone()])
            .unwrap();
        let Err(err) = mgr.ensure_session_sandbox("acme", "s-1", None, None).await else {
            panic!("expected commit rollback error");
        };
        assert!(
            matches!(err, SandboxProviderError::Unavailable(_, _)),
            "unconfirmed destroy after commit failure must fail closed with Unavailable, got: {err:?}"
        );
        assert!(
            mgr.has_pending_durable_create("acme", "s-1"),
            "pending_durable_creates must stay armed when remote sandbox cannot be confirmed terminated"
        );
        assert!(quota.state.lock().unwrap().active_res.is_empty());

        // Second session trying to take the same writable volume MUST be fenced with WORKSPACE_LEASE_HELD.
        quota.state.lock().unwrap().fail_commit = false;
        mgr.bind_session_volume_mounts("acme", "s-2", vec![mount.clone()])
            .unwrap();
        let Err(fence_err) = mgr.ensure_session_sandbox("acme", "s-2", None, None).await else {
            panic!("second session must be fenced while first sandbox may still be mounted");
        };
        assert!(
            matches!(fence_err, SandboxProviderError::Conflict(ref m) if m.contains("WORKSPACE_LEASE_HELD")),
            "expected WORKSPACE_LEASE_HELD fencing error, got: {fence_err:?}"
        );
    }

    // Case B: commit fails AND remote destroy succeeds + confirmed absent -> pending intent & writer ownership cleared.
    {
        let provider = Arc::new(DurableStubProvider::new("cubesandbox"));
        let registry = SandboxProviderRegistry::new();
        let quota = Arc::new(MockSandboxQuotaPort::with_caps(2, 2_000, 1_024));
        quota.state.lock().unwrap().fail_commit = true;
        let mgr = SessionSandboxManager::new_durable(
            registry,
            provider.clone(),
            SessionSandboxConfig::default(),
        )
        .unwrap()
        .with_quota_port(quota.clone());

        mgr.bind_session_volume_mounts("acme", "s-1", vec![mount.clone()])
            .unwrap();
        assert!(mgr
            .ensure_session_sandbox("acme", "s-1", None, None)
            .await
            .is_err());
        assert!(!mgr.has_pending_durable_create("acme", "s-1"));
        assert!(provider.list_remote_sandboxes().await.unwrap().is_empty());

        quota.state.lock().unwrap().fail_commit = false;
        mgr.bind_session_volume_mounts("acme", "s-2", vec![mount])
            .unwrap();
        let (_, lease2) = mgr
            .ensure_session_sandbox("acme", "s-2", None, None)
            .await
            .expect("confirmed termination must release writer ownership for subsequent session");
        assert_eq!(lease2.session_id, "s-2");
    }
}

#[tokio::test]
async fn remote_sandbox_disappearance_and_not_found_recover_quota_under_cap_one() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(MockCloudSandboxProvider::with_id(
        "primary",
        "Primary",
        dir.path().to_path_buf(),
    ));
    let registry = SandboxProviderRegistry::new();
    let quota = Arc::new(MockSandboxQuotaPort::with_caps(1, 1_000, 512));
    let mgr = SessionSandboxManager::new(
        registry,
        provider.clone(),
        SessionSandboxConfig {
            fallback_enabled: false,
            ..Default::default()
        },
    )
    .with_quota_port(quota.clone());

    // 1. Provision sandbox under cap=1, then destroy it directly on the provider (simulating remote eviction).
    let (_, lease1) = mgr
        .ensure_session_sandbox("acme", "s-1", None, None)
        .await
        .unwrap();
    provider.destroy_sandbox(&lease1.sandbox_id).await.unwrap();

    // Re-ensuring session must mark old sandbox "stopped" and succeed creating replacement under cap=1!
    let (_, lease2) = mgr
        .ensure_session_sandbox("acme", "s-1", None, None)
        .await
        .expect("replacement sandbox must succeed after remote disappearance frees cap=1 quota");
    assert_ne!(lease1.sandbox_id, lease2.sandbox_id);
    {
        let g = quota.state.lock().unwrap();
        assert_eq!(g.instances[&lease1.sandbox_id].state, "stopped");
        assert_eq!(g.instances[&lease2.sandbox_id].state, "running");
    }

    // 2. Evict lease2 remotely; pause_sandbox_by_id returns NotFound AND marks it "stopped" in quota.
    provider.destroy_sandbox(&lease2.sandbox_id).await.unwrap();
    assert!(matches!(
        mgr.pause_sandbox_by_id("acme", &lease2.sandbox_id).await,
        Err(SandboxProviderError::NotFound(_))
    ));
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease2.sandbox_id].state,
        "stopped"
    );

    // 3. Provision lease3, evict remotely, and verify destroy_sandbox_by_id succeeds idempotently
    //    (clearing local lease and marking "stopped" in quota).
    let (_, lease3) = mgr
        .ensure_session_sandbox("acme", "s-1", None, None)
        .await
        .unwrap();
    provider.destroy_sandbox(&lease3.sandbox_id).await.unwrap();
    mgr.destroy_sandbox_by_id("acme", &lease3.sandbox_id)
        .await
        .expect("destroy_sandbox_by_id should treat remote NotFound as already terminated");
    assert_eq!(
        quota.state.lock().unwrap().instances[&lease3.sandbox_id].state,
        "stopped"
    );
    assert!(mgr.list_leases(Some("acme")).is_empty());
}
