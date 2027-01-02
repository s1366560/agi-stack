use super::*;
use crate::agipkg::automations::{self, COMPONENTS};
use std::path::PathBuf;

fn component(id: &str, version: &str) -> PluginManifestV2 {
    let mut m = paired_manifest(&format!(
        "event:request:host.service.{}",
        id.strip_prefix("agistack.").unwrap()
    ));
    m.id = id.into();
    m.version = version.into();
    m
}

fn manager(root: &Path) -> Arc<PluginManager> {
    let host = HostKernel::new("cloud");
    for id in COMPONENTS {
        let service = Durable(component(id, "1.0.0"), Default::default());
        host.register_guest_adapter(service.guest_contract(), move || Arc::new(service))
            .unwrap();
    }
    PluginManager::new("cloud", root, host, Arc::new(WasmtimePtcRuntime::new()))
}

fn build(root: &Path, key: &Path, id: &str, version: &str) -> PathBuf {
    let input = package(root, &component(id, version), key);
    let output = root.join(format!("{id}-{version}.agipkg"));
    fs::rename(input.spec, &output).unwrap();
    output
}

fn release(root: &Path, key: &Path, version: &str, components: [&Path; 2]) -> PluginInstallRequest {
    let stage = tempfile::tempdir().unwrap();
    automations::stage(stage.path(), version, components[0], components[1]).unwrap();
    let out = root.join(format!("automations-{version}.agipkg"));
    agipkg::pack(stage.path(), &out).unwrap();
    agipkg::sign(&out, key).unwrap();
    request(&out)
}

fn request(file: &Path) -> PluginInstallRequest {
    PluginInstallRequest {
        spec: file.display().to_string(),
        allow_incompatible: false,
        accept_risk: false,
        risk_reason: None,
    }
}

async fn finish(
    pm: &Arc<PluginManager>,
    job: crate::PluginTaskSnapshot,
    expected: PluginTaskStatus,
) {
    let result = pm.tasks().wait_for(&job.id, 15000).await.unwrap();
    assert_eq!(result.status, expected, "{result:?}");
}

