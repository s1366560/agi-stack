use super::*;

#[tokio::test]
async fn bundle_plan_is_explicit_and_reuses_existing_members() {
    let f = Fixture::new();
    let root = "agistack.agent-runtime";
    f.package(root, &["capability:agent-runtime"], json!([]));
    f.package("agistack.bot-agent-bridge", &[], json!([]));
    f.package(
        "agistack.deliverables",
        &[],
        json!([{"target":"capability:agent-runtime"}]),
    );
    let single = f.install(&[root.into()]).await;
    assert_eq!(single.enqueued_tasks.len(), 1);
    let bundles = f
        .manager
        .list_market_packs()
        .await
        .into_iter()
        .filter(|pack| pack.category == "bundle")
        .collect::<Vec<_>>();
    assert_eq!(bundles.len(), 3);
    let pack = bundles.iter().find(|pack| pack.id == root).unwrap();
    assert_eq!(pack.installed_count, 1);
    assert_eq!(pack.plugin_ids, agipkg::bundle::GROUPS[0]);
    let requests = [format!("pack:{root}"), "agistack.deliverables".into()];
    let result = f.install(&requests).await;
    assert_eq!(result.skipped_already_installed, [root]);
    assert_eq!(result.enqueued_tasks.len(), 2);
    // Older callers receive the exact component rows needed for RBAC.
    assert_eq!(f.manager.list_plugins().await.len(), 3);
    assert_eq!(f.manager.packages.read().unwrap().len(), 1);
    assert_eq!(f.manager.runtime().list_fibers().len(), 1);
    assert!(f.install(&requests).await.enqueued_tasks.is_empty());
}

#[tokio::test]
async fn bundle_distribution_is_installable_without_merging_security_scopes() {
    let f = Fixture::new();
    let root = "agistack.agent-runtime";
    let output = f._dir.path().join("dist");
    for group in agipkg::bundle::GROUPS {
        if group[0] == agipkg::automations::ID {
            // Its real signed release is covered in install/intent/tests/automations.rs.
            continue;
        }
        for id in *group {
            f.package(id, &[], json!([]));
        }
    }
    for i in 0..19 {
        f.package(&format!("acme.other{i}"), &[], json!([]));
    }
    assert_eq!(
        agipkg::bundle::distribute(&f.seed, &output, &f.key).unwrap(),
        21
    );
    assert_eq!(fs::read_dir(&output).unwrap().count(), 21);
    let archives = fs::read_dir(&output)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    let all = Fixture::new();
    TrustedPublisherStore::for_profile(&all.manager.profile_dir)
        .add(
            &fs::read_to_string(f.key.with_extension("pub")).unwrap(),
            None,
        )
        .unwrap();
    all.manager.provision_missing(&archives).await.unwrap();
    assert_eq!(all.manager.packages.read().unwrap().len(), 21);
    assert_eq!(all.manager.runtime().list_fibers().len(), 21);
    assert_eq!(all.manager.kernel.active_plugin_owners().len(), 21);
    let raw: serde_json::Value =
        serde_json::from_slice(&fs::read(&all.manager.ledger_path).unwrap()).unwrap();
    assert_eq!(raw["packages"].as_object().unwrap().len(), 21);
    assert_eq!(all.manager.list_plugins().await.len(), 24);
    let path = output.join(format!("{root}.agibundle"));
    let mut bytes = fs::read(&path).unwrap();
    let bundle = agipkg::bundle::verify(&bytes, None).unwrap();
    assert!(!bundle.trusted);
    assert_eq!(bundle.members.len(), 3);
    for (id, member) in bundle.members {
        assert_eq!(
            member,
            fs::read(f.seed.join(format!("{id}.agipkg"))).unwrap()
        );
    }
    let bad = f._dir.path().join("tampered.agibundle");
    bytes[24] ^= 1;
    fs::write(&bad, bytes).unwrap();
    assert!(f
        .manager
        .provision_missing(&[path.clone(), bad])
        .await
        .is_err());
    assert!(f.manager.list_plugins().await.is_empty());
    let disabled = "agistack.deliverables";
    f.manager
        .provision_missing(&[f.seed.join(format!("{disabled}.agipkg"))])
        .await
        .unwrap();
    f.manager
        .toggle_plugin(disabled, false, false)
        .await
        .unwrap();
    f.manager.provision_missing(&[path]).await.unwrap();
    assert_eq!(f.manager.list_plugins().await.len(), 3);
    assert!(!f.manager.runtime().plugin_registry().is_active(disabled));
    assert!(f.manager.runtime().plugin_registry().is_active(root));
    assert!(f
        .manager
        .runtime()
        .plugin_registry()
        .is_active("agistack.bot-agent-bridge"));
}

