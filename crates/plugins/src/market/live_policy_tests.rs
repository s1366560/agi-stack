use super::*;
use crate::agipkg::PackageTrust;
use crate::lifecycle::artifacts::VerifiedArtifactMeta;
use crate::log_store::{InstalledVersionRecord, ParallelRelease};
use crate::PluginManager;
use agistack_runtime::{
    HostKernel, PluginManifestV2, PluginRuntimeKind, RuntimeResult, ScopedHostApi,
    ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;

struct TestGuest(PluginManifestV2);

#[async_trait]
impl ZeroPrivilegePlugin for TestGuest {
    fn manifest(&self) -> PluginManifestV2 {
        self.0.clone()
    }

    async fn activate(&self, _host: &ScopedHostApi) -> RuntimeResult<()> {
        Ok(())
    }
}

fn manifest(id: &str, version: &str) -> PluginManifestV2 {
    let mut value =
        PluginManifestV2::new(id, "Live policy", version, PluginRuntimeKind::NativeModule);
    value.schema_version = "2.1".into();
    value.runtime.parallel = true;
    value
}

fn record(id: &str, version: &str, signer: &str) -> InstalledVersionRecord {
    InstalledVersionRecord {
        plugin_id: id.into(),
        version: version.into(),
        previous_version: None,
        source: "market".into(),
        installed_at_ms: 1,
        updated_at_ms: 1,
        sha256: "a".repeat(64),
        package_trust: Some(PackageTrust {
            portable: true,
            trusted: true,
            signer_key_id: Some(signer.into()),
            curated: false,
            risk_accepted: false,
        }),
        seed_installation: None,
    }
}

fn cache_release(manager: &PluginManager, record: &InstalledVersionRecord) {
    manager.artifact_cache.insert(
        manager.artifact_dir(&record.sha256).unwrap(),
        record.sha256.clone(),
        manager.artifact_cache.generation(),
        VerifiedArtifactMeta {
            manifest: manifest(&record.plugin_id, &record.version),
            trust: record.package_trust.clone(),
            package_binding: None,
            client_assets: None,
            readme: None,
        },
    );
}

#[tokio::test]
async fn signed_refresh_revokes_live_guests_and_old_slots_without_reentering_profile_lock() {
    let root = tempfile::tempdir().unwrap();
    let kernel = HostKernel::new("test");
    let manager = PluginManager::new(
        "test",
        root.path(),
        kernel.clone(),
        Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new()),
    );
    let signer = crate::market_packs::official_key_id().unwrap();
    let old = record("live.previous", "1.0.0", &signer);
    let mut entries = Vec::new();
    for (id, state) in [
        ("live.revoked", "revoked"),
        ("live.retired", "retired"),
        ("live.foreign", "revoked"),
        ("live.withdrawn", "withdrawn"),
        ("live.previous", "revoked"),
    ] {
        let version = if id == old.plugin_id {
            "2.0.0"
        } else {
            "1.0.0"
        };
        let publisher = if id == "live.foreign" {
            "independent-publisher"
        } else {
            signer.as_str()
        };
        let mut current = record(id, version, publisher);
        current.sha256 = "b".repeat(64);
        manager
            .ledger
            .write()
            .unwrap()
            .packages
            .insert(id.into(), current);
        kernel
            .mount_plugin(Arc::new(TestGuest(manifest(id, version))), None, None)
            .await
            .unwrap();
        entries.push(json!({"plugin_id":id,"version":"1.0.0","archive_sha256":"a".repeat(64),"state":state,"reason":"end of life"}));
    }
    manager.ledger.write().unwrap().parallel.insert(
        old.plugin_id.clone(),
        ParallelRelease {
            installation: "instance".into(),
            revision: 2,
            previous: Some(old.clone()),
            unavailable_optional: vec![],
        },
    );
    cache_release(&manager, &old);
    assert!(manager.open_artifact_cached(&old.plugin_id, &old).is_ok());
    let key = root.path().join("index.key");
    crate::agipkg::keygen(&key).unwrap();
    let pk = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let payload = json!({"schema_version":3,"version":3,"generated_at":"2026-02-01T00:00:00Z",
        "packages":[],"release_policy":{"schema_version":1,"releases":entries}});
    let raw = serde_json::to_vec(&payload).unwrap();
    let (_, signature) = crate::agipkg::sign_detached(&raw, &key).unwrap();
    assert!(
        verify_index_bytes(&raw, &signature, None, Some(pk.trim()))
            .unwrap()
            .1
    );
    let lock = manager.lock_profile().await.unwrap();
    manager
        .market()
        .official_policy
        .store(&raw, &signature, &payload)
        .unwrap();
    // Even concurrent cache fills may not resurrect a blocked old release.
    cache_release(&manager, &old);
    assert!(manager.open_artifact_cached(&old.plugin_id, &old).is_err());
    tokio::task::yield_now().await;
    assert!(kernel.active_manifest("live.revoked").is_some());
    drop(lock);
    tokio::time::timeout(Duration::from_secs(5), async {
        while kernel.active_manifest("live.revoked").is_some()
            || kernel.active_manifest("live.retired").is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for id in ["live.previous", "live.withdrawn", "live.foreign"] {
        assert!(
            kernel.active_manifest(id).is_some(),
            "{id} must stay available"
        );
    }
    let ledger = manager.ledger.read().unwrap();
    assert_eq!(ledger.packages.len(), 5);
    assert!(ledger.retired.is_empty());
    assert!(ledger.parallel[&old.plugin_id].previous.is_some());
}
