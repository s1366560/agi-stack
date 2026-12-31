//! Multi-replica PostgreSQL integration tests for atomic `PgUiLeaseStore::transact`
//! under project-scoped `pg_advisory_xact_lock`.
//!
//! Run against a live PostgreSQL instance with:
//! `TEST_DATABASE_URL=postgres://... cargo test -p agistack-storage-pg --test multi_replica_ui_leases -- --ignored --test-threads=1`

use agistack_storage_pg::{PgStore, PgUiLeaseRow};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::Executor;
use uuid::Uuid;

#[path = "multi_replica_ui_leases/seed_retirement.rs"]
mod seed_retirement;

async fn setup_dual_replica_stores() -> Option<(PgStore, PgStore, String)> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let schema = format!("agistack_ui_leases_{}", Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect admin pg");
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
        .execute(&admin)
        .await
        .expect("create isolated schema");
    drop(admin);

    let connect = |schema_name: String, url_owned: String| async move {
        let pool = PgPoolOptions::new()
            .max_connections(12)
            .after_connect(move |conn, _meta| {
                let s = schema_name.clone();
                Box::pin(async move {
                    conn.execute(format!("SET search_path TO \"{s}\"").as_str())
                        .await?;
                    Ok(())
                })
            })
            .connect(&url_owned)
            .await
            .expect("connect replica pool");
        PgStore::from_pool(pool)
    };

    let replica_a = connect(schema.clone(), url.clone()).await;
    replica_a.migrate().await.expect("run migrations");
    let replica_b = connect(schema.clone(), url).await;
    Some((replica_a, replica_b, schema))
}

async fn teardown_schema(store: &PgStore, schema: &str) {
    let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
        .execute(store.pool())
        .await;
}