#[tokio::test]
async fn bootstrap_orders_automation_dependencies_before_install_without_enabling_components() {
    use agistack_runtime::PluginDependencySpec;
    const TARGET: &str = "capability:agent-runtime";
    let dependency = |target: &str| PluginDependencySpec {
        target: target.into(),
        version_range: Some("^1.0".into()),
        optional: false,
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let host = HostKernel::new("cloud");
    let components = COMPONENTS.map(|id| {
        let mut manifest = component(id, "1.0.0");
        manifest.dependencies.push(dependency(TARGET));
        let service = Durable(manifest.clone(), Default::default());
        host.register_guest_adapter(service.guest_contract(), move || Arc::new(service))
            .unwrap();
        manifest
    });
    let pm = PluginManager::new("cloud", root, host, Arc::new(WasmtimePtcRuntime::new()));
    let key = publisher(root, &pm);
    let paths = components.map(|manifest| {
        let path = root.join(format!("{}.agipkg", manifest.id));
        fs::rename(package(root, &manifest, &key).spec, &path).unwrap();
        path
    });
    let envelope = release(root, &key, "1.0.0", [&paths[0], &paths[1]]);
    let bundle = PathBuf::from(&envelope.spec);
    let preview = pm.inspect_spec(&envelope.spec).await.unwrap();
    assert!(!preview.entries_valid);
    assert!(preview.entry_error.unwrap().contains(TARGET));
    let revision = pm.patch_revision().unwrap();
    let error = pm
        .provision_missing(std::slice::from_ref(&bundle))
        .await
        .unwrap_err();
    assert!(error.contains(TARGET), "{error}");
    let mut provider = PluginManifestV2::new(
        "agistack.agent-runtime",
        "Agent",
        "1.0.0",
        PluginRuntimeKind::Declarative,
    );
    provider.schema_version = "2.1".into();
    provider.runtime.parallel = true;
    provider.provides.push(TARGET.into());
    let batch = |m: &PluginManifestV2| [bundle.clone(), PathBuf::from(package(root, m, &key).spec)];
    provider.dependencies.push(dependency(automations::ID));
    let cycle = pm.provision_missing(&batch(&provider)).await.unwrap_err();
    assert!(cycle.contains("cyclic"), "{cycle}");
    provider.dependencies.clear();
    provider.version = "2.0.0".into();
    assert!(pm
        .provision_missing(&batch(&provider))
        .await
        .unwrap_err()
        .contains(TARGET));
    assert_eq!(pm.patch_revision().unwrap(), revision);
    assert!(pm.manifest_for(&provider.id).is_none());
    provider.version = "1.0.0".into();
    let files = batch(&provider);
    pm.provision_missing(&files).await.unwrap();
    let installed = pm.patch_revision().unwrap();
    pm.provision_missing(&files).await.unwrap();
    assert_eq!(pm.patch_revision().unwrap(), installed);
    assert!(pm.kernel.is_dependency_satisfied(TARGET));
    let preview = pm.inspect_spec(&envelope.spec).await.unwrap();
    assert!(preview.entries_valid, "{preview:?}");
    assert_eq!(preview.dependencies, [TARGET]);
    for id in COMPONENTS {
        assert!(pm.manifest_for(id).is_some());
        assert!(!pm.runtime().plugin_registry().is_active(id));
        assert!(pm.kernel.permissions().plugin_grants(id).is_empty());
    }
}

#[tokio::test]
async fn migrate_disabled_and_active_identity_upgrade_rollback_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let first = COMPONENTS.map(|id| build(root, &key, id, "1.0.0"));
    let [schedules, workflow] = COMPONENTS;
    finish(
        &pm,
        pm.enqueue_install(request(&first[0])).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    let saved = pm.parallel_installation(schedules).unwrap();
    let grants = pm.kernel().permissions().plugin_grants(schedules);

    let pkg = release(root, &key, "1.0.0", [&first[0], &first[1]]);
    let preview = pm.inspect_spec(&pkg.spec).await.unwrap();
    assert!(preview.trusted && preview.entries_valid, "{preview:?}");
    assert!(preview
        .readme_markdown
        .unwrap()
        .contains("installed disabled"));
    assert!(preview.permissions_required.is_empty());
    finish(
        &pm,
        pm.enqueue_install(pkg).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    assert_eq!(pm.parallel_installation(schedules).unwrap(), saved);
    assert_eq!(pm.kernel().permissions().plugin_grants(schedules), grants);
    assert!(pm.runtime().plugin_registry().is_active(schedules));
    assert!(!pm.runtime().plugin_registry().is_active(workflow));
    assert!(pm.kernel().permissions().plugin_grants(workflow).is_empty());
    let ids = [schedules, workflow, automations::ID];
    let before = ids.map(|id| pm.parallel_entry(id).unwrap().0);
    let next = COMPONENTS.map(|id| build(root, &key, id, "1.1.0"));
    let upgrade = release(root, &key, "2.0.0", [&next[0], &next[1]]);
    finish(
        &pm,
        pm.enqueue_install(upgrade).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    let after = ids.map(|id| pm.parallel_entry(id).unwrap());
    assert!(after.iter().all(|(_, revision)| *revision == after[0].1));
    assert!(after
        .iter()
        .zip(&before)
        .all(|((sha, _), prior)| sha != prior));
    finish(
        &pm,
        pm.enqueue_install(request(&first[0])).unwrap(),
        PluginTaskStatus::Failed,
    )
    .await;
    assert_eq!(ids.map(|id| pm.parallel_entry(id).unwrap()), after);
    let rollback = pm.enqueue_rollback(automations::ID, after[0].1).unwrap();
    finish(&pm, rollback, PluginTaskStatus::Done).await;
    assert_eq!(ids.map(|id| pm.parallel_entry(id).unwrap().0), before);
    drop(pm);
    let pm = manager(root);
    pm.bootstrap_all(&[]).await;
    assert_eq!(ids.map(|id| pm.parallel_entry(id).unwrap().0), before);
    assert_eq!(pm.parallel_installation(schedules).unwrap(), saved);
    assert!(pm.runtime().plugin_registry().is_active(schedules));
    assert!(!pm.runtime().plugin_registry().is_active(workflow));
}

#[tokio::test]
async fn second_component_rejected_leaves_no_partial_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let first = build(root, &key, COMPONENTS[0], "1.0.0");
    let mut second = component(COMPONENTS[1], "1.0.0");
    second
        .permissions
        .required
        .push("event:request:agent.command.secret".into());
    let invalid = package(root, &second, &key);
    let pkg = release(root, &key, "1.0.0", [&first, Path::new(&invalid.spec)]);
    assert!(!pm.inspect_spec(&pkg.spec).await.unwrap().entries_valid);
    let revision = pm.patch_revision().unwrap();
    finish(
        &pm,
        pm.enqueue_install(pkg).unwrap(),
        PluginTaskStatus::Failed,
    )
    .await;
    assert_eq!(pm.patch_revision().unwrap(), revision);
    for id in COMPONENTS.into_iter().chain([automations::ID]) {
        assert!(pm.parallel_entry(id).is_none());
        assert!(pm.manifest_for(id).is_none());
        assert!(!pm.runtime().plugin_registry().is_active(id));
    }
}

#[test]
fn release_enforces_component_identity_and_signer_before_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let key = root.join("a.key");
    let other = root.join("b.key");
    agipkg::keygen(&key).unwrap();
    agipkg::keygen(&other).unwrap();
    let [a, b] = COMPONENTS.map(|id| build(root, &key, id, "1.0.0"));
    let forged = build(root, &other, COMPONENTS[1], "1.1.0");
    for (i, second) in [&a, &forged, &b].into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        automations::stage(dir.path(), "1.0.0", &a, second).unwrap();
        let out = root.join(format!("release-{i}.agipkg"));
        agipkg::pack(dir.path(), &out).unwrap();
        if i == 2 {
            let original = fs::read(&out).unwrap();
            assert!(agipkg::sign(&out, &other).is_err());
            assert_eq!(original, fs::read(&out).unwrap());
        } else {
            assert!(agipkg::verify(&fs::read(&out).unwrap(), None).is_err());
        }
    }
}

