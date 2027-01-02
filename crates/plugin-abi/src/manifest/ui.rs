//! Portable UI declarations shared by native and sandboxed plugins.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod binding;
pub use binding::PluginUiBindingSpec;
mod sidebar;
pub use sidebar::*;

/// Maximum uncompressed size per platform binary for `[ui.native_companion]` (9 MiB).
pub const NATIVE_COMPANION_MAX_BYTES: u64 = 9 * 1024 * 1024;
/// Chunk size used to slice signed native binaries inside `.agipkg` archives (12 MiB).
pub const NATIVE_COMPANION_CHUNK_BYTES: u64 = 12 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum PluginUiRenderer {
    ClientModule,
    SandboxIframe,
    #[default]
    Declarative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum PluginUiViewChrome {
    #[default]
    Standard,
    Fullscreen,
}

impl PluginUiViewChrome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fullscreen => "fullscreen",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginUiViewSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default = "default_nav_group")]
    pub nav_group: String,
    #[serde(default = "default_order")]
    pub order: i32,
    #[serde(default)]
    pub chrome: PluginUiViewChrome,
    #[serde(default)]
    pub renderer: PluginUiRenderer,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "import('../json').Json | null"))]
    pub declarative_spec: Option<Value>,
}

fn default_icon() -> String {
    "box".to_string()
}

fn default_nav_group() -> String {
    "workspace".to_string()
}

fn default_order() -> i32 {
    100
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum PluginUiSlotScope {
    #[default]
    Root,
    Session,
    SessionMaybe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginUiSlotSpec {
    pub slot: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_order")]
    pub order: i32,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub renderer: PluginUiRenderer,
    #[serde(default)]
    pub action_view: Option<String>,
    #[serde(default)]
    pub action_event: Option<String>,
    #[serde(default)]
    pub scope: PluginUiSlotScope,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub export_name: Option<String>,
    #[serde(default)]
    pub match_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tab: Option<PluginUiTabSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginUiCommandSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub view_id: Option<String>,
    #[serde(default)]
    pub event_topic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct ProgramVariantSpec {
    pub sha256: String,
    #[cfg_attr(test, ts(type = "number"))]
    pub size: u64,
    pub chunks: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginNativeCompanionSpec {
    pub program: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(
        test,
        ts(as = "Option<BTreeMap<String, ProgramVariantSpec>>", optional)
    )]
    pub program_variants: BTreeMap<String, ProgramVariantSpec>,
}

pub(super) fn deserialize_native_companion<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PluginNativeCompanionSpec>, D::Error> {
    let fields = BTreeMap::<String, Value>::deserialize(deserializer)?;
    let values = serde::de::value::MapDeserializer::new(fields.into_iter());
    PluginNativeCompanionSpec::deserialize(values)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub struct PluginUiSpec {
    #[serde(
        default,
        deserialize_with = "super::notifications::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional))]
    pub binding: Option<PluginUiBindingSpec>,
    #[serde(
        default,
        deserialize_with = "super::notifications::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional, type = "'sandbox'"))]
    pub isolation: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::notifications::declaration",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional))]
    pub notifications: Option<super::PluginNotificationSpec>,
    #[serde(
        default,
        deserialize_with = "deserialize_native_companion",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional))]
    pub native_companion: Option<PluginNativeCompanionSpec>,
    #[serde(default)]
    pub views: Vec<PluginUiViewSpec>,
    #[serde(default)]
    pub slots: Vec<PluginUiSlotSpec>,
    #[serde(default)]
    pub settings_view: Option<PluginUiViewSpec>,
    #[serde(default)]
    pub commands: Vec<PluginUiCommandSpec>,
    #[serde(default)]
    pub external_imports: Vec<String>,
}

/// Public import specifiers mirrored by @agistack/plugin-bundler.
pub const SHARED_CLIENT_MODULES: &[&str] = &[
    "react",
    "react-dom",
    "react/jsx-runtime",
    "zustand",
    "zustand/react/shallow",
    "@agistack/plugin-ui-sdk",
    "@agistack/ui-primitives",
];

pub fn canonical_ui_path(path: &str) -> bool {
    !path.contains("..")
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
        })
}

