//! Seed installation retirement must retire only the project-scoped seed
//! identity and its pinned UI leases without purging plugin KV or vault rows
//! (which are not project-scoped) and without holding PostgreSQL locks across
//! synchronous local disk publication.

use std::time::Duration;

use agistack_runtime::ScopedStoragePort;
use agistack_storage_pg::{PgStore, PgUiLeaseRow};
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
        assert_eq!(value.is_some(), has_kv, "KV presence for {tenant}");
        assert_eq!(secret.is_some(), has_secret, "vault presence for {tenant}");
    }
}

fn pinned_lease(lease_id: &str, plugin: &str, installation: &str, artifact: &str) -> PgUiLeaseRow {
    PgUiLeaseRow {
        lease_id: lease_id.into(),
        owner_tenant: "tenant-a".into(),
        tenant_id: Some("tenant-a".into()),
        owner_user: "u1".into(),
        plugin_id: plugin.into(),
        payload_json: json!({
            "plugin_id": plugin,
            "pins": { plugin: { "installation": installation, "artifact": artifact } }
        }),
        expires_at_ms: i64::MAX / 2,
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn retiring_last_seed_preserves_kv_and_vault_while_invalidating_seed_and_leases() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let left = a.ui_leases("proj-a");
    let right = b.ui_leases("proj-a");
    assert!(!left.uses_shared_vault());
    let digest = "a".repeat(64);
    let id = left.claim_seed_installation(PLUGIN, &digest).await.unwrap();
    left.upsert(&pinned_lease("lease-1", PLUGIN, &id, &digest))
        .await
        .unwrap();
    write_scoped(&a).await;

    left.retire_seed_installation(PLUGIN, &id).await.unwrap();

    // Seed identity is retired and pinned UI leases are revoked.
    assert!(right.load_all().await.unwrap().is_empty());
    let successor = right
        .claim_seed_installation(PLUGIN, &digest)
        .await
        .unwrap();
    assert_ne!(
        successor, id,
        "retired seed must receive a fresh installation id"
    );

    // Non-project-scoped plugin KV and vault secrets MUST remain intact.
    check_scoped(&b, true, true).await;
    teardown_schema(&a, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires TEST_DATABASE_URL"]
async fn publish_callback_runs_outside_pg_transaction_without_holding_advisory_locks() {
    let Some((a, b, schema)) = setup_dual_replica_stores().await else {
        return;
    };
    let proj_a = format!("{schema}-a");
    let proj_b = format!("{schema}-b");
    let left = a.ui_leases(&proj_a);
    let left_peer = b.ui_leases(&proj_a);
    let right = b.ui_leases(&proj_b);
    let plugin = "ext.seed_no_lock_io";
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

    // Neither cross-project nor same-project PG operations may block while local
    // filesystem publication is in flight.
    timeout(
        Duration::from_secs(2),
        right.claim_seed_installation(plugin, &digest),
    )
    .await
    .expect("cross-project claim must not block on local disk publish")
    .unwrap();
    timeout(
        Duration::from_secs(2),
        left_peer.claim_seed_installation("ext.sibling", &digest),
    )
    .await
    .expect("same-project claim must not block on local disk publish")
    .unwrap();

    release.send(()).unwrap();
    retirement.await.unwrap().unwrap();
    teardown_schema(&a, &schema).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn shared_vault_last_seed_retirement_preserves_kv_and_encrypted_secrets_across_projects() {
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
    let foreign = right
        .claim_seed_installation(PLUGIN, &digest)
        .await
        .unwrap();
    left.upsert(&pinned_lease("left-lease", PLUGIN, &first, &digest))
        .await
        .unwrap();
    right
        .upsert(&pinned_lease("right-lease", PLUGIN, &foreign, &digest))
        .await
        .unwrap();
    write_scoped(&a).await;

    // Retiring proj-a's first seed revokes only proj-a's pinned lease and keeps all KV/vault data.
    left.retire_seed_installation(PLUGIN, &first).await.unwrap();
    assert!(left.load_all().await.unwrap().is_empty());
    assert_eq!(right.load_all().await.unwrap().len(), 1);
    check_scoped(&b, true, true).await;

    // Retiring proj-a's second seed keeps foreign seed and all KV/vault data intact.
    left.retire_seed_installation(PLUGIN, &second)
        .await
        .unwrap();
    check_scoped(&b, true, true).await;

    // Publish failure leaves PG seed identity, leases, KV, and secrets untouched.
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
    assert_eq!(right.load_all().await.unwrap().len(), 1);
    check_scoped(&a, true, true).await;

    // Retiring the LAST remaining seed across all projects STILL preserves plugin_scoped_kv
    // and plugin_encrypted_secrets (including across tenants) while retiring the seed row and lease.
    right
        .retire_seed_installation(PLUGIN, &foreign)
        .await
        .unwrap();
    assert!(right.load_all().await.unwrap().is_empty());
    check_scoped(&a, true, true).await;

    // Re-claiming produces a new installation id; re-retiring an old id is a safe no-op.
    let successor = left.claim_seed_installation(PLUGIN, &digest).await.unwrap();
    assert_ne!(first, successor);
    left.retire_seed_installation(PLUGIN, &first).await.unwrap();
    assert_eq!(
        left.claim_seed_installation(PLUGIN, &digest).await.unwrap(),
        successor
    );
    check_scoped(&b, true, true).await;
    teardown_schema(&a, &schema).await;
}