fn make_row(id: &str, expires_at_ms: i64) -> PgUiLeaseRow {
    PgUiLeaseRow {
        lease_id: id.into(),
        owner_tenant: "demo".into(),
        tenant_id: Some("demo".into()),
        owner_user: "usr-1".into(),
        plugin_id: "ext.pinned".into(),
        payload_json: json!({
            "plugin_id": "ext.pinned",
            "expires_at_ms": expires_at_ms,
        }),
        expires_at_ms,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_ui_lease_transactions_serialize_and_prevent_lost_updates_or_resurrection() {
    let Some((replica_a, replica_b, schema)) = setup_dual_replica_stores().await else {
        return;
    };

    // 1. 16 concurrent cross-pool inserts via `transact` must preserve every lease without clobbering.
    let mut handles = Vec::new();
    for idx in 0..16usize {
        let store = if idx % 2 == 0 {
            replica_a.ui_leases("proj-atomic")
        } else {
            replica_b.ui_leases("proj-atomic")
        };
        handles.push(tokio::spawn(async move {
            let lease_id = format!("lease-{idx:02}");
            store
                .transact(move |mut rows| {
                    rows.push(make_row(&lease_id, 10_000 + idx as i64));
                    Ok((Some(rows), ()))
                })
                .await
        }));
    }
    for handle in handles {
        handle.await.expect("task panic").expect("transact insert");
    }

    let leases_a = replica_a.ui_leases("proj-atomic");
    let leases_b = replica_b.ui_leases("proj-atomic");
    let all = leases_b.load_all().await.expect("load all leases");
    assert_eq!(
        all.len(),
        16,
        "all 16 concurrent lease inserts must persist"
    );

    // 2. No-op transaction (`Ok((None, result))`) returns result without mutating rows.
    let count = leases_a
        .transact(|rows| Ok((None, rows.len())))
        .await
        .expect("read-only transact");
    assert_eq!(count, 16);

    // 3. Concurrent delete on pool A and conditional renew on pool B never resurrects deleted lease.
    let del_store = leases_a.clone();
    let ren_store = leases_b.clone();
    let (del_res, ren_res) = tokio::join!(
        async move {
            del_store
                .transact(|mut rows| {
                    rows.retain(|r| r.lease_id != "lease-00");
                    Ok((Some(rows), ()))
                })
                .await
        },
        async move {
            ren_store
                .transact(|mut rows| {
                    if let Some(row) = rows.iter_mut().find(|r| r.lease_id == "lease-00") {
                        row.expires_at_ms = 99_999;
                        Ok((Some(rows), true))
                    } else {
                        Ok((None, false))
                    }
                })
                .await
        }
    );
    del_res.expect("delete transact");
    let _renewed_before_delete = ren_res.expect("renew transact");

    assert!(
        leases_a.get("lease-00", 0).await.unwrap().is_none()
            && leases_b.get("lease-00", 0).await.unwrap().is_none(),
        "deleted lease must not be resurrected regardless of serialization order"
    );
    assert_eq!(leases_a.load_all().await.unwrap().len(), 15);

    teardown_schema(&replica_a, &schema).await;
}

fn pinned_row(id: &str, plugin: &str, installation: &str, digest: &str) -> PgUiLeaseRow {
    let mut row = make_row(id, 10_000);
    row.payload_json["pins"] = json!({
        (plugin): { "artifact": digest, "installation": installation }
    });
    row
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn seed_installations_are_shared_per_project_plugin_and_artifact() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let left = a.ui_leases("proj-a");
    let right = b.ui_leases("proj-a");
    let other = b.ui_leases("proj-b");
    let current = "a".repeat(64);
    let next = "b".repeat(64);
    let plugin = "ext.pinned";
    let ids = futures::future::try_join_all((0..16).map(|i| {
        let store = if i % 2 == 0 { &left } else { &right };
        store.claim_seed_installation(plugin, &current)
    }))
    .await
    .unwrap();
    let id = &ids[0];
    Uuid::parse_str(id.strip_prefix("seed:").unwrap()).unwrap();
    assert!(ids.iter().all(|value| value == id));
    assert!(left.claim_seed_installation(plugin, "bad").await.is_err());
    assert!(left.claim_seed_installation("", &current).await.is_err());
    let foreign = other
        .claim_seed_installation(plugin, &current)
        .await
        .unwrap();
    let different = left.claim_seed_installation(plugin, &next).await.unwrap();
    assert_ne!(id, &foreign);
    assert_ne!(id, &different);
    let root = pinned_row("root", plugin, id, &current);
    let upgraded = pinned_row("new", plugin, id, &next);
    let legacy = pinned_row("old", plugin, "old-local-id", &current);
    let unrelated = pinned_row("sibling", plugin, &different, &next);
    left.replace_all(&[root.clone(), upgraded, legacy.clone(), unrelated.clone()])
        .await
        .unwrap();
    assert!(other.upsert(&root).await.is_err());
    assert!(right
        .upsert(&pinned_row("bad", "ext.other", id, &current))
        .await
        .is_err());
    other
        .upsert(&pinned_row("root", plugin, &foreign, &current))
        .await
        .unwrap();
    right
        .retire_seed_installation("ext.other", id)
        .await
        .unwrap();
    other.retire_seed_installation(plugin, id).await.unwrap();
    assert_eq!(left.load_all().await.unwrap().len(), 4);
    let failure = right
        .retire_seed_installation_with(plugin, id, || {
            Err(agistack_core::ports::CoreError::Storage(
                "local publication failed".into(),
            ))
        })
        .await
        .unwrap_err();
    assert!(failure.to_string().contains("local publication failed"));
    assert_eq!(
        left.claim_seed_installation(plugin, &current)
            .await
            .unwrap(),
        *id
    );
    assert_eq!(left.load_all().await.unwrap().len(), 4);
    assert_eq!(left.get("root", 0).await.unwrap().as_ref(), Some(&root));
    right.retire_seed_installation(plugin, id).await.unwrap();
    assert_eq!(left.load_all().await.unwrap(), [legacy, unrelated]);
    assert!(other.get("root", 0).await.unwrap().is_some());
    let reinstalled = right
        .claim_seed_installation(plugin, &current)
        .await
        .unwrap();
    assert_ne!(&reinstalled, id);
    let mut published = false;
    left.retire_seed_installation_with(plugin, id, || {
        published = true;
        Ok(())
    })
    .await
    .unwrap();
    assert!(published, "retry still publishes its local changes");
    assert_eq!(
        left.claim_seed_installation(plugin, &current)
            .await
            .unwrap(),
        reinstalled
    );
    right
        .upsert(&pinned_row("root", plugin, &reinstalled, &current))
        .await
        .unwrap();
    assert!(left.upsert(&root).await.is_err());
    assert!(left.replace_all(std::slice::from_ref(&root)).await.is_err());
    assert!(left
        .transact(|mut rows| {
            *rows.iter_mut().find(|r| r.lease_id == "root").unwrap() = root.clone();
            Ok((Some(rows), ()))
        })
        .await
        .is_err());
    assert_eq!(right.load_all().await.unwrap().len(), 3);
    assert_eq!(
        right.get("root", 0).await.unwrap().unwrap().payload_json["pins"][plugin]["installation"],
        reinstalled
    );
    teardown_schema(&a, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn seed_retirement_fences_dependent_renewals_and_stale_writers() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let left = a.ui_leases("proj-fence");
    let right = b.ui_leases("proj-fence");
    let root = "ext.pinned";
    let dep = "ext.dependency";
    let digest = "d".repeat(64);
    let root_id = left.claim_seed_installation(root, &digest).await.unwrap();
    let dep_id = right.claim_seed_installation(dep, &digest).await.unwrap();
    assert_ne!(root_id, dep_id);
    let keep = pinned_row("root", root, &root_id, &digest);
    let mut panel = pinned_row("panel", root, &root_id, &digest);
    panel.payload_json["pins"][dep] = json!({"installation": dep_id, "artifact": digest});
    left.replace_all(&[panel.clone(), keep.clone()])
        .await
        .unwrap();

    // Either the renewal wins and is subsequently purged, or the dependent
    // panel has already disappeared when the renewal takes the project lock.
    let (retire, renew, insert) = tokio::join!(
        left.retire_seed_installation(dep, &dep_id),
        right.transact(|mut rows| {
            if let Some(row) = rows.iter_mut().find(|r| r.lease_id == "panel") {
                row.expires_at_ms += 10_000;
                Ok((Some(rows), ()))
            } else {
                Ok((None, ()))
            }
        }),
        right.upsert(&panel)
    );
    retire.unwrap();
    renew.unwrap();
    if let Err(error) = insert {
        assert!(error
            .to_string()
            .contains("inactive UI lease seed installation"));
    }
    assert_eq!(left.load_all().await.unwrap(), [keep]);
    let raw_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM client_ui_leases WHERE project_id = $1")
            .bind(left.project_id())
            .fetch_one(a.pool())
            .await
            .unwrap();
    assert_eq!(raw_count, 1, "retirement must delete the dependent pin");
    assert!(right
        .transact(|mut rows| {
            rows.push(panel.clone());
            Ok((Some(rows), ()))
        })
        .await
        .is_err());

    // Simulate a pre-migration writer replaying an obsolete payload. Updating
    // unrelated rows remains possible, but the old installation cannot renew.
    sqlx::query(
        "UPDATE client_ui_leases SET payload_json = $1
                 WHERE project_id = $2 AND lease_id = 'root'",
    )
    .bind(&panel.payload_json)
    .bind(left.project_id())
    .execute(a.pool())
    .await
    .unwrap();
    assert!(left.get("root", 0).await.unwrap().is_none());
    assert!(right.load_active(0).await.unwrap().is_empty());
    assert!(right.load_all().await.unwrap().is_empty());
    left.transact(|mut rows| {
        assert!(rows.is_empty(), "obsolete rows must not reserve a scope");
        rows.push(make_row("legacy", 20_000));
        Ok((Some(rows), ()))
    })
    .await
    .unwrap();
    assert_eq!(
        right.load_all().await.unwrap(),
        [make_row("legacy", 20_000)]
    );
    assert!(right
        .transact(|mut rows| {
            panel.lease_id = "root".into();
            panel.expires_at_ms += 10_000;
            rows.push(panel);
            Ok((Some(rows), ()))
        })
        .await
        .is_err());
    let stored: i64 = sqlx::query_scalar(
        "SELECT expires_at_ms FROM client_ui_leases WHERE project_id = $1 AND lease_id = 'root'",
    )
    .bind(left.project_id())
    .fetch_one(a.pool())
    .await
    .unwrap();
    assert_eq!(
        stored, 10_000,
        "visibility checks must leave raw data intact"
    );
    teardown_schema(&a, &schema).await;
}
