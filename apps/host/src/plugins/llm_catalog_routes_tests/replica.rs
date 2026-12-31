//! Distinct kernels, shared storage. No shared model slot or external inference.
use super::*;
use agistack_runtime::{PluginFactory, RuntimeResult, ScopedStoragePort};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::time::{sleep, timeout, Duration};

#[derive(Default)]
struct SharedSelection {
    binding: Mutex<Option<Value>>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    unavailable: AtomicBool,
}

#[async_trait::async_trait]
impl ScopedStoragePort for SharedSelection {
    async fn get_value(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
    ) -> RuntimeResult<Option<Value>> {
        if key != "active_binding" {
            return Ok(None);
        }
        assert_eq!((tenant, plugin), ("default", LLM_PLUGIN_ID));
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(agistack_runtime::RuntimeError::Other("unavailable".into()));
        }
        Ok(self.binding.lock().unwrap().clone())
    }

    async fn set_value(
        &self,
        tenant: &str,
        plugin: &str,
        key: &str,
        value: Value,
    ) -> RuntimeResult<()> {
        assert_eq!(
            (tenant, plugin, key),
            ("default", LLM_PLUGIN_ID, "active_binding")
        );
        self.writes.fetch_add(1, Ordering::SeqCst);
        *self.binding.lock().unwrap() = Some(value);
        Ok(())
    }

    async fn delete_value(&self, _: &str, _: &str, _: &str) -> RuntimeResult<bool> {
        Ok(self.binding.lock().unwrap().take().is_some())
    }

    async fn list_keys(&self, _: &str, _: &str, _: &str) -> RuntimeResult<Vec<String>> {
        Ok(Vec::new())
    }
}

async fn mount(profile: &str, store: Arc<SharedSelection>) -> HostKernel {
    let kernel = HostKernel::new(profile);
    kernel.attach_storage_port(store);
    let factory = LlmRouterFactory::new(
        Arc::new(ModelsDevRegistry::builtin_only()),
        None,
        "local".into(),
        "echo".into(),
        String::new(),
    );
    kernel
        .mount_plugin(
            factory.build(),
            Some(json!({"auto_sync_catalog":false})),
            None,
        )
        .await
        .unwrap();
    kernel
}

async fn select(kernel: &HostKernel, model: &str, url: &str) {
    let (code, _) = call_plugin_route(
        kernel,
        "POST",
        "/configure",
        BTreeMap::new(),
        Some(json!({"provider_id":"ollama","model":model,"base_url":url,"activate":true})),
    )
    .await;
    assert_eq!(code, 200);
}

async fn until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("peer did not converge");
}

fn handle(kernel: &HostKernel) -> Arc<BoundModelHandle> {
    kernel.active_model_handle::<BoundModelHandle>().unwrap().1
}

async fn expect_selection(peer: &HostKernel, model: &str, url: &str) {
    until(|| {
        peer.active_model_handle::<BoundModelHandle>()
            .unwrap()
            .0
            .model
            == model
    })
    .await;
    let (code, state) = call_plugin_route(peer, "GET", "/status", BTreeMap::new(), None).await;
    assert_eq!(code, 200);
    assert_eq!(state["provider"], "ollama");
    assert_eq!(state["model"], model);
    assert_eq!(state["base_url"], url);
}

#[tokio::test]
async fn running_cloud_replicas_follow_each_other_without_feedback_or_restarting() {
    let store = Arc::new(SharedSelection::default());
    let a = mount("cloud", store.clone()).await;
    let b = mount("cloud", store.clone()).await;
    let first = "https://first.example";
    let other = "https://second.example";
    let old = handle(&b);
    select(&a, "alpha", first).await;
    let local = handle(&a);
    expect_selection(&b, "alpha", first).await;
    assert!(!Arc::ptr_eq(&old, &handle(&b)));
    assert!(Arc::ptr_eq(&local, &handle(&a)));
    select(&b, "beta", first).await;
    expect_selection(&a, "beta", first).await;
    let original = handle(&b);
    select(&a, "beta", other).await;
    until(|| !Arc::ptr_eq(&original, &handle(&b))).await;
    expect_selection(&b, "beta", other).await;
    let final_handle = handle(&b);
    let reads = store.reads.load(Ordering::SeqCst);
    until(|| store.reads.load(Ordering::SeqCst) >= reads + 4).await;
    assert!(Arc::ptr_eq(&final_handle, &handle(&b)));
    assert_eq!(store.writes.load(Ordering::SeqCst), 3);
    a.dispose().await;
    b.dispose().await;
}

