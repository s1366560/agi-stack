//! Platform resources available to independently delivered Wasm packages.
use super::*;

pub const CAP_SANDBOX_DUPLEX: &str = "host_port:sandbox_duplex:v1";
pub const CAP_SANDBOX: &str = "host_port:sandbox:v1";
pub const CAP_MOUNTS: &str = "host_port:mounts:v1";
pub const CAP_TOOL_RUNTIME: &str = "host_port:tool_runtime:v1";
pub const CAP_DEVICE_TRANSPORT: &str = "host_port:device_transport:v1";
const DEVICES: &str = "event:request:host.device_transport";
pub const CAP_JOURNAL_WORKER: &str = "host_port:journal_worker:v1";
const JOURNAL_WORKER: &str = "event:request:host.journal_worker";
pub const CAP_TOOL_ACCESS: &str = "host_port:tool_access:v1";
const TOOL_ACCESS: &str = "event:request:host.tool_access";
pub const CAP_EVAL_TRANSPORT: &str = "host_port:eval_transport:v1";
pub const CAP_MCP_CONNECTIONS: &str = "host_port:mcp_connections:v1";
const EVAL_TRANSPORT: &str = "event:request:host.eval_transport";
const MCP_CONNECTIONS: &str = "event:request:host.mcp_connections";
pub const CAP_HARNESS: &str = "host_port:harness:v1";
const HARNESS: &str = "event:request:host.harness";
pub const CAP_MODEL_PROVIDER: &str = "host_port:model_provider:v1";
const MODEL_PROVIDER: &str = "event:request:host.model_provider";
pub const CAP_DESKTOP_ASSISTANT: &str = "host_port:desktop_assistant:v1";
const DESKTOP_ASSISTANT: &str = "event:request:host.desktop_assistant";
pub const CAP_DESKTOP_CONTROL: &str = "host_port:desktop_control:v1";
const DESKTOP_CONTROL: &str = "event:request:host.desktop_control";
const MOUNTS: &str = "event:request:host.mounts";
const TOOL_RUNTIME: &str = "event:request:host.tool_runtime";
const DUPLEX: &str = "event:request:host.sandbox_duplex";
const SANDBOX: &str = "event:request:host.sandbox";

/// Shared by manifest validation, the package verifier and market resolution.
/// A grant without its matching host capability is not a portable fallback.
pub fn capability(grant: &str) -> Option<&'static str> {
    match grant {
        DUPLEX => Some(CAP_SANDBOX_DUPLEX),
        MOUNTS => Some(CAP_MOUNTS),
        DESKTOP_CONTROL => Some(CAP_DESKTOP_CONTROL),
        DESKTOP_ASSISTANT => Some(CAP_DESKTOP_ASSISTANT),
        MODEL_PROVIDER => Some(CAP_MODEL_PROVIDER),
        HARNESS => Some(CAP_HARNESS),
        EVAL_TRANSPORT => Some(CAP_EVAL_TRANSPORT),
        MCP_CONNECTIONS => Some(CAP_MCP_CONNECTIONS),
        TOOL_ACCESS => Some(CAP_TOOL_ACCESS),
        JOURNAL_WORKER => Some(CAP_JOURNAL_WORKER),
        DEVICES => Some(CAP_DEVICE_TRANSPORT),
        TOOL_RUNTIME => Some(CAP_TOOL_RUNTIME),
        SANDBOX => Some(CAP_SANDBOX),
        _ => None,
    }
}

pub(super) fn permits(grant: &str, required: &[String]) -> bool {
    let has = |s: &str| required.iter().any(|p| p == s);
    match grant {
        DUPLEX => has("sandbox:duplex") && has("secret:self") && has("process:acp"),
        MOUNTS => has("workspace:mounts") && has("storage:kv:self"),
        DESKTOP_CONTROL => has("desktop:control"),
        DESKTOP_ASSISTANT => {
            has("desktop:surface")
                && has("desktop:consent")
                && has("desktop:input")
                && has("desktop:inspect")
                && has("desktop:audio")
                && has("desktop:browser_isolated")
                && has("storage:kv:self")
                && has("storage:journal:self")
        }
        MODEL_PROVIDER => {
            has("llm:bind") && has("llm:use") && has("secret:self") && has("storage:kv:self")
        }
        HARNESS => has("llm:use") && has("storage:journal:self"),
        EVAL_TRANSPORT => has("secret:self") && has("evals:transport"),
        MCP_CONNECTIONS => has("secret:self") && has("mcp:connections"),
        TOOL_ACCESS => has("storage:journal:self") && has("event:handle:bot.worker.tick.v1"),
        JOURNAL_WORKER => {
            has("storage:journal:self")
                && has("storage:kv:self")
                && has("event:request:bot.worker.tick.v1")
                && has("event:handle:bot.worker.tick.v1")
        }
        DEVICES => {
            has("device:transport")
                && has("storage:kv:self")
                && has("storage:journal:self")
                && has("secret:self")
        }
        TOOL_RUNTIME => has("sandbox:exec") && has("network:public_https"),
        SANDBOX => has("sandbox:provider:bind") && has("storage:kv:self") && has("secret:self"),
        "sandbox:duplex" | "process:acp" => has(DUPLEX),
        "sandbox:provider:bind" => has(SANDBOX),
        "secret:self" => has(DUPLEX) || has(SANDBOX),
        _ => false,
    }
}

