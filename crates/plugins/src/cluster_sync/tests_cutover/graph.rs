use super::*;
use crate::cluster_backend::{ClusterDesiredMutation, PluginClusterStateStore};

#[tokio::test]
async fn disabling_or_removing_a_required_provider_must_leave_the_snapshot_untouched() {
    let replicas = Replicas::standalone();
    Box::pin(replicas.install()).await;
    let Replicas {
        writer, peer, old, ..
    } = &replicas;
    let id = &old.id;
    let initial = writer.cluster_load_snapshot().await.unwrap();
    let consumer = peer.kernel().execution_activation(CONSUMER);
    let error = Box::pin(writer.cluster_toggle_plugin(id, false, false, None))
        .await
        .unwrap_err();
    assert!(error.contains(CONSUMER), "{error}");
    let change = crate::manager::PluginRowChange {
        row_id: id.clone(),
        enabled: Some(false),
        ..Default::default()
    };
    let error = Box::pin(
        writer.cluster_apply_profile_patch(vec![change], initial.head.desired_revision as u64),
    )
    .await
    .unwrap_err();
    assert!(error.contains(CONSUMER), "{error}");
    let task = writer.enqueue_uninstall_cluster(id, None).await.unwrap();
    assert!(Box::pin(writer.run_cluster_task_once()).await.unwrap());
    let result = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed, "{result:?}");
    assert!(result.error.as_deref().unwrap().contains(CONSUMER));
    let after = writer.cluster_load_snapshot().await.unwrap();
    assert_eq!(initial.head.desired_revision, after.head.desired_revision);
    assert_eq!(initial.packages, after.packages);
    assert_eq!(initial.rows, after.rows);
    reconcile(peer).await.unwrap();
    assert_eq!(peer.kernel().execution_activation(CONSUMER), consumer);
    for enable in [false, true] {
        Box::pin(writer.cluster_toggle_plugin(id, enable, true, None))
            .await
            .unwrap();
        reconcile(peer).await.unwrap();
        for pm in [writer, peer] {
            assert_eq!(pm.kernel().execution_activation(CONSUMER).is_some(), enable);
            assert_eq!(pm.kernel().execution_activation(id).is_some(), enable);
        }
    }
}

#[tokio::test]
async fn lagging_peer_stages_new_provider_and_config_before_consumer_replacement() {
    let replicas = Replicas::standalone();
    let mut dependency = Box::pin(replicas.install()).await;
    let Replicas {
        writer,
        peer,
        old,
        state,
        dir,
        key,
        ..
    } = &replicas;
    let kernel = peer.kernel();
    let consumer = kernel.execution_activation(CONSUMER);
    let old_activation = kernel.execution_activation(&old.id);
    let call = kernel
        .events()
        .bind_execution(
            kernel.scope(),
            &agistack_runtime::PrincipalContext::local_desktop(),
        )
        .unwrap();

    let initial = writer.cluster_load_snapshot().await.unwrap();
    let mut row = initial
        .rows
        .into_iter()
        .find(|r| r.row_id == old.id)
        .unwrap();
    row.config_revision += 1;
    row.config_json = json!({"limit":3});
    state
        .commit_desired_mutation(&ClusterDesiredMutation {
            expected_desired_revision: initial.head.desired_revision,
            upsert_rows: vec![row],
            ..Default::default()
        })
        .await
        .unwrap();
    reconcile(writer).await.unwrap();

    dependency.id = INDEPENDENT.into();
    dependency.dependencies.clear();
    let path = sign_test_manifest(dir.path(), &dependency, "independent", key);
    let add = writer
        .enqueue_install_cluster(install_req(path.display().to_string()), Default::default())
        .await
        .unwrap();
    run(writer, &add.id).await;
    let mut next = old.clone();
    next.version = "1.0.1".into();
    next.dependencies
        .push(serde_json::from_value(json!({"target":INDEPENDENT,"optional":false})).unwrap());
    Box::pin(replicas.update(&next)).await;
    reconcile(peer).await.unwrap();
    assert_eq!(kernel.active_manifest(&old.id).unwrap(), next);
    assert_eq!(kernel.active_manifest(INDEPENDENT).unwrap(), dependency);
    assert_eq!(kernel.execution_activation(CONSUMER), consumer);
    assert_eq!(
        call.run(async { kernel.execution_activation(&old.id) })
            .await,
        old_activation
    );
    assert_eq!(writer.patch_revision(), peer.patch_revision());
}

#[tokio::test]
async fn a_verified_legacy_envelope_is_expanded_once_even_with_concurrent_boot() {
    Box::pin(legacy_envelope(false)).await;
}

#[tokio::test]
async fn concurrent_boot_preserves_independent_members_of_a_legacy_envelope() {
    Box::pin(legacy_envelope(true)).await;
}

