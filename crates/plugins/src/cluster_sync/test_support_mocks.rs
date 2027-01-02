//! Offline mock helpers (`DummyPtc`, `InMemKvAndSecrets`, `MockBlobStore`, `MockSyncBroker`,
//! synthetic signed `.agipkg` builder, and `make_cluster_manager`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_runtime::{
    HostKernel, JsExecOutcome, JsExecRequest, JsToolInvoker, PluginManifestV2, PluginRuntimeKind,
    RuntimeResult, ScopedSecretPort, ScopedStoragePort, WasmJsExecutorPort,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::test_support::MockStateStore;
use crate::agipkg;
use crate::cluster_backend::*;
use crate::manager::PluginManager;

pub(super) struct DummyPtc;

#[async_trait]
impl WasmJsExecutorPort for DummyPtc {
    async fn execute(
        &self,
        _request: &JsExecRequest,
        _invoker: &dyn JsToolInvoker,
    ) -> RuntimeResult<JsExecOutcome> {
        Ok(JsExecOutcome {
            output: json!({"ok": true}),
            output_truncated: false,
            tool_calls_used: 0,
            fuel_used: 0,
        })
    }

    fn validate_js_syntax(&self, _source: &str) -> RuntimeResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct InMemKvAndSecrets {
    kv: Mutex<BTreeMap<(String, String, String), Value>>,
    secrets: Mutex<BTreeMap<(String, String, String), String>>,
}

#[async_trait]
impl ScopedStoragePort for InMemKvAndSecrets {
    async fn get_value(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        Ok(self
            .kv
            .lock()
            .unwrap()
            .get(&(tenant.into(), plugin.into(), key.into()))
            .cloned())
    }
    async fn set_value(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
        val: Value,
    ) -> RuntimeResult<()> {
        self.kv
            .lock()
            .unwrap()
            .insert((tenant.into(), plugin.into(), key.into()), val);
        Ok(())
    }
    async fn delete_value(&self, tenant: &str, plugin: &str, key: &str) -> RuntimeResult<bool> {
        Ok(self
            .kv
            .lock()
            .unwrap()
            .remove(&(tenant.into(), plugin.into(), key.into()))
            .is_some())
    }
    async fn list_keys(
        &self,
        tenant: &str,
        plugin: &str,
        prefix: &str,
    ) -> RuntimeResult<Vec<String>> {
        Ok(self
            .kv
            .lock()
            .unwrap()
            .keys()
            .filter(|(t, p, k)| t == tenant && p == plugin && k.starts_with(prefix))
            .map(|(_, _, k)| k.clone())
            .collect())
    }
    async fn purge_plugin(&self, plugin: &str) -> RuntimeResult<u64> {
        let mut g = self.kv.lock().unwrap();
        let before = g.len();
        g.retain(|(_, p, _), _| p != plugin);
        Ok((before - g.len()) as u64)
    }
}

#[async_trait]
impl ScopedSecretPort for InMemKvAndSecrets {
    async fn get_secret(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
    ) -> RuntimeResult<Option<String>> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .get(&(tenant.into(), plugin.into(), key.into()))
            .cloned())
    }
    async fn set_secret(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
        value: &str,
    ) -> RuntimeResult<()> {
        self.secrets
            .lock()
            .unwrap()
            .insert((tenant.into(), plugin.into(), key.into()), value.into());
        Ok(())
    }
    async fn delete_secret(&self, tenant: &str, plugin: &str, key: &str) -> RuntimeResult<bool> {
        Ok(self
            .secrets
            .lock()
            .unwrap()
            .remove(&(tenant.into(), plugin.into(), key.into()))
            .is_some())
    }
    async fn purge_plugin(&self, plugin: &str) -> RuntimeResult<u64> {
        let mut g = self.secrets.lock().unwrap();
        let before = g.len();
        g.retain(|(_, p, _), _| p != plugin);
        Ok((before - g.len()) as u64)
    }
}

// --- In-memory mock ClusterStateStore, BlobStore, and SyncHintBroker ---

#[derive(Default)]
pub(super) struct MockBlobStore {
    objects: Mutex<BTreeMap<(String, i64), Vec<u8>>>,
    delay_ms: Mutex<u64>,
    put_delay_ms: Mutex<u64>,
}

impl MockBlobStore {
    pub(super) fn tamper(&self, archive_sha256: &str, gen: i64, bad_bytes: Vec<u8>) {
        self.objects
            .lock()
            .unwrap()
            .insert((archive_sha256.into(), gen), bad_bytes);
    }
    pub(super) fn set_delay_ms(&self, ms: u64) {
        *self.delay_ms.lock().unwrap() = ms;
    }
    pub(super) fn set_put_delay_ms(&self, ms: u64) {
        *self.put_delay_ms.lock().unwrap() = ms;
    }
}

