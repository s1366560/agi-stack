//! Implicit runtime capability inference matching
//! `scripts/plugin-governance/contract-audit.mjs::extractManifestContractSummary`.
use agistack_runtime::{PluginManifestV2, PluginRuntimeKind};

pub(super) fn append_implicit_capabilities(
    manifest: &PluginManifestV2,
    required_capabilities: &mut Vec<String>,
) {
    let mut push_cap = |cap: &str| {
        if !required_capabilities.iter().any(|existing| existing == cap) {
            required_capabilities.push(cap.to_owned());
        }
    };
    if manifest.runtime.is_process() {
        push_cap("execution:process");
        if manifest.requires_process_v2() {
            push_cap("execution:process:v2");
        }
    }
    if manifest.runtime.is_on_tool() {
        push_cap("activation:on_tool");
    }
    let has_req = |perm: &str| manifest.permissions.required.iter().any(|p| p == perm);
    let is_parallel_standalone_wasm = manifest.runtime.kind == PluginRuntimeKind::WasmModule
        && manifest.runtime.parallel
        && agistack_runtime::scoped_api::service::service_name(manifest)
            .ok()
            .flatten()
            .is_none();
    if is_parallel_standalone_wasm {
        if has_req(agistack_runtime::journal::JOURNAL_CAPABILITY) {
            push_cap("wasm_abi:journal:v1");
        }
        if has_req(agistack_plugin_abi::TIMER_CAPABILITY) {
            push_cap(agistack_runtime::CAP_WASM_ABI_TIMER_V1);
        }
        if !manifest.runtime.intervals.is_empty() {
            push_cap(agistack_runtime::CAP_WASM_ABI_INTERVAL_V1);
        }
        if has_req(agistack_runtime::SHARED_CATALOG_CAPABILITY) {
            push_cap(agistack_runtime::CAP_WASM_ABI_SHARED_CATALOG_V1);
        }
        if manifest.runtime.policy_retention.is_some() {
            push_cap(agistack_runtime::CAP_WASM_ABI_POLICY_RETENTION_V1);
        }
        for grant in &manifest.permissions.required {
            if let Some(cap) = agistack_plugin_abi::manifest::resource_ports::capability(grant) {
                push_cap(cap);
            }
        }
        if has_req("event:request:host.ptc.eval") {
            push_cap(agistack_runtime::CAP_HOST_PORT_PTC_EVAL);
        }
        if has_req("event:request:host.memory") || has_req("event:request:host.graph") {
            push_cap(agistack_runtime::CAP_HOST_PORT_MEMORY_GRAPH);
        }
        if has_req("event:request:host.task") {
            push_cap(agistack_runtime::CAP_HOST_PORT_TASK);
        }
        if has_req("event:request:host.workspace_fs") {
            push_cap(agistack_runtime::CAP_HOST_PORT_WORKSPACE_FS);
        }
        if has_req("event:request:host.plugin_assets") {
            push_cap(agistack_runtime::CAP_HOST_PORT_PLUGIN_ASSETS);
        }
    }
}