async fn legacy_envelope(mixed: bool) {
    use crate::agipkg::automations::{self, COMPONENTS, SOURCE};
    use crate::cluster_sync::install_review::Expected;
    let replicas = Replicas::standalone();
    let Replicas {
        writer,
        peer,
        state,
        key,
        dir,
        ..
    } = &replicas;
    let root = dir.path();
    let publisher = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    writer
        .add_trusted_publisher_cluster(&publisher, None)
        .await
        .unwrap();

    let files = COMPONENTS.map(|id| {
        let mut m = paired_manifest("event:request:host.task");
        m.id = id.into();
        let out = root.join(format!("{id}.agipkg"));
        std::fs::rename(package(root, &m, key).spec, &out).unwrap();
        out
    });
    let stage = tempfile::tempdir().unwrap();
    automations::stage(stage.path(), "1.0.0", &files[0], &files[1]).unwrap();
    let file = root.join("automation.agipkg");
    agipkg::pack(stage.path(), &file).unwrap();
    agipkg::sign(&file, key).unwrap();

    let head = writer.cluster_load_snapshot().await.unwrap().head;
    let parent = writer
        .verify_cluster_bytes(
            std::fs::read(file).unwrap(),
            "local".into(),
            Expected::Unpinned,
            head.trust_generation,
        )
        .await
        .unwrap();
    let rt = writer.cluster_runtime().unwrap();
    let generation = writer
        .reserve_and_upload_artifact(&parent, &rt)
        .await
        .unwrap()
        .unwrap();
    let row = parent.desired(None).unwrap();
    let mut seed = ClusterDesiredMutation {
        expected_desired_revision: head.desired_revision,
        activate_artifacts: vec![generation],
        upsert_packages: vec![row.clone()],
        upsert_rows: vec![parent.initial_row()],
        ..Default::default()
    };
    if mixed {
        // A standalone install of just one of the two members, even if its
        // archive is byte-identical, must not be taken over by the envelope.
        let independent = writer
            .verify_cluster_bytes(
                std::fs::read(&files[0]).unwrap(),
                "local:standalone".into(),
                Expected::Unpinned,
                head.trust_generation,
            )
            .await
            .unwrap();
        seed.activate_artifacts.extend(
            writer
                .reserve_and_upload_artifact(&independent, &rt)
                .await
                .unwrap(),
        );
        seed.upsert_packages
            .push(independent.desired(None).unwrap());
        let mut standalone = independent.initial_row();
        standalone.enabled = false;
        standalone.config_revision = 73;
        seed.upsert_rows.push(standalone);
    }
    state.commit_desired_mutation(&seed).await.unwrap();
    let (a, b) = tokio::join!(reconcile(writer), reconcile(peer));
    assert_eq!(a.unwrap().applied_revision, head.desired_revision + 2);
    assert_eq!(b.unwrap().applied_revision, head.desired_revision + 2);
    let snapshot = writer.cluster_load_snapshot().await.unwrap();
    if mixed {
        assert_eq!(snapshot.packages.len(), 2);
        assert!(snapshot.packages.contains(&seed.upsert_packages[1]));
        assert!(snapshot.rows.contains(&seed.upsert_rows[1]));
        let outer = snapshot
            .packages
            .iter()
            .find(|p| p.plugin_id == automations::ID)
            .unwrap();
        assert_eq!(outer.source, "detached:legacy:local");
        assert_eq!(outer.installation_id, row.installation_id);
        assert_eq!(outer.parallel_revision, row.parallel_revision + 1);
        assert_eq!(outer.current_archive_sha256, row.current_archive_sha256);
        // Removing only the detached envelope must leave even a dormant
        // independent member untouched on both replicas.
        let task = writer
            .enqueue_uninstall_cluster(automations::ID, None)
            .await
            .unwrap();
        assert!(Box::pin(writer.run_cluster_task_once()).await.unwrap());
        let result = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
        assert_eq!(result.status, PluginTaskStatus::Done, "{result:?}");
        for replica in [writer, peer] {
            reconcile(replica).await.unwrap();
            let remaining = replica.cluster_load_snapshot().await.unwrap();
            assert_eq!(remaining.packages, seed.upsert_packages[1..]);
            assert!(remaining.rows.contains(&seed.upsert_rows[1]));
        }
        return;
    }
    assert_eq!(snapshot.packages.len(), 3);
    assert!(snapshot.packages.contains(&row));
    for (id, file) in COMPONENTS.into_iter().zip(files) {
        let child = snapshot
            .packages
            .iter()
            .find(|p| p.plugin_id == id)
            .unwrap();
        assert_eq!(child.source, SOURCE);
        assert_eq!(
            child.current_archive_sha256,
            agipkg::sha256(&std::fs::read(file).unwrap())
        );
        assert!(
            !snapshot
                .rows
                .iter()
                .find(|r| r.row_id == id)
                .unwrap()
                .enabled
        );
    }
}

