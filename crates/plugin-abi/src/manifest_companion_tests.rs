use serde_json::{json, Value};

use super::{PluginManifestV2, PluginRuntimeKind};

#[test]
fn native_companion_requires_desktop_parallel_and_desktop_surface() {
    let legacy = PluginManifestV2::new(
        "demo.plain",
        "Plain",
        "1.0.0",
        PluginRuntimeKind::Declarative,
    );
    let legacy_wire = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_wire["ui"].get("native_companion").is_none());

    let valid = json!({
        "schema_version": "2.1",
        "id": "demo.desktop",
        "name": "Desktop Demo",
        "version": "1.0.0",
        "compatibility": { "platforms": ["desktop"] },
        "runtime": {
            "kind": "wasm_module",
            "parallel": true,
            "entry": "backend/plugin.wasm"
        },
        "permissions": { "required": ["desktop:surface"] },
        "ui": {
            "native_companion": {
                "program": "agistack-opensky-ui"
            }
        }
    });
    let manifest: PluginManifestV2 = serde_json::from_value(valid.clone()).unwrap();
    manifest.validate_source().unwrap();
    manifest.validate().unwrap();
    assert_eq!(
        manifest.ui.native_companion.as_ref().unwrap().program,
        "agistack-opensky-ui"
    );

    // Invalid schema version, platforms, parallel, missing desktop:surface, or bad program name must fail.
    for (pointer, value) in [
        ("/schema_version", json!("2.0")),
        ("/compatibility/platforms", json!(["*"])),
        ("/compatibility/platforms", json!(["desktop", "cloud"])),
        ("/compatibility/platforms", json!([])),
        ("/runtime/parallel", json!(false)),
        ("/permissions/required", json!([])),
        ("/ui/native_companion/program", json!("")),
        ("/ui/native_companion/program", json!("../bad")),
        ("/ui/native_companion/program", json!("bad/name")),
        ("/ui/native_companion/program", json!("bad.exe")),
        ("/ui/native_companion/program", json!("a".repeat(97))),
    ] {
        let mut invalid = valid.clone();
        *invalid.pointer_mut(pointer).unwrap() = value.clone();
        let parsed: PluginManifestV2 = serde_json::from_value(invalid).unwrap();
        assert!(parsed.validate().is_err(), "{pointer} = {value}");
    }

    // desktop:surface in optional instead of required must fail.
    let mut optional_only = valid.clone();
    optional_only["permissions"] = json!({ "required": [], "optional": ["desktop:surface"] });
    assert!(serde_json::from_value::<PluginManifestV2>(optional_only)
        .unwrap()
        .validate()
        .is_err());

    // Unknown fields and explicit null/array on native_companion must fail deserialization.
    for bad_companion in [
        json!({ "program": "agistack-opensky-ui", "command": "/bin/sh" }),
        json!({ "program": "agistack-opensky-ui", "url": "https://example.org" }),
        json!({ "program": "agistack-opensky-ui", "program_sha256": "0".repeat(64) }),
        Value::Null,
        json!(["agistack-opensky-ui"]),
    ] {
        let mut bad = valid.clone();
        bad["ui"]["native_companion"] = bad_companion.clone();
        assert!(
            serde_json::from_value::<PluginManifestV2>(bad).is_err(),
            "accepted invalid native_companion: {bad_companion}"
        );
    }

    // Hand-written program_variants in source manifests fail validate_source(), while valid packaged variants pass validate().
    let mut with_variants = valid.clone();
    with_variants["ui"]["native_companion"]["program_variants"] = json!({
        "linux-x86_64": {
            "sha256": "a".repeat(64),
            "size": 1024,
            "chunks": 1
        }
    });
    let packaged: PluginManifestV2 = serde_json::from_value(with_variants).unwrap();
    assert!(packaged.validate_source().is_err());
    packaged.validate().unwrap();
}
