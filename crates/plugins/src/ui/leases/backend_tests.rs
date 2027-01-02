use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, InMemoryScopedStorage, RuntimeResult, ScopedSecretPort, ScopedStoragePort,
};
use serde_json::{json, Value};

use super::*;
use crate::ui::{UiLeaseBackend, UiLeaseTxnFn};
use crate::{agipkg, PluginInstallRequest, PluginTaskStatus};

const PANEL_ID: &str = "demo.shared.panel";

#[derive(Default)]
struct MockUiLeaseBackend {
    rows: Mutex<BTreeMap<String, Value>>,
    fail_reads: Mutex<bool>,
    fail_commit: Mutex<bool>,
    local_vault: Mutex<bool>,
    seeds: Mutex<BTreeMap<(String, String), String>>,
    replace_all_calls: AtomicU64,
    transact_calls: AtomicU64,
}

impl UiLeaseBackend for MockUiLeaseBackend {
    fn uses_local_seed_vault(&self) -> bool {
        *self.local_vault.lock().unwrap()
    }

    fn claim_seed_installation(&self, id: &str, artifact: &str) -> Result<String, String> {
        if *self.fail_reads.lock().unwrap() {
            return Err("offline".into());
        }
        Ok(self
            .seeds
            .lock()
            .unwrap()
            .entry((id.into(), artifact.into()))
            .or_insert_with(|| format!("seed:{}", uuid::Uuid::new_v4()))
            .clone())
    }

    fn retire_seed_installation(
        &self,
        id: &str,
        installation: &str,
        publish: Box<dyn FnOnce() -> Result<(), String> + Send + '_>,
    ) -> Result<(), String> {
        if *self.fail_reads.lock().unwrap() {
            return Err("offline".into());
        }
        publish()?;
        if *self.fail_commit.lock().unwrap() {
            return Err("lost retirement transaction".into());
        }
        self.rows
            .lock()
            .unwrap()
            .retain(|_, row| row["pins"][id]["installation"].as_str() != Some(installation));
        self.seeds
            .lock()
            .unwrap()
            .retain(|(plugin, _), active| plugin != id || active != installation);
        Ok(())
    }

    fn load_all(&self) -> Result<BTreeMap<String, Value>, String> {
        if *self.fail_reads.lock().unwrap() {
            return Err("simulated backend read error".into());
        }
        Ok(self.rows.lock().unwrap().clone())
    }

    fn get(&self, lease_id: &str) -> Result<Option<Value>, String> {
        if *self.fail_reads.lock().unwrap() {
            return Err("simulated backend read error".into());
        }
        Ok(self.rows.lock().unwrap().get(lease_id).cloned())
    }

    fn replace_all(&self, rows: &BTreeMap<String, Value>) -> Result<(), String> {
        self.replace_all_calls.fetch_add(1, Ordering::Relaxed);
        *self.rows.lock().unwrap() = rows.clone();
        Ok(())
    }

    fn transact(&self, mutate: UiLeaseTxnFn<'_>) -> Result<(), String> {
        self.transact_calls.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.rows.lock().unwrap();
        if *self.fail_reads.lock().unwrap() {
            return Err("simulated backend read error".into());
        }
        if let Some(updated) = mutate(guard.clone())? {
            *guard = updated;
        }
        Ok(())
    }
}

fn sample_lease(owner: &UiLeaseOwner) -> Lease {
    let now = now_ms().unwrap();
    let mut pins = BTreeMap::new();
    pins.insert(
        PANEL_ID.into(),
        Pin {
            artifact: "sha256-v1".into(),
            installation: "inst-1".into(),
            revision: 1,
            parallel: true,
        },
    );
    Lease {
        session: None,
        owner: owner.clone(),
        tenant_id: Some("default".into()),
        plugin_id: PANEL_ID.into(),
        scope: "tab-shared".into(),
        entry: "ui/main.mjs".into(),
        generation: "gen-uuid-1".into(),
        expires_at_ms: now + TTL_MS,
        last_active_at_ms: now,
        pins,
        configs: BTreeMap::new(),
    }
}