struct SessionPins(bool);

#[async_trait::async_trait]
impl agistack_runtime::SessionArtifactPort for SessionPins {
    async fn pinned(
        &self,
        _: &str,
        _: &agistack_runtime::PrincipalContext,
        _: &str,
    ) -> RuntimeResult<(String, Option<String>)> {
        unreachable!()
    }
    async fn in_use(&self, _: &str, _: &str) -> RuntimeResult<bool> {
        Ok(self.0)
    }
}

#[tokio::test]
async fn reject_changed_session_pair_before_commit_and_quarantine_an_unused_legacy_slot() {
    use crate::cluster_sync::install_review::Expected;
    let mut replicas = Replicas::standalone();
    replicas.old = paired_manifest("event:request:host.session.document");
    Box::pin(replicas.install()).await;
    let Replicas {
        writer,
        peer,
        old,
        state,
        dir,
        key,
        ..
    } = &replicas;
    writer
        .kernel()
        .set_session_artifacts(Arc::new(SessionPins(true)))
        .unwrap();
    peer.kernel()
        .set_session_artifacts(Arc::new(SessionPins(false)))
        .unwrap();
    let initial = writer.cluster_load_snapshot().await.unwrap();
    let mut candidate = old.clone();
    candidate.version = "1.0.1".into();
    candidate
        .dependencies
        .push(serde_json::from_value(json!({"target":"test.other","optional":true})).unwrap());
    let req = package(dir.path(), &candidate, key);
    let bytes = std::fs::read(&req.spec).unwrap();
    let task = writer
        .enqueue_install_cluster(req, Default::default())
        .await
        .unwrap();
    assert!(Box::pin(writer.run_cluster_task_once()).await.unwrap());
    let result = writer.get_task_cluster(&task.id).await.unwrap().unwrap();
    assert_eq!(result.status, PluginTaskStatus::Failed, "{result:?}");
    assert!(
        result
            .error
            .as_deref()
            .unwrap()
            .contains("session releases must share"),
        "{result:?}"
    );
    let after = writer.cluster_load_snapshot().await.unwrap();
    assert_eq!(after.head.desired_revision, initial.head.desired_revision);
    assert_eq!(after.packages, initial.packages);

    // Simulate an old writer having rolled back to this current version but
    // retaining an incompatible previous document handler.
    let rt = writer.cluster_runtime().unwrap();
    let payload = writer
        .verify_cluster_bytes(
            bytes,
            "local".into(),
            Expected::Unpinned,
            initial.head.trust_generation,
        )
        .await
        .unwrap();
    let generation = writer
        .reserve_and_upload_artifact(&payload, &rt)
        .await
        .unwrap()
        .unwrap();
    let mut slot = initial
        .packages
        .into_iter()
        .find(|p| p.plugin_id == old.id)
        .unwrap();
    slot.previous_dir_sha256 = Some(payload.dir_sha256);
    slot.previous_archive_sha256 = Some(payload.archive_sha256);
    slot.previous_version = Some(candidate.version);
    slot.parallel_revision += 2;
    state
        .commit_desired_mutation(&ClusterDesiredMutation {
            expected_desired_revision: initial.head.desired_revision,
            upsert_packages: vec![slot.clone()],
            activate_artifacts: vec![generation],
            ..Default::default()
        })
        .await
        .unwrap();
    let error = reconcile(writer).await.unwrap_err();
    assert!(error.contains("parallel_slots_busy"), "{error}");
    // Recreate a fresh replica without the existing activation or bytes.
    let kernel = HostKernel::new("cloud");
    kernel
        .set_session_artifacts(Arc::new(SessionPins(false)))
        .unwrap();
    let fresh = PluginManager::new(
        "cloud",
        &dir.path().join("fresh"),
        kernel,
        Arc::new(WasmtimePtcRuntime::new()),
    );
    attach_backend(
        &fresh,
        "fresh",
        state.clone(),
        replicas.blobs.clone(),
        MockSyncBroker::new(),
    );
    for replica in [peer, &fresh] {
        let ready = reconcile(replica).await.unwrap();
        assert!(!ready.degraded);
        assert_eq!(&replica.kernel().active_manifest(&old.id).unwrap(), old);
        assert!(replica
            .parallel_package(&old.id, slot.previous_dir_sha256.as_ref().unwrap())
            .is_none());
    }
}