#[async_trait]
impl PluginArtifactBlobStore for MockBlobStore {
    async fn put_once_expected(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        let delay = *self.put_delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.objects
            .lock()
            .unwrap()
            .entry((archive_sha256.into(), storage_generation))
            .or_insert(bytes);
        Ok(())
    }
    async fn get_verified(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<Vec<u8>, String> {
        let delay = *self.delay_ms.lock().unwrap();
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        // Intentionally return raw bytes without verifying here so we prove `ReplicaSyncWorker`
        // performs zero-trust local SHA-256 + Ed25519 re-verification even if BlobStore lies!
        self.objects
            .lock()
            .unwrap()
            .get(&(archive_sha256.into(), storage_generation))
            .cloned()
            .ok_or_else(|| "mock s3 object not found".into())
    }
    async fn delete_unreferenced(
        &self,
        archive_sha256: &str,
        storage_generation: i64,
    ) -> Result<(), String> {
        self.objects
            .lock()
            .unwrap()
            .remove(&(archive_sha256.into(), storage_generation));
        Ok(())
    }
}

pub(super) struct MockSyncBroker {
    tx: broadcast::Sender<SyncBrokerEvent>,
}

impl MockSyncBroker {
    pub(super) fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(64);
        Arc::new(Self { tx })
    }
}

struct MockHintStream {
    rx: broadcast::Receiver<SyncBrokerEvent>,
}

#[async_trait]
impl SyncHintStream for MockHintStream {
    async fn next_event(&mut self) -> SyncBrokerEvent {
        match self.rx.recv().await {
            Ok(ev) => ev,
            Err(e) => SyncBrokerEvent::Disconnected(e.to_string()),
        }
    }
}

#[async_trait]
impl PluginSyncHintBroker for MockSyncBroker {
    async fn notify(
        &self,
        project_id: &str,
        profile_name: &str,
        desired_revision: i64,
        trust_generation: i64,
        kind: ClusterSyncHintKind,
    ) -> Result<(), String> {
        let _ = self.tx.send(SyncBrokerEvent::Hint(ClusterSyncHintEnvelope {
            origin_replica_id: "mock".into(),
            project_id: project_id.into(),
            profile_name: profile_name.into(),
            desired_revision,
            trust_generation,
            kind,
        }));
        Ok(())
    }
    async fn subscribe(&self) -> Result<Box<dyn SyncHintStream>, String> {
        Ok(Box::new(MockHintStream {
            rx: self.tx.subscribe(),
        }))
    }
}

pub(super) fn build_signed_declarative_agipkg(
    dir: &Path,
    plugin_id: &str,
    version: &str,
    asset_body: &str,
    key_path: &Path,
) -> std::path::PathBuf {
    let mut manifest = PluginManifestV2::new(
        plugin_id,
        plugin_id,
        version,
        PluginRuntimeKind::Declarative,
    );
    manifest.assets.ui_dir = Some("ui".into());
    manifest.settings.defaults = json!({"greeting": "hello"});
    manifest.settings.secret_fields = vec!["api_token".into()];
    manifest.settings.schema = Some(json!({
        "type": "object",
        "properties": {
            "greeting": { "type": "string" },
            "api_token": { "type": "string", "secret": true }
        }
    }));
    sign_test_manifest(dir, &manifest, asset_body, key_path)
}

pub(super) fn sign_test_manifest(
    dir: &Path,
    manifest: &PluginManifestV2,
    asset_body: &str,
    key_path: &Path,
) -> std::path::PathBuf {
    let (plugin_id, version) = (&manifest.id, &manifest.version);
    let stage = dir.join(format!("stage-{plugin_id}-{version}"));
    std::fs::create_dir_all(stage.join("ui")).unwrap();
    std::fs::write(
        stage.join("agistack-plugin.json"),
        serde_json::to_vec_pretty(manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(stage.join("ui/index.html"), asset_body).unwrap();
    let archive = dir.join(format!("{plugin_id}-{version}.agipkg"));
    agipkg::pack(&stage, &archive).unwrap();
    agipkg::sign(&archive, key_path).unwrap();
    archive
}

pub(super) fn install_req(spec: impl Into<String>) -> crate::fiber_bridge::PluginInstallRequest {
    crate::fiber_bridge::PluginInstallRequest {
        spec: spec.into(),
        allow_incompatible: false,
        accept_risk: false,
        risk_reason: None,
    }
}

pub(super) fn make_cluster_manager(
    data_dir: &Path,
    replica_id: &str,
    state: Arc<MockStateStore>,
    blobs: Arc<MockBlobStore>,
    broker: Arc<MockSyncBroker>,
    shared_kv: Arc<InMemKvAndSecrets>,
) -> Arc<PluginManager> {
    let kernel = HostKernel::new(replica_id);
    kernel.attach_storage_port(shared_kv.clone());
    kernel.attach_secret_port(shared_kv);
    let pm = PluginManager::new("cloud", data_dir, kernel, Arc::new(DummyPtc));
    attach_backend(&pm, replica_id, state, blobs, broker);
    pm
}

pub(super) fn attach_backend(
    pm: &Arc<PluginManager>,
    replica_id: &str,
    state: Arc<MockStateStore>,
    blobs: Arc<MockBlobStore>,
    broker: Arc<MockSyncBroker>,
) {
    pm.attach_cluster_backend(ClusterPluginBackend {
        state,
        blobs,
        broker,
        project_id: "proj-test".into(),
        replica_id: replica_id.into(),
        boot_id: format!("boot-{replica_id}"),
        s3_key_prefix: None,
        config: ClusterSyncConfig {
            periodic_reconcile_interval: Duration::from_millis(80),
            heartbeat_interval: Duration::from_millis(80),
            task_poll_interval: Duration::from_millis(40),
            reconnect_base_delay: Duration::from_millis(30),
            reconnect_max_delay: Duration::from_millis(120),
            gc_interval: Duration::from_secs(60),
            ..Default::default()
        },
        on_network_policy_hint: None,
    });
}
