use super::*;
use agistack_runtime::{
    EventHandleSpec, PluginManifestV2, PluginRuntimeKind, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;

struct TestAssetConsumer {
    manifest: PluginManifestV2,
    api_slot: Arc<Mutex<Option<ScopedHostApi>>>,
    mount_dir: Option<(PluginAssetKind, String)>,
}

#[async_trait]
impl ZeroPrivilegePlugin for TestAssetConsumer {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        *self.api_slot.lock().unwrap() = Some(host.clone());
        if let Some((kind, dir)) = &self.mount_dir {
            host.register_plugin_asset_mount(*kind, dir.clone())?;
        }
        Ok(())
    }
}

struct TestDynamicProvider {
    manifest: PluginManifestV2,
}

#[async_trait]
impl ZeroPrivilegePlugin for TestDynamicProvider {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        host.events_handle(
            "demo.provider.list",
            Arc::new(|_| {
                Box::pin(async move {
                    Ok(json!({
                        "skills": [{ "name": "dyn-skill", "description": "from provider" }]
                    }))
                })
            }),
        )?;
        host.events_handle(
            "demo.provider.load",
            Arc::new(|env| {
                Box::pin(async move {
                    Ok(json!({
                        "name": env.payload["name"],
                        "content": "# Dynamic Skill Body"
                    }))
                })
            }),
        )?;
        Ok(())
    }
}

fn consumer_manifest(id: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Demo Assets", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![CAP_PLUGIN_ASSETS.to_owned()];
    m
}

fn provider_manifest(id: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Demo Provider", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![
        "event:handle:demo.provider.list".into(),
        "event:handle:demo.provider.load".into(),
    ];
    for topic in ["demo.provider.list", "demo.provider.load"] {
        m.events.handles.push(EventHandleSpec {
            topic: topic.into(),
            description: "provider handler".into(),
            input_schema: None,
            output_schema: None,
        });
    }
    m
}

