use super::*;
use agistack_runtime::{
    EventHandleSpec, PluginManifestV2, PluginRuntimeKind, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;

struct TestAssetConsumer {
    manifest: PluginManifestV2,
    api_slot: Arc<Mutex<Option<ScopedHostApi>>>,
    mount_dir: Option<(PluginAssetKind, String)>,
    broker_topics: bool,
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
        if self.broker_topics {
            for (topic, op) in [
                ("skills.mount_dir", "register_compat_mount"),
                ("skills.register_runtime", "ephemeral_put"),
                ("skills.unregister_runtime", "ephemeral_delete"),
                ("skills.register_provider", "provider_register"),
                ("skills.unregister_provider", "provider_unregister"),
            ] {
                let h = host.clone();
                host.events_handle(
                    topic,
                    Arc::new(move |env| {
                        let h = h.clone();
                        Box::pin(async move {
                            let mut payload = env.payload.clone();
                            payload["op"] = json!(op);
                            payload["owner_plugin"] = json!(env.source_plugin);
                            h.events_request(&env.to_principal(), HOST_PLUGIN_ASSETS, payload)
                                .await
                        })
                    }),
                )?;
            }
        }
        Ok(())
    }
}

struct TestDynamicProvider {
    manifest: PluginManifestV2,
    api_slot: Arc<Mutex<Option<ScopedHostApi>>>,
    seen_sources: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ZeroPrivilegePlugin for TestDynamicProvider {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        *self.api_slot.lock().unwrap() = Some(host.clone());
        let seen_list = Arc::clone(&self.seen_sources);
        host.events_handle(
            "demo.provider.list",
            Arc::new(move |env| {
                let seen_list = Arc::clone(&seen_list);
                Box::pin(async move {
                    seen_list.lock().unwrap().push(env.source_plugin);
                    Ok(json!({
                        "skills": [{ "name": "dyn-skill", "description": "from provider" }]
                    }))
                })
            }),
        )?;
        let seen_load = Arc::clone(&self.seen_sources);
        host.events_handle(
            "demo.provider.load",
            Arc::new(move |env| {
                let seen_load = Arc::clone(&seen_load);
                Box::pin(async move {
                    seen_load.lock().unwrap().push(env.source_plugin);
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

fn consumer_manifest(id: &str, broker_topics: bool) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Demo Assets", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![
        CAP_PLUGIN_ASSETS.to_owned(),
        "event:request:skills.mount_dir".into(),
        "event:request:skills.register_runtime".into(),
        "event:request:skills.unregister_runtime".into(),
    ];
    if broker_topics {
        for topic in [
            "skills.mount_dir",
            "skills.register_runtime",
            "skills.unregister_runtime",
            "skills.register_provider",
            "skills.unregister_provider",
        ] {
            m.permissions.required.push(format!("event:handle:{topic}"));
            m.events.handles.push(EventHandleSpec {
                topic: topic.into(),
                description: "broker topic".into(),
                input_schema: None,
                output_schema: None,
            });
        }
    }
    m
}

fn provider_manifest(id: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Demo Provider", "0.1.0", PluginRuntimeKind::WasmModule);
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![
        "event:handle:demo.provider.list".into(),
        "event:handle:demo.provider.load".into(),
        "event:request:skills.register_provider".into(),
        "event:request:skills.unregister_provider".into(),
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
        manifest: consumer_manifest("demo.reader", true),
        api_slot: Arc::clone(&reader_slot),
        mount_dir: None,
        broker_topics: true,
    });
    let _reader_fiber = kernel.mount_plugin(reader, None, None).await.unwrap();
    let reader_api = reader_slot.lock().unwrap().clone().unwrap();

    let owner_slot = Arc::new(Mutex::new(None));
    let owner_plugin = Arc::new(TestAssetConsumer {
        manifest: consumer_manifest("demo.pack", false),
        api_slot: Arc::clone(&owner_slot),
        mount_dir: Some((
            PluginAssetKind::Skills,
            skills_dir.to_string_lossy().into_owned(),
        )),
        broker_topics: false,
    });
    let owner_fiber = kernel.mount_plugin(owner_plugin, None, None).await.unwrap();
    let owner_api = owner_slot.lock().unwrap().clone().unwrap();
    let owner = PrincipalContext::local_desktop();

    // Mounted assets are visible via list_mounts / read_text.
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

    // Unsolicited spoofing of another plugin's owner_plugin is denied fail-closed.
    let spoofed_mount = reader_api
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
        .await;
    assert!(matches!(
        spoofed_mount,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Host-attested broker flow via skills.mount_dir idempotently acknowledges verified [assets].
    let compat_ack = owner_api
        .events_request(
            &owner,
            "skills.mount_dir",
            json!({ "kind": "skills", "dir": skills_dir.to_string_lossy() }),
        )
        .await
        .unwrap();
    assert_eq!(compat_ack["mounted"], true);
    assert_eq!(compat_ack["mount_id"], mount_id);

    // Unverified dir still fails closed even through attested broker topic.
    let other_dir = tmp.path().join("unverified");
    std::fs::create_dir_all(&other_dir).unwrap();
    let compat_denied = owner_api
        .events_request(
            &owner,
            "skills.mount_dir",
            json!({ "kind": "skills", "dir": other_dir.to_string_lossy() }),
        )
        .await;
    assert!(matches!(
        compat_denied,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Unsolicited ephemeral_put on behalf of demo.pack is denied fail-closed.
    let spoofed_put = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "ephemeral_put",
                "namespace": "runtime_skills",
                "owner_plugin": "demo.pack",
                "key": "cua-helper",
                "value": { "name": "cua-helper" }
            }),
        )
        .await;
    assert!(matches!(
        spoofed_put,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Brokered ephemeral_put via skills.register_runtime succeeds and rejects cross-owner conflict.
    owner_api
        .events_request(
            &owner,
            "skills.register_runtime",
            json!({
                "namespace": "runtime_skills",
                "key": "cua-helper",
                "value": { "name": "cua-helper", "body": "use cua" }
            }),
        )
        .await
        .unwrap();

    // Unrelated plugin cannot see or delete demo.reader's scoped registry entries.
    let other_listed = owner_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({ "op": "ephemeral_list", "namespace": "runtime_skills" }),
        )
        .await
        .unwrap();
    assert_eq!(other_listed["entries"].as_array().unwrap().len(), 0);

    // Duplicate key owned by demo.reader itself in its own registry conflicts with demo.pack's live entry.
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

    // Unsolicited ephemeral_delete on behalf of demo.pack is denied.
    let spoofed_del = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "ephemeral_delete",
                "namespace": "runtime_skills",
                "owner_plugin": "demo.pack",
                "key": "cua-helper"
            }),
        )
        .await;
    assert!(matches!(
        spoofed_del,
        Err(RuntimeError::PermissionDenied { .. })
    ));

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
async fn brokered_provider_verifies_caller_attestation_and_authentic_query_source() {
    let kernel = HostKernel::new("desktop");
    let _reg = register(&kernel, None, None).unwrap();

    let reader_slot = Arc::new(Mutex::new(None));
    let reader = Arc::new(TestAssetConsumer {
        manifest: consumer_manifest("demo.reader", true),
        api_slot: Arc::clone(&reader_slot),
        mount_dir: None,
        broker_topics: true,
    });
    let _reader_fiber = kernel.mount_plugin(reader, None, None).await.unwrap();
    let reader_api = reader_slot.lock().unwrap().clone().unwrap();

    let prov_slot = Arc::new(Mutex::new(None));
    let seen_sources = Arc::new(Mutex::new(Vec::new()));
    let prov = Arc::new(TestDynamicProvider {
        manifest: provider_manifest("demo.prov"),
        api_slot: Arc::clone(&prov_slot),
        seen_sources: Arc::clone(&seen_sources),
    });
    let prov_fiber = kernel.mount_plugin(prov, None, None).await.unwrap();
    let prov_api = prov_slot.lock().unwrap().clone().unwrap();
    let owner = PrincipalContext::local_desktop();

    // Unsolicited provider_register spoofing demo.prov is denied fail-closed.
    let spoofed_reg = reader_api
        .events_request(
            &owner,
            HOST_PLUGIN_ASSETS,
            json!({
                "op": "provider_register",
                "namespace": "skills",
                "owner_plugin": "demo.prov",
                "provider_id": "spoof",
                "list_topic": "demo.provider.list",
                "load_topic": "demo.provider.load"
            }),
        )
        .await;
    assert!(matches!(
        spoofed_reg,
        Err(RuntimeError::PermissionDenied { .. })
    ));

    // Undeclared topic rejected fail-closed even through attested broker flow.
    let bad_reg = prov_api
        .events_request(
            &owner,
            "skills.register_provider",
            json!({
                "namespace": "skills",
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

    // Valid declared topics register via skills.register_provider and broker list/load queries
    // delivering caller_plugin ("demo.reader") — NEVER "host" — as env.source_plugin.
    let ok_reg = prov_api
        .events_request(
            &owner,
            "skills.register_provider",
            json!({
                "namespace": "skills",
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
    assert_eq!(
        seen_sources.lock().unwrap().as_slice(),
        &["demo.reader".to_owned(), "demo.reader".to_owned()]
    );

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
