//! The Cloud KV and vault keys are plugin scoped, even across projects.

use std::time::Duration;

use agistack_runtime::ScopedStoragePort;
use agistack_storage_pg::PgStore;
use serde_json::json;
use tokio::time::timeout;

use super::{setup_dual_replica_stores, teardown_schema};

const PLUGIN: &str = "ext.seed_1";
const TENANTS: [&str; 2] = ["tenant-a", "tenant_b"];

async fn write_scoped(store: &PgStore) {
    for tenant in TENANTS {
        store
            .scoped_storage()
            .set_value(tenant, PLUGIN, "state", json!({"value": 1}))
            .await
            .unwrap();
        store
            .secret_store()
            .put(
                &format!("tenant:{tenant}:plugin:{PLUGIN}:slot"),
                "synthetic-envelope",
            )
            .await
            .unwrap();
    }
}

async fn check_scoped(store: &PgStore, has_kv: bool, has_secret: bool) {
    for tenant in TENANTS {
        let value = store
            .scoped_storage()
            .get_value(tenant, PLUGIN, "state")
            .await
            .unwrap();
        let secret = store
            .secret_store()
            .get(&format!("tenant:{tenant}:plugin:{PLUGIN}:slot"))
            .await
            .unwrap();
        assert_eq!(value.is_some(), has_kv, "KV presence");
        assert_eq!(secret.is_some(), has_secret, "vault presence");
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn last_seed_removes_shared_kv_and_preserves_vault_by_default() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let left = a.ui_leases("proj-a");
    assert!(!left.uses_shared_vault());
    let id = left
        .claim_seed_installation(PLUGIN, &"a".repeat(64))
        .await
        .unwrap();
    write_scoped(&a).await;
    left.retire_seed_installation(PLUGIN, &id).await.unwrap();
    check_scoped(&b, false, true).await;
    teardown_schema(&a, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn retirement_serializes_same_plugin_across_projects_only() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    // Advisory locks are database-wide, including across test schemas.
    let left = a.ui_leases(&format!("{schema}-a"));
    let right = b.ui_leases(&format!("{schema}-b"));
    let plugin = "ext.seed_serialization";
    let digest = "a".repeat(64);
    let id = left.claim_seed_installation(plugin, &digest).await.unwrap();
    let (started, entered) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let retirement = tokio::spawn(async move {
        left.retire_seed_installation_with(plugin, &id, move || {
            started.send(()).unwrap();
            tokio::task::block_in_place(|| wait.recv_timeout(Duration::from_secs(10))).unwrap();
            Ok(())
        })
        .await
    });
    timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    timeout(
        Duration::from_secs(3),
        right.claim_seed_installation("ext.other", &digest),
    )
    .await
    .unwrap()
    .unwrap();
    let claim = right.claim_seed_installation(plugin, &digest);
    tokio::pin!(claim);
    let blocked = timeout(Duration::from_millis(300), &mut claim)
        .await
        .is_err();
    release.send(()).unwrap();
    retirement.await.unwrap().unwrap();
    assert!(blocked, "cross-project claim must wait for retirement");
    timeout(Duration::from_secs(5), claim)
        .await
        .unwrap()
        .unwrap();
    teardown_schema(&a, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn only_last_matching_seed_purges_shared_data_and_rolls_back_on_publish_failure() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let left = a.ui_leases("proj-a").with_shared_vault(true);
    let right = b.ui_leases("proj-b").with_shared_vault(true);
    assert!(left.uses_shared_vault());
    let digest = "a".repeat(64);
    let first = left.claim_seed_installation(PLUGIN, &digest).await.unwrap();
    let second = left
        .claim_seed_installation(PLUGIN, &"b".repeat(64))
        .await
        .unwrap();
    write_scoped(&a).await;
    left.retire_seed_installation(PLUGIN, &first).await.unwrap();
    check_scoped(&b, true, true).await;
    let foreign = right
        .claim_seed_installation(PLUGIN, &digest)
        .await
        .unwrap();
    left.retire_seed_installation(PLUGIN, &second)
        .await
        .unwrap();
    check_scoped(&b, true, true).await;
    let failed = right
        .retire_seed_installation_with(PLUGIN, &foreign, || {
            Err(agistack_core::ports::CoreError::Storage(
                "publish failed".into(),
            ))
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(
        right
            .claim_seed_installation(PLUGIN, &digest)
            .await
            .unwrap(),
        foreign
    );
    check_scoped(&a, true, true).await;

    // Keep non-plugin records, similar names and invalid scoped keys intact.
    let preserved = [
        "tenant:t:plugin:ext.seed_10:slot",
        "tenant:t:plugin:extXseed_1:slot",
        "tenant:t:plugin:ext.seedX1:slot",
        "user:t:plugin:ext.seed_1:slot",
        "tenant:t:other:ext.seed_1:slot",
        "tenant::plugin:ext.seed_1:slot",
        "tenant:t:plugin:ext.seed_1",
        "tenant:t:plugin:ext.seed_1:",
        "tenant:t:plugin:ext.seed_1:slot:extra",
        "tenant:t:plugin:ext.seed_1:invalid/slot",
        "tenant:..:plugin:ext.seed_1:slot",
    ];
    for key in preserved {
        a.secret_store()
            .put(key, "synthetic-envelope")
            .await
            .unwrap();
    }
    a.scoped_storage()
        .set_value(TENANTS[0], "ext.seed_10", "state", json!(true))
        .await
        .unwrap();
    right
        .retire_seed_installation(PLUGIN, &foreign)
        .await
        .unwrap();
    check_scoped(&a, false, false).await;
    for key in preserved {
        assert!(a.secret_store().get(key).await.unwrap().is_some());
    }
    assert!(a
        .scoped_storage()
        .get_value(TENANTS[0], "ext.seed_10", "state")
        .await
        .unwrap()
        .is_some());

    // No matching row means no authority to purge, even with zero active seeds.
    write_scoped(&a).await;
    right
        .retire_seed_installation(PLUGIN, &foreign)
        .await
        .unwrap();
    check_scoped(&a, true, true).await;
    let successor = left.claim_seed_installation(PLUGIN, &digest).await.unwrap();
    assert_ne!(first, successor);
    left.retire_seed_installation(PLUGIN, &first).await.unwrap();
    check_scoped(&b, true, true).await;
    teardown_schema(&a, &schema).await;
}
