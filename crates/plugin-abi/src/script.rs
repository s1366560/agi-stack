//! Script tools split guest policy from the asynchronous, host-owned execution.
//! Neither the callback address nor execution authority crosses this interface.
use crate::PluginManifestV2;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const EXECUTE: &str = "sandbox:script:execute";
pub const EXPORT: &str = "__agistack_script_v1";
pub const PREPARE: u32 = 6;
pub const FINISH: u32 = 7;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptInput {
    pub tool: String,
    pub arguments: Value,
    pub available_tools: Vec<String>,
}

/// The guest may adapt the input and narrow the tool set. The script itself,
/// resource limits, callback binding and audit records remain host-owned.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptPlan {
    pub input: Value,
    pub tools: Vec<String>,
}

pub fn enabled(manifest: &PluginManifestV2) -> bool {
    manifest
        .permissions
        .required
        .iter()
        .any(|grant| grant == EXECUTE)
}

/// Checked during source inspection, package admission and direct compilation.
pub fn validate_manifest(manifest: &PluginManifestV2) -> Result<(), String> {
    if manifest
        .permissions
        .optional
        .iter()
        .any(|grant| grant == EXECUTE)
    {
        return Err(format!("{EXECUTE} cannot be an optional permission"));
    }
    if !enabled(manifest) {
        return Ok(());
    }
    let runtime = &manifest.runtime;
    if !runtime.parallel
        || runtime.kind != crate::PluginRuntimeKind::WasmModule
        || manifest
            .permissions
            .required
            .iter()
            .chain(&manifest.permissions.optional)
            .any(|grant| grant.starts_with("event:request:host.service."))
        || runtime.is_process()
        || !runtime.tools.is_empty()
    {
        return Err("expected standalone parallel script tool".into());
    }
    let mut names = manifest
        .events
        .handles
        .iter()
        .filter_map(|h| h.topic.strip_prefix("tools.invoke."))
        .peekable();
    if names.peek().is_none()
        || !names.all(|name| {
            !name.is_empty()
                && !name.contains('*')
                && manifest.provides.contains(&format!("tool:{name}"))
                && manifest
                    .permissions
                    .required
                    .contains(&format!("event:handle:tools.invoke.{name}"))
        })
    {
        return Err("script tools require explicit matching tool declarations".into());
    }
    Ok(())
}