#[tokio::test]
async fn ui_leases_with_shared_backend_share_state_and_generation_across_instances() {
    let backend = Arc::new(MockUiLeaseBackend::default());
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_local = tempfile::tempdir().unwrap();

    let leases_a = UiLeases::load(dir_a.path());
    let leases_b = UiLeases::load(dir_b.path());
    let leases_local = UiLeases::load(dir_local.path());
    leases_a.attach_backend(backend.clone());
    leases_b.attach_backend(backend.clone());

    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-multi");
    let lease = sample_lease(&owner);

    // Local instance without a backend keeps random boot-prefixed generation.
    let local_gen = leases_local.generation(&lease);
    assert!(!local_gen.starts_with("cloud-"));
    assert!(local_gen.ends_with(&format!("-{}", lease.generation)));

    // Backend-attached instances emit deterministic `cloud-{generation}` across pods.
    let expected_gen = format!("cloud-{}", lease.generation);
    let mut rows = BTreeMap::new();
    rows.insert("lease-1".into(), lease.clone());
    leases_a.save(&rows).unwrap();
    assert_eq!(leases_a.generation(&lease), expected_gen);

    // Instance B observes the lease and identical generation with no shared directory.
    let observed = leases_b
        .get_cached("lease-1")
        .unwrap()
        .expect("instance B must observe lease acquired on instance A");
    assert_eq!(observed.owner, owner);
    assert_eq!(observed.scope, "tab-shared");
    assert_eq!(leases_b.generation(&observed), expected_gen);
    assert!(leases_b.has_pin_synced(PANEL_ID, "sha256-v1"));
    assert!(!dir_a.path().join("ui-leases.json").exists());
    assert!(!dir_b.path().join("ui-leases.json").exists());

    // Revoking on instance B is immediately visible on instance A.
    leases_b.save(&BTreeMap::new()).unwrap();
    assert!(leases_a.get_cached("lease-1").unwrap().is_none());
    assert!(!leases_a.has_pin_synced(PANEL_ID, "sha256-v1"));

    // Fail-closed on backend read error: get_cached returns Err and has_pin_synced returns true.
    *backend.fail_reads.lock().unwrap() = true;
    assert!(leases_b.get_cached("lease-1").is_err());
    assert!(leases_b.has_pin_synced(PANEL_ID, "sha256-v1"));
    *backend.fail_reads.lock().unwrap() = false;
}

struct SeedPair {
    pm_dir_a: tempfile::TempDir,
    _pm_dir_b: tempfile::TempDir,
    pm_a: Arc<PluginManager>,
    pm_b: Arc<PluginManager>,
    backend: Arc<MockUiLeaseBackend>,
}

