use agistack_runtime::{PluginManifestV2, PluginRuntimeKind};

/// Disk adapters must never silently omit a declared transport.
pub fn check_package_transport(m: &PluginManifestV2) -> Result<(), String> {
    // The registered adapter must opt in as well. Preflight checks its
    // authority contract and the compiler checks the guest policy export.
    let legacy_service =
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
    if m.routes.iter().any(|r| {
        r.method.eq_ignore_ascii_case("WS")
            && (m.runtime.kind != PluginRuntimeKind::WasmModule
                || (legacy_service.is_none() && !m.resource_socket(&r.path)))
    }) {
        return Err("WebSocket requires a scoped duplex service".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_preflight_only_accepts_the_socket_owned_by_the_authorized_resource() {
        for source in [
            include_str!("../../../../plugins/agistack.cloud-edge/agistack-plugin.toml"),
            include_str!("../../../../plugins/agistack.dev-workspace/agistack-plugin.toml"),
        ] {
            let manifest: PluginManifestV2 = toml::from_str(source).unwrap();
            check_package_transport(&manifest).unwrap();
            let mut renamed = manifest.clone();
            renamed.id = "other.plugin".into();
            assert!(check_package_transport(&renamed).is_err());
            let mut extra = manifest.clone();
            let mut ws = manifest
                .routes
                .iter()
                .find(|r| r.method == "WS")
                .unwrap()
                .clone();
            ws.path = "/other".into();
            extra.routes.push(ws);
            assert!(check_package_transport(&extra).is_err());
            let mut missing = manifest;
            missing
                .permissions
                .required
                .retain(|grant| !grant.starts_with("event:request:host."));
            assert!(check_package_transport(&missing).is_err());
        }
    }
}
