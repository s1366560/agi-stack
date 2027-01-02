//! Signed delivery contract. Capability protocol majors are independent of
//! package SemVer. Existing v2 packages keep their original serialized shape.
use super::*;

pub const PLUGIN_SCHEMA_VERSION_V3: &str = "3.0";
pub const PLUGIN_DELIVERY_ABI: u32 = 3;
pub const CAP_DESKTOP_STDIO: &str = "host_port:desktop_stdio:v1";
pub const DEFAULT_BROWSER_BRIDGE: &str = "ws://127.0.0.1:9229/api/v1/browser-bridge/ws";
pub const CAP_RESTRICTED_STDIO: &str = "host_port:restricted_stdio";

/// A per-handler authorization boundary, checked before a guest or its
/// journal receives the request. Identities come from the host execution.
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
pub struct PluginDelegationSpec {
    pub source: String,
    pub provider: String,
    pub permission: String,
    pub topic: String,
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
pub struct PluginDeliverySpec {
    pub abi_major: u32,
    pub data_read_min: u32,
    pub data_read_max: u32,
    pub data_write: u32,
    #[serde(default)]
    pub provides: BTreeMap<String, u32>,
    #[serde(default)]
    pub requires: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub delegations: BTreeMap<String, PluginDelegationSpec>,
}

impl PluginDeliverySpec {
    pub fn reads(&self, version: u32) -> bool {
        (self.data_read_min..=self.data_read_max).contains(&version)
    }

    /// Both generations can write while requests drain. Neither direction
    /// is optional, even when the requested operation is a rollback.
    pub fn can_coexist(&self, other: &Self) -> bool {
        self.reads(other.data_write) && other.reads(self.data_write)
    }
}

impl PluginManifestV2 {
    /// A desktop profile is a closed launch contract, never an exception for
    /// an arbitrary MCP command. Bind name, executable, settings and workspace.
    pub fn desktop_stdio_profile(&self) -> Option<&'static str> {
        if self.delivery.is_none()
            || self.runtime.kind != PluginRuntimeKind::Mcp
            || self.compatibility.platforms.as_slice() != ["desktop"]
        {
            return None;
        }
        let [server] = self.runtime.mcp_servers.as_slice() else {
            return None;
        };
        let settings = &self.settings.defaults;
        let profile = match self.id.as_str() {
            "agistack.browser"
                if server["name"] == "agistack_browser"
                    && server["program"] == "agistack-browser-mcp"
                    && server.get("workspace_snapshot").is_none()
                    && settings["bridge_url"] == DEFAULT_BROWSER_BRIDGE =>
            {
                "browser"
            }
            "agistack.lsp"
                if server["name"] == "agistack_lsp"
                    && server["program"] == "agistack-lsp-mcp"
                    && server["workspace_snapshot"] == true
                    && settings["command"] == ""
                    && settings["language"] == "" =>
            {
                "lsp"
            }
            _ => return None,
        };
        (server["desktop_profile"] == profile
            && server["transport"] == "stdio"
            && server["sidecar_bin"] == server["program"]
            && server["enabled"] == true
            && settings["sidecar_bin"] == ""
            && server.as_object()?.keys().all(|name| {
                matches!(
                    name.as_str(),
                    "name"
                        | "program"
                        | "sidecar_bin"
                        | "desktop_profile"
                        | "enabled"
                        | "transport"
                        | "workspace_snapshot"
                        | "program_variants"
                )
            }))
        .then_some(profile)
    }

