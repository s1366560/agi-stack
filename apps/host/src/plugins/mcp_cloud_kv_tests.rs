//! Cross-replica Cloud KV persistence tests for `agistack.mcp` (P1-C7):
//! - Cloud mode persists secret-free MCP server definitions to shared KV (`mcp_servers_v1`)
//!   without ever creating Pod-local `mcp_servers.json`, keeping secrets strictly in vault;
//! - Peer replica observes added and removed MCP servers via `GET /servers` and tool discovery;
//! - Local/Desktop mode preserves `mcp_servers.json` (`0o600` on Unix) untouched.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use agistack_mcp_plugin::{
    decode_config_store_value, encode_config_store_value, DiskMcpServerConfig, McpClientFactory,
    McpConfigStore, McpError, PersistedMcpServerConfig, MCP_PLUGIN_ID,
};
use agistack_plugins::PluginManager;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, InMemoryScopedStorage, PluginHttpRequest, PrincipalContext, ScopedStoragePort,
};
use agistack_vault_auth::ApplicationCredentialVault;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::adapters::VaultScopedSecretAdapter;

struct SharedKvMcpStore {
    storage: Arc<InMemoryScopedStorage>,
}

#[async_trait]
impl McpConfigStore for SharedKvMcpStore {
    async fn load_entries(&self) -> Result<Option<Vec<DiskMcpServerConfig>>, McpError> {
        let raw = self
            .storage
            .get_value("default", MCP_PLUGIN_ID, "mcp_servers_v1")
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))?;
        raw.map(decode_config_store_value).transpose()
    }

    async fn save_entries(&self, entries: &[PersistedMcpServerConfig]) -> Result<(), McpError> {
        let val = encode_config_store_value(entries)?;
        self.storage
            .set_value("default", MCP_PLUGIN_ID, "mcp_servers_v1", val)
            .await
            .map_err(|e| McpError::SecretStore(e.to_string()))
    }
}

async fn spawn_mock_http_mcp(
    expected_token: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_auth = Arc::new(RwLock::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_auth);
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let seen = Arc::clone(&seen_bg);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let auth_ok = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .is_some_and(|l| l.contains(expected_token));
                if let Ok(mut g) = seen.write() {
                    g.push(if auth_ok { "ok".into() } else { "bad".into() });
                }
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                let id = parsed.get("id").cloned().unwrap_or(json!(1));
                let method = parsed.get("method").and_then(Value::as_str).unwrap_or("");
                let resp_json = if !auth_ok {
                    let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                } else if method == "initialize" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": {},
                            "serverInfo": { "name": "mock-http", "version": "0.1.0" }
                        }
                    })
                } else if method == "tools/list" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping_cloud",
                                "description": "Cloud ping tool",
                                "inputSchema": { "type": "object", "properties": {} }
                            }]
                        }
                    })
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "ok": true } })
                };
                let bytes = serde_json::to_vec(&resp_json).unwrap();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&bytes).await;
            });
        }
    });
    (format!("http://{addr}/mcp"), handle)
}

async fn call_mcp_route(
    kernel: &HostKernel,
    method: &str,
    path: &str,
    principal: &PrincipalContext,
    body: Option<Value>,
) -> (u16, Value) {
    let matched = kernel
        .routes()
        .match_route(MCP_PLUGIN_ID, method, path)
        .unwrap_or_else(|| panic!("route {method} {path} not found"));
    let req = PluginHttpRequest {
        method: method.to_string(),
        plugin_id: MCP_PLUGIN_ID.to_string(),
        relative_path: path.to_string(),
        full_path: matched.info.full_path.clone(),
        path_params: matched.path_params,
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: body
            .map(|b| serde_json::to_vec(&b).unwrap())
            .unwrap_or_default(),
        principal: principal.clone(),
        trace_id: "mcp-cloud-kv-test".to_string(),
    };
    let resp = (matched.handler)(req).await;
    let json_body: Value = serde_json::from_slice(resp.body_bytes()).unwrap_or(Value::Null);
    (resp.status, json_body)
}

