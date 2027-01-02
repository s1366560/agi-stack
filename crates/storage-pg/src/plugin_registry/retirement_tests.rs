//! Exercise the same PG CAS transaction used by a remote Cloud task worker.

use super::*;

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_retirement_fences_replicas_reinstalls_and_explicit_deletion() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("test.p{suffix}");
    let first = store
        .plugin_registry(&format!("a_{suffix}"), "cloud", None)
        .unwrap();
    let last = store
        .plugin_registry(&format!("b_{suffix}"), "cloud", None)
        .unwrap();
    let install = |revision, sha: &str| DesiredStateMutation {
        expected_desired_revision: revision,
        upsert_packages: vec![PluginDesiredPackageRecord {
            plugin_id: id.clone(),
            installation_id: format!("id-{revision}"),
            parallel_revision: 1,
            current_archive_sha256: sha.into(),
            current_dir_sha256: sha.into(),
            current_version: "1.0.0".into(),
            previous_archive_sha256: None,
            previous_dir_sha256: None,
            previous_version: None,
            source: "market".into(),
            unavailable_optional_json: json!([]),
            updated_at_ms: 1,
        }],
        ..Default::default()
    };
    let scoped = format!("__host_cfg_scope_{SHA_2}");
    let uninstall = |revision| DesiredStateMutation {
        expected_desired_revision: revision,
        delete_packages: vec![id.clone()],
        delete_rows: vec![id.clone()],
        retire_scoped_keys: Some(vec![scoped.clone()]),
        ..Default::default()
    };
    for reg in [&first, &last] {
        seed_active_artifact(reg, &id, "1.0.0", SHA_1, SHA_1).await;
        reg.commit_desired_mutation(&install(0, SHA_1))
            .await
            .unwrap();
    }
    let write =
        "INSERT INTO plugin_scoped_kv (tenant_id, plugin_id, key, value_json, updated_at_ms)
                  VALUES ($1,$2,'key','{}',0)";
    let secret = "INSERT INTO plugin_encrypted_secrets (record_key,encrypted_value,updated_at_ms)
                  VALUES ($1,'encrypted',0)";
    for tenant in ["default", "other"] {
        sqlx::query(write)
            .bind(tenant)
            .bind(&id)
            .execute(&last.pool)
            .await
            .unwrap();
    }
    for key in [
        format!("tenant:default:plugin:{id}:{scoped}"),
        format!("tenant:other:plugin:{id}:legacy"),
    ] {
        sqlx::query(secret)
            .bind(key)
            .execute(&last.pool)
            .await
            .unwrap();
    }
    let count = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM plugin_encrypted_secrets
             WHERE split_part(record_key, ':', 4)=$1",
        )
        .bind(&id)
        .fetch_one(&last.pool)
    };
    first.commit_desired_mutation(&uninstall(1)).await.unwrap();
    assert_eq!(count().await.unwrap(), 1);
    assert!(first.list_retired_data().await.unwrap().is_empty());
    // While the second project still owns this plugin, reclaiming the
    // first installation must respect that project's signer and data.
    seed_active_artifact(&first, &id, "1.0.0", SHA_2, SHA_2).await;
    for (signer, write_version, expected) in [
        ("other-key", 1, "retained_data_owner_mismatch"),
        ("official-key", 2, "retained_data_incompatible"),
    ] {
        sqlx::query(
            "UPDATE plugin_artifacts
             SET signer_key_id=$3, manifest_json=jsonb_set(manifest_json,'{delivery}',$4)
             WHERE project_id=$1 AND archive_sha256=$2",
        )
        .bind(&first.project_id)
        .bind(SHA_2)
        .bind(signer)
        .bind(json!({"data_read_min":1,"data_read_max":2,"data_write":write_version}))
        .execute(&first.pool)
        .await
        .unwrap();
        let err = first
            .commit_desired_mutation(&install(2, SHA_2))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(expected), "{err}");
    }
    assert!(
        sqlx::query(secret)
            .bind(format!("tenant:default:plugin:{id}:{scoped}"))
            .execute(&last.pool)
            .await
            .is_err(),
        "a lagging sibling must not re-create revoked credentials"
    );
    assert!(matches!(
        last.commit_desired_mutation(&uninstall(0)).await.unwrap(),
        CommitDesiredOutcome::RevisionConflict { .. }
    ));
    assert_eq!(count().await.unwrap(), 1);

    // PostgreSQL TEXT rejects NUL when updating the head after credential
    // revocation. The failed CAS must also roll back the retirement record.
    let mut failure = uninstall(1);
    failure.updated_by = Some("invalid\0actor".into());
    assert!(last.commit_desired_mutation(&failure).await.is_err());
    assert_eq!(count().await.unwrap(), 1);
    assert!(last.list_retired_data().await.unwrap().is_empty());
    assert_eq!(last.get_head().await.unwrap().unwrap().desired_revision, 1);

    let heartbeat = |pod: &str, revision| UpsertReplicaStateInput {
        replica_id: pod.into(),
        boot_id: format!("boot-{pod}"),
        host_version: "1".into(),
        applied_revision: revision,
        applied_trust_generation: 0,
        sync_phase: PluginSyncPhase::Synced,
        plugins_json: json!([]),
        last_error: None,
        last_sync_ms: 0,
        heartbeat_at_ms: 0,
        lease_expires_at_ms: 60_000,
    };
    for pod in ["writer", "peer"] {
        last.upsert_replica_state(&heartbeat(pod, 1)).await.unwrap();
    }
    last.commit_desired_mutation(&uninstall(1)).await.unwrap();
    // The writer has already acknowledged the uninstall, but the live peer
    // still holds the old projection. Neither deletion nor reclaim may pass.
    last.upsert_replica_state(&heartbeat("writer", 2))
        .await
        .unwrap();
    assert_eq!(count().await.unwrap(), 0);
    assert!(sqlx::query(write)
        .bind("late")
        .bind(&id)
        .execute(&last.pool)
        .await
        .is_err());
    assert!(sqlx::query(secret)
        .bind(format!("tenant:other:plugin:{id}:new"))
        .execute(&last.pool)
        .await
        .is_err());
    let retired = last.list_retired_data().await.unwrap().remove(0);
    let generation = retired.generation;
    assert_eq!(retired.counts, None);
    assert!(!last
        .delete_retired_data(&id, &generation, 2, 2)
        .await
        .unwrap());
    assert!(last
        .commit_desired_mutation(&install(2, SHA_1))
        .await
        .is_err());
    last.upsert_replica_state(&heartbeat("peer", 2))
        .await
        .unwrap();
    let mut tx = last.pool.begin().await.unwrap();
    assert!(matches!(
        artifacts::lock_active_artifacts_for_admission(&mut tx, &last.project_id, &[(&id, SHA_1)])
            .await,
        Err(artifacts::ArtifactAdmissionError::NotActive { .. })
    ));
    tx.rollback().await.unwrap();
    // Existing dependent panels on a different replica still pin this code.
    sqlx::query(
        "INSERT INTO client_ui_leases
         (lease_id,project_id,owner_tenant,owner_user,plugin_id,payload_json,expires_at_ms)
         VALUES ('panel',$1,'one','admin','test.parent',$2,9223372036854775807)",
    )
    .bind(&last.project_id)
    .bind(json!({"pins":{(id.clone()):{"artifact":SHA_1}}}))
    .execute(&last.pool)
    .await
    .unwrap();
    assert_eq!(last.list_retired_data().await.unwrap()[0].counts, None);
    assert!(!last
        .delete_retired_data(&id, &generation, 2, 2)
        .await
        .unwrap());
    sqlx::query("DELETE FROM client_ui_leases WHERE project_id=$1 AND lease_id='panel'")
        .bind(&last.project_id)
        .execute(&last.pool)
        .await
        .unwrap();
    assert_eq!(
        last.list_retired_data().await.unwrap()[0].counts,
        Some((2, 2))
    );
    assert!(!first
        .delete_retired_data(&id, &generation, 2, 2)
        .await
        .unwrap());
    assert!(!last
        .delete_retired_data(&id, &generation, 2, 1)
        .await
        .unwrap());
    assert!(first
        .commit_desired_mutation(&install(2, SHA_1))
        .await
        .is_err());
    seed_active_artifact(&last, &id, "1.0.0", SHA_2, SHA_2).await;
    sqlx::query("UPDATE plugin_artifacts SET signer_key_id='other-key' WHERE project_id=$1 AND archive_sha256=$2")
        .bind(&last.project_id).bind(SHA_2).execute(&last.pool).await.unwrap();
    assert!(last
        .commit_desired_mutation(&install(2, SHA_2))
        .await
        .is_err());
    sqlx::query("UPDATE plugin_artifacts SET signer_key_id='official-key',
                manifest_json=jsonb_set(manifest_json,'{delivery}','{\"data_read_min\":2,\"data_read_max\":2,\"data_write\":2}') WHERE project_id=$1 AND archive_sha256=$2")
        .bind(&last.project_id).bind(SHA_2).execute(&last.pool).await.unwrap();
    assert!(last
        .commit_desired_mutation(&install(2, SHA_2))
        .await
        .is_err());
    // A signed market pack may include this ID as a transitive dependency.
    // A retained owner must be restored through the individual install flow.
    let automatic = DesiredStateMutation {
        prevent_retained_reclaim: true,
        ..install(2, SHA_1)
    };
    let refusal = last.commit_desired_mutation(&automatic).await.unwrap_err();
    assert!(refusal.to_string().contains("requires explicit reinstall"));
    assert_eq!(
        last.list_retired_data().await.unwrap()[0].generation,
        generation
    );
    last.commit_desired_mutation(&install(2, SHA_1))
        .await
        .unwrap();
    assert!(last.list_retired_data().await.unwrap().is_empty());
    assert_eq!(
        last.get_desired_snapshot().await.unwrap().unwrap().packages[0].parallel_revision,
        2
    );
    for pod in ["writer", "peer"] {
        last.upsert_replica_state(&heartbeat(pod, 3)).await.unwrap();
    }
    last.commit_desired_mutation(&uninstall(3)).await.unwrap();
    // Invert the acknowledgement order on the next generation.
    last.upsert_replica_state(&heartbeat("peer", 4))
        .await
        .unwrap();
    let pending = last.list_retired_data().await.unwrap().remove(0);
    assert_eq!(pending.counts, None);
    assert!(!last
        .delete_retired_data(&id, &pending.generation, 2, 2)
        .await
        .unwrap());
    last.upsert_replica_state(&heartbeat("writer", 4))
        .await
        .unwrap();
    assert!(!last
        .delete_retired_data(&id, &generation, 2, 2)
        .await
        .unwrap());
    let current = last.list_retired_data().await.unwrap().remove(0);
    assert_ne!(current.generation, generation);
    assert!(last
        .delete_retired_data(&id, &current.generation, 2, 2)
        .await
        .unwrap());
    assert!(last.list_retired_data().await.unwrap().is_empty());
    assert!(sqlx::query(write)
        .bind("late")
        .bind(&id)
        .execute(&last.pool)
        .await
        .is_err());
    first
        .commit_desired_mutation(&install(2, SHA_1))
        .await
        .unwrap();
    // Explicit KV deletion must not resurrect stale release tokens.
    assert_eq!(
        first
            .get_desired_snapshot()
            .await
            .unwrap()
            .unwrap()
            .packages[0]
            .parallel_revision,
        2
    );
    sqlx::query(write)
        .bind("default")
        .bind(&id)
        .execute(&last.pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_retirement_rechecks_writes_waiting_on_namespace_lock() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let id = format!("test.p{}", uuid::Uuid::new_v4().simple());
    let mut tx = store.pool().begin().await.unwrap();
    retirement::lock_namespace(&mut tx, &id).await.unwrap();
    let write = sqlx::query(
        "INSERT INTO plugin_scoped_kv (tenant_id,plugin_id,key,value_json,updated_at_ms)
         VALUES ('active',$1,'example','{}',0)",
    )
    .bind(&id)
    .execute(store.pool());
    tokio::pin!(write);
    assert!(tokio::time::timeout(Duration::from_millis(100), &mut write)
        .await
        .is_err());
    sqlx::query(
        "INSERT INTO plugin_data_retirements
         (plugin_id, project_id, profile_name, version, data_write, desired_revision)
         VALUES ($1, 'isolated', 'cloud', '1.0.0', 1, 1)",
    )
    .bind(&id)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let err = write.await.expect_err("stale replica write accepted");
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("55000")
    );
}

