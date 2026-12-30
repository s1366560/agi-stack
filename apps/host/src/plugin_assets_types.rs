//! Request schema and state types for the `host.plugin_assets` Host EventBus port.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use agistack_runtime::{EventEnvelope, PluginAssetKind, PrincipalContext, RuntimeError};
use serde::Deserialize;
use serde_json::Value;

use crate::workspace_fs_ops::{MAX_READ_BYTES, MAX_TREE_DEPTH, MAX_TREE_ENTRIES};

pub(super) const CAP_PLUGIN_ASSETS: &str = "event:request:host.plugin_assets";

#[derive(Clone)]
pub(super) struct MountEntry {
    pub(super) mount_id: String,
    pub(super) owner_plugin: String,
    pub(super) activation_id: u64,
    pub(super) kind: PluginAssetKind,
    pub(super) canonical_dir: PathBuf,
    pub(super) compat: bool,
    pub(super) registry_plugin: Option<String>,
}

#[derive(Clone)]
pub(super) struct EphemeralEntry {
    pub(super) owner_plugin: String,
    pub(super) activation_id: u64,
    pub(super) key: String,
    pub(super) value: Value,
}

#[derive(Clone)]
pub(super) struct ProviderEntry {
    pub(super) owner_plugin: String,
    pub(super) activation_id: u64,
    pub(super) provider_id: String,
    pub(super) rank: i32,
    pub(super) order: u64,
    pub(super) list_topic: String,
    pub(super) load_topic: String,
}

#[derive(Default)]
pub(super) struct AssetsState {
    pub(super) mounts: BTreeMap<String, MountEntry>,
    pub(super) ephemeral: BTreeMap<(String, String, String), EphemeralEntry>,
    pub(super) providers: BTreeMap<(String, String, String), ProviderEntry>,
    pub(super) registered_activations: BTreeSet<(String, u64)>,
}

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

pub(super) fn valid_non_host_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 256
        && topic != "host"
        && !topic.starts_with("host.")
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(super) fn event_principal(env: &EventEnvelope) -> PrincipalContext {
    let mut principal = env.to_principal();
    if !env.caller_superadmin && env.caller_auth_method == "session_tool" {
        principal.auth_method = "session_tool".into();
    }
    principal
}

pub(super) fn map_assets_err(plugin: &str, code: u16, msg: String) -> RuntimeError {
    if code == 403 {
        RuntimeError::PermissionDenied {
            plugin: plugin.to_owned(),
            capability: CAP_PLUGIN_ASSETS.into(),
            reason: msg,
        }
    } else {
        RuntimeError::Other(msg)
    }
}

pub(super) const COMPAT_MOUNT_TOPICS: &[&str] =
    &["skills.mount_dir", "rules.mount_dir", "workflows.mount_dir"];
pub(super) const COMPAT_UNMOUNT_TOPICS: &[&str] = &[
    "skills.unmount_dir",
    "rules.unmount_dir",
    "workflows.unmount_dir",
];
pub(super) const EPHEMERAL_PUT_TOPICS: &[&str] = &["skills.register_runtime"];
pub(super) const EPHEMERAL_DELETE_TOPICS: &[&str] = &["skills.unregister_runtime"];
pub(super) const PROVIDER_REGISTER_TOPICS: &[&str] = &["skills.register_provider"];
pub(super) const PROVIDER_UNREGISTER_TOPICS: &[&str] = &["skills.unregister_provider"];
