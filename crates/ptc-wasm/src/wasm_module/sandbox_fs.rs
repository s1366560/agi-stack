//! Host-side confined, session-authorized, non-provisioning, RAM-bounded handler for Wasm
//! guest `sandbox_fs_read_file` host calls (NEW-C1, NEW-I3).

use agistack_plugin_abi as abi;
use agistack_runtime::{PrincipalContext, ScopedHostApi};
use serde::Deserialize;
use serde_json::Value;
use wasmtime::{Error, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxSessionReq {
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxReadFileReq {
    #[serde(default)]
    session_id: Option<String>,
    path: String,
}

pub(super) fn parse_sandbox_remote_op(
    op: &[u8],
    raw: &[u8],
) -> Result<agistack_plugin_host_protocol::HostCall> {
    match op {
        b"sandbox_uses_remote_fs" => {
            let req: SandboxSessionReq = serde_json::from_slice(raw)
                .map_err(|_| Error::msg("invalid sandbox_uses_remote_fs request"))?;
            Ok(
                agistack_plugin_host_protocol::HostCall::SandboxUsesRemoteFs {
                    session_id: req.session_id,
                },
            )
        }
        b"sandbox_fs_read_file" => {
            let req: SandboxReadFileReq = serde_json::from_slice(raw)
                .map_err(|_| Error::msg("invalid sandbox_fs_read_file request"))?;
            Ok(agistack_plugin_host_protocol::HostCall::SandboxFsReadFile {
                session_id: req.session_id,
                path: req.path,
            })
        }
        _ => Err(Error::msg("unsupported process import")),
    }
}

pub(super) fn handle_sandbox_uses_remote_fs(
    host: &ScopedHostApi,
    raw: &[u8],
) -> Result<std::result::Result<Value, abi::PluginError>> {
    let req: SandboxSessionReq = serde_json::from_slice(raw)
        .map_err(|_| Error::msg("invalid sandbox_uses_remote_fs request"))?;
    Ok(Ok(Value::Bool(
        host.sandbox_uses_remote_fs(req.session_id.as_deref()),
    )))
}

pub(super) async fn handle_sandbox_fs_read_file(
    host: &ScopedHostApi,
    principal: &PrincipalContext,
    raw: &[u8],
) -> Result<std::result::Result<Value, abi::PluginError>> {
    let req: SandboxReadFileReq = serde_json::from_slice(raw)
        .map_err(|_| Error::msg("invalid sandbox_fs_read_file request"))?;
    Ok(host
        .guest_sandbox_fs_read_file(principal, req.session_id.as_deref(), &req.path)
        .await)
}