async fn boot_cloud_replica(
    dir: &Path,
    vault: Arc<ApplicationCredentialVault>,
    kv_store: Arc<dyn McpConfigStore>,
) -> (HostKernel, Arc<PluginManager>) {
    let kernel = HostKernel::new("cloud");
    kernel.attach_secret_port(Arc::new(VaultScopedSecretAdapter::new(vault)));
    let pm = PluginManager::new(
        "cloud",
        dir,
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm.register_native_plugin(Arc::new(
        McpClientFactory::new(dir.join("mcp_servers.json")).with_config_store(kv_store),
    ));
    pm.bootstrap_all(&[MCP_PLUGIN_ID.to_string()]).await;
    (kernel, pm)
}

fn cloud_superadmin() -> PrincipalContext {
    PrincipalContext::system()
}

#[tokio::test]
async fn cloud_kv_persists_scrubbed_mcp_servers_across_replicas_without_local_file() {
    agistack_net_guard::with_global_policy_async(
        agistack_net_guard::GlobalNetworkPolicyConfig::unrestricted(),
        || async {
            let secret_token = "super-secret-cloud-mcp-token-xyz";
            let (mcp_url, server_handle) = spawn_mock_http_mcp(secret_token).await;

            let vault_dir = tempfile::tempdir().unwrap();
            let dir_a = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();
            let shared_vault =
                Arc::new(ApplicationCredentialVault::open(vault_dir.path()).unwrap());
            let shared_kv_raw = Arc::new(InMemoryScopedStorage::new());
            let shared_kv: Arc<dyn McpConfigStore> = Arc::new(SharedKvMcpStore {
                storage: Arc::clone(&shared_kv_raw),
            });

            let (kernel_a, _pm_a) = boot_cloud_replica(
                dir_a.path(),
                Arc::clone(&shared_vault),
                Arc::clone(&shared_kv),
            )
            .await;
            let (kernel_b, _pm_b) = boot_cloud_replica(
                dir_b.path(),
                Arc::clone(&shared_vault),
                Arc::clone(&shared_kv),
            )
            .await;

            let admin = cloud_superadmin();
            let (status, body) = call_mcp_route(
                &kernel_a,
                "POST",
                "/servers",
                &admin,
                Some(json!({
                    "name": "shared-http",
                    "transport": "http",
                    "url": mcp_url,
                    "bearer_token": secret_token,
                })),
            )
            .await;
            assert_eq!(status, 200, "POST /servers failed: {body}");
            assert_eq!(body["tool_count"], 1);

            // Pod-local mcp_servers.json MUST NOT be created on either replica.
            assert!(
                !dir_a.path().join("mcp_servers.json").exists(),
                "Cloud KV mode must not write Pod-local mcp_servers.json on replica A"
            );
            assert!(
                !dir_b.path().join("mcp_servers.json").exists(),
                "Cloud KV mode must not write Pod-local mcp_servers.json on replica B"
            );

            // Shared KV entry MUST hold the server metadata WITHOUT plaintext secret.
            let persisted = shared_kv_raw
                .get_value("default", MCP_PLUGIN_ID, "mcp_servers_v1")
                .await
                .unwrap()
                .expect("shared KV must contain mcp_servers_v1");
            let persisted_text = serde_json::to_string(&persisted).unwrap();
            assert!(persisted_text.contains("shared-http"));
            assert!(
                !persisted_text.contains(secret_token),
                "shared KV must never store plaintext bearer token: {persisted_text}"
            );

            // Replica B immediately sees the server & hydrated tools via GET /servers.
            let (list_status, list_body) =
                call_mcp_route(&kernel_b, "GET", "/servers", &admin, None).await;
            assert_eq!(list_status, 200);
            let arr = list_body.as_array().expect("servers array");
            assert_eq!(arr.len(), 1);
            assert_eq!(arr[0]["name"], "shared-http");
            assert_eq!(arr[0]["tool_count"], 1);

            // Replica B deletes the server -> Replica A observes removal on next GET /servers.
            let (del_status, del_body) =
                call_mcp_route(&kernel_b, "DELETE", "/servers/shared-http", &admin, None).await;
            assert_eq!(del_status, 200);
            assert_eq!(del_body["removed"], true);

            let (after_status, after_body) =
                call_mcp_route(&kernel_a, "GET", "/servers", &admin, None).await;
            assert_eq!(after_status, 200);
            assert_eq!(after_body.as_array().unwrap().len(), 0);

            kernel_a.dispose().await;
            kernel_b.dispose().await;
            server_handle.abort();
        },
    )
    .await;
}
