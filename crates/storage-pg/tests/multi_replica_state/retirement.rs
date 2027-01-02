use super::*;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn coordinated_retirement_purges_exact_plugin_through_runtime_port() {
    use agistack_runtime::ScopedStoragePort;
    use std::sync::Arc;

    let (a, b, schema) = setup_dual_replica_stores()
        .await
        .expect("TEST_DATABASE_URL required");
    let port: Arc<dyn ScopedStoragePort> = Arc::new(a.scoped_storage());
    assert!(port.requires_cluster_retirement());
    let peer = b.scoped_storage();
    for (tenant, id) in [
        ("one", "demo.kv"),
        ("two", "demo.kv"),
        ("one", "demo.kv.other"),
    ] {
        peer.set_value(tenant, id, "key", json!(id)).await.unwrap();
    }
    assert_eq!(port.plugin_data_counts("demo.kv").await.unwrap(), (2, 2));
    assert_eq!(port.purge_plugin("demo.kv").await.unwrap(), 2);
    assert_eq!(port.plugin_data_counts("demo.kv").await.unwrap(), (0, 0));
    assert_eq!(port.purge_plugin("demo.kv").await.unwrap(), 0);
    assert!(peer
        .get_value("one", "demo.kv", "key")
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        peer.get_value("one", "demo.kv.other", "key").await.unwrap(),
        Some(json!("demo.kv.other"))
    );
    teardown_schema(&a, &schema).await;
}