#[tokio::test]
async fn bundle_seeds_obey_profile_selection_and_can_supply_market_plans() {
    let f = Fixture::new();
    let root = "agistack.plan-todo";
    f.package(root, &[], json!([]));
    let output = f._dir.path().join("dist");
    assert!(agipkg::bundle::distribute(&f.seed, &output, &f.key).is_err());
    assert!(!output.exists());
    f.package("agistack.subagent-team", &[], json!([]));
    assert_eq!(
        agipkg::bundle::distribute(&f.seed, &output, &f.key).unwrap(),
        1
    );
    let state = f
        .manager
        .provision_default_plugins(&[root.into()], Some(&output), false)
        .await;
    assert!(state.completed, "{state:?}");
    assert_eq!(f.manager.list_plugins().await.len(), 1);
    let batch = f.install(&[format!("pack:{root}")]).await;
    assert_eq!(batch.skipped_already_installed, [root]);
    assert_eq!(batch.enqueued_tasks.len(), 1);
}

#[tokio::test]
async fn bundle_profile_defaults_resolve_deliverables_without_activating_the_bridge() {
    // Project real dependency declarations onto lightweight signed guests.
    // The full wasm startup path is covered in plugin_first_boot.mjs.
    #[derive(Deserialize)]
    struct Defaults {
        default_plugins: Vec<String>,
    }
    for profile in ["cloud", "desktop"] {
        let f = Fixture::profile(profile);
        let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let config = fs::read(repo.join(format!("profiles/{profile}.yaml"))).unwrap();
        let ids = serde_yaml::from_slice::<Defaults>(&config)
            .unwrap()
            .default_plugins;
        let bridge = "agistack.bot-agent-bridge";
        for id in ids.iter().map(String::as_str).chain([bridge]) {
            let path = repo.join(format!("plugins/{id}/agistack-plugin.toml"));
            let src: serde_json::Value =
                toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
            let provides = src["provides"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().filter(|s| s.starts_with("capability:")))
                .collect::<Vec<_>>();
            f.package(
                id,
                &provides,
                src.get("dependencies").cloned().unwrap_or(json!([])),
            );
        }
        let output = f._dir.path().join("dist");
        agipkg::bundle::distribute(&f.seed, &output, &f.key).unwrap();
        let state = f
            .manager
            .provision_default_plugins(&ids, Some(&output), false)
            .await;
        assert!(state.completed, "{profile}: {state:?}");
        let registry = f.manager.runtime().plugin_registry();
        assert!(registry.is_active("agistack.deliverables"));
        assert!(!registry.is_active(bridge));
        assert_eq!(state.installed_plugins, ids);
    }
}

#[tokio::test]
async fn a_bundle_cannot_restore_an_uninstalled_member_or_publish_a_partial_plan() {
    let f = Fixture::new();
    let group = agipkg::bundle::GROUPS[0];
    for id in group {
        f.package(id, &[], json!([]));
    }
    let dist = f._dir.path().join("dist");
    agipkg::bundle::distribute(&f.seed, &dist, &f.key).unwrap();
    *f.manager.seed_plugins_dir.write().unwrap() = Some(dist.clone());
    let retained = group[1];
    f.manager.ledger.write().unwrap().retired.insert(
        retained.into(),
        serde_json::from_value(json!({
            "generation": "removed", "version": "3.1.4", "signer_key_id": "publisher",
            "dir_sha256": "ff".repeat(32), "requires_vault": false,
            "phase": "retained", "artifacts": []
        }))
        .unwrap(),
    );
    let specs = [format!("pack:{}", group[0])];
    let plan = f.manager.resolve_install_plan(&specs).await.unwrap();
    assert!(plan.unresolved.iter().any(|id| id == retained));
    let batch = f
        .manager
        .enqueue_batch_install_at_digest(&specs, false, false, &plan.plan_sha256)
        .await
        .unwrap();
    assert!(batch.enqueued_tasks.is_empty());
    let file = dist.join(format!("{}.agibundle", group[0]));
    assert!(f.manager.provision_missing(&[file]).await.is_err());
    assert!(f.manager.list_plugins().await.is_empty());
    assert!(f
        .manager
        .ledger
        .read()
        .unwrap()
        .retired
        .contains_key(retained));
}
