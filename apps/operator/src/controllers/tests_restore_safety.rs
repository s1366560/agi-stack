use super::*;

#[tokio::test]
async fn invalid_backup_location_never_copies_manifest_values_into_events() {
    let api = FakeK8sApiPort::new();
    boot_ready_cluster(&api, sample_cluster("v1.0.0"), t0()).await;
    seed_succeeded_backup(&api, "bk-review");
    let jobs = api.all_jobs(TEST_NS);
    let mut backup = api.backup(TEST_NS, "bk-review").unwrap();
    backup.status.as_mut().unwrap().manifest_key =
        Some("other/private-fixture/manifest.json".into());
    api.put_backup(backup);
    let request = api.put_restore(sample_restore_cr("rs-review", "bk-review"));
    reconcile_restore(&request, &api, &ControllerConfig::default(), &t0)
        .await
        .unwrap();
    let status = api.restore(TEST_NS, "rs-review").unwrap().status.unwrap();
    assert_eq!(status.phase, RestorePhase::Failed);
    assert!(status.message.as_deref().unwrap().contains("manifestKey"));
    assert!(!format!("{status:?} {:?}", api.events()).contains("private-fixture"));
    assert_eq!(api.all_jobs(TEST_NS), jobs);
}

async fn validated_fixture(suspend: bool) -> FakeK8sApiPort {
    let api = FakeK8sApiPort::new();
    boot_ready_cluster(&api, sample_cluster("v1.0.0"), t0()).await;
    seed_succeeded_backup(&api, "bk-review");
    let mut request = sample_restore_cr("rs-review", "bk-review");
    request.spec.suspend_cluster_during_restore = suspend;
    let request = api.put_restore(request);
    reconcile_restore(&request, &api, &ControllerConfig::default(), &t0)
        .await
        .unwrap();
    let status = api.restore(TEST_NS, "rs-review").unwrap().status.unwrap();
    api.mark_job_succeeded(
        TEST_NS,
        &status.validation_job_name.unwrap(),
        Some(restore_termination_json(
            "restore-validate",
            true,
            true,
            "validated",
        )),
    );
    api
}

#[tokio::test]
async fn missing_write_jobs_never_replay_or_release_maintenance() {
    for phase in [RestorePhase::Restoring, RestorePhase::PostRestoreMigrate] {
        let api = validated_fixture(true).await;
        let mut request = api.restore(TEST_NS, "rs-review").unwrap();
        let status = request.status.as_mut().unwrap();
        status.phase = phase;
        status.restore_job_name = Some("gone".into());
        if phase == RestorePhase::PostRestoreMigrate {
            status.migration_job_name = Some("gone".into());
        }
        let mut cluster = api.cluster(TEST_NS, TEST_CLUSTER);
        cluster.status.as_mut().unwrap().maintenance_owner = Some("rs-review".into());
        api.put_cluster(cluster);
        let request = api.put_restore(request);
        let decision = reconcile_restore(&request, &api, &ControllerConfig::default(), &t0)
            .await
            .unwrap();
        assert!(api.job(TEST_NS, "gone").is_none());
        assert_eq!(decision, ReconcileDecision::AwaitChange);
        let status = api.restore(TEST_NS, "rs-review").unwrap().status.unwrap();
        assert_eq!(status.phase, RestorePhase::Failed);
        let msg = status.message.unwrap();
        assert!(msg.contains("missing") && msg.contains("Verify") && msg.contains("maintenance"));
        assert_eq!(
            api.cluster(TEST_NS, TEST_CLUSTER)
                .status
                .unwrap()
                .maintenance_owner
                .as_deref(),
            Some("rs-review")
        );
    }
}

#[tokio::test]
async fn online_failure_does_not_claim_a_stop_or_copy_runner_diagnostics() {
    let api = validated_fixture(false).await;
    let request = api.restore(TEST_NS, "rs-review").unwrap();
    reconcile_restore(&request, &api, &ControllerConfig::default(), &t0)
        .await
        .unwrap();
    let request = api.restore(TEST_NS, "rs-review").unwrap();
    let status = request.status.as_ref().unwrap();
    assert_eq!(status.phase, RestorePhase::Restoring);
    let job = status.restore_job_name.as_ref().unwrap();
    api.mark_job_failed(
        TEST_NS,
        job,
        "private-fixture",
        Some(restore_termination_json(
            "restore",
            false,
            false,
            "private-fixture",
        )),
    );
    reconcile_restore(&request, &api, &ControllerConfig::default(), &t0)
        .await
        .unwrap();
    let status = api.restore(TEST_NS, "rs-review").unwrap().status.unwrap();
    assert_eq!(status.phase, RestorePhase::Failed);
    assert!(!format!("{status:?} {:?}", api.events()).contains("private-fixture"));
    let msg = status.message.unwrap();
    assert!(msg.contains("No stop requested") && msg.contains("partial") && msg.contains("Verify"));
    assert!(!msg.contains("quiesced"));
}
