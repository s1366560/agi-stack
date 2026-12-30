//! PostgreSQL 16 volume GC queue fairness and anti-starvation integration tests.

use super::tests::{durable_input, setup_isolated_pg, teardown};

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_volume_gc_queue_prioritizes_fresh_and_rotates_failed_entries_without_starvation() {
    let Some((store, schema)) = setup_isolated_pg().await else {
        return;
    };
    let ws_store = store.workspace_store();

    let create_and_enqueue = |ws_id: &'static str| {
        let ws_store = ws_store.clone();
        async move {
            let created = ws_store
                .create_workspace(durable_input(
                    "tenant-gc",
                    "proj-gc",
                    ws_id,
                    "owner-1",
                    "private",
                ))
                .await
                .expect("create workspace");
            let vol = created.cube_volume_id.expect("auto-generated volume id");
            assert!(ws_store
                .mark_deleting_and_enqueue_volume_gc(
                    "tenant-gc",
                    "proj-gc",
                    ws_id,
                    &vol,
                    "user_delete",
                )
                .await
                .unwrap());
            vol
        }
    };

    let vol1 = create_and_enqueue("ws-gc-1").await;
    let vol2 = create_and_enqueue("ws-gc-2").await;
    let vol3 = create_and_enqueue("ws-gc-3").await;

    // Simulate a small batch cap (limit=2) where the two oldest entries fail deletion.
    let batch1 = ws_store.list_pending_volume_gc(2).await.unwrap();
    assert_eq!(batch1.len(), 2);
    for row in &batch1 {
        assert!(ws_store
            .record_volume_gc_attempt(
                &row.tenant_id,
                &row.project_id,
                &row.workspace_id,
                &row.cube_volume_id,
                Some("provider 500"),
            )
            .await
            .unwrap());
    }

    // Next batch with limit=2 MUST pick the never-attempted 3rd entry FIRST instead of
    // re-fetching the two failing older entries forever.
    let batch2 = ws_store.list_pending_volume_gc(2).await.unwrap();
    assert_eq!(batch2.len(), 2);
    let first_two_ids: std::collections::BTreeSet<&str> =
        batch1.iter().map(|r| r.workspace_id.as_str()).collect();
    assert!(
        !first_two_ids.contains(batch2[0].workspace_id.as_str()),
        "never-attempted volume must sort ahead of failed entries, got {:?}",
        batch2.iter().map(|r| &r.workspace_id).collect::<Vec<_>>()
    );
    assert_eq!(batch2[0].attempt_count, 0);
    assert_eq!(batch2[0].last_attempt_ms, None);

    // Fail the 3rd entry once and fail one of the earlier entries a 2nd time; the lower-attempt
    // entry must sort ahead of the higher-attempt entry even within the same millisecond.
    assert!(ws_store
        .record_volume_gc_attempt(
            &batch2[0].tenant_id,
            &batch2[0].project_id,
            &batch2[0].workspace_id,
            &batch2[0].cube_volume_id,
            Some("provider 500"),
        )
        .await
        .unwrap());
    assert!(ws_store
        .record_volume_gc_attempt(
            &batch1[0].tenant_id,
            &batch1[0].project_id,
            &batch1[0].workspace_id,
            &batch1[0].cube_volume_id,
            Some("provider 500 again"),
        )
        .await
        .unwrap());

    let batch3 = ws_store.list_pending_volume_gc(3).await.unwrap();
    assert_eq!(batch3.len(), 3);
    assert_eq!(
        batch3[2].workspace_id, batch1[0].workspace_id,
        "entry with 2 failed attempts (10s backoff) must sort behind 1-attempt entries (5s backoff)"
    );
    assert_eq!(batch3[2].attempt_count, 2);

    // Clean up all three volumes to verify confirm_volume_deleted works across all rows.
    for (ws_id, vol) in [("ws-gc-1", vol1), ("ws-gc-2", vol2), ("ws-gc-3", vol3)] {
        assert!(ws_store
            .confirm_volume_deleted("tenant-gc", "proj-gc", ws_id, &vol)
            .await
            .unwrap());
    }
    assert!(ws_store
        .list_pending_volume_gc(10)
        .await
        .unwrap()
        .is_empty());

    teardown(&store, &schema).await;
}
