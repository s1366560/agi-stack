use super::*;

#[tokio::test]
async fn retirement_blocks_shared_cleanup_then_recovers_after_a_vault_failure() {
    use std::sync::atomic::Ordering;

    let profile = Profile::new();
    let pm = profile.manager();
    let source = profile.root.join("demo");
    write_pkg(
        &source,
        json!({
            "schema_version": "2.0", "id": A, "name": "Demo", "version": "1.0.0",
            "runtime": { "kind": "declarative" }
        }),
        "",
    );
    let install = pm.enqueue_install(install_req(&source)).unwrap();
    assert_eq!(
        pm.tasks()
            .wait_for(&install.id, 10_000)
            .await
            .unwrap()
            .status,
        PluginTaskStatus::Done
    );
    let storage = pm.kernel().storage_port().unwrap();
    for (tenant, id) in [("one", A), ("two", A), ("one", B)] {
        storage
            .set_value(tenant, id, "key", json!(tenant))
            .await
            .unwrap();
        profile
            .vault
            .set_secret(tenant, id, "key", "secret")
            .await
            .unwrap();
    }

    let guard = pm.kernel().drain_plugin(A).await.unwrap();
    let task = pm.enqueue_uninstall(A).unwrap();
    let result = pm.tasks().wait_for(&task.id, 10_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed);
    assert!(result.error.unwrap().contains("parallel_slots_busy"));
    assert!(pm.kernel().active_manifest(A).is_some());
    assert!(pm.plugin_retirements().await.unwrap().is_empty());
    drop(guard);

    profile.vault.cluster.store(true, Ordering::SeqCst);
    let task = pm.enqueue_uninstall(A).unwrap();
    let result = pm.tasks().wait_for(&task.id, 10_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed);
    assert!(result.error.unwrap().contains("requires_coordination"));
    assert!(pm.kernel().active_manifest(A).is_some());

    profile.vault.cluster.store(false, Ordering::SeqCst);
    profile.vault.fail_cleanup.store(true, Ordering::SeqCst);
    let task = pm.enqueue_uninstall(A).unwrap();
    let result = pm.tasks().wait_for(&task.id, 10_000).await.unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed);
    assert!(result.error.unwrap().contains("cleanup_pending"));
    assert!(pm.kernel().active_manifest(A).is_none());
    let rows = pm.plugin_retirements().await.unwrap();
    assert_eq!(rows[0].state, "cleanup_pending");
    let generation = rows[0].generation.clone().unwrap();
    assert!(pm.delete_retained_data(A, &generation, 2, 2).await.is_err());
    let blocked = pm.enqueue_install(install_req(&source)).unwrap();
    assert_eq!(
        pm.tasks()
            .wait_for(&blocked.id, 10_000)
            .await
            .unwrap()
            .status,
        PluginTaskStatus::Failed
    );
    pm.kernel().dispose().await;
    drop(pm);

    profile.vault.fail_cleanup.store(false, Ordering::SeqCst);
    let restored = profile.manager();
    restored.kernel().attach_storage_port(storage.clone());
    restored.bootstrap_all(&[]).await;
    assert!(restored.kernel().active_manifest(A).is_none());
    assert!(!profile
        .root
        .join("profiles/desktop/installed")
        .join(A)
        .exists());
    assert!(profile.vault.get_direct("one", A, "key").is_none());
    assert!(profile.vault.get_direct("two", A, "key").is_none());
    assert!(profile.vault.get_direct("one", B, "key").is_some());
    let preview = restored.plugin_retirements().await.unwrap();
    assert_eq!(preview[0].state, "retained");
    assert_eq!(preview[0].counts, Some((2, 2)));
    assert_eq!(preview[0].generation.as_deref(), Some(generation.as_str()));
    assert!(restored
        .delete_retained_data(A, "wrong", 2, 2)
        .await
        .is_err());
    assert!(restored
        .delete_retained_data(A, &generation, 1, 1)
        .await
        .is_err());
    assert_eq!(
        storage.get_value("two", A, "key").await.unwrap(),
        Some(json!("two"))
    );
    // An acknowledged request survives a partial backend failure. A retry
    // finishes that exact generation, without asking for a new confirmation.
    restored
        .kernel()
        .attach_storage_port(Arc::new(PartialDeletion(storage.clone())));
    assert_eq!(
        restored
            .delete_retained_data(A, &generation, 2, 2)
            .await
            .unwrap_err(),
        "plugin_manager/cleanup_pending",
    );
    assert_eq!(storage.plugin_data_counts(A).await.unwrap(), (1, 1));
    assert_eq!(
        restored.plugin_retirements().await.unwrap()[0].state,
        "deletion_pending"
    );
    restored.kernel().attach_storage_port(storage.clone());
    restored.retry_retirement(A, &generation).await.unwrap();
    assert_eq!(storage.plugin_data_counts(A).await.unwrap(), (0, 0));
    assert_eq!(storage.plugin_data_counts(B).await.unwrap(), (1, 1));
    assert!(restored.plugin_retirements().await.unwrap().is_empty());
    assert!(restored.retry_retirement(A, &generation).await.is_err());
    restored.kernel().dispose().await;
}

struct PartialDeletion(Arc<dyn agistack_runtime::ScopedStoragePort>);

#[async_trait]
impl agistack_runtime::ScopedStoragePort for PartialDeletion {
    async fn get_value(&self, tenant: &str, id: &str, key: &str) -> RuntimeResult<Option<Value>> {
        self.0.get_value(tenant, id, key).await
    }

    async fn set_value(
        &self,
        tenant: &str,
        id: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        self.0.set_value(tenant, id, key, value).await
    }

    async fn delete_value(&self, tenant: &str, id: &str, key: &str) -> RuntimeResult<bool> {
        self.0.delete_value(tenant, id, key).await
    }

    async fn list_keys(&self, tenant: &str, id: &str, prefix: &str) -> RuntimeResult<Vec<String>> {
        self.0.list_keys(tenant, id, prefix).await
    }

    async fn plugin_data_counts(&self, id: &str) -> RuntimeResult<(u64, u64)> {
        self.0.plugin_data_counts(id).await
    }

    async fn purge_plugin(&self, id: &str) -> RuntimeResult<u64> {
        self.0.delete_value("one", id, "key").await?;
        Err(RuntimeError::Other("backend interrupted".into()))
    }
}
