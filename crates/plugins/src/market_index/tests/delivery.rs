use super::*;

#[tokio::test]
async fn independently_signed_v3_releases_never_reach_older_clients() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stage = root.join("stage");
    fs::create_dir(&stage).unwrap();
    let key = root.join("publisher.key");
    crate::agipkg::keygen(&key).unwrap();
    let input = root.join("sources.yaml");
    let v1 = root.join("market/index.json");
    let v2 = root.join("market/v2/index.json");
    let v3 = root.join("market/v3/index.json");
    let policy = root.join("policy.json");
    let mut sources = vec![];
    let mut hidden = vec![];
    for version in ["1.0.0", "1.1.0", "2.0.0"] {
        let mut manifest = PluginManifestV2::new(
            "acme.test",
            "Test",
            version,
            agistack_runtime::PluginRuntimeKind::Declarative,
        );
        manifest.schema_version = "2.1".into();
        manifest.runtime.parallel = true;
        if version == "2.0.0" {
            manifest.schema_version = "3.0".into();
            manifest.delivery = Some(
                serde_json::from_value(
                    json!({"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1}),
                )
                .unwrap(),
            );
        }
        fs::write(
            stage.join("agistack-plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let name = format!("acme.test-{version}.agipkg");
        let path = root.join(&name);
        crate::agipkg::pack(&stage, &path).unwrap();
        crate::agipkg::sign(&path, &key).unwrap();
        sources.push(
            json!({"kind":"package","path":name,"url":format!("https://example.org/{name}")}),
        );
        hidden.push(json!({"plugin_id":"acme.test","version":version,"state":"withdrawn","archive_sha256":sha256_hex(&fs::read(&path).unwrap()),"reason":"sunset"}));
    }
    fs::write(&input, json!({"sources":sources}).to_string()).unwrap();
    let opts = IndexGenOptions {
        sign_key: Some(key),
        v2_output: Some(v2.clone()),
        ..Default::default()
    };
    assert!(generate_market_index_with_options(&input, &v1, &opts)
        .await
        .is_err());
    generate_market_catalogs(&input, &v1, &opts, Some(&v3), None)
        .await
        .unwrap();
    for path in [&v1, &v2, &v3] {
        assert!(verify_market_index(path, None)
            .unwrap()
            .signer_key_id
            .is_some());
        let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let item = &doc["packages"][0];
        if path == &v3 {
            assert_eq!(item["version"], "2.0.0");
            assert_eq!(item["versions"][0]["delivery"]["abi_major"], 3);
            assert_eq!(item["versions"].as_array().unwrap().len(), 3);
        } else {
            assert_eq!(item["version"], "1.1.0");
            assert_eq!(item["versions"].as_array().unwrap().len(), 2);
        }
    }
    let caps = root.join("caps.json");
    fs::write(
        &caps,
        json!({"schema_version":1,"legacy_v1_caps":{"acme.test":"1.0.0"}}).to_string(),
    )
    .unwrap();
    let opts = IndexGenOptions {
        compatibility_policy: Some(caps),
        ..opts
    };
    fs::write(
        &policy,
        json!({"schema_version":1,"releases":[hidden[0]]}).to_string(),
    )
    .unwrap();
    generate_market_catalogs(&input, &v1, &opts, Some(&v3), Some(&policy))
        .await
        .unwrap();
    assert_eq!(verify_market_index(&v1, None).unwrap().package_count, 0);
    assert_eq!(verify_market_index(&v2, None).unwrap().package_count, 1);
    fs::write(
        &policy,
        json!({"schema_version":1,"releases":hidden}).to_string(),
    )
    .unwrap();
    generate_market_catalogs(&input, &v1, &opts, Some(&v3), Some(&policy))
        .await
        .unwrap();
    for path in [&v1, &v2, &v3] {
        assert_eq!(verify_market_index(path, None).unwrap().package_count, 0);
    }
}