#[tokio::test]
#[ignore = "requires isolated TEST_DATABASE_URL PostgreSQL instance"]
async fn pg_live_retirement_detaches_members_but_cannot_replace_their_slots() {
    let Some(store) = connect_live_store().await else {
        return;
    };
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let reg = store
        .plugin_registry(&format!("group_{suffix}"), "cloud", None)
        .unwrap();
    let parent = format!("test.parent{suffix}");
    let member = format!("test.member{suffix}");
    let mut install = DesiredStateMutation::default();
    for (id, sha, source) in [
        (&parent, SHA_1, "local".into()),
        (&member, SHA_2, format!("component:{parent}")),
    ] {
        seed_active_artifact(&reg, id, "1.0.0", sha, sha).await;
        install.upsert_packages.push(PluginDesiredPackageRecord {
            plugin_id: id.clone(),
            installation_id: format!("inst-{id}"),
            parallel_revision: 1,
            current_archive_sha256: sha.into(),
            current_dir_sha256: sha.into(),
            current_version: "1.0.0".into(),
            previous_archive_sha256: None,
            previous_dir_sha256: None,
            previous_version: None,
            source,
            unavailable_optional_json: json!([]),
            updated_at_ms: 1,
        });
    }
    reg.commit_desired_mutation(&install).await.unwrap();
    let before = reg.get_desired_snapshot().await.unwrap().unwrap();
    let mut detached = install.upsert_packages[1].clone();
    detached.parallel_revision += 1;
    detached.source = "local".into();
    let mut mutation = DesiredStateMutation {
        expected_desired_revision: before.head.desired_revision,
        delete_packages: vec![parent.clone()],
        delete_rows: vec![parent.clone()],
        upsert_packages: vec![detached.clone()],
        retire_scoped_keys: Some(Vec::new()),
        ..Default::default()
    };
    mutation.upsert_packages[0]
        .installation_id
        .push_str("-different");
    assert!(reg.commit_desired_mutation(&mutation).await.is_err());
    assert_eq!(reg.get_desired_snapshot().await.unwrap().unwrap(), before);
    mutation.upsert_packages[0] = detached.clone();
    reg.commit_desired_mutation(&mutation).await.unwrap();
    let after = reg.get_desired_snapshot().await.unwrap().unwrap();
    assert_eq!(
        after.head.desired_revision,
        before.head.desired_revision + 1
    );
    detached.updated_at_ms = after.packages[0].updated_at_ms;
    assert_eq!(after.packages, vec![detached]);
}