impl PluginManifestV2 {
    /// WebSocket frame handling is a transport effect registered during mount.
    /// An ordinary guest must never be able to bypass route validation.
    pub fn resource_socket(&self, path: &str) -> bool {
        self.delivery.is_some()
            && !self.runtime.is_process()
            && match (self.id.as_str(), path) {
                ("agistack.dev-workspace", "/terminals/{id}") => {
                    self.permissions.required.iter().any(|g| g == MOUNTS)
                }
                ("agistack.cloud-edge", "/device-tunnel") => {
                    self.permissions.required.iter().any(|g| g == DEVICES)
                }
                _ => false,
            }
    }

    pub fn requires_resource_rpc(&self) -> bool {
        self.permissions
            .required
            .iter()
            .any(|g| capability(g).is_some())
    }

    pub(super) fn validate_resource_ports(&self) -> Result<(), String> {
        if self
            .permissions
            .optional
            .iter()
            .any(|g| capability(g).is_some())
        {
            return Err("resource ports must be required grants".into());
        }
        for grant in &self.permissions.required {
            if capability(grant).is_some()
                && (self.delivery.is_none()
                    || !self.runtime.parallel
                    || self.runtime.kind != PluginRuntimeKind::WasmModule
                    || (self.runtime.is_process() && !matches!(grant.as_str(), SANDBOX | DUPLEX))
                    || !permits(grant, &self.permissions.required))
            {
                return Err(format!("resource port requires a parallel v3 Wasm package and its scoped grant: {grant}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(grants: &[&str]) -> PluginManifestV2 {
        let mut permissions = vec!["event:handle:demo.request"];
        permissions.extend_from_slice(grants);
        serde_json::from_value(json!({
            "schema_version": "3.0", "id":"demo.sandbox", "name":"Sandbox", "version":"1.0.0",
            "runtime":{"kind":"wasm_module","entry":"backend/plugin.wasm","parallel":true,
                "execution":"process","activation":"on_request"},
            "delivery":{"abi_major":3,"data_read_min":1,"data_read_max":1,"data_write":1},
            "events":{"handles":[{"topic":"demo.request"}]},
            "permissions":{"required":permissions}
        }))
        .unwrap()
    }

    #[test]
    fn process_resources_require_v3_and_exact_port_grants() {
        for grants in [
            vec![
                "event:request:host.sandbox_duplex",
                "sandbox:duplex",
                "process:acp",
                "secret:self",
            ],
            vec![
                "event:request:host.sandbox",
                "sandbox:provider:bind",
                "storage:kv:self",
                "secret:self",
            ],
        ] {
            let mut m = manifest(&grants);
            m.validate().unwrap();
            m.delivery = None;
            m.schema_version = "2.2".into();
            assert!(m.validate().is_err());
        }
        for grants in [
            vec!["event:request:host.sandbox_duplex"],
            vec![DUPLEX, "sandbox:duplex", "secret:self"],
            vec![SANDBOX, "sandbox:provider:bind", "secret:self"],
            vec![
                TOOL_ACCESS,
                "storage:journal:self",
                "event:handle:bot.worker.tick.v1",
            ],
            vec![JOURNAL_WORKER, "storage:journal:self", "storage:kv:self"],
            vec!["event:request:host.sandbox", "sandbox:duplex"],
            vec!["event:request:host.sandbox_other", "sandbox:duplex"],
            vec!["secret:self"],
            vec!["process:acp"],
        ] {
            assert!(manifest(&grants).validate().is_err(), "{grants:?}");
        }
    }
}
