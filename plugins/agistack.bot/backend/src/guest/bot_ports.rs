use super::*;
pub(super) use agistack_bot_contracts::{GENERATE, MODELS, REFERENCE};
use futures::FutureExt;

pub(super) async fn tool(host: &GuestHostApi, op: &str, input: Value) -> Result<Value, String> {
    host.events_request("host.tool_access", json!({"op":op,"input":input}))
        .await
        .map_err(|_| format!("Provider unavailable or permission denied for {op}"))
}

pub(super) fn provider(host: &GuestHostApi, topic: &str) -> Value {
    tool(host, "provider", json!({"topic":topic}))
        .now_or_never()
        .and_then(Result::ok)
        .unwrap_or_default()
}

pub(super) async fn system_folder(
    host: &GuestHostApi,
    _: &CallContext,
    path: &str,
    resolve_only: bool,
) -> Result<Value, String> {
    tool(
        host,
        "folder",
        json!({"workspace":path,"resolve_only":resolve_only}),
    )
    .await
}
pub(super) async fn directories(
    host: &GuestHostApi,
    _: &CallContext,
    path: &str,
) -> Result<Value, String> {
    tool(host, "directories", json!({"workspace":path})).await
}
