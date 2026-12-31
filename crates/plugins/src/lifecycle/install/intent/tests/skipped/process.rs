//! Sign temporary WAT guests using the actual historical and current manifests.
use super::*;
use agistack_runtime::CompatibilityContracts;

const PORTS: [&str; 2] = ["event:request:host.memory", "event:request:host.graph"];
const CURRENT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../plugins/agistack.memory-graph/agistack-plugin.toml"
));

fn manifests() -> (PluginManifestV2, PluginManifestV2) {
    let old = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/agistack.memory-graph/backend/src/legacy_service_v04.json"
    )))
    .unwrap();
    (old, toml::from_str(CURRENT).unwrap())
}

fn manager(root: &Path) -> Arc<PluginManager> {
    let host = HostKernel::new("cloud");
    host.register_host_capability("host_port:memory_graph");
    PluginManager::new("cloud", root, host, Arc::new(WasmtimePtcRuntime::new()))
}

#[test]
fn skipped_service_migration_requires_process_v2_and_preserved_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(dir.path());
    let (old, next) = manifests();
    let allowed = |target: &PluginManifestV2, approved: &[&str]| {
        pm.validate_guest_repair(&old, target, approved).is_ok()
    };
    assert!(allowed(&next, &PORTS));
    assert!(!allowed(&next, &[]));
    assert!(!allowed(&next, &PORTS[..1]));
    let mut foreign = next.clone();
    foreign.id = "other.notes".into();
    assert!(!allowed(&foreign, &PORTS));
    let mut in_process = next.clone();
    in_process.runtime.execution = None;
    in_process.runtime.activation = None;
    assert!(!allowed(&in_process, &PORTS));
    let mut shrinking = next.clone();
    shrinking.routes.clear();
    assert!(!allowed(&shrinking, &PORTS));
    let mut different_service = old.clone();
    different_service.permissions.required = vec![SERVICE.into()];
    assert!(!allowed(&different_service, &[SERVICE]));
}

#[tokio::test]
#[ignore = "requires agistack-plugin-host built by make wasm"]
async fn signed_skipped_service_to_process_requires_an_exact_review() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (old, next) = manifests();
    let id = &old.id;
    let original = Notes {
        contract: old.clone(),
        activations: Default::default(),
    };
    let pm = original.manager(root);
    let key = publisher(root, &pm);
    let install = pm.enqueue_install(package(root, &old, &key)).unwrap();
    let done = pm.tasks().wait_for(&install.id, 10000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
    let wasm = pm.package_dir(id).unwrap().join("backend/plugin.wasm");
    pm.kernel().dispose().await;
    drop(pm);

    let pm = manager(root);
    pm.bootstrap_installed_plugins().await;
    assert!(pm.kernel().preflight_guest_service(&old).is_err());
    assert!(pm.kernel().active_manifest(id).is_none());
    let contracts =
        CompatibilityContracts::from_manifest_value(&toml::from_str(CURRENT).unwrap()).unwrap();
    let build =
        |manifest: &PluginManifestV2| package_with_contracts(root, manifest, &key, &contracts);
    let candidate = build(&next);
    let preview = pm.inspect_spec(&candidate.spec).await.unwrap();
    assert!(
        preview.trusted && preview.entries_valid && preview.installed,
        "{preview:?}"
    );
    let review = preview.update_review.unwrap();
    assert_eq!(review.missing_permissions, PORTS);
    assert_eq!(review.previous_signer_key_id, review.signer_key_id);
    let request = PluginUpdateRequest {
        expected_sha256: preview.package_sha256.clone(),
        ..Default::default()
    };
    let ordinary = pm
        .enqueue_install_at_digest(candidate.clone(), preview.package_sha256)
        .unwrap();
    let denied = pm.tasks().wait_for(&ordinary.id, 10000).await.unwrap();
    assert_eq!(denied.status, PluginTaskStatus::Failed, "{denied:?}");
    assert!(
        denied
            .error
            .as_deref()
            .unwrap()
            .contains("requires a reviewed upgrade"),
        "{denied:?}"
    );
    let mut forged = review.clone();
    forged.missing_permissions.clear();
    assert!(pm
        .enqueue_confirmed_update(id, request.clone(), forged)
        .is_err());

    let saved = fs::read(&wasm).unwrap();
    fs::write(&wasm, b"tampered").unwrap();
    assert!(pm
        .enqueue_confirmed_update(id, request.clone(), review.clone())
        .is_err());
    fs::write(&wasm, saved).unwrap();

    // Even a trusted signer cannot replace the reviewed artifact in place.
    let mut changed = next.clone();
    changed.permissions.required.push(ADDED.into());
    build(&changed);
    let stale = pm.enqueue_confirmed_update(id, request, review).unwrap();
    let denied = pm.tasks().wait_for(&stale.id, 10000).await.unwrap();
    assert_eq!(denied.status, PluginTaskStatus::Failed, "{denied:?}");
    assert!(
        denied
            .error
            .as_deref()
            .unwrap()
            .contains("changed since inspection"),
        "{denied:?}"
    );

    // Even explicit consent to all new ports cannot remove an existing route.
    let mut shrinking = next.clone();
    shrinking
        .routes
        .retain(|r| !(r.method == "GET" && r.path == "/memories"));
    let preview = pm.inspect_spec(&build(&shrinking).spec).await.unwrap();
    let request = PluginUpdateRequest {
        expected_sha256: preview.package_sha256,
        ..Default::default()
    };
    let approved = pm
        .enqueue_confirmed_update(id, request, preview.update_review.unwrap())
        .unwrap();
    let denied = pm.tasks().wait_for(&approved.id, 10000).await.unwrap();
    assert_eq!(denied.status, PluginTaskStatus::Failed, "{denied:?}");
    assert!(
        denied
            .error
            .as_deref()
            .unwrap()
            .contains("incompatible service repair"),
        "{denied:?}"
    );
    assert!(pm.kernel().active_manifest(id).is_none());
    assert!(pm.kernel().permissions().plugin_grants(id).is_empty());

    let preview = pm.inspect_spec(&build(&next).spec).await.unwrap();
    let request = PluginUpdateRequest {
        expected_sha256: preview.package_sha256,
        ..Default::default()
    };
    let approved = pm
        .enqueue_confirmed_update(id, request, preview.update_review.unwrap())
        .unwrap();
    let done = pm.tasks().wait_for(&approved.id, 10000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
    assert_eq!(pm.kernel().active_manifest(id).unwrap(), next);
    let mut expected = next.permissions.required.clone();
    expected.sort();
    assert_eq!(pm.kernel().permissions().plugin_grants(id), expected);
    assert!(pm.ledger.read().unwrap().parallel[id].previous.is_none());
    pm.kernel().dispose().await;
    drop(pm);

    let restarted = manager(root);
    restarted.bootstrap_installed_plugins().await;
    assert_eq!(restarted.kernel().active_manifest(id).unwrap(), next);
    assert!(restarted.kernel().preflight_guest_service(&old).is_err());
    assert_eq!(*original.activations.lock().unwrap(), [old.version]);
}