#[test]
fn rollback_must_only_remove_an_authenticated_literal_registration_to_skip_draining() {
    use crate::cluster_sync::delivery::removes_only_registration;
    let prior = paired_manifest("event:request:host.task");
    let mut extended = prior.clone();
    extended.version = "1.0.1".into();
    extended.routes.push(
        serde_json::from_value(json!({
            "method":"POST", "path":"/notes/export", "auth":"required",
            "permission":"demo.notes:write"
        }))
        .unwrap(),
    );
    extended
        .permissions
        .required
        .push("route:register:/notes/export".into());
    let unchanged = |candidate: &PluginManifestV2| {
        removes_only_registration(
            candidate,
            &prior,
            &candidate.permissions.required,
            &prior.permissions.required,
        )
    };
    assert!(unchanged(&extended));
    let mut public = extended.clone();
    public.routes.last_mut().unwrap().auth = agistack_runtime::RouteAuthMode::Public;
    assert!(!unchanged(&public));
    let mut wildcard = extended.clone();
    wildcard.routes.last_mut().unwrap().path = "/notes/*".into();
    *wildcard.permissions.required.last_mut().unwrap() = "route:register:/notes/*".into();
    assert!(!unchanged(&wildcard));
    for grant in [
        "event:request:notes",
        "llm:use",
        "event:request:host.service.notes",
    ] {
        let mut live = extended.permissions.required.clone();
        live.push(grant.into());
        assert!(!removes_only_registration(
            &extended,
            &prior,
            &live,
            &prior.permissions.required
        ));
    }
}

async fn session_replicas() -> Replicas {
    let mut replicas = Replicas::standalone();
    replicas.old = paired_manifest("event:request:host.session.document");
    Box::pin(replicas.install()).await;
    for pm in [&replicas.writer, &replicas.peer] {
        pm.kernel()
            .set_session_artifacts(Arc::new(SessionPins(false)))
            .unwrap();
    }
    replicas
}

// Observe the lock attempt itself, independent of the speed of archive
// verification. No other task in this fixture uses the local mutex.
async fn wait_for_contention(pm: &PluginManager, pending: &mut (impl std::future::Future + Unpin)) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            assert!(futures::poll!(&mut *pending).is_pending());
            if pm.config_serial.try_lock().is_err() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cluster operation did not reach the profile lock");
}

#[tokio::test]
async fn replica_waits_for_document_commit_before_applying_the_next_signed_pair() {
    let replicas = session_replicas().await;
    let peer = &replicas.peer;
    let id = &replicas.old.id;
    let old = peer.parallel_entry(id).unwrap();
    let commit = peer.session_write_guard(id, &old.0).await.unwrap();
    // Interactive management remains fail-fast.
    assert!(peer.lock_profile().await.is_err());
    let mut next = replicas.old.clone();
    next.version = "1.0.1".into();
    let writer = &replicas.writer;
    let write = writer.session_write_guard(id, &old.0).await.unwrap();
    let mut update = Box::pin(replicas.update(&next));
    wait_for_contention(writer, &mut update).await;
    assert_eq!(writer.parallel_entry(id).unwrap(), old);
    drop(write);
    update.await;
    let mut pending = reconcile(peer);
    wait_for_contention(peer, &mut pending).await;
    let waiting = peer.cluster_readiness().unwrap();
    assert!(!waiting.degraded);
    assert!(waiting.applied_revision < waiting.desired_revision);
    assert_eq!(peer.parallel_entry(id).unwrap(), old);
    drop(commit);
    let ready = pending.await.unwrap();
    assert!(!ready.degraded);
    assert_eq!(ready.applied_revision, waiting.desired_revision);
    assert_eq!(peer.kernel().active_manifest(id).unwrap(), next);
    assert_eq!(
        peer.release_view(id).unwrap().previous_artifact,
        Some(old.0)
    );
}

#[tokio::test]
async fn periodic_sync_cancels_cleanly_and_reports_persistent_document_contention() {
    let replicas = session_replicas().await;
    let peer = &replicas.peer;
    let id = &replicas.old.id;
    let old = peer.parallel_entry(id).unwrap();
    let commit = peer.session_write_guard(id, &old.0).await.unwrap();
    let mut pending = reconcile(peer);
    wait_for_contention(peer, &mut pending).await;
    drop(pending);
    assert!(peer.config_serial.try_lock().is_ok());
    assert!(!peer.cluster_readiness().unwrap().degraded);
    let failure = tokio::time::timeout(Duration::from_secs(10), reconcile(peer))
        .await
        .expect("profile lock wait must be bounded")
        .unwrap_err();
    assert_eq!(failure, "plugin_manager/revision_conflict");
    assert!(peer.cluster_readiness().unwrap().degraded);
    assert_eq!(peer.parallel_entry(id).unwrap(), old);
    drop(commit);
    assert!(!reconcile(peer).await.unwrap().degraded);
}