#[tokio::test]
async fn new_components_start_off_and_detach_without_data_loss() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let [a, b] = COMPONENTS.map(|id| build(root, &key, id, "1.0.0"));
    let pkg = release(root, &key, "1.0.0", [&a, &b]);
    pm.market().enable_local_dir(root).unwrap();
    let query = crate::market::MarketSearchQuery {
        index_id: Some(crate::market::LOCAL_INDEX_ID.into()),
        ..Default::default()
    };
    assert_eq!(pm.search_market(&query).await.total, 3);
    assert!(pm.check_atomic_group_member(automations::ID).is_err());
    assert!(pm.check_atomic_group_member(COMPONENTS[0]).is_ok());
    assert!(pm
        .provision_missing(&[a, PathBuf::from(&pkg.spec)])
        .await
        .is_err());
    assert!(pm.parallel_entry(COMPONENTS[0]).is_none());
    finish(
        &pm,
        pm.enqueue_install(pkg).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    let visible = pm.search_market(&query).await;
    assert_eq!(visible.total, 1);
    assert_eq!(visible.items[0].id, automations::ID);
    for id in COMPONENTS {
        assert!(!pm.runtime().plugin_registry().is_active(id));
        assert!(pm.kernel.permissions().plugin_grants(id).is_empty());
        assert!(pm.enqueue_uninstall(id).is_err());
        assert!(pm.check_atomic_group_member(id).is_err());
        assert_eq!(pm.disk_package_for(id).unwrap().source, automations::SOURCE);
    }
    let id = COMPONENTS[1];
    let history = pm.parallel_installation(id);
    pm.toggle_plugin(id, true, false).await.unwrap();
    assert!(pm.runtime().plugin_registry().is_active(id));
    assert!(!pm.runtime().plugin_registry().is_active(COMPONENTS[0]));
    assert!(pm
        .update_plugin_permissions(id, vec!["event:request:host.service.orchestration".into()])
        .await
        .is_err());
    let grants = pm.kernel.permissions().plugin_grants(id);
    assert!(!grants.is_empty());
    assert!(pm
        .toggle_plugin(automations::ID, false, false)
        .await
        .is_err());
    finish(
        &pm,
        pm.enqueue_uninstall(automations::ID).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    assert!(pm.parallel_entry(automations::ID).is_none());
    assert_eq!(pm.search_market(&query).await.total, 3);
    for component in COMPONENTS {
        assert_eq!(pm.disk_package_for(component).unwrap().source, "local");
        assert!(pm.check_atomic_group_member(component).is_ok());
    }
    assert_eq!(pm.parallel_installation(id), history);
    assert_eq!(pm.kernel.permissions().plugin_grants(id), grants);
    assert!(pm.runtime().plugin_registry().is_active(id));
}

#[tokio::test]
async fn corrupt_selection_cannot_boot_half_an_automation_release() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let [a, b] = COMPONENTS.map(|id| build(root, &key, id, "1.0.0"));
    let pkg = release(root, &key, "1.0.0", [&a, &b]);
    finish(
        &pm,
        pm.enqueue_install(pkg).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    pm.toggle_plugin(COMPONENTS[0], true, false).await.unwrap();
    let broken = pm.disk_package_for(COMPONENTS[1]).unwrap().dir;
    drop(pm);
    fs::write(broken.join("backend/plugin.wasm"), b"corrupt").unwrap();
    let reboot = manager(root);
    reboot.bootstrap_all(&[]).await;
    for id in COMPONENTS.into_iter().chain([automations::ID]) {
        assert!(reboot.manifest_for(id).is_none());
        assert!(!reboot.runtime().plugin_registry().is_active(id));
    }
}

#[tokio::test]
async fn adoption_preserves_a_disabled_workflow_and_its_private_notification_grant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let [schedules, workflow] = COMPONENTS;
    let a = build(root, &key, schedules, "1.0.0");
    let mut m = component(workflow, "1.0.0");
    m.permissions.optional = vec![PERM_UI_NOTIFY.into()];
    m.ui.isolation = Some("sandbox".into());
    m.ui.notifications = Some(agistack_runtime::manifest::PluginNotificationSpec {
        types: vec!["notice".into()],
        actions: vec![],
        reasons: vec![],
        pending_source: None,
    });
    let input = package(root, &m, &key);
    let digest = pm.inspect_spec(&input.spec).await.unwrap().package_sha256;
    let install = pm
        .enqueue_install_with_notifications(input.clone(), digest, None, None, Some(true))
        .unwrap();
    finish(&pm, install, PluginTaskStatus::Done).await;
    pm.toggle_plugin(workflow, false, false).await.unwrap();
    let old = pm.parallel_installation(workflow);
    let envelope = release(root, &key, "1.0.0", [&a, Path::new(&input.spec)]);
    let preview = pm.inspect_spec(&envelope.spec).await.unwrap();
    assert!(preview.entries_valid && preview.readme_markdown.unwrap().contains("stays disabled"));
    finish(
        &pm,
        pm.enqueue_install_at_digest(envelope, preview.package_sha256)
            .unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    assert_eq!(pm.parallel_installation(workflow), old);
    assert!(!pm.runtime().plugin_registry().is_active(workflow));
    pm.toggle_plugin(workflow, true, false).await.unwrap();
    assert!(pm.notifications_granted(workflow));
    assert!(!pm.notifications_granted(schedules));
    pm.update_plugin_permissions(workflow, m.permissions.required)
        .await
        .unwrap();
    assert!(!pm.notifications_granted(workflow));
    assert!(pm.kernel.permissions().plugin_grants(schedules).is_empty());
}

#[test]
fn standalone_wasm_automation_components_verify_without_legacy_service_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let key = root.join("pub.key");
    agipkg::keygen(&key).unwrap();
    let [a, b] = COMPONENTS.map(|id| {
        let mut m = component(id, "1.0.0");
        m.permissions
            .required
            .retain(|cap| !cap.starts_with("event:request:host.service."));
        assert_eq!(
            agistack_runtime::scoped_api::service::service_name(&m).unwrap(),
            None
        );
        let input = package(root, &m, &key);
        let out = root.join(format!("{id}-standalone.agipkg"));
        fs::rename(input.spec, &out).unwrap();
        out
    });
    let pkg = release(root, &key, "1.0.0", [&a, &b]);
    let verified = agipkg::verify(&fs::read(&pkg.spec).unwrap(), None).unwrap();
    assert_eq!(verified.manifest.id, automations::ID);
}

