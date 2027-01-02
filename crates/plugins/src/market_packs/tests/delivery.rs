//! Use signed archives and an actual release pointer, including failed
//! replacements. Never reuse a running host module or a network index.
use super::*;

fn guest(id: &str, version: &str) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(id, "Guest", version, PluginRuntimeKind::Declarative);
    m.schema_version = "3.0".into();
    m.runtime.parallel = true;
    m.delivery = Some(
        serde_json::from_value(json!({
            "abi_major":3, "data_read_min":1, "data_read_max":2, "data_write":1
        }))
        .unwrap(),
    );
    m
}

async fn deploy(fixture: &Fixture, m: &PluginManifestV2, expected_error: Option<&str>) {
    let pm = &fixture.manager;
    let task = pm
        .enqueue_install(PluginInstallRequest {
            spec: fixture.write(m).display().to_string(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    let result = pm.tasks.wait_for(&task.id, 10000).await.unwrap();
    if let Some(error) = expected_error {
        assert_eq!(result.status, PluginTaskStatus::Failed, "{result:?}");
        assert!(
            result.error.as_deref().unwrap().contains(error),
            "{result:?}"
        );
    } else {
        assert_eq!(result.status, PluginTaskStatus::Done, "{result:?}");
    }
}

#[tokio::test]
async fn signed_releases_require_data_and_protocol_compatibility_even_when_semver_matches() {
    let f = Fixture::new();
    let pm = &f.manager;
    let cap = "capability:notes";
    let mut provider = guest("test.notes", "1.0.0");
    provider.provides.push(cap.into());
    provider
        .delivery
        .as_mut()
        .unwrap()
        .provides
        .insert(cap.into(), 1);
    deploy(&f, &provider, None).await;
    let mut consumer = guest("test.editor", "1.0.0");
    consumer.dependencies =
        serde_json::from_value(json!([{"target":cap,"version_range":"^1.0.0"}])).unwrap();
    consumer
        .delivery
        .as_mut()
        .unwrap()
        .requires
        .insert(cap.into(), 1);
    deploy(&f, &consumer, None).await;
    let before = pm.parallel_entry(&provider.id).unwrap();
    provider.version = "1.1.0".into();
    provider
        .delivery
        .as_mut()
        .unwrap()
        .provides
        .insert(cap.into(), 2);
    deploy(&f, &provider, Some("compatible provider")).await;
    provider
        .delivery
        .as_mut()
        .unwrap()
        .provides
        .insert(cap.into(), 1);
    provider.delivery.as_mut().unwrap().data_write = 2;
    provider.delivery.as_mut().unwrap().data_read_min = 2;
    deploy(&f, &provider, Some("incompatible plugin data")).await;
    assert_eq!(pm.parallel_entry(&provider.id).unwrap(), before);
    provider.delivery.as_mut().unwrap().data_read_min = 1;
    deploy(&f, &provider, None).await;
    let (_, revision) = pm.parallel_entry(&provider.id).unwrap();
    assert!(pm.enqueue_rollback(&provider.id, before.1).is_err());
    let task = pm.enqueue_rollback(&provider.id, revision).unwrap();
    let done = pm.tasks.wait_for(&task.id, 10000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
    assert_eq!(pm.parallel_entry(&provider.id).unwrap().0, before.0);
    assert!(pm.runtime().plugin_registry().is_active(&consumer.id));
}
