use crate::cluster_backend::ClusterDesiredSnapshot;
use crate::config::patch::{PluginPatchOverride, ProfilePatchFile};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) fn build_patch_from_snapshot(snap: &ClusterDesiredSnapshot) -> ProfilePatchFile {
    let bundles: Vec<Value> = snap
        .head
        .bundles_json
        .as_array()
        .cloned()
        .unwrap_or_default();
    let cascade_disabled_dependents: BTreeMap<String, Vec<String>> =
        serde_json::from_value(snap.head.cascade_disabled_json.clone()).unwrap_or_default();
    let mut plugins = BTreeMap::new();
    for row in &snap.rows {
        let is_inserted = row.row_id != row.plugin_id;
        let grants: Option<Vec<String>> = row
            .granted_permissions_json
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let config = match &row.config_json {
            Value::Object(map) if map.is_empty() => None,
            Value::Null => None,
            other => Some(other.clone()),
        };
        plugins.insert(
            row.row_id.clone(),
            PluginPatchOverride {
                enabled: Some(row.enabled),
                config,
                config_revision: Some(row.config_revision.max(1) as u64),
                granted_permissions: grants,
                source: if is_inserted
                    && row.source == crate::cluster_backend::ClusterRowSource::Installed
                {
                    Some("installed".into())
                } else {
                    None
                },
                plugin_id: is_inserted.then(|| row.plugin_id.clone()),
                op: is_inserted.then(|| "insert".into()),
                instance_key: row.instance_key.clone(),
                extensions: BTreeMap::new(),
            },
        );
    }
    ProfilePatchFile {
        version: 2,
        revision: snap.head.desired_revision.max(0) as u64,
        bundles,
        plugins,
        cascade_disabled_dependents,
        extensions: BTreeMap::new(),
    }
}
