//! Selection metadata in a signed manifest. A binding may only point at one
//! module already declared by its owner. It never adds a URL or a permission.
use super::{PluginUiRenderer, PluginUiSpec};
use serde::{Deserialize, Serialize};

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
pub struct PluginUiBindingSpec {
    pub version: u32,
    pub role: String,
    #[cfg_attr(test, ts(type = "'view' | 'slot' | 'settings'"))]
    pub target: String,
    pub key: String,
    #[serde(
        default,
        deserialize_with = "super::super::notifications::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional))]
    pub slot: Option<String>,
    #[serde(
        default,
        deserialize_with = "super::super::notifications::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(test, ts(optional))]
    pub provider: Option<String>,
}

fn local_name(value: &str) -> bool {
    (1..=96).contains(&value.len())
        && !matches!(value, "__proto__" | "prototype" | "constructor")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

impl PluginUiSpec {
    pub(super) fn validate_binding(&self, extended: bool) -> Result<(), String> {
        let Some(binding) = &self.binding else {
            return Ok(());
        };
        if !extended
            || !self.sandboxed()
            || binding.version != 1
            || !local_name(&binding.role)
            || !local_name(&binding.key)
            || binding.provider.as_deref().is_some_and(|p| !local_name(p))
        {
            return Err("invalid or unsupported sandbox UI binding".into());
        }
        // The role is an integration hint, never an authorization. Only the
        // caller may select the corresponding package for a host surface.
        let module = |renderer, entry: &Option<String>| {
            renderer == PluginUiRenderer::ClientModule
                && entry
                    .as_ref()
                    .is_some_and(|path| super::canonical_ui_path(path))
        };
        let valid = match (binding.target.as_str(), &binding.slot) {
            ("view", None) => {
                let mut found = self.views.iter().filter(|v| v.id == binding.key);
                found.next().is_some_and(|v| module(v.renderer, &v.entry)) && found.next().is_none()
            }
            ("settings", None) => self
                .settings_view
                .as_ref()
                .is_some_and(|s| s.id == binding.key && module(s.renderer, &s.entry)),
            ("slot", Some(slot)) if local_name(slot) => self
                .slots
                .iter()
                .any(|s| s.id == binding.key && &s.slot == slot && module(s.renderer, &s.entry)),
            _ => false,
        };
        if !valid {
            return Err("ui.binding requires a matching local client_module entry".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn spec() -> Value {
        json!({
            "isolation":"sandbox",
            "views":[{"id":"notes","title":"Notes","renderer":"client_module","entry":"ui/index.mjs"}],
            "binding":{"version":1,"role":"notes","target":"view","key":"notes","provider":"NotesProvider"}
        })
    }

    fn accepts(value: Value) -> bool {
        serde_json::from_value::<PluginUiSpec>(value)
            .is_ok_and(|ui| ui.validate_slots("vendor.notes", true).is_ok())
    }

    #[test]
    fn signed_binding_is_local_unambiguous_and_never_extends_authority() {
        assert!(accepts(spec()));
        for (field, value) in [
            ("version", json!(2)),
            ("key", json!("vendor.other:notes")),
            ("key", json!("missing")),
            ("target", json!("url")),
            ("target", json!("settings")),
            ("slot", json!("sidebar")),
            ("provider", json!("__proto__")),
            ("provider", Value::Null),
            ("module_url", json!("https://elsewhere.invalid/plugin.mjs")),
        ] {
            let mut candidate = spec();
            candidate["binding"][field] = value;
            assert!(!accepts(candidate), "{field}");
        }
        let mut candidate = spec();
        candidate["views"][0]["renderer"] = json!("declarative");
        assert!(!accepts(candidate));
        let mut duplicate = spec();
        duplicate["views"]
            .as_array_mut()
            .unwrap()
            .push(spec()["views"][0].clone());
        assert!(!accepts(duplicate));
        let mut old = spec();
        old.as_object_mut().unwrap().remove("binding");
        let old: PluginUiSpec = serde_json::from_value(old).unwrap();
        let new: PluginUiSpec = serde_json::from_value(spec()).unwrap();
        assert!(serde_json::to_value(&old).unwrap().get("binding").is_none());
        assert!(old.same_entries(&new) && new.same_entries(&old));
    }

    #[test]
    fn slot_and_settings_must_be_authorized_local_targets() {
        let mut slot = spec();
        slot["slots"] = json!([{"slot":"workspace.resources","id":"notes","title":"Notes","renderer":"client_module","entry":"ui/index.mjs"}]);
        slot["binding"]["target"] = json!("slot");
        assert!(!accepts(slot.clone()));
        slot["binding"]["slot"] = json!("workspace.resources");
        assert!(accepts(slot.clone()));
        slot["binding"]["slot"] = json!("header.actions");
        assert!(!accepts(slot));
        let mut editor = spec();
        editor["settings_view"] = spec()["views"][0].clone();
        editor["binding"]["target"] = json!("settings");
        assert!(accepts(editor));
    }
}