async fn seed_pair() -> SeedPair {
    let pm_dir_a = tempfile::tempdir().unwrap();
    let pm_dir_b = tempfile::tempdir().unwrap();
    let pm_a = PluginManager::new(
        "cloud",
        pm_dir_a.path(),
        HostKernel::new("cloud"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    let key = pm_dir_a.path().join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let pub_key = fs::read_to_string(key.with_extension("pub")).unwrap();
    pm_a.add_trusted_publisher(pub_key.trim(), Some("pub".into()))
        .unwrap();

    let stage = pm_dir_a.path().join("stage");
    fs::create_dir_all(stage.join("ui")).unwrap();
    fs::write(stage.join("ui/main.mjs"), "export const ok = true;\n").unwrap();
    let spec = json!({
        "schema_version": "2.1",
        "id": PANEL_ID,
        "name": "Shared Panel",
        "version": "1.0.0",
        "runtime": { "kind": "declarative", "parallel": true },
        "permissions": { "required": ["ui:client_module", "ui:slot:header.actions"] },
        "ui": {
            "slots": [{
                "slot": "header.actions",
                "id": "panel",
                "title": "Panel",
                "renderer": "client_module",
                "scope": "session_maybe",
                "entry": "ui/main.mjs",
                "export_name": "Panel",
                "match_key": "shared-test"
            }]
        },
        "assets": { "ui_dir": "ui" }
    });
    fs::write(stage.join("agistack-plugin.json"), spec.to_string()).unwrap();
    let pkg = pm_dir_a.path().join(format!("{PANEL_ID}.agipkg"));
    agipkg::pack(&stage, &pkg).unwrap();
    agipkg::sign(&pkg, &key).unwrap();
    // Kubernetes starts each replica on an empty data volume. Sharing a
    // copied installed-versions.json here would hide independent installs.
    let pm_b = PluginManager::new(
        "cloud",
        pm_dir_b.path(),
        HostKernel::new("cloud"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm_b.add_trusted_publisher(pub_key.trim(), Some("pub".into()))
        .unwrap();
    let shared_pm_backend = Arc::new(MockUiLeaseBackend::default());
    pm_a.attach_ui_lease_backend(shared_pm_backend.clone());
    pm_b.attach_ui_lease_backend(shared_pm_backend.clone());
    pm_a.publish_patch(pm_a.begin_patch(None).unwrap()).unwrap();
    let defaults = [PANEL_ID.to_owned()];
    let files = [pkg];
    let (explicit, default) = tokio::join!(
        pm_a.provision_missing(&files),
        pm_b.provision_default_plugins(&defaults, Some(pm_dir_a.path()), false)
    );
    explicit.unwrap();
    assert!(default.completed, "{default:?}");
    assert_ne!(
        pm_a.patch_revision().unwrap(),
        pm_b.patch_revision().unwrap()
    );
    let identity = pm_a.parallel_installation(PANEL_ID).unwrap();
    assert!(identity.starts_with("seed:"));
    assert_eq!(pm_b.parallel_installation(PANEL_ID).unwrap(), identity);
    SeedPair {
        pm_dir_a,
        _pm_dir_b: pm_dir_b,
        pm_a,
        pm_b,
        backend: shared_pm_backend,
    }
}

#[tokio::test]
async fn independent_cloud_bootstraps_share_signed_module_leases() {
    let SeedPair {
        ref pm_a, ref pm_b, ..
    } = seed_pair().await;
    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-multi");
    let rev = pm_a.client_modules(PANEL_ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{PANEL_ID}/assets/ui/main.mjs?rev={rev}");
    let acquired = pm_a
        .acquire_ui_lease(
            &owner,
            &PrincipalContext::local_desktop(),
            UiLeaseRequest {
                plugin_id: PANEL_ID,
                scope: "tab-replica",
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();
    assert!(acquired.generation.starts_with("cloud-"));
    assert!(!pm_a.ui_leases.path.exists());
    assert!(!pm_b.ui_leases.path.exists());

    let fetched_on_b = pm_b
        .ui_lease(&owner, &acquired.lease_id, None)
        .await
        .expect("pm_b must load lease via shared backend");
    assert_eq!(fetched_on_b.generation, acquired.generation);
    let (_, body) = pm_b
        .ui_lease_asset(&owner, &acquired.lease_id, PANEL_ID, &rev, "ui/main.mjs")
        .await
        .expect("a sibling replica must serve the same signed module");
    assert_eq!(body, b"export const ok = true;\n");
    let resolved_on_b = pm_b
        .resolve_active_ui_lease(
            &owner,
            &acquired.lease_id,
            PANEL_ID,
            &acquired.generation,
            None,
        )
        .expect("pm_b must validate generation from pm_a");
    assert_eq!(resolved_on_b.lease_id, acquired.lease_id);

    pm_b.release_ui_leases(&owner, Some(&acquired.lease_id))
        .await
        .unwrap();
    assert!(pm_a
        .resolve_active_ui_lease(
            &owner,
            &acquired.lease_id,
            PANEL_ID,
            &acquired.generation,
            None,
        )
        .is_none());
}

async fn uninstall_panel(pm: &Arc<PluginManager>) {
    let task = pm.enqueue_uninstall(PANEL_ID).unwrap();
    let result = pm.tasks().wait_for(&task.id, 15_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Done, "{:?}", result.error);
}

#[derive(Default)]
struct VaultProbe(AtomicU64);

#[async_trait::async_trait]
impl ScopedSecretPort for VaultProbe {
    async fn get_secret(&self, _: &str, _: &str, _: &str) -> RuntimeResult<Option<String>> {
        Ok(None)
    }

    async fn set_secret(&self, _: &str, _: &str, _: &str, _: &str) -> RuntimeResult<()> {
        unreachable!()
    }

    async fn delete_secret(&self, _: &str, _: &str, _: &str) -> RuntimeResult<bool> {
        unreachable!()
    }

    async fn purge_plugin(&self, id: &str) -> RuntimeResult<u64> {
        assert_eq!(id, PANEL_ID);
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(1)
    }
}

#[tokio::test]
async fn stale_seed_uninstall_does_not_revoke_a_successor_or_grant_a_market_install() {
    let pair = seed_pair().await;
    let pm = &pair.pm_a;
    let first = pm.parallel_installation(PANEL_ID).unwrap();
    let pkg = pair.pm_dir_a.path().join(format!("{PANEL_ID}.agipkg"));
    uninstall_panel(pm).await;
    assert!(pair.backend.seeds.lock().unwrap().is_empty());
    *pair.backend.fail_reads.lock().unwrap() = true;
    assert!(pm
        .provision_missing(std::slice::from_ref(&pkg))
        .await
        .is_err());
    assert!(pm.parallel_installation(PANEL_ID).is_none());
    *pair.backend.fail_reads.lock().unwrap() = false;
    pm.provision_missing(std::slice::from_ref(&pkg))
        .await
        .unwrap();
    let second = pm.parallel_installation(PANEL_ID).unwrap();
    assert_ne!(first, second);
    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "replacement");
    let revision = pm.client_modules(PANEL_ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{PANEL_ID}/assets/ui/main.mjs?rev={revision}");
    let issued = pm
        .acquire_ui_lease(
            &owner,
            &PrincipalContext::local_desktop(),
            UiLeaseRequest {
                plugin_id: PANEL_ID,
                scope: "tab-successor",
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();
    let shared = Arc::new(InMemoryScopedStorage::new());
    let vault = Arc::new(VaultProbe::default());
    pair.pm_b.kernel.attach_secret_port(vault.clone());
    pair.pm_b.kernel.attach_storage_port(shared.clone());
    shared
        .set_value("tenant", PANEL_ID, "state", json!(2))
        .await
        .unwrap();
    uninstall_panel(&pair.pm_b).await;
    assert_eq!(vault.0.load(Ordering::Relaxed), 0);
    assert_eq!(
        shared.get_value("tenant", PANEL_ID, "state").await.unwrap(),
        Some(json!(2))
    );
    pm.ui_lease(
        &owner,
        &issued.lease_id,
        Some(&PrincipalContext::local_desktop()),
    )
    .await
    .unwrap();
    uninstall_panel(pm).await;
    assert!(pair.backend.rows.lock().unwrap().is_empty());
    let task = pm
        .enqueue_missing_with_notifications(
            PluginInstallRequest {
                spec: pkg.display().to_string(),
                allow_incompatible: false,
                accept_risk: false,
                risk_reason: None,
            },
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let result = pm.tasks().wait_for(&task.id, 15_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Done, "{:?}", result.error);
    assert!(!pm
        .parallel_installation(PANEL_ID)
        .unwrap()
        .starts_with("seed:"));
    assert!(pair.backend.seeds.lock().unwrap().is_empty());
}

#[tokio::test]
async fn seed_retirement_retries_after_restart_before_same_archive_can_rejoin() {
    let pair = seed_pair().await;
    let first = pair.pm_a.parallel_installation(PANEL_ID).unwrap();
    *pair.backend.fail_commit.lock().unwrap() = true;
    let task = pair.pm_a.enqueue_uninstall(PANEL_ID).unwrap();
    let result = pair.pm_a.tasks().wait_for(&task.id, 15_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed);
    assert!(pair.pm_a.parallel_installation(PANEL_ID).is_none());
    assert_eq!(pair.backend.seeds.lock().unwrap().len(), 1);
    let root = pair.pm_dir_a.path();
    let pm = PluginManager::new(
        "cloud",
        root,
        HostKernel::new("cloud"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm.attach_ui_lease_backend(pair.backend.clone());
    let vault = Arc::new(VaultProbe::default());
    *pair.backend.local_vault.lock().unwrap() = true;
    pm.kernel.attach_secret_port(vault.clone());
    let pkg = [root.join(format!("{PANEL_ID}.agipkg"))];
    assert_eq!(
        pm.provision_missing(&pkg).await.unwrap_err(),
        "lost retirement transaction"
    );
    assert!(pm.ledger.read().unwrap().pending_seed_retirement.is_some());
    assert!(pm.parallel_installation(PANEL_ID).is_none());
    assert_eq!(vault.0.load(Ordering::Relaxed), 0);
    *pair.backend.fail_commit.lock().unwrap() = false;
    pm.provision_missing(&pkg).await.unwrap();
    assert!(pm.ledger.read().unwrap().pending_seed_retirement.is_none());
    let second = pm.parallel_installation(PANEL_ID).unwrap();
    assert_ne!(first, second);
    drop(pm.lock_profile().await.unwrap());
    assert_eq!(vault.0.load(Ordering::Relaxed), 1);
    assert_eq!(pair.backend.seeds.lock().unwrap().len(), 1);
}

#[test]
fn backend_attached_reads_and_writes_never_lock_or_populate_local_table() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(MockUiLeaseBackend::default());
    let leases = Arc::new(UiLeases::load(dir.path()));
    leases.attach_backend(backend);

    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-lock");
    let lease = sample_lease(&owner);

    // Hold an exclusive write guard on `self.table` and mark it corrupt on the current thread.
    // Backend-attached `save`, `get_cached`, `read_raw_synced`, and `matches_persisted`
    // must complete concurrently without acquiring `self.table` or cloning rows into it.
    let mut table_guard = leases.table.write().unwrap();
    table_guard.corrupt = true;
    let leases_worker = Arc::clone(&leases);
    let lease_worker = lease.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut rows = BTreeMap::new();
        rows.insert("lease-no-table".into(), lease_worker);
        let bytes = leases_worker.save(&rows).unwrap();
        let cached = leases_worker.get_cached("lease-no-table").unwrap();
        assert!(cached.is_some());
        let raw = leases_worker.read_raw_synced().unwrap();
        assert_eq!(raw.len(), 1);
        assert!(leases_worker.matches_persisted(&bytes));
        let _ = tx.send(());
    });
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .expect("backend-attached UiLeases methods must not block on self.table");
    worker.join().unwrap();
    assert!(
        table_guard.rows.is_empty() && table_guard.corrupt,
        "backend-attached reads/writes must not touch or clone rows into unused self.table"
    );
}

#[test]
fn matches_persisted_fails_closed_when_backend_lock_is_poisoned() {
    let dir = tempfile::tempdir().unwrap();
    // Write matching bytes on disk to prove poisoned backend does NOT fall back to local disk.
    fs::write(dir.path().join("ui-leases.json"), b"{}").unwrap();
    let leases = Arc::new(UiLeases::load(dir.path()));
    leases.attach_backend(Arc::new(MockUiLeaseBackend::default()));

    let poison_target = Arc::clone(&leases);
    let _ = std::thread::spawn(move || {
        let _guard = poison_target.backend.write().unwrap();
        panic!("intentional poison for fail-closed test");
    })
    .join();

    assert!(
        !leases.matches_persisted(b"{}"),
        "poisoned backend lock must fail closed rather than falling back to local disk"
    );
}

#[tokio::test]
async fn restore_ui_revocation_drops_patch_and_ledger_locks_before_backend_io() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Weak;

    struct LockCheckingBackend {
        rows: Mutex<BTreeMap<String, Value>>,
        manager: Mutex<Weak<PluginManager>>,
        probe_enabled: AtomicBool,
        probe_ran: AtomicBool,
        patch_unlocked: AtomicBool,
        ledger_unlocked: AtomicBool,
    }

    impl UiLeaseBackend for LockCheckingBackend {
        fn load_all(&self) -> Result<BTreeMap<String, Value>, String> {
            if self.probe_enabled.load(Ordering::Acquire) {
                if let Some(pm) = self.manager.lock().unwrap().upgrade() {
                    self.probe_ran.store(true, Ordering::Release);
                    self.patch_unlocked
                        .store(pm.patch.try_write().is_ok(), Ordering::Release);
                    self.ledger_unlocked
                        .store(pm.ledger.try_write().is_ok(), Ordering::Release);
                }
            }
            Ok(self.rows.lock().unwrap().clone())
        }

        fn replace_all(&self, rows: &BTreeMap<String, Value>) -> Result<(), String> {
            *self.rows.lock().unwrap() = rows.clone();
            Ok(())
        }

        fn transact(&self, mutate: UiLeaseTxnFn<'_>) -> Result<(), String> {
            if self.probe_enabled.load(Ordering::Acquire) {
                if let Some(pm) = self.manager.lock().unwrap().upgrade() {
                    self.probe_ran.store(true, Ordering::Release);
                    self.patch_unlocked
                        .store(pm.patch.try_write().is_ok(), Ordering::Release);
                    self.ledger_unlocked
                        .store(pm.ledger.try_write().is_ok(), Ordering::Release);
                }
            }
            let mut guard = self.rows.lock().unwrap();
            if let Some(updated) = mutate(guard.clone())? {
                *guard = updated;
            }
            Ok(())
        }
    }

    let root = tempfile::tempdir().unwrap();
    let pm = PluginManager::new(
        "cloud",
        root.path(),
        HostKernel::new("cloud"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    let key = root.path().join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let pub_key = fs::read_to_string(key.with_extension("pub")).unwrap();
    pm.add_trusted_publisher(pub_key.trim(), Some("pub".into()))
        .unwrap();

    let stage = root.path().join("stage");
    fs::create_dir_all(stage.join("ui")).unwrap();
    fs::write(stage.join("ui/main.mjs"), "export const ok = true;\n").unwrap();
    let spec = json!({
        "schema_version": "2.1",
        "id": PANEL_ID,
        "name": "Lock Check Panel",
        "version": "1.0.0",
        "runtime": { "kind": "declarative", "parallel": true },
        "permissions": { "required": ["ui:client_module", "ui:slot:header.actions"] },
        "ui": {
            "slots": [{
                "slot": "header.actions",
                "id": "panel",
                "title": "Panel",
                "renderer": "client_module",
                "scope": "session_maybe",
                "entry": "ui/main.mjs",
                "export_name": "Panel",
                "match_key": "lock-check-test"
            }]
        },
        "assets": { "ui_dir": "ui" }
    });
    fs::write(stage.join("agistack-plugin.json"), spec.to_string()).unwrap();
    let pkg = root.path().join("panel.agipkg");
    agipkg::pack(&stage, &pkg).unwrap();
    agipkg::sign(&pkg, &key).unwrap();
    let job = pm
        .enqueue_install(PluginInstallRequest {
            spec: pkg.display().to_string(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    assert_eq!(
        pm.tasks().wait_for(&job.id, 15_000).await.unwrap().status,
        PluginTaskStatus::Done
    );

    let backend = Arc::new(LockCheckingBackend {
        rows: Mutex::new(BTreeMap::new()),
        manager: Mutex::new(Arc::downgrade(&pm)),
        probe_enabled: AtomicBool::new(false),
        probe_ran: AtomicBool::new(false),
        patch_unlocked: AtomicBool::new(false),
        ledger_unlocked: AtomicBool::new(false),
    });
    pm.attach_ui_lease_backend(backend.clone());

    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-rev");
    let rev = pm.client_modules(PANEL_ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{PANEL_ID}/assets/ui/main.mjs?rev={rev}");
    let acquired = pm
        .acquire_ui_lease(
            &owner,
            &PrincipalContext::local_desktop(),
            UiLeaseRequest {
                plugin_id: PANEL_ID,
                scope: "tab-rev",
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();

    let undo = pm
        .stage_ui_revocation([PANEL_ID])
        .unwrap()
        .expect("staged revocation must capture active lease");
    assert!(pm.list_ui_leases(&owner).await.unwrap().is_empty());

    backend.probe_enabled.store(true, Ordering::Release);
    pm.restore_ui_revocation(Some(undo), "CONFIG_SAVE_FAILED")
        .unwrap();
    backend.probe_enabled.store(false, Ordering::Release);

    assert!(
        backend.probe_ran.load(Ordering::Acquire),
        "unpublished() / restore_ui_revocation() must invoke backend with locks dropped"
    );
    assert!(
        backend.patch_unlocked.load(Ordering::Acquire),
        "self.patch read guard must be dropped before backend I/O"
    );
    assert!(
        backend.ledger_unlocked.load(Ordering::Acquire),
        "self.ledger read guard must be dropped before backend I/O"
    );
    let restored = pm.list_ui_leases(&owner).await.unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].lease_id, acquired.lease_id);
}

#[tokio::test]
async fn renew_ui_leases_batch_uses_single_transaction_and_blocking_summary_counts() {
    let seed = seed_pair().await;
    let pm = &seed.pm_a;
    let backend = &seed.backend;

    let mut principal = PrincipalContext::local_desktop();
    principal.tenant_id = "batch-tenant".into();
    let owner = UiLeaseOwner::new("proj", &principal, "sess-batch");
    let rev = pm.client_modules(PANEL_ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{PANEL_ID}/assets/ui/main.mjs?rev={rev}");
    let l1 = pm
        .acquire_ui_lease(
            &owner,
            &principal,
            UiLeaseRequest {
                plugin_id: PANEL_ID,
                scope: "tab-1",
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();
    let l2 = pm
        .acquire_ui_lease(
            &owner,
            &principal,
            UiLeaseRequest {
                plugin_id: PANEL_ID,
                scope: &format!("page-{}", uuid::Uuid::new_v4()),
                entry: &entry,
                expected_lease_id: None,
                session_id: None,
            },
        )
        .await
        .unwrap();

    // Leases persisted before migration 0018 have no plaintext tenant attribution.
    backend
        .rows
        .lock()
        .unwrap()
        .get_mut(&l1.lease_id)
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("tenant_id");
    backend.transact_calls.store(0, Ordering::Relaxed);
    let results = pm
        .renew_ui_leases_batch(
            &owner,
            &[l1.lease_id.clone(), l2.lease_id.clone(), "missing".into()],
            &principal,
        )
        .await
        .unwrap();
    assert_eq!(
        backend.transact_calls.load(Ordering::Relaxed),
        1,
        "renew_ui_leases_batch must execute exactly ONE persisted transaction"
    );
    assert_eq!(results.len(), 3);
    assert!(results[0].1.is_ok());
    assert!(results[1].1.is_ok());
    assert!(matches!(results[2].1, Err(UiLeaseError::Missing)));
    for lease in [&l1, &l2] {
        assert_eq!(
            backend.rows.lock().unwrap()[&lease.lease_id]["tenant_id"],
            "batch-tenant"
        );
    }

    let blocking = pm.blocking_ui_leases(Some(PANEL_ID)).await.unwrap();
    assert_eq!(blocking.len(), 1);
    assert_eq!(blocking[0].plugin_id, PANEL_ID);
    assert_eq!(blocking[0].current_artifact_leases, 2);
    assert_eq!(blocking[0].previous_artifact_leases, 0);
    assert_eq!(blocking[0].durable_leases, 1);
    assert_eq!(blocking[0].renderer_leases, 1);
    assert!(blocking[0].oldest_idle_ms.is_some());
}
