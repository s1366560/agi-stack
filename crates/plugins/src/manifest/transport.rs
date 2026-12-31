use agistack_runtime::{PluginManifestV2, PluginRuntimeKind};

/// Disk adapters must never silently omit a declared transport.
pub fn check_package_transport(m: &PluginManifestV2) -> Result<(), String> {
    // The registered adapter must opt in as well. Preflight checks its
    // authority contract and the compiler checks the guest policy export.
    agistack_runtime::scoped_api::service::service_name(m).map_err(|e| e.to_string())?;
    crate::program::check_transport(m)?;
    if m.runtime.parallel
        && (!matches!(
            m.runtime.kind,
            PluginRuntimeKind::WasmModule | PluginRuntimeKind::Declarative | PluginRuntimeKind::Mcp
        ) || (m.runtime.kind != PluginRuntimeKind::Mcp && !m.runtime.mcp_servers.is_empty())
            || m.assets.patch_file.is_some()
            || m.assets.workflows_dir.is_some()
            || (m.runtime.kind != PluginRuntimeKind::Declarative
                && (m.assets.skills_dir.is_some() || m.assets.rules_dir.is_some())))
    {
        return Err("unsupported parallel runtime or startup effects".into());
    }
    if m.routes.iter().any(|r| r.method.eq_ignore_ascii_case("WS"))
        && (m.runtime.kind != PluginRuntimeKind::WasmModule
            || agistack_runtime::scoped_api::service::service_name(m)
                .map_err(|e| e.to_string())?
                .is_none())
    {
        return Err("WebSocket requires a scoped duplex service".into());
    }
    Ok(())
}

/// The signed compatibility sidecar and the executable manifest must agree.
/// The permission by itself must never activate an undeclared host protocol.
pub fn check_script_contract(
    manifest: &PluginManifestV2,
    contracts: &agistack_runtime::CompatibilityContracts,
) -> Result<bool, String> {
    use agistack_plugin_abi::script;
    script::validate_manifest(manifest)?;
    let declared = contracts
        .required_capabilities
        .iter()
        .any(|cap| cap == script::EXECUTE);
    if declared != script::enabled(manifest) {
        return Err(format!(
            "{} requires matching permission and capability declarations",
            script::EXECUTE
        ));
    }
    Ok(declared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agistack_plugin_abi::script::EXECUTE;
    use agistack_runtime::CompatibilityContracts;
    use serde_json::json;

    #[test]
    fn script_permission_and_signed_contract_must_match() {
        let mut manifest: PluginManifestV2 = serde_json::from_value(json!({
            "id":"example.script","name":"script","version":"1.0.0","schema_version":"3.0",
            "delivery":{"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1},
            "runtime":{"kind":"wasm_module","parallel":true,"entry":"backend/plugin.wasm"},
            "provides":["tool:compute"],"events":{"handles":[{"topic":"tools.invoke.compute"}]},
            "permissions":{"required":["event:handle:tools.invoke.compute"]}
        }))
        .unwrap();
        manifest.validate().unwrap();
        let contract = CompatibilityContracts {
            required_capabilities: vec![EXECUTE.into()],
            ..Default::default()
        };
        assert!(check_script_contract(&manifest, &contract).is_err());
        manifest.permissions.optional.push(EXECUTE.into());
        assert!(check_script_contract(&manifest, &contract).is_err());
        manifest.permissions.optional.clear();
        manifest.permissions.required.push(EXECUTE.into());
        assert!(check_script_contract(&manifest, &Default::default()).is_err());
        assert!(check_script_contract(&manifest, &contract).unwrap());
        manifest
            .permissions
            .required
            .push("event:request:host.service.old".into());
        assert!(check_script_contract(&manifest, &contract).is_err());
    }
}
