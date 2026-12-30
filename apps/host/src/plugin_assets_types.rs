//! Request schema for the `host.plugin_assets` Host EventBus port.
use serde::Deserialize;
use serde_json::Value;

use crate::workspace_fs_ops::{MAX_READ_BYTES, MAX_TREE_DEPTH, MAX_TREE_ENTRIES};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum PluginAssetsRequest {
    ListMounts {
        #[serde(default)]
        kind: Option<String>,
    },
    ListDir {
        mount_id: String,
        #[serde(default)]
        rel_path: String,
    },
    ListTree {
        mount_id: String,
        #[serde(default)]
        rel_path: String,
        #[serde(default = "default_depth")]
        max_depth: usize,
        #[serde(default = "default_entries")]
        max_entries: usize,
    },
    ReadText {
        mount_id: String,
        rel_path: String,
        #[serde(default = "default_max_bytes")]
        max_bytes: usize,
        #[serde(default)]
        truncate: bool,
    },
    RegisterCompatMount {
        owner_plugin: String,
        kind: String,
        dir: String,
    },
    UnregisterCompatMount {
        owner_plugin: String,
        kind: String,
    },
    EphemeralPut {
        namespace: String,
        owner_plugin: String,
        key: String,
        value: Value,
    },
    EphemeralDelete {
        namespace: String,
        owner_plugin: String,
        key: String,
    },
    EphemeralList {
        namespace: String,
    },
    ProviderRegister {
        namespace: String,
        owner_plugin: String,
        provider_id: String,
        #[serde(default)]
        rank: i32,
        list_topic: String,
        load_topic: String,
    },
    ProviderUnregister {
        namespace: String,
        owner_plugin: String,
        provider_id: String,
    },
    ProviderList {
        namespace: String,
    },
    ProviderQuery {
        namespace: String,
        provider_key: String,
        mode: String,
        #[serde(default)]
        payload: Value,
    },
}

fn default_depth() -> usize {
    MAX_TREE_DEPTH
}

fn default_entries() -> usize {
    MAX_TREE_ENTRIES
}

fn default_max_bytes() -> usize {
    MAX_READ_BYTES
}