#[tokio::test]
async fn signed_distribution_keeps_the_automation_envelope_and_rejects_divergent_children() {
    let tmp = tempfile::tempdir().unwrap();
    let pm = manager(tmp.path());
    let key = publisher(tmp.path(), &pm);
    let input = tmp.path().join("signed");
    fs::create_dir(&input).unwrap();
    let [schedule, workflow] = COMPONENTS.map(|id| build(&input, &key, id, "1.0.0"));
    let root = release(&input, &key, "1.0.0", [&schedule, &workflow]);
    let archive = fs::read(&root.spec).unwrap();
    let mut others = (0..18)
        .map(|i| format!("acme.other{i}"))
        .collect::<Vec<_>>();
    for &members in agipkg::bundle::GROUPS {
        if members[0] != automations::ID {
            others.extend(members.iter().map(|id| id.to_string()));
        }
    }
    for id in others {
        let manifest = PluginManifestV2::new(&id, &id, "1.0.0", PluginRuntimeKind::Declarative);
        let src = tempfile::tempdir().unwrap();
        fs::write(
            src.path().join("agistack-plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let file = input.join(format!("{id}.agipkg"));
        agipkg::pack(src.path(), &file).unwrap();
        agipkg::sign(&file, &key).unwrap();
    }
    assert_eq!(fs::read_dir(&input).unwrap().count(), 26);
    let path = tmp.path().join("distribution");
    assert_eq!(agipkg::bundle::distribute(&input, &path, &key).unwrap(), 21);
    let expected = path.join("agistack.automations-1.0.0.agipkg");
    assert_eq!(fs::read(&expected).unwrap(), archive);
    let files = fs::read_dir(&path)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(files.len(), 21);
    assert_eq!(
        files
            .iter()
            .filter(|p| p.extension().is_some_and(|ext| ext == "agibundle"))
            .count(),
        2
    );
    pm.provision_missing(&files).await.unwrap();
    assert_eq!(pm.list_plugins().await.len(), 26);
    assert_eq!(pm.packages.read().unwrap().len(), 21);
    let current: serde_json::Value =
        serde_json::from_slice(&fs::read(&pm.ledger_path).unwrap()).unwrap();
    assert_eq!(current["packages"].as_object().unwrap().len(), 21);
    let components = &current["packages"][automations::ID]["components"];
    assert_eq!(components.as_object().unwrap().len(), 3);
    for id in COMPONENTS {
        assert_eq!(components[id]["plugin_id"], id);
        assert_eq!(components[id]["source"], automations::SOURCE);
        assert!(!pm.runtime().plugin_registry().is_active(id));
    }
    let single = tmp.path().join("single");
    fs::create_dir(&single).unwrap();
    fs::copy(root.spec, single.join("root.agipkg")).unwrap();
    let only = tmp.path().join("only");
    assert_eq!(agipkg::bundle::distribute(&single, &only, &key).unwrap(), 1);
    let different = build(tmp.path(), &key, COMPONENTS[0], "2.0.0");
    fs::copy(different, schedule).unwrap();
    let conflict = tmp.path().join("conflict");
    assert!(agipkg::bundle::distribute(&input, &conflict, &key)
        .unwrap_err()
        .contains("different signed bytes"));
    assert!(!conflict.exists());
}

#[tokio::test]
async fn managed_workflow_update_preserves_sibling_activation_and_rollback_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pm = manager(root);
    let key = publisher(root, &pm);
    let [schedules, workflow] = COMPONENTS;
    let a = build(root, &key, schedules, "1.0.0");
    let later = build(root, &key, schedules, "1.1.0");
    let b = build(root, &key, workflow, "1.0.0");
    let b2 = build(root, &key, workflow, "1.2.0");

    // Adopt a standalone component that has already rolled back once.
    for file in [&a, &later] {
        finish(
            &pm,
            pm.enqueue_install(request(file)).unwrap(),
            PluginTaskStatus::Done,
        )
        .await;
    }
    let revision = pm.parallel_release(schedules).await.unwrap().revision;
    let rollback = pm.enqueue_rollback(schedules, revision).unwrap();
    finish(&pm, rollback, PluginTaskStatus::Done).await;
    let saved = pm.parallel_release(schedules).await.unwrap();
    assert_eq!(saved.previous_version.as_deref(), Some("1.1.0"));
    let owner = pm.parallel_installation(schedules);
    let first = release(root, &key, "2.0.0", [&a, &b]);
    finish(
        &pm,
        pm.enqueue_install(first).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    pm.toggle_plugin(workflow, true, false).await.unwrap();
    let before = pm.parallel_release(schedules).await.unwrap();
    assert_eq!(before.artifact, saved.artifact);
    assert_eq!(before.previous_artifact, saved.previous_artifact);
    let activation = pm.kernel().execution_activation(schedules).unwrap();

    let second = release(root, &key, "2.0.1", [&a, &b2]);
    finish(
        &pm,
        pm.enqueue_install(second).unwrap(),
        PluginTaskStatus::Done,
    )
    .await;
    assert_eq!(
        pm.kernel().active_manifest(workflow).unwrap().version,
        "1.2.0"
    );
    assert_eq!(
        pm.kernel().execution_activation(schedules),
        Some(activation)
    );
    assert_eq!(pm.parallel_release(schedules).await.unwrap(), before);
    drop(pm);

    // A sibling's earlier release revision must remain valid at boot.
    let pm = manager(root);
    pm.bootstrap_all(&[]).await;
    assert_eq!(pm.parallel_release(schedules).await.unwrap(), before);
    assert_eq!(
        pm.kernel().active_manifest(workflow).unwrap().version,
        "1.2.0"
    );
    let activation = pm.kernel().execution_activation(schedules).unwrap();
    let revision = pm.parallel_release(automations::ID).await.unwrap().revision;
    let rollback = pm.enqueue_rollback(automations::ID, revision).unwrap();
    finish(&pm, rollback, PluginTaskStatus::Done).await;
    assert_eq!(
        pm.kernel().active_manifest(workflow).unwrap().version,
        "1.0.0"
    );
    assert_eq!(
        pm.kernel().execution_activation(schedules),
        Some(activation)
    );
    assert_eq!(pm.parallel_release(schedules).await.unwrap(), before);
    assert_eq!(pm.parallel_installation(schedules), owner);
}

#[test]
fn automation_envelope_authenticates_presentation_without_widening_authority() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let key = root.join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let [a, b] = COMPONENTS.map(|id| build(root, &key, id, "1.0.0"));
    let original = release(root, &key, "1.0.0", [&a, &b]);
    let envelope = agipkg::verify(&fs::read(original.spec).unwrap(), None).unwrap();
    let mut template = envelope.manifest;
    template.name = "Daily planning".into();
    template.description = "Organize recurring work.".into();
    template.category = "productivity".into();
    let stage = tempfile::tempdir().unwrap();
    let write = |source, claims| {
        automations::stage_with_source(stage.path(), "1.0.1", &a, &b, Some((source, claims)))
    };
    let mut privileged = template.clone();
    privileged.permissions.required.push("ui:notify".into());
    assert!(write(privileged, envelope.contracts.clone()).is_err());
    assert!(write(template.clone(), Default::default()).is_err());
    write(template.clone(), envelope.contracts).unwrap();
    let output = root.join("renamed.agipkg");
    agipkg::pack(stage.path(), &output).unwrap();
    agipkg::sign(&output, &key).unwrap();
    let signed = agipkg::verify(&fs::read(&output).unwrap(), None).unwrap();
    template.version = "1.0.1".into();
    assert_eq!(signed.manifest, template);
    assert!(signed.signer_key_id.is_some());

    // Bypass the source checker and check the host independently.
    let file = stage.path().join("agistack-plugin.json");
    let raw: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    for (index, field) in ["/runtime/parallel", "/compatibility/required_capabilities"]
        .into_iter()
        .enumerate()
    {
        let mut changed = raw.clone();
        *changed.pointer_mut(field).unwrap() = if index == 0 {
            serde_json::json!(false)
        } else {
            serde_json::json!([])
        };
        fs::write(&file, serde_json::to_vec(&changed).unwrap()).unwrap();
        let forged = root.join(format!("forged-{index}.agipkg"));
        agipkg::pack(stage.path(), &forged).unwrap();
        assert!(agipkg::verify(&fs::read(&forged).unwrap(), None).is_err());
    }
}