pub fn is_valid_companion_program_name(name: &str) -> bool {
    (1..=96).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_valid_program_target(key: &str) -> bool {
    key.len() <= 64
        && key.split_once('-').is_some_and(|(os, arch)| {
            [os, arch].iter().all(|v| {
                !v.is_empty()
                    && v.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
        })
}

impl super::PluginManifestV2 {
    pub(super) fn validate_native_companion(&self) -> Result<(), String> {
        let Some(companion) = &self.ui.native_companion else {
            return Ok(());
        };
        if !self.supports_portable_runtime() {
            return Err("ui.native_companion requires Schema 2.1+".into());
        }
        if self.compatibility.platforms.as_slice() != ["desktop"] {
            return Err(
                "ui.native_companion requires compatibility.platforms = [\"desktop\"]".into(),
            );
        }
        if !self.runtime.parallel {
            return Err("ui.native_companion requires runtime.parallel = true".into());
        }
        if !self
            .permissions
            .required
            .iter()
            .any(|p| p == "desktop:surface")
        {
            return Err(
                "ui.native_companion requires permissions.required to include desktop:surface"
                    .into(),
            );
        }
        companion.validate("ui.native_companion")
    }

    pub(super) fn validate_desktop_helper(&self) -> Result<(), String> {
        let Some(helper) = &self.runtime.desktop_helper else {
            return Ok(());
        };
        let mut services = self
            .permissions
            .required
            .iter()
            .filter_map(|cap| cap.strip_prefix("event:request:host.service."));
        if !self.supports_portable_runtime()
            || !self.runtime.parallel
            || self.runtime.kind != super::PluginRuntimeKind::WasmModule
            || self.runtime.activation.is_some()
            || self.runtime.execution.is_some()
            || !self.runtime.mcp_servers.is_empty()
            || self.ui.native_companion.is_some()
            || if self.delivery.is_some() {
                self.id != "agistack.cua"
                    || helper.program != "agistack-cua-helper"
                    || !self
                        .permissions
                        .required
                        .iter()
                        .any(|g| g == "event:request:host.desktop_control")
                    || services.next().is_some()
            } else {
                services
                    .next()
                    .is_none_or(|s| s.is_empty() || s.contains('*'))
                    || services.next().is_some()
            }
        {
            return Err("runtime.desktop_helper requires one parallel Wasm service without other native programs".into());
        }
        helper.validate("runtime.desktop_helper")
    }
}

impl PluginNativeCompanionSpec {
    fn validate(&self, field: &str) -> Result<(), String> {
        if !is_valid_companion_program_name(&self.program) {
            return Err(format!("invalid {field}.program name"));
        }
        for (platform, variant) in &self.program_variants {
            if !is_valid_program_target(platform) {
                return Err(format!("invalid {field} program target"));
            }
            if !(1..=NATIVE_COMPANION_MAX_BYTES).contains(&variant.size) {
                return Err(format!("invalid {field} variant size"));
            }
            if variant.sha256.len() != 64
                || !variant
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(format!("invalid {field} variant digest"));
            }
            let expected_chunks = variant.size.div_ceil(NATIVE_COMPANION_CHUNK_BYTES) as u32;
            if variant.chunks != expected_chunks {
                return Err(format!("invalid {field} chunk count"));
            }
        }
        Ok(())
    }
}

impl PluginUiSpec {
    pub fn sandboxed(&self) -> bool {
        self.isolation.as_deref() == Some("sandbox")
    }

    /// Selection metadata is pinned separately in each lease. A publication
    /// can change the selected surface without changing its authorized entries.
    pub fn same_entries(&self, other: &Self) -> bool {
        self.slots == other.slots
            && self.views == other.views
            && self.commands == other.commands
            && self.external_imports == other.external_imports
            && self.settings_view == other.settings_view
            && self.native_companion.as_ref().map(|c| &c.program)
                == other.native_companion.as_ref().map(|c| &c.program)
    }

    pub(super) fn validate_slots(&self, owner: &str, extended: bool) -> Result<(), String> {
        self.validate_binding(extended)?;
        let mut imports = std::collections::BTreeSet::new();
        for dep in &self.external_imports {
            if !extended
                || !imports.insert(dep)
                || dep == owner
                || !(SHARED_CLIENT_MODULES.contains(&dep.as_str())
                    || super::is_valid_plugin_id(dep))
            {
                return Err("invalid or duplicate ui.external_imports specifier".into());
            }
        }
        let mut slots = std::collections::BTreeSet::new();
        for slot in &self.slots {
            if slot.id.trim().is_empty()
                || slot.slot.trim().is_empty()
                || !slots.insert((&slot.slot, &slot.id))
            {
                return Err("empty or duplicate UI slot".into());
            }
            if !extended
                && (slot.entry.is_some()
                    || slot.export_name.is_some()
                    || slot.match_key.is_some()
                    || slot.scope != PluginUiSlotScope::Root)
            {
                return Err("component slots require Schema 2.1".into());
            }
            if let Some(path) = &slot.entry {
                if !canonical_ui_path(path)
                    || match slot.renderer {
                        PluginUiRenderer::ClientModule => {
                            !path.ends_with(".mjs") && !path.ends_with(".js")
                        }
                        PluginUiRenderer::SandboxIframe => {
                            !path.ends_with(".html") && !path.ends_with(".htm")
                        }
                        PluginUiRenderer::Declarative => true,
                    }
                {
                    return Err("invalid UI slot entry".into());
                }
            }
            if let Some(export) = &slot.export_name {
                if slot.renderer != PluginUiRenderer::ClientModule
                    || slot.entry.is_none()
                    || export.is_empty()
                    || !export.bytes().enumerate().all(|(i, c)| {
                        c.is_ascii_alphabetic()
                            || matches!(c, b'_' | b'$')
                            || i > 0 && c.is_ascii_digit()
                    })
                {
                    return Err("invalid UI slot component export".into());
                }
            }
        }
        self.validate_sidebar()
    }
}