    pub(super) fn validate_delivery(&self) -> Result<(), String> {
        self.validate_resource_ports()?;
        if self
            .runtime
            .mcp_servers
            .iter()
            .any(|s| s.get("desktop_profile").is_some())
            && self.desktop_stdio_profile().is_none()
        {
            return Err("invalid desktop stdio profile or overrides".into());
        }
        let spec = match (&self.delivery, self.schema_version.as_str()) {
            (None, PLUGIN_SCHEMA_VERSION_V3) => return Err("Schema 3.0 requires delivery".into()),
            (None, _) => return Ok(()),
            (Some(spec), PLUGIN_SCHEMA_VERSION_V3) => spec,
            (Some(_), _) => return Err("delivery requires Schema 3.0".into()),
        };
        if !self.runtime.parallel
            || self.runtime.kind == PluginRuntimeKind::NativeModule
            || spec.abi_major != PLUGIN_DELIVERY_ABI
        {
            return Err("unsupported delivery ABI or non-parallel guest".into());
        }
        if self
            .permissions
            .required
            .iter()
            .chain(&self.permissions.optional)
            .any(|p| p.starts_with("event:request:host.service."))
        {
            return Err("v3 guests cannot rely on a compiled business adapter".into());
        }
        for (handler, grant) in &spec.delegations {
            if self.runtime.kind != PluginRuntimeKind::WasmModule
                || !self.runtime.is_process()
                || !self.events.handles.iter().any(|h| &h.topic == handler)
                || handler.contains('*')
                || handler.starts_with("tools.invoke.")
                || !is_valid_plugin_id(&grant.source)
                || grant.source == self.id
                || !self.dependencies.iter().any(|d| d.target == grant.provider)
                || !is_valid_plugin_id(&grant.provider)
                || grant.provider == self.id
                || grant.permission.is_empty()
                || grant.permission.contains('*')
                || grant.topic.starts_with("host.")
                || grant.topic.is_empty()
                || grant.topic.contains('*')
                || !self
                    .permissions
                    .required
                    .contains(&format!("event:request:{}", grant.topic))
                || !self
                    .permissions
                    .required
                    .contains(&"storage:journal:self".into())
            {
                return Err("delegated handler requires a declared source, provider, permission and journal".into());
            }
        }
        if self.ui.native_companion.as_ref().is_some_and(|c| {
            self.id != "agistack.opensky"
                || c.program != "agistack-opensky-ui"
                || self.runtime.kind != PluginRuntimeKind::WasmModule
                || !self
                    .permissions
                    .required
                    .iter()
                    .any(|g| g == "event:request:host.desktop_assistant")
        }) {
            return Err(
                "v3 native programs must use restricted stdio or a bound desktop surface".into(),
            );
        }
        if self.runtime.kind == PluginRuntimeKind::Mcp
            && self.desktop_stdio_profile().is_none()
            && (self.runtime.mcp_servers.is_empty()
                || self.runtime.mcp_servers.iter().any(|server| {
                    server["transport"] != "stdio"
                        || server["required"] != true
                        || server["enabled"] == false
                        || !server["program"].is_string()
                        || server["program"] != server["sidecar_bin"]
                        || server.as_object().is_none_or(|obj| {
                            obj.keys().any(|key| {
                                !matches!(
                                    key.as_str(),
                                    "name"
                                        | "transport"
                                        | "program"
                                        | "sidecar_bin"
                                        | "enabled"
                                        | "required"
                                        | "program_variants"
                                )
                            })
                        })
                }))
        {
            return Err("v3 MCP requires signed, required stdio programs without overrides".into());
        }
        if spec.data_read_min == 0 || !spec.reads(spec.data_write) {
            return Err("delivery must read its own data version".into());
        }
        let check = |declared: &BTreeMap<String, u32>, names: Vec<&str>| {
            let capabilities = names
                .into_iter()
                .filter(|name| name.starts_with("capability:"))
                .collect::<BTreeSet<_>>();
            if capabilities.len() != declared.len()
                || declared
                    .iter()
                    .any(|(name, major)| *major == 0 || !capabilities.contains(name.as_str()))
            {
                return Err("delivery must version exactly the declared capabilities".to_owned());
            }
            Ok(())
        };
        check(
            &spec.provides,
            self.provides.iter().map(String::as_str).collect(),
        )?;
        check(
            &spec.requires,
            self.dependencies
                .iter()
                .map(|d| d.target.as_str())
                .collect(),
        )
    }

    pub fn accepts_protocol(&self, target: &str, provider: &Self) -> bool {
        self.delivery
            .as_ref()
            .and_then(|s| s.requires.get(target))
            .is_none_or(|required| {
                provider
                    .delivery
                    .as_ref()
                    .and_then(|s| s.provides.get(target))
                    == Some(required)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn guest() -> PluginManifestV2 {
        let mut m = PluginManifestV2::new(
            "example.v3",
            "Demo",
            "1.0.0",
            PluginRuntimeKind::Declarative,
        );
        m.schema_version = PLUGIN_SCHEMA_VERSION_V3.into();
        m.runtime.parallel = true;
        m.delivery = Some(PluginDeliverySpec {
            abi_major: 3,
            data_read_min: 1,
            data_read_max: 2,
            data_write: 1,
            provides: BTreeMap::new(),
            requires: BTreeMap::new(),
            delegations: BTreeMap::new(),
        });
        m
    }

    #[test]
    fn restricted_stdio_forbids_arbitrary_launch_configuration() {
        let mut m = guest();
        m.runtime.kind = PluginRuntimeKind::Mcp;
        assert!(m.validate_delivery().is_err());
        m.runtime.mcp_servers.push(serde_json::json!({
            "transport":"stdio","program":"demo-mcp","sidecar_bin":"demo-mcp","required":true
        }));
        m.validate_delivery().unwrap();
        for key in [
            "env",
            "args",
            "cwd",
            "command",
            "workspace_snapshot",
            "restricted_program",
        ] {
            let mut invalid = m.clone();
            invalid.runtime.mcp_servers[0][key] = serde_json::json!(false);
            assert!(invalid.validate_delivery().is_err(), "{key}");
        }
    }

    #[test]
    fn signed_contract_requires_exact_capability_coverage() {
        let mut m = guest();
        m.validate().unwrap();
        let cap = "capability:notes";
        m.provides.push(cap.into());
        assert!(m.validate().is_err());
        m.delivery.as_mut().unwrap().provides.insert(cap.into(), 1);
        m.validate().unwrap();
        let mut consumer = guest();
        consumer
            .delivery
            .as_mut()
            .unwrap()
            .requires
            .insert(cap.into(), 2);
        assert!(!consumer.accepts_protocol(cap, &m));
        m.delivery.as_mut().unwrap().provides.insert(cap.into(), 2);
        assert!(consumer.accepts_protocol(cap, &m));
        m.schema_version = "2.2".into();
        assert!(m.validate().is_err());
        m.delivery = None;
        assert!(serde_json::to_value(&m).unwrap().get("delivery").is_none());
    }

    #[test]
    fn coexistence_checks_old_and_new_writers() {
        let old = guest().delivery.unwrap();
        let mut new = old.clone();
        new.data_write = 2;
        assert!(old.can_coexist(&new));
        new.data_read_min = 2;
        assert!(!old.can_coexist(&new));
        new.data_read_min = 1;
        new.data_write = 3;
        new.data_read_max = 3;
        assert!(!old.can_coexist(&new));
    }
}