#[tokio::test]
async fn activating_a_rotated_credential_rebuilds_the_peer_even_for_an_unchanged_model() {
    let dir = tempfile::tempdir().unwrap();
    let vault = Arc::new(ApplicationCredentialVault::open(dir.path()).unwrap());
    let store = Arc::new(SharedSelection::default());
    let a = mount("cloud", store.clone()).await;
    let b = mount("cloud", store.clone()).await;
    for host in [&a, &b] {
        host.attach_secret_port(Arc::new(VaultScopedSecretAdapter::new(vault.clone())));
    }
    for key in ["first-fixture", "second-fixture"] {
        let before = handle(&b);
        let (code, _) = call_plugin_route(
            &a,
            "POST",
            "/configure",
            BTreeMap::new(),
            Some(json!({
                "provider_id":"openai", "model":"gpt-4o", "api_key": key, "activate": true
            })),
        )
        .await;
        assert_eq!(code, 200);
        let local = handle(&a);
        until(|| !Arc::ptr_eq(&before, &handle(&b))).await;
        assert!(Arc::ptr_eq(&local, &handle(&a)));
        assert_eq!(b.active_model_metadata().unwrap().model, "gpt-4o");
        let binding = store.binding.lock().unwrap().clone().unwrap();
        assert!(!binding.to_string().contains("fixture"));
    }
    let peer = handle(&b);
    let reads = store.reads.load(Ordering::SeqCst);
    until(|| store.reads.load(Ordering::SeqCst) >= reads + 4).await;
    assert!(Arc::ptr_eq(&peer, &handle(&b)));
    assert_eq!(store.writes.load(Ordering::SeqCst), 2);
    a.dispose().await;
    b.dispose().await;
}

#[tokio::test]
async fn sync_ignores_invalid_bindings_retries_reads_and_stops_when_unloaded() {
    let store = Arc::new(SharedSelection::default());
    let peer = mount("cloud", store.clone()).await;
    let desktop = mount("desktop", store.clone()).await;
    let original = handle(&peer);
    let initial = store.reads.load(Ordering::SeqCst);
    store.unavailable.store(true, Ordering::SeqCst);
    until(|| store.reads.load(Ordering::SeqCst) > initial).await;
    *store.binding.lock().unwrap() =
        Some(json!({"provider":"local","model":"unexpected","base_url":""}));
    store.unavailable.store(false, Ordering::SeqCst);
    let count = store.reads.load(Ordering::SeqCst);
    until(|| store.reads.load(Ordering::SeqCst) > count + 1).await;
    assert!(Arc::ptr_eq(&original, &handle(&peer)));
    *store.binding.lock().unwrap() =
        Some(json!({"provider":"ollama","model":"latest","base_url":""}));
    expect_selection(&peer, "latest", "").await;
    assert_eq!(
        desktop
            .active_model_handle::<BoundModelHandle>()
            .unwrap()
            .0
            .model,
        "echo"
    );
    peer.unload_plugin(LLM_PLUGIN_ID, false).await.unwrap();
    let count = store.reads.load(Ordering::SeqCst);
    sleep(Duration::from_millis(1100)).await;
    assert_eq!(store.reads.load(Ordering::SeqCst), count);
    assert_eq!(store.writes.load(Ordering::SeqCst), 0);
    desktop.dispose().await;
}

#[tokio::test]
async fn a_failed_credential_write_never_advertises_the_selection_to_other_hosts() {
    struct DenySecrets;
    #[async_trait::async_trait]
    impl agistack_runtime::ScopedSecretPort for DenySecrets {
        async fn get_secret(&self, _: &str, _: &str, _: &str) -> RuntimeResult<Option<String>> {
            Ok(None)
        }
        async fn set_secret(&self, _: &str, _: &str, _: &str, _: &str) -> RuntimeResult<()> {
            Err(agistack_runtime::RuntimeError::Other(
                "vault offline".into(),
            ))
        }
        async fn delete_secret(&self, _: &str, _: &str, _: &str) -> RuntimeResult<bool> {
            Ok(false)
        }
    }
    let store = Arc::new(SharedSelection::default());
    let kernel = mount("cloud", store.clone()).await;
    kernel.attach_secret_port(Arc::new(DenySecrets));
    let before = handle(&kernel);
    let (code, _) = call_plugin_route(
        &kernel,
        "POST",
        "/configure",
        BTreeMap::new(),
        Some(json!({"provider_id":"openai","model":"gpt-4o","api_key":"fixture","activate":true})),
    )
    .await;
    assert_eq!(code, 503);
    assert_eq!(store.writes.load(Ordering::SeqCst), 0);
    assert!(Arc::ptr_eq(&before, &handle(&kernel)));
    kernel.dispose().await;
}