#[tokio::test]
async fn activation_bound_mounts_ephemeral_and_compat_mount_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let skills_dir = tmp.path().join("pkg-skills");
    std::fs::create_dir_all(skills_dir.join("hello")).unwrap();
    std::fs::write(skills_dir.join("hello/SKILL.md"), "# Hello Skill\n").unwrap();

    let kernel = HostKernel::new("desktop");
    let _reg = register(&kernel, None, None).unwrap();

    let reader_slot = Arc::new(Mutex::new(None));
    let reader = Arc::new(TestAssetConsumer {
        manifest: consumer_manifest("demo.reader"),
        api_slot: Arc::clone(&reader_slot),
        mount_dir: None,
    });
    let _reader_fiber = kernel.mount_plugin(reader, None, None).await.unwrap();
    let reader_api = reader_slot.lock().unwrap().clone().unwrap();

    let owner_slot = Arc::new(Mutex::new(None));
    let owner_plugin = Arc::new(TestAssetConsumer {
        manifest: consumer_manifest("demo.pack"),
        api_slot: Arc::clone(&owner_slot),
        mount_dir: Some((
            PluginAssetKind::Skills,
            skills_dir.to_string_lossy().into_owned(),
        )),
    });
    let owner_fiber = kernel.mount_plugin(owner_plugin, None, None).await.unwrap();
    let owner = PrincipalContext::local_desktop();

    // Mounted assets are visible via list_mounts / list_tree / read_text.
    let mounts = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_mounts", "kind": "skills" }),
        )
        .await
        .unwrap();
    let list = mounts["mounts"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["owner_plugin"], "demo.pack");
    let mount_id = list[0]["mount_id"].as_str().unwrap().to_owned();

    let text = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "read_text", "mount_id": mount_id, "rel_path": "hello/SKILL.md" }),
        )
        .await
        .unwrap();
    assert_eq!(text["exists"], true);
    assert_eq!(text["content"], "# Hello Skill\n");

    // register_compat_mount idempotently acknowledges an exact Host-verified [assets] mount.
    let compat_ack = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "register_compat_mount",
                "owner_plugin": "demo.pack",
                "kind": "skills",
                "dir": skills_dir.to_string_lossy()
            }),
        )
        .await
        .unwrap();
    assert_eq!(compat_ack["mounted"], true);
    assert_eq!(compat_ack["mount_id"], mount_id);

    // register_compat_mount fails closed when dir is outside verified [assets] mounts and owner has no verified package_dir.
    let other_dir = tmp.path().join("unverified");
    std::fs::create_dir_all(&other_dir).unwrap();
    let compat_denied = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "register_compat_mount",
                "owner_plugin": "demo.pack",
                "kind": "skills",
                "dir": other_dir.to_string_lossy()
            }),
        )
        .await;
    assert!(matches!(
        compat_denied,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Ephemeral put + conflict check + list.
    reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "ephemeral_put",
                "namespace": "runtime_skills",
                "owner_plugin": "demo.pack",
                "key": "cua-helper",
                "value": { "name": "cua-helper", "body": "use cua" }
            }),
        )
        .await
        .unwrap();

    // Duplicate key owned by a different active plugin returns conflict.
    let conflict = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "ephemeral_put",
                "namespace": "runtime_skills",
                "owner_plugin": "demo.reader",
                "key": "cua-helper",
                "value": { "name": "cua-helper" }
            }),
        )
        .await;
    assert!(conflict.is_err());

    let listed = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "ephemeral_list", "namespace": "runtime_skills" }),
        )
        .await
        .unwrap();
    assert_eq!(listed["entries"].as_array().unwrap().len(), 1);

    // Disposing owner_fiber automatically unmounts its assets and purges ephemeral entries.
    owner_fiber.dispose().await;

    let mounts_after = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "list_mounts", "kind": "skills" }),
        )
        .await
        .unwrap();
    assert_eq!(mounts_after["mounts"].as_array().unwrap().len(), 0);

    let ephemeral_after = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "ephemeral_list", "namespace": "runtime_skills" }),
        )
        .await
        .unwrap();
    assert_eq!(ephemeral_after["entries"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn brokered_provider_verifies_declared_topics_queries_and_cleans_up_on_dispose() {
    let kernel = HostKernel::new("desktop");
    let _reg = register(&kernel, None, None).unwrap();

    let reader_slot = Arc::new(Mutex::new(None));
    let reader = Arc::new(TestAssetConsumer {
        manifest: consumer_manifest("demo.reader"),
        api_slot: Arc::clone(&reader_slot),
        mount_dir: None,
    });
    let _reader_fiber = kernel.mount_plugin(reader, None, None).await.unwrap();
    let reader_api = reader_slot.lock().unwrap().clone().unwrap();

    let prov = Arc::new(TestDynamicProvider {
        manifest: provider_manifest("demo.prov"),
    });
    let prov_fiber = kernel.mount_plugin(prov, None, None).await.unwrap();
    let owner = PrincipalContext::local_desktop();

    // Undeclared topic rejected fail-closed.
    let bad_reg = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_register",
                "namespace": "skills",
                "owner_plugin": "demo.prov",
                "provider_id": "bad",
                "list_topic": "demo.undeclared.list",
                "load_topic": "demo.provider.load"
            }),
        )
        .await;
    assert!(matches!(
        bad_reg,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Valid declared topics register cleanly and broker list/load queries.
    let ok_reg = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_register",
                "namespace": "skills",
                "owner_plugin": "demo.prov",
                "provider_id": "main",
                "rank": 10,
                "list_topic": "demo.provider.list",
                "load_topic": "demo.provider.load"
            }),
        )
        .await
        .unwrap();
    assert_eq!(ok_reg["registered"], true);
    let key = ok_reg["provider_key"].as_str().unwrap().to_owned();

    let list_res = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_query",
                "namespace": "skills",
                "provider_key": key,
                "mode": "list",
                "payload": {}
            }),
        )
        .await
        .unwrap();
    assert_eq!(list_res["skills"][0]["name"], "dyn-skill");

    let load_res = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_query",
                "namespace": "skills",
                "provider_key": key,
                "mode": "load",
                "payload": { "name": "dyn-skill" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(load_res["content"], "# Dynamic Skill Body");

    // Disposing the provider automatically removes it from the registry.
    prov_fiber.dispose().await;
    let listed_after = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "provider_list", "namespace": "skills" }),
        )
        .await
        .unwrap();
    assert_eq!(listed_after["providers"].as_array().unwrap().len(), 0);
}
